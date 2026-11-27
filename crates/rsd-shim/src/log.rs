//! The container log file, kept record-aligned: a record that cannot be written in full
//! (e.g. ENOSPC) is rolled back so it cannot corrupt the records after it, and a torn tail
//! left by a writer that died mid-record is cut off when the log is reopened.
use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::time::{Duration, Instant};

use rsd_runtime::logfmt::{self, Stream};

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

pub struct LogFile<W> {
    inner: W,
    /// Length of the record-aligned prefix.
    len: u64,
    /// The sink may hold a partial record past `len` (a rollback failed).
    dirty: bool,
    /// Inside a streak of failed appends.
    failing: bool,
    last_report: Option<Instant>,
}

impl LogFile<File> {
    /// Open (creating it and its directory) the log for appending.
    pub fn open(path: &Path) -> io::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new().create(true).read(true).append(true).mode(0o640).open(path)?;
        let size = file.metadata()?.len();
        let len = valid_prefix(&file, size)?;
        if len < size {
            // A previous writer died mid-record (or the tail is garbage): cut it off, or
            // every record appended after it would be unreadable.
            file.set_len(len)?;
        }
        Ok(Self::new(file, len))
    }

    pub fn sync(&self) -> io::Result<()> {
        self.inner.sync_all()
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

impl<W: Write + Truncate> LogFile<W> {
    pub fn new(inner: W, len: u64) -> Self {
        Self { inner, len, dirty: false, failing: false, last_report: None }
    }

    /// Append one encoded record, all or nothing. Returns an error only when it should be
    /// reported: the first failure of a streak, then at most once per `REPORT_EVERY`.
    pub fn append(&mut self, rec: &[u8]) -> Option<io::Error> {
        match self.try_append(rec) {
            Ok(()) => {
                self.failing = false;
                None
            }
            Err(e) => {
                let due = !self.failing || self.last_report.is_none_or(|t| t.elapsed() >= REPORT_EVERY);
                self.failing = true;
                if due {
                    self.last_report = Some(Instant::now());
                    Some(e)
                } else {
                    None
                }
            }
        }
    }

    fn try_append(&mut self, rec: &[u8]) -> io::Result<()> {
        if self.dirty {
            self.inner.truncate_to(self.len)?;
            self.dirty = false;
        }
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
            let mut l = LogFile::open(&path).unwrap();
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
        let l = LogFile::open(&path).unwrap();
        assert_eq!((l.len, std::fs::metadata(&path).unwrap().len()), (good, good));
        let empty = dir.path().join("new.log");
        assert_eq!(LogFile::open(&empty).unwrap().len, 0);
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
        l.last_report = Instant::now().checked_sub(REPORT_EVERY);
        assert!(l.append(b"c").is_some(), "reported again after the interval");
        l.inner.budget = 10;
        assert!(l.append(b"d").is_none());
        l.inner.budget = 0;
        assert!(l.append(b"e").is_some(), "a new streak is reported");
    }
}
