//! Reading `container.log`: record scanning, `tail`, timestamps and following a live log.
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rsd_runtime::logfmt::{self, Record, Stream};
use tokio::sync::watch;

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

/// The last `n` lines of `records`, counted across both streams. A line may span several
/// records (a record need not end at `\n`); the record holding the first kept line start
/// is cut there.
pub fn tail_lines(records: &[Record], n: usize) -> Vec<Record> {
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
}
