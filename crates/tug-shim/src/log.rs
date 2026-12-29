//! The container log file, kept record-aligned: a record that cannot be written in full
//! (e.g. ENOSPC) is rolled back so it cannot corrupt the records after it, and a torn tail
//! left by a writer that died mid-record is cut off when the log is reopened.
//!
//! With a size limit, the log rotates between records: the current file is renamed to
//! `container.log.<start>` (see [`tug_runtime::logseg`]), a new one is created, and the oldest
//! files beyond the limit are deleted. A failed rotation never stops logging.
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tug_runtime::LogLimits;
use tug_runtime::logfmt::{self, Stream};
use tug_runtime::logseg;

/// Report write errors at most this often while they keep happening.
const REPORT_EVERY: Duration = Duration::from_secs(10);

/// A sink that can be cut back to a known length.
pub trait Truncate {
    fn truncate_to(&mut self, len: u64) -> io::Result<()>;
}

impl Truncate for File {
    fn truncate_to(&mut self, len: u64) -> io::Result<()> {
        self.set_len(len)?;
        self.seek(SeekFrom::End(0)).map(drop)
    }
}

/// A sink that can start a new segment.
pub trait Rotate {
    /// Keep the current segment, which starts at logical offset `base`, as an old one and
    /// write to a new, empty one. On error, writes keep going to the current segment.
    fn rotate(&mut self, base: u64) -> io::Result<()>;
    /// Delete the oldest old segments until at most `keep` remain.
    fn prune(&mut self, keep: usize) -> io::Result<()>;
}

/// The current segment on disk.
pub struct SegmentFile {
    file: File,
    /// `<dir>/container.log`.
    path: PathBuf,
    /// The file was renamed away and could not be renamed back.
    renamed: bool,
    /// [`create_segment`]; replaced by tests to make it fail.
    create: fn(&Path) -> io::Result<File>,
}

impl Write for SegmentFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Truncate for SegmentFile {
    fn truncate_to(&mut self, len: u64) -> io::Result<()> {
        self.file.truncate_to(len)
    }
}

impl Rotate for SegmentFile {
    fn rotate(&mut self, base: u64) -> io::Result<()> {
        // The next base is computed from this file's length, so it must be on disk first.
        self.file.sync_all()?;
        let old = self.path.with_file_name(logseg::segment_name(base));
        if !self.renamed {
            fs::rename(&self.path, &old)?;
        }
        match (self.create)(&self.path) {
            Ok(file) => {
                self.file = file;
                self.renamed = false;
                Ok(())
            }
            Err(e) => {
                // Old segments are never written, so put the name back. If that fails too,
                // the next attempt only has to create the new file.
                self.renamed = fs::rename(&old, &self.path).is_err();
                Err(e)
            }
        }
    }

    fn prune(&mut self, keep: usize) -> io::Result<()> {
        let mut old = old_segments(dir_of(&self.path))?;
        old.sort_unstable_by_key(|(start, _)| *start);
        let excess = old.len().saturating_sub(keep);
        let mut result = Ok(());
        for (_, path) in &old[..excess] {
            match fs::remove_file(path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => result = result.and(Err(e)),
                _ => {}
            }
        }
        result
    }
}

fn dir_of(path: &Path) -> &Path {
    path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

/// The old segments in `dir` as (start, path), unordered.
fn old_segments(dir: &Path) -> io::Result<Vec<(u64, PathBuf)>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if let Some(start) = entry.file_name().to_str().and_then(logseg::parse_segment_name)
            && entry.file_type()?.is_file()
        {
            out.push((start, entry.path()));
        }
    }
    Ok(out)
}

/// The logical offset just past the newest old segment (0 without one).
fn base_offset(dir: &Path) -> io::Result<u64> {
    match old_segments(dir)?.into_iter().max_by_key(|(start, _)| *start) {
        Some((start, path)) => Ok(start + fs::metadata(path)?.len()),
        None => Ok(0),
    }
}

fn open_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true).append(true).mode(0o640);
    options
}

fn create_segment(path: &Path) -> io::Result<File> {
    open_options().create_new(true).open(path)
}

/// Rate limit for one kind of repeating error.
#[derive(Default)]
struct Streak {
    failing: bool,
    last_report: Option<Instant>,
}

impl Streak {
    /// Returns `e` if it should be reported: the first failure of a streak, then at most once
    /// per `REPORT_EVERY`.
    fn fail(&mut self, e: io::Error) -> Option<io::Error> {
        let due = !self.failing || self.last_report.is_none_or(|t| t.elapsed() >= REPORT_EVERY);
        self.failing = true;
        due.then(|| {
            self.last_report = Some(Instant::now());
            e
        })
    }
}

pub struct LogFile<W> {
    inner: W,
    /// Length of the record-aligned prefix of the current segment.
    len: u64,
    /// Logical offset of the current segment's first byte.
    base: u64,
    limits: LogLimits,
    /// The sink may hold a partial record past `len` (a rollback failed).
    dirty: bool,
    writes: Streak,
    /// Separate from `writes`: appends succeed while rotation keeps failing.
    rotations: Streak,
}

impl LogFile<SegmentFile> {
    /// Open (creating it and its directory) the log for appending. `path` is the current
    /// segment, `<dir>/container.log`; old segments are looked for next to it.
    pub fn open(path: &Path, limits: LogLimits) -> io::Result<Self> {
        let dir = dir_of(path);
        fs::create_dir_all(dir)?;
        let base = base_offset(dir)?;
        let file = open_options().create(true).open(path)?;
        let size = file.metadata()?.len();
        let len = valid_prefix(&file, size)?;
        if len < size {
            // A previous writer died mid-record (or the tail is garbage): cut it off, or
            // every record appended after it would be unreadable.
            file.set_len(len)?;
        }
        let inner = SegmentFile { file, path: path.to_path_buf(), renamed: false, create: create_segment };
        Ok(Self { base, limits, ..Self::new(inner, len) })
    }

    pub fn sync(&self) -> io::Result<()> {
        self.inner.file.sync_all()
    }
}

/// Length of the longest prefix of `file` (`size` bytes) made of complete, valid log
/// records. Only the headers are read; payloads are skipped.
fn valid_prefix(file: &File, size: u64) -> io::Result<u64> {
    let mut pos = 0u64;
    let mut header = [0u8; logfmt::HEADER_LEN];
    while size - pos >= logfmt::HEADER_LEN as u64 {
        file.read_exact_at(&mut header, pos)?;
        let len = match logfmt::decode_header(&header) {
            // Exit records only exist on attach/exec sockets, never in the log.
            Ok((Stream::Exit, ..)) | Err(_) => break,
            Ok((_, _, len)) => len as u64,
        };
        let end = pos + logfmt::HEADER_LEN as u64 + len;
        if end > size {
            break;
        }
        pos = end;
    }
    Ok(pos)
}

impl<W: Write + Truncate + Rotate> LogFile<W> {
    /// A log with no size limit over `inner`, which holds `len` bytes of records.
    pub fn new(inner: W, len: u64) -> Self {
        Self {
            inner,
            len,
            base: 0,
            limits: LogLimits::default(),
            dirty: false,
            writes: Streak::default(),
            rotations: Streak::default(),
        }
    }

    /// Append one encoded record, all or nothing, rotating first if it would not fit. Returns
    /// an error only when it should be reported: the first failure of a streak, then at most
    /// once per `REPORT_EVERY`. A rotation error does not mean the record was lost.
    pub fn append(&mut self, rec: &[u8]) -> Option<io::Error> {
        let rotation = self.rotate_if_full(rec.len() as u64);
        let report = match self.try_append(rec) {
            Ok(()) => {
                self.writes.failing = false;
                None
            }
            Err(e) => self.writes.fail(e),
        };
        report.or_else(|| {
            let e = rotation?.err()?;
            self.rotations.fail(io::Error::new(e.kind(), format!("rotate: {e}")))
        })
    }

    /// `None` if no rotation was needed for a record of `incoming` bytes.
    fn rotate_if_full(&mut self, incoming: u64) -> Option<io::Result<()>> {
        let max = self.limits.max_size;
        if max == 0 || self.len == 0 || self.len.saturating_add(incoming) <= max {
            return None;
        }
        Some(self.rotate())
    }

    fn rotate(&mut self) -> io::Result<()> {
        // A partial record must not end up in an old segment.
        self.repair()?;
        self.inner.rotate(self.base)?;
        self.base += self.len;
        self.len = 0;
        // The current segment is one of the `max_files`.
        self.inner.prune(self.limits.max_files.max(2) as usize - 1)?;
        self.rotations.failing = false;
        Ok(())
    }

    fn repair(&mut self) -> io::Result<()> {
        if self.dirty {
            self.inner.truncate_to(self.len)?;
            self.dirty = false;
        }
        Ok(())
    }

    fn try_append(&mut self, rec: &[u8]) -> io::Result<()> {
        self.repair()?;
        match self.inner.write_all(rec) {
            Ok(()) => {
                self.len += rec.len() as u64;
                Ok(())
            }
            Err(e) => {
                if self.inner.truncate_to(self.len).is_err() {
                    self.dirty = true;
                }
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Accepts `budget` more bytes, then fails every write (after a partial one).
    struct Fake {
        data: Vec<u8>,
        budget: usize,
        truncate_fails: bool,
    }

    impl Write for Fake {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.budget == 0 {
                return Err(io::Error::from_raw_os_error(libc::ENOSPC));
            }
            let n = buf.len().min(self.budget);
            self.budget -= n;
            self.data.extend_from_slice(&buf[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Truncate for Fake {
        fn truncate_to(&mut self, len: u64) -> io::Result<()> {
            if self.truncate_fails {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            self.data.truncate(len as usize);
            Ok(())
        }
    }

    impl Rotate for Fake {
        fn rotate(&mut self, _base: u64) -> io::Result<()> {
            unreachable!("no size limit")
        }
        fn prune(&mut self, _keep: usize) -> io::Result<()> {
            unreachable!("no size limit")
        }
    }

    fn log(budget: usize) -> LogFile<Fake> {
        LogFile::new(Fake { data: Vec::new(), budget, truncate_fails: false }, 0)
    }

    /// Two complete records followed by `tail`; returns (bytes, end of record 2).
    fn torn(tail: &[u8]) -> (Vec<u8>, u64) {
        let mut out = Vec::new();
        logfmt::encode(Stream::Stdout, 1, b"one\n", &mut out);
        logfmt::encode(Stream::Stderr, 2, b"two\n", &mut out);
        let good = out.len() as u64;
        out.extend_from_slice(tail);
        (out, good)
    }

    #[test]
    fn open_repairs_a_torn_tail() {
        let mut third = Vec::new();
        logfmt::encode(Stream::Stdout, 3, b"three\n", &mut third);
        let mut garbage = third.clone();
        garbage[0] = 9;
        let cases: [(&str, &[u8]); 5] = [
            ("header only", &third[..logfmt::HEADER_LEN]),
            ("partial header", &third[..5]),
            ("half body", &third[..third.len() - 3]),
            ("garbage stream byte", &garbage),
            ("exit record", &{
                let mut e = Vec::new();
                logfmt::encode_exit(0, &mut e);
                e
            }),
        ];
        for (name, tail) in cases {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("logs/container.log");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let (bytes, good) = torn(tail);
            std::fs::write(&path, &bytes).unwrap();
            let mut l = LogFile::open(&path, LogLimits::default()).unwrap();
            assert_eq!(std::fs::metadata(&path).unwrap().len(), good, "{name}");
            assert_eq!(l.len, good, "{name}");
            let mut rec = Vec::new();
            logfmt::encode(Stream::Stdout, 4, b"four\n", &mut rec);
            assert!(l.append(&rec).is_none());
            let recs: Vec<_> = logfmt::Reader::new(std::fs::File::open(&path).unwrap()).map(Result::unwrap).collect();
            let data: Vec<&[u8]> = recs.iter().map(|r| r.data.as_slice()).collect();
            assert_eq!(data, [&b"one\n"[..], b"two\n", b"four\n"], "{name}");
        }
    }

    #[test]
    fn open_keeps_an_intact_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("container.log");
        let (bytes, good) = torn(b"");
        std::fs::write(&path, &bytes).unwrap();
        let l = LogFile::open(&path, LogLimits::default()).unwrap();
        assert_eq!((l.len, std::fs::metadata(&path).unwrap().len()), (good, good));
        let empty = dir.path().join("new.log");
        assert_eq!(LogFile::open(&empty, LogLimits::default()).unwrap().len, 0);
    }

    #[test]
    fn partial_write_is_rolled_back() {
        let mut l = log(6);
        assert!(l.append(b"abcd").is_none());
        assert!(l.append(b"efgh").is_some(), "half-written record fails");
        assert_eq!(l.inner.data, b"abcd", "partial record removed");
        l.inner.budget = 100;
        assert!(l.append(b"ijkl").is_none());
        assert_eq!(l.inner.data, b"abcdijkl");
    }

    #[test]
    fn failed_rollback_is_retried_before_the_next_record() {
        let mut l = log(6);
        l.append(b"abcd");
        l.inner.truncate_fails = true;
        assert!(l.append(b"efgh").is_some());
        assert_eq!(l.inner.data, b"abcdef");
        l.inner.budget = 100;
        l.append(b"ijkl"); // still failing (and in the same streak, so not reported)
        assert_eq!(l.inner.data, b"abcdef", "nothing appended after a partial record");
        l.inner.truncate_fails = false;
        assert!(l.append(b"mnop").is_none());
        assert_eq!(l.inner.data, b"abcdmnop");
    }

    #[test]
    fn errors_are_reported_once_per_streak() {
        let mut l = log(0);
        assert!(l.append(b"a").is_some());
        assert!(l.append(b"b").is_none(), "same streak, within the interval");
        l.writes.last_report = Instant::now().checked_sub(REPORT_EVERY);
        assert!(l.append(b"c").is_some(), "reported again after the interval");
        l.inner.budget = 10;
        assert!(l.append(b"d").is_none());
        l.inner.budget = 0;
        assert!(l.append(b"e").is_some(), "a new streak is reported");
    }

    /// A stdout record of exactly `size` bytes, its payload tagged with `i`.
    fn record(i: usize, size: usize) -> Vec<u8> {
        let data = format!("{i:0width$}", width = size - logfmt::HEADER_LEN);
        let mut out = Vec::new();
        logfmt::encode(Stream::Stdout, i as u64, data.as_bytes(), &mut out);
        out
    }

    fn limits(max_size: u64, max_files: u32) -> LogLimits {
        LogLimits { max_size, max_files }
    }

    /// File names in `dir`, sorted: the current segment first, then old ones by start.
    fn names(dir: &Path) -> Vec<String> {
        let mut out: Vec<String> =
            fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        out.sort();
        out
    }

    /// Old segments by start, then the current one.
    fn contents(dir: &Path) -> Vec<Vec<u8>> {
        let mut names = names(dir);
        names.rotate_left(1);
        names.iter().map(|n| fs::read(dir.join(n)).unwrap()).collect()
    }

    #[test]
    fn rotates_at_max_size_and_keeps_max_files() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("container.log");
        let mut l = LogFile::open(&path, limits(4096, 3)).unwrap();
        let mut written = Vec::new();
        for i in 0..1000 {
            let rec = record(i, 100);
            assert!(l.append(&rec).is_none());
            written.extend_from_slice(&rec);
        }
        // 40 records of 100 bytes fit in 4096, and 1000 = 25 * 40.
        let expected = ["container.log".to_string(), logseg::segment_name(22 * 4000), logseg::segment_name(23 * 4000)];
        assert_eq!(names(tmp.path()), expected);
        let kept = contents(tmp.path());
        assert!(kept.iter().all(|c| c.len() <= 4096));
        let kept = kept.concat();
        assert_eq!(kept, written[written.len() - kept.len()..]);
        assert_eq!(l.base + l.len, written.len() as u64);

        // Reopening continues at the same logical offset.
        drop(l);
        let l = LogFile::open(&path, limits(4096, 3)).unwrap();
        assert_eq!((l.base, l.len), (24 * 4000, 4000));
    }

    #[test]
    fn oversized_record_gets_its_own_segment() {
        let tmp = tempfile::tempdir().unwrap();
        let mut l = LogFile::open(&tmp.path().join("container.log"), limits(256, 5)).unwrap();
        let recs = [record(0, 50), record(1, 1000), record(2, 50)];
        for rec in &recs {
            assert!(l.append(rec).is_none());
        }
        assert_eq!(contents(tmp.path()), recs);

        // As the very first record it does not leave an empty segment behind.
        let tmp = tempfile::tempdir().unwrap();
        let mut l = LogFile::open(&tmp.path().join("container.log"), limits(256, 5)).unwrap();
        assert!(l.append(&recs[1]).is_none());
        assert_eq!(names(tmp.path()), ["container.log"]);
    }

    #[test]
    fn reopen_after_crash_between_rename_and_create() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join(logseg::segment_name(0)), record(0, 100)).unwrap();
        fs::write(tmp.path().join(logseg::segment_name(100)), record(1, 60)).unwrap();
        let mut l = LogFile::open(&tmp.path().join("container.log"), limits(4096, 3)).unwrap();
        assert_eq!((l.base, l.len), (160, 0));
        assert!(l.append(&record(2, 100)).is_none());
        assert_eq!(fs::read(tmp.path().join("container.log")).unwrap(), record(2, 100));
    }

    #[test]
    fn rotation_failure_keeps_logging() {
        let tmp = tempfile::tempdir().unwrap();
        // A directory where the old segment would go makes the rename fail, even for root.
        let blocker = tmp.path().join(logseg::segment_name(0));
        fs::create_dir(&blocker).unwrap();
        let mut l = LogFile::open(&tmp.path().join("container.log"), limits(256, 3)).unwrap();
        assert!(l.append(&record(0, 200)).is_none());
        let e = l.append(&record(1, 200)).expect("reported");
        assert!(e.to_string().starts_with("rotate: "), "{e}");
        assert!(l.append(&record(2, 200)).is_none(), "reported once");
        let all = [record(0, 200), record(1, 200), record(2, 200)].concat();
        assert_eq!(fs::read(tmp.path().join("container.log")).unwrap(), all);

        // Retried on the next record.
        fs::remove_dir(&blocker).unwrap();
        assert!(l.append(&record(3, 200)).is_none());
        assert_eq!(contents(tmp.path()), [all, record(3, 200)]);
    }

    #[test]
    fn failed_create_puts_the_current_file_back() {
        let tmp = tempfile::tempdir().unwrap();
        let mut l = LogFile::open(&tmp.path().join("container.log"), limits(256, 3)).unwrap();
        l.inner.create = |_| Err(io::Error::from_raw_os_error(libc::EMFILE));
        assert!(l.append(&record(0, 200)).is_none());
        assert!(l.append(&record(1, 200)).is_some());
        assert_eq!(names(tmp.path()), ["container.log"]);
        assert_eq!(contents(tmp.path()), [[record(0, 200), record(1, 200)].concat()]);

        l.inner.create = create_segment;
        assert!(l.append(&record(2, 200)).is_none());
        assert_eq!(names(tmp.path()), ["container.log".to_string(), logseg::segment_name(0)]);
        assert_eq!(l.base, 400);
    }

    #[test]
    fn no_limit_never_rotates() {
        let tmp = tempfile::tempdir().unwrap();
        let mut l = LogFile::open(&tmp.path().join("container.log"), LogLimits::default()).unwrap();
        for i in 0..200 {
            assert!(l.append(&record(i, 1000)).is_none());
        }
        assert_eq!(names(tmp.path()), ["container.log"]);
        assert_eq!(l.len, 200_000);
    }
}
