//! Reading `container.log`: record scanning, `tail`, timestamps and following a live log.
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::watch;
use tug_runtime::logfmt::{self, Record, Stream};

use crate::sys::Inotify;

/// Query options of `GET /v1/containers/{id}/logs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogOptions {
    pub follow: bool,
    /// Last n lines only; `None` = everything.
    pub tail: Option<usize>,
    pub timestamps: bool,
    pub stdout: bool,
    pub stderr: bool,
    /// Start reading at this byte offset instead of the beginning.
    pub from_offset: Option<u64>,
}

impl Default for LogOptions {
    fn default() -> Self {
        Self { follow: false, tail: None, timestamps: false, stdout: true, stderr: true, from_offset: None }
    }
}

impl LogOptions {
    /// Whether records on `stream` are wanted (never `Exit` or `Stdin`).
    pub fn wants(&self, stream: Stream) -> bool {
        match stream {
            Stream::Stdout => self.stdout,
            Stream::Stderr => self.stderr,
            Stream::Stdin | Stream::Exit => false,
        }
    }
}

/// Decode records from `buf`, stopping at the first incomplete one. Errors (corrupt
/// headers) are returned with the records decoded before them.
fn parse_records(buf: &[u8]) -> (Vec<Record>, usize, Option<io::Error>) {
    let mut records = Vec::new();
    let mut pos = 0;
    loop {
        match logfmt::decode(&buf[pos..]) {
            Ok(Some((rec, used))) => {
                records.push(rec);
                pos += used;
            }
            Ok(None) => return (records, pos, None),
            Err(e) => return (records, pos, Some(e)),
        }
    }
}

/// All complete records at the start of `buf` and the number of bytes they span. A
/// partial (or corrupt) tail is left unconsumed.
pub fn read_records(buf: &[u8]) -> (Vec<Record>, usize) {
    let (records, used, err) = parse_records(buf);
    if let Some(e) = err {
        tracing::warn!("container log is corrupt after byte {used}: {e}");
    }
    (records, used)
}

/// Reads the log from an offset up to its length at open, one [`READ_CHUNK`] at a time, so
/// memory use does not depend on the size of the log.
#[derive(Debug)]
pub struct SnapshotReader {
    /// `None` once the snapshot is exhausted (or there is no log).
    file: Option<io::Take<File>>,
    /// Bytes read but not yet decoded (a partial record).
    buf: Vec<u8>,
    /// The offset just after the last complete record returned.
    end: u64,
}

impl SnapshotReader {
    /// A missing file is an empty log; an offset past the end is clamped to it.
    pub fn open(path: &Path, offset: u64) -> io::Result<Self> {
        let mut file = match File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(Self { file: None, buf: Vec::new(), end: offset });
            }
            Err(e) => return Err(e),
        };
        let len = file.metadata()?.len();
        let start = offset.min(len);
        file.seek(SeekFrom::Start(start))?;
        Ok(Self { file: Some(file.take(len - start)), buf: Vec::new(), end: start })
    }

    /// The next complete records; `None` at the end, at a partial record or after a
    /// corrupt header.
    pub fn next_batch(&mut self) -> io::Result<Option<Vec<Record>>> {
        let Some(file) = self.file.as_mut() else { return Ok(None) };
        loop {
            let n = Read::by_ref(file).take(READ_CHUNK).read_to_end(&mut self.buf)?;
            let (records, used, err) = parse_records(&self.buf);
            self.buf.drain(..used);
            self.end += used as u64;
            if n == 0 || err.is_some() {
                if let Some(e) = err {
                    tracing::warn!("container log is corrupt after byte {}: {e}", self.end);
                }
                self.file = None;
                return Ok((!records.is_empty()).then_some(records));
            }
            // A record larger than one chunk needs more reads.
            if !records.is_empty() {
                return Ok(Some(records));
            }
        }
    }

    pub fn end(&self) -> u64 {
        self.end
    }
}

/// A record held by [`TailWindow`].
#[derive(Debug)]
struct Kept {
    rec: Record,
    /// Whether the record begins at a line start of its stream.
    begins: bool,
    /// Lines beginning inside this record.
    starts: usize,
}

/// The fewest trailing records that hold the last `n` lines of those pushed so far.
#[derive(Debug)]
struct TailWindow {
    n: usize,
    at_start: [bool; 4],
    /// Line starts in `kept`.
    lines: usize,
    kept: VecDeque<Kept>,
}

impl TailWindow {
    fn new(n: usize) -> Self {
        Self { n, at_start: [true; 4], lines: 0, kept: VecDeque::new() }
    }

    fn push(&mut self, rec: Record) {
        let slot = &mut self.at_start[rec.stream as usize];
        let begins = *slot;
        if let Some(&last) = rec.data.last() {
            *slot = last == b'\n';
        }
        let inner =
            rec.data.len().checked_sub(1).map_or(0, |end| rec.data[..end].iter().filter(|&&b| b == b'\n').count());
        let starts = inner + usize::from(begins && !rec.data.is_empty());
        self.lines += starts;
        self.kept.push_back(Kept { rec, begins, starts });
        // Drop the front while what follows it still holds n line starts.
        while let Some(front) = self.kept.front()
            && self.lines - front.starts >= self.n
        {
            self.lines -= front.starts;
            self.kept.pop_front();
        }
    }

    /// The last `n` lines, cutting the front record at the first of them.
    fn finish(mut self) -> Vec<Record> {
        if self.lines >= self.n
            && let Some(front) = self.kept.front_mut()
        {
            // Which of the front record's line starts, counted from its end, comes first.
            let nth = self.n - (self.lines - front.starts);
            // `begins` was recorded on push: the dropped records are needed to know it.
            let data = &front.rec.data;
            let starts = (1..data.len()).rev().filter(|&p| data[p - 1] == b'\n');
            let cut = starts.chain(front.begins.then_some(0)).take(nth).last();
            if let Some(p) = cut {
                front.rec.data.drain(..p);
            }
        }
        self.kept.into_iter().map(|k| k.rec).collect()
    }
}

/// The next record of a log, or `None` at the end or at a partial record.
fn next_record(r: &mut impl Read) -> io::Result<Option<Record>> {
    let partial = |e: io::Error| if e.kind() == io::ErrorKind::UnexpectedEof { Ok(None) } else { Err(e) };
    let mut header = [0; logfmt::HEADER_LEN];
    if let Err(e) = r.read_exact(&mut header) {
        return partial(e);
    }
    let (stream, ts_nanos, len) = logfmt::decode_header(&header)?;
    let mut data = vec![0; len];
    if let Err(e) = r.read_exact(&mut data) {
        return partial(e);
    }
    Ok(Some(Record { stream, ts_nanos, data }))
}

/// The last `n` lines of the wanted records in the log at `path`, counted as one sequence
/// across streams, and the offset just after the last complete record. Memory use depends
/// on the size of those lines, not of the file. A missing file is an empty log.
pub fn read_tail(path: &Path, n: usize, wants: impl Fn(Stream) -> bool) -> io::Result<(Vec<Record>, u64)> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
        Err(e) => return Err(e),
    };
    // Stop at today's end: a fast writer must not keep the read going for ever.
    let len = file.metadata()?.len();
    let mut reader = BufReader::new(file.take(len));
    let mut window = TailWindow::new(n);
    let mut end = 0;
    loop {
        match next_record(&mut reader) {
            Ok(Some(rec)) => {
                end += (logfmt::HEADER_LEN + rec.data.len()) as u64;
                if wants(rec.stream) {
                    window.push(rec);
                }
            }
            Ok(None) => break,
            // `decode_header` rejected the record.
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                tracing::warn!("container log is corrupt after byte {end}: {e}");
                break;
            }
            Err(e) => return Err(e),
        }
    }
    Ok((window.finish(), end))
}

/// Prefixes every line with its record's timestamp, tracking line starts per stream so
/// a line split across records is stamped once.
#[derive(Debug, Clone)]
pub struct LineStamper {
    at_start: [bool; 4],
}

impl Default for LineStamper {
    fn default() -> Self {
        Self { at_start: [true; 4] }
    }
}

impl LineStamper {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append `rec.data` to `out` with `rfc3339_nanos(ts) + " "` before each line start.
    pub fn stamp(&mut self, rec: &Record, out: &mut Vec<u8>) {
        let slot = &mut self.at_start[rec.stream as usize];
        let mut stamp: Option<String> = None;
        for piece in rec.data.split_inclusive(|&b| b == b'\n') {
            if *slot {
                let s = stamp.get_or_insert_with(|| rfc3339_nanos(rec.ts_nanos));
                out.extend_from_slice(s.as_bytes());
                out.push(b' ');
            }
            out.extend_from_slice(piece);
            *slot = piece.last() == Some(&b'\n');
        }
    }
}

/// Howard Hinnant's civil-from-days: days since 1970-01-01 → (year, month, day).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    // Both values are small and positive (1..=31, 1..=12).
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// `2026-12-04T10:00:00.123456789Z` for nanoseconds since the epoch.
pub fn rfc3339_nanos(ts_nanos: u64) -> String {
    let secs = ts_nanos / 1_000_000_000;
    let nanos = ts_nanos % 1_000_000_000;
    // u64 seconds / 86400 always fits in i64.
    let (y, mo, d) = civil((secs / 86_400) as i64);
    let sod = secs % 86_400;
    format!("{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}.{nanos:09}Z", sod / 3600, sod / 60 % 60, sod % 60)
}

/// Safety net against missed inotify events (and the only wake-up without inotify).
const FOLLOW_TICK: Duration = Duration::from_secs(1);

/// Upper bound on one read of new log data, so a large backlog never blocks the runtime
/// thread (or allocates) in one go.
const READ_CHUNK: u64 = 64 * 1024;

/// Follows a growing `container.log` from a byte offset.
#[derive(Debug)]
pub struct LogFollower {
    path: PathBuf,
    /// `None` until the file exists.
    file: Option<File>,
    offset: u64,
    /// Bytes read but not yet decoded (a partial record).
    buf: Vec<u8>,
    /// `None` when inotify is unavailable (e.g. `max_user_instances` exhausted): the
    /// follower then polls every `FOLLOW_TICK` instead of failing the stream.
    inotify: Option<Inotify>,
    exit_closed: bool,
}

impl LogFollower {
    /// Follow `log` (inside `dir`, which is watched) starting at byte `offset`. A missing
    /// log file is fine: it is opened once it appears.
    pub fn open(dir: &Path, log: &Path, offset: u64) -> io::Result<Self> {
        let inotify = match Inotify::watch_dir(dir) {
            Ok(i) => Some(i),
            Err(e) => {
                tracing::warn!("inotify on {}: {e}; falling back to polling", dir.display());
                None
            }
        };
        let mut f = Self { path: log.to_path_buf(), file: None, offset, buf: Vec::new(), inotify, exit_closed: false };
        f.ensure_open()?;
        Ok(f)
    }

    /// Continue from byte `offset` instead.
    pub fn seek_to(&mut self, offset: u64) -> io::Result<()> {
        self.offset = offset;
        self.buf.clear();
        if let Some(file) = self.file.as_mut() {
            file.seek(SeekFrom::Start(offset))?;
        }
        Ok(())
    }

    fn ensure_open(&mut self) -> io::Result<bool> {
        if self.file.is_none() {
            match File::open(&self.path) {
                Ok(mut file) => {
                    file.seek(SeekFrom::Start(self.offset))?;
                    self.file = Some(file);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }

    /// Read whatever was appended since the last call and decode the complete records.
    fn read_new(&mut self) -> io::Result<Vec<Record>> {
        if !self.ensure_open()? {
            return Ok(Vec::new());
        }
        let Some(file) = self.file.as_mut() else { return Ok(Vec::new()) };
        let (records, used, err) = loop {
            let n = Read::by_ref(file).take(READ_CHUNK).read_to_end(&mut self.buf)?;
            self.offset += n as u64;
            let parsed = parse_records(&self.buf);
            // Keep reading only while a record larger than one chunk is still incomplete.
            if !parsed.0.is_empty() || parsed.2.is_some() || (n as u64) < READ_CHUNK {
                break parsed;
            }
        };
        self.buf.drain(..used);
        match err {
            Some(e) if records.is_empty() => Err(e),
            _ => Ok(records),
        }
    }

    /// The next batch of records, waiting for more when there is none. `None` once
    /// `done()` (the container is not running) and the file has no new data.
    pub async fn next_chunk(
        &mut self,
        exited: &mut watch::Receiver<u64>,
        done: impl Fn() -> bool,
    ) -> io::Result<Option<Vec<Record>>> {
        loop {
            let records = self.read_new()?;
            if !records.is_empty() {
                return Ok(Some(records));
            }
            if done() {
                let records = self.read_new()?;
                return Ok((!records.is_empty()).then_some(records));
            }
            let exit_open = !self.exit_closed;
            tokio::select! {
                r = async {
                    match self.inotify.as_mut() {
                        Some(i) => i.changed().await,
                        None => std::future::pending().await,
                    }
                } => r?,
                r = exited.changed(), if exit_open => {
                    if r.is_err() {
                        self.exit_closed = true;
                    }
                }
                () = tokio::time::sleep(FOLLOW_TICK) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn rec(stream: Stream, data: &str) -> Record {
        Record { stream, ts_nanos: 0, data: data.as_bytes().to_vec() }
    }

    fn texts(records: &[Record]) -> Vec<(Stream, String)> {
        records.iter().map(|r| (r.stream, String::from_utf8_lossy(&r.data).into_owned())).collect()
    }

    /// Reference for `read_tail`: the last `n` lines of `records`, counted across both streams. A line may span several
    /// records (a record need not end at `\n`); the record holding the first kept line start
    /// is cut there.
    fn tail_lines(records: &[Record], n: usize) -> Vec<Record> {
        if n == 0 {
            return Vec::new();
        }
        // Whether each record begins at a line start of its stream.
        let mut at_start = [true; 4];
        let begins: Vec<bool> = records
            .iter()
            .map(|r| {
                let slot = &mut at_start[r.stream as usize];
                let begins = *slot;
                if let Some(&last) = r.data.last() {
                    *slot = last == b'\n';
                }
                begins
            })
            .collect();
        let mut seen = 0;
        for (i, rec) in records.iter().enumerate().rev() {
            // Line starts within this record, last first.
            let starts = (1..rec.data.len()).rev().filter(|&p| rec.data[p - 1] == b'\n');
            let starts = starts.chain((begins[i] && !rec.data.is_empty()).then_some(0));
            for p in starts {
                seen += 1;
                if seen == n {
                    let mut out = Vec::with_capacity(records.len() - i);
                    out.push(Record { stream: rec.stream, ts_nanos: rec.ts_nanos, data: rec.data[p..].to_vec() });
                    out.extend_from_slice(&records[i + 1..]);
                    return out;
                }
            }
        }
        records.to_vec()
    }

    #[test]
    fn rfc3339_known_instants() {
        assert_eq!(rfc3339_nanos(0), "1970-01-01T00:00:00.000000000Z");
        assert_eq!(rfc3339_nanos(1_733_306_400_123_456_789), "2024-12-04T10:00:00.123456789Z");
        assert_eq!(rfc3339_nanos(951_782_400_000_000_001), "2000-02-29T00:00:00.000000001Z");
    }

    #[test]
    fn tail_counts_lines_across_streams_and_split_records() {
        let records = vec![
            rec(Stream::Stdout, "a\nb"),
            rec(Stream::Stdout, "c\n"),
            rec(Stream::Stderr, "e1\n"),
            rec(Stream::Stdout, "d\n"),
        ];
        assert_eq!(
            texts(&tail_lines(&records, 2)),
            vec![(Stream::Stderr, "e1\n".into()), (Stream::Stdout, "d\n".into())]
        );
        assert_eq!(
            texts(&tail_lines(&records, 3)),
            vec![
                (Stream::Stdout, "b".into()),
                (Stream::Stdout, "c\n".into()),
                (Stream::Stderr, "e1\n".into()),
                (Stream::Stdout, "d\n".into())
            ]
        );
        assert_eq!(tail_lines(&records, 4), records);
        assert_eq!(tail_lines(&records, 100), records);
        assert!(tail_lines(&records, 0).is_empty());
        // An unterminated last line counts as a line.
        let records = vec![rec(Stream::Stdout, "x\ny\nz")];
        assert_eq!(texts(&tail_lines(&records, 1)), vec![(Stream::Stdout, "z".into())]);
        assert_eq!(texts(&tail_lines(&records, 2)), vec![(Stream::Stdout, "y\nz".into())]);
    }

    #[test]
    fn stamper_prefixes_each_line_once_across_partial_records() {
        let mut s = LineStamper::new();
        let mut out = Vec::new();
        s.stamp(&Record { stream: Stream::Stdout, ts_nanos: 0, data: b"ab".to_vec() }, &mut out);
        s.stamp(&Record { stream: Stream::Stderr, ts_nanos: 1_000_000_000, data: b"x\n".to_vec() }, &mut out);
        s.stamp(&Record { stream: Stream::Stdout, ts_nanos: 2_000_000_000, data: b"c\nd\n".to_vec() }, &mut out);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "1970-01-01T00:00:00.000000000Z ab\
             1970-01-01T00:00:01.000000000Z x\n\
             c\n1970-01-01T00:00:02.000000000Z d\n"
        );
    }

    #[test]
    fn read_records_stops_at_partial_tail() {
        let mut buf = Vec::new();
        logfmt::encode(Stream::Stdout, 1, b"one\n", &mut buf);
        logfmt::encode(Stream::Stderr, 2, b"two\n", &mut buf);
        let complete = buf.len();
        let mut partial = Vec::new();
        logfmt::encode(Stream::Stdout, 3, b"three\n", &mut partial);
        buf.extend_from_slice(&partial[..partial.len() - 2]);
        let (records, used) = read_records(&buf);
        assert_eq!(used, complete);
        assert_eq!(texts(&records), vec![(Stream::Stdout, "one\n".into()), (Stream::Stderr, "two\n".into())]);
        assert_eq!(read_records(&buf[..5]), (Vec::new(), 0));
    }

    #[tokio::test]
    async fn follower_yields_appended_records_then_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("container.log");
        let mut old = Vec::new();
        logfmt::encode(Stream::Stdout, 1, b"old\n", &mut old);
        std::fs::write(&log, &old).unwrap();

        let (tx, mut rx) = watch::channel(0u64);
        let done = Arc::new(AtomicBool::new(false));
        let mut follower = LogFollower::open(dir.path(), &log, old.len() as u64).unwrap();

        let writer = {
            let (log, done) = (log.clone(), done.clone());
            tokio::spawn(async move {
                let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;
                let mut buf = Vec::new();
                logfmt::encode(Stream::Stdout, 2, b"first\n", &mut buf);
                // Write the record in two pieces: the follower must buffer the partial one.
                f.write_all(&buf[..4]).unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;
                f.write_all(&buf[4..]).unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;
                let mut buf = Vec::new();
                logfmt::encode(Stream::Stderr, 3, b"second\n", &mut buf);
                f.write_all(&buf).unwrap();
                done.store(true, Ordering::SeqCst);
                tx.send_modify(|n| *n += 1);
            })
        };

        let mut got = Vec::new();
        let finished = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(chunk) = follower.next_chunk(&mut rx, || done.load(Ordering::SeqCst)).await.unwrap() {
                got.extend(chunk);
            }
        })
        .await;
        assert!(finished.is_ok(), "follower did not finish");
        writer.await.unwrap();
        assert_eq!(texts(&got), vec![(Stream::Stdout, "first\n".into()), (Stream::Stderr, "second\n".into())]);
    }

    /// xorshift64.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    /// Empty records, several lines per record and lines spanning records, on both
    /// streams, sometimes ending in a partial record.
    fn random_log(rng: &mut Rng) -> Vec<u8> {
        let mut buf = Vec::new();
        for ts in 0..rng.below(12) {
            let stream = if rng.below(3) == 0 { Stream::Stderr } else { Stream::Stdout };
            let data: Vec<u8> = (0..rng.below(7)).map(|_| if rng.below(3) == 0 { b'\n' } else { b'a' }).collect();
            logfmt::encode(stream, ts, &data, &mut buf);
        }
        if rng.below(4) == 0 {
            let complete = buf.len();
            logfmt::encode(Stream::Stdout, 99, b"partial\n", &mut buf);
            buf.truncate(complete + 1 + rng.below((buf.len() - complete - 1) as u64) as usize);
        }
        buf
    }

    #[test]
    fn read_tail_matches_reference() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("container.log");
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        let filters: [fn(Stream) -> bool; 3] = [|_| true, |s| s == Stream::Stdout, |s| s == Stream::Stderr];
        for case in 0..2000 {
            let buf = random_log(&mut rng);
            std::fs::write(&log, &buf).unwrap();
            let (records, used) = read_records(&buf);
            for (filter, wants) in filters.iter().enumerate() {
                let wanted: Vec<Record> = records.iter().filter(|r| wants(r.stream)).cloned().collect();
                // There are never more lines than bytes, so this covers 0..=lines + 1.
                let bytes: usize = wanted.iter().map(|r| r.data.len()).sum();
                for n in 0..=bytes + 1 {
                    let got = read_tail(&log, n, wants).unwrap();
                    assert_eq!(got, (tail_lines(&wanted, n), used as u64), "case {case}, filter {filter}, n {n}");
                }
            }
        }
    }

    #[test]
    fn read_tail_stops_before_partial_and_corrupt_records() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("container.log");
        let mut good = Vec::new();
        logfmt::encode(Stream::Stdout, 1, b"one\n", &mut good);
        logfmt::encode(Stream::Stderr, 2, b"two\n", &mut good);
        let mut next = Vec::new();
        logfmt::encode(Stream::Stdout, 3, b"three\n", &mut next);
        let mut corrupt = next.clone();
        corrupt[0] = 9;
        corrupt.extend_from_slice(&next);
        // Partial header, partial payload, corrupt header followed by a good record.
        for tail in [&next[..5], &next[..next.len() - 2], &corrupt[..]] {
            std::fs::write(&log, [&good[..], tail].concat()).unwrap();
            for (n, want) in [(0, vec![]), (1, vec![(Stream::Stderr, "two\n".into())])] {
                let (records, end) = read_tail(&log, n, |_| true).unwrap();
                assert_eq!((texts(&records), end), (want, good.len() as u64));
            }
            // An unwanted record still moves the offset.
            let (records, end) = read_tail(&log, 5, |s| s == Stream::Stdout).unwrap();
            assert_eq!((texts(&records), end), (vec![(Stream::Stdout, "one\n".into())], good.len() as u64));
        }
    }

    #[test]
    fn read_tail_missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let got = read_tail(&dir.path().join("container.log"), 10, |_| true).unwrap();
        assert_eq!(got, (Vec::new(), 0));
    }

    #[test]
    fn tail_window_memory_is_bounded() {
        // A line break in the middle, so every line spans two records.
        let mut data = vec![b'a'; 100];
        data[50] = b'\n';
        let mut window = TailWindow::new(10);
        for ts_nanos in 0..200_000 {
            window.push(Record { stream: Stream::Stdout, ts_nanos, data: data.clone() });
            let held: usize = window.kept.iter().map(|k| k.rec.data.capacity()).sum();
            assert!(held <= 11 * data.len(), "{held} bytes held after record {ts_nanos}");
        }
        assert_eq!(window.finish().len(), 10);
    }
}
