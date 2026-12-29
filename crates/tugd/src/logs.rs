//! Reading a container's log: record scanning, `tail`, timestamps and following a live log.
//! The log may be rotated into several files (see [`segments`]); every offset here is logical.
pub mod segments;

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::watch;
use tug_runtime::logfmt::{self, Record, Stream};

use crate::sys::Inotify;
use segments::Part;

/// Query options of `GET /v1/containers/{id}/logs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogOptions {
    pub follow: bool,
    /// Last n lines only; `None` = everything.
    pub tail: Option<usize>,
    pub timestamps: bool,
    pub stdout: bool,
    pub stderr: bool,
    /// Start reading at this logical offset instead of the beginning.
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

/// The next thing a [`LogFollower`] has for its reader.
#[derive(Debug, PartialEq, Eq)]
pub enum Chunk {
    Records(Vec<Record>),
    /// This many bytes of the log (record headers included) were rotated away before they
    /// were read. It comes where they are missing.
    Lost(u64),
}

/// A message of tug's own among a container's output: one line on stderr. A `tty` reader's
/// terminal is raw, so its lines end in `\r\n`.
pub fn notice(message: &str, tty: bool) -> Record {
    let eol = if tty { "\r\n" } else { "\n" };
    let text = format!("tug: {message}{eol}");
    Record { stream: Stream::Stderr, ts_nanos: logfmt::now_nanos(), data: text.into_bytes() }
}

/// The [`notice`] telling a reader about a [`Chunk::Lost`].
pub fn lost_notice(bytes: u64, tty: bool) -> Record {
    notice(&format!("{bytes} bytes of output were lost: the log rotated before they were read"), tty)
}

fn warn_lost(path: &Path, bytes: u64) {
    tracing::warn!("{}: {bytes} bytes were rotated away before a reader got to them", path.display());
}

/// Reads the log from an offset up to its end at open, one [`READ_CHUNK`] at a time, so
/// memory use does not depend on the size of the log.
#[derive(Debug)]
pub struct SnapshotReader {
    /// The segment being read; `None` once the snapshot is exhausted (or there is no log).
    file: Option<io::Take<File>>,
    /// The segments after it.
    rest: std::vec::IntoIter<Part>,
    /// Bytes read but not yet decoded (a partial record).
    buf: Vec<u8>,
    /// The offset just after the last complete record returned.
    end: u64,
    /// The end of the last segment opened. `end` can fall short of it (a torn or corrupt
    /// tail), which is not a loss.
    covered: u64,
    /// Bytes rotated away under the reader and not yet taken.
    lost: u64,
    /// `container.log`.
    path: PathBuf,
}

impl SnapshotReader {
    /// `path` is that of `container.log`. A missing log is empty; an offset past the end is
    /// clamped to it, and one before the oldest kept segment starts there.
    pub fn open(path: &Path, offset: u64) -> io::Result<Self> {
        let parts = segments::parts(log_dir(path))?;
        let end = parts.last().map_or(offset, |last| offset.min(last.end()));
        let mut reader = Self {
            file: None,
            rest: parts.into_iter(),
            buf: Vec::new(),
            end,
            covered: end,
            lost: 0,
            path: path.to_path_buf(),
        };
        reader.advance()?;
        // What was rotated away before the log was opened is not this reader's loss.
        reader.lost = 0;
        Ok(reader)
    }

    /// Open the next segment with something at or after `end`, skipping those rotated away
    /// since they were listed.
    fn advance(&mut self) -> io::Result<()> {
        self.file = None;
        self.buf.clear();
        for part in self.rest.by_ref() {
            if part.end() <= self.end {
                continue;
            }
            let (start, len) = (part.start, part.len);
            let skip = self.end.saturating_sub(start);
            if let Some(file) = part.open(skip)? {
                self.lost += start.saturating_sub(self.end.max(self.covered));
                self.covered = start + len;
                self.end = start + skip;
                self.file = Some(file.take(len - skip));
                break;
            }
        }
        Ok(())
    }

    /// Bytes rotated away between the records returned so far and the next ones.
    pub fn take_lost(&mut self) -> u64 {
        let lost = std::mem::take(&mut self.lost);
        if lost > 0 {
            warn_lost(&self.path, lost);
        }
        lost
    }

    /// The next complete records (none if [`Self::take_lost`] has something to report
    /// first); `None` at the end. A partial record or a corrupt header
    /// ends its segment, so ends the log if that is the newest one.
    pub fn next_batch(&mut self) -> io::Result<Option<Vec<Record>>> {
        loop {
            let Some(file) = self.file.as_mut() else { return Ok(None) };
            let n = Read::by_ref(file).take(READ_CHUNK).read_to_end(&mut self.buf)?;
            let (records, used, err) = parse_records(&self.buf);
            self.buf.drain(..used);
            self.end += used as u64;
            if n == 0 || err.is_some() {
                if let Some(e) = err {
                    tracing::warn!("container log is corrupt after byte {}: {e}", self.end);
                }
                self.advance()?;
            }
            // A record larger than one chunk needs more reads.
            if !records.is_empty() || self.lost > 0 {
                return Ok(Some(records));
            }
        }
    }

    pub fn end(&self) -> u64 {
        self.end
    }
}

/// The directory holding the log whose current file is `path`.
fn log_dir(path: &Path) -> &Path {
    path.parent().unwrap_or(Path::new("."))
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

/// The last `n` lines of the wanted records in the log whose current file is `path`, counted
/// as one sequence across streams and segments, and the offset just after the last complete
/// record. Memory use depends on the size of those lines, not of the log. A missing log is
/// empty.
pub fn read_tail(path: &Path, n: usize, wants: impl Fn(Stream) -> bool) -> io::Result<(Vec<Record>, u64)> {
    let mut window = TailWindow::new(n);
    let mut end = 0;
    for part in segments::parts(log_dir(path))? {
        // Stop at today's end: a fast writer must not keep the read going for ever.
        let (start, len) = (part.start, part.len);
        let Some(file) = part.open(0)? else { continue };
        let mut reader = BufReader::new(file.take(len));
        end = start;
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

/// Follows a growing log from a logical offset, across rotations.
#[derive(Debug)]
pub struct LogFollower {
    /// `container.log`.
    path: PathBuf,
    /// The segment being read; `None` until there is one.
    file: Option<File>,
    /// The logical offset just after the bytes read.
    offset: u64,
    /// Bytes rotated away before they were read, not yet reported.
    lost: u64,
    /// Bytes read but not yet decoded (a partial record).
    buf: Vec<u8>,
    /// `None` when inotify is unavailable (e.g. `max_user_instances` exhausted): the
    /// follower then polls every `FOLLOW_TICK` instead of failing the stream.
    inotify: Option<Inotify>,
    exit_closed: bool,
}

impl LogFollower {
    /// Follow `log` (inside `dir`, which is watched) starting at logical `offset`. A missing
    /// log file is fine: it is opened once it appears.
    pub fn open(dir: &Path, log: &Path, offset: u64) -> io::Result<Self> {
        let inotify = match Inotify::watch_dir(dir) {
            Ok(i) => Some(i),
            Err(e) => {
                tracing::warn!("inotify on {}: {e}; falling back to polling", dir.display());
                None
            }
        };
        let mut f =
            Self { path: log.to_path_buf(), file: None, offset, lost: 0, buf: Vec::new(), inotify, exit_closed: false };
        f.switch()?;
        Ok(f)
    }

    /// Continue from logical `offset` instead.
    pub fn seek_to(&mut self, offset: u64) -> io::Result<()> {
        self.offset = offset;
        self.lost = 0;
        self.buf.clear();
        self.file = None;
        self.switch()?;
        Ok(())
    }

    /// Open the segment holding `offset`, or if that was rotated away the oldest one after
    /// it. `false` if there is none other than the open one.
    fn switch(&mut self) -> io::Result<bool> {
        loop {
            let parts = segments::parts(log_dir(&self.path))?;
            let Some(part) = parts.into_iter().find(|p| p.current || p.end() > self.offset) else {
                return Ok(false);
            };
            let start = part.start;
            // Deleted since it was listed: list again.
            let Some(file) = part.open(self.offset.saturating_sub(start))? else { continue };
            if let Some(open) = &self.file
                && segments::identity(&open.metadata()?) == segments::identity(&file.metadata()?)
            {
                return Ok(false);
            }
            if start > self.offset {
                self.lost += start - self.offset;
                self.offset = start;
            }
            self.buf.clear();
            self.file = Some(file);
            return Ok(true);
        }
    }

    /// Read whatever was appended since the last call and decode the complete records. Reads
    /// nothing while a loss is unreported, which keeps it in its place.
    fn read_new(&mut self) -> io::Result<Vec<Record>> {
        loop {
            if self.file.is_none() && !self.switch()? {
                return Ok(Vec::new());
            }
            if self.lost > 0 {
                return Ok(Vec::new());
            }
            let Some(file) = self.file.as_mut() else { return Ok(Vec::new()) };
            // Looked at before reading: a file renamed by then gets nothing more, so reading
            // to its end takes all of it.
            let rotated = segments::identity_at(&self.path)? != Some(segments::identity(&file.metadata()?));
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
            if !records.is_empty() {
                return Ok(records);
            }
            if let Some(e) = err {
                if !rotated {
                    return Err(e);
                }
                // As the snapshot does: give up on this segment, go on with the next.
                tracing::warn!("container log is corrupt before byte {}: {e}", self.offset);
                self.offset += io::copy(file, &mut io::sink())?;
                self.buf.clear();
            }
            if !rotated || !self.switch()? {
                return Ok(Vec::new());
            }
        }
    }

    /// What there is to report now, without waiting.
    fn poll(&mut self) -> io::Result<Option<Chunk>> {
        let records = self.read_new()?;
        if self.lost > 0 {
            warn_lost(&self.path, self.lost);
            return Ok(Some(Chunk::Lost(std::mem::take(&mut self.lost))));
        }
        Ok((!records.is_empty()).then_some(Chunk::Records(records)))
    }

    /// The next batch of records (or the report of a loss), waiting for more when there is none. `None` once
    /// `done()` (the container is not running) and the file has no new data.
    pub async fn next_chunk(
        &mut self,
        exited: &mut watch::Receiver<u64>,
        done: impl Fn() -> bool,
    ) -> io::Result<Option<Chunk>> {
        loop {
            if let Some(chunk) = self.poll()? {
                return Ok(Some(chunk));
            }
            if done() {
                return self.poll();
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
    use std::fs;
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tug_runtime::logseg::segment_name;

    fn rec(stream: Stream, data: &str) -> Record {
        Record { stream, ts_nanos: 0, data: data.as_bytes().to_vec() }
    }

    fn records_of(chunk: Chunk) -> Vec<Record> {
        match chunk {
            Chunk::Records(records) => records,
            Chunk::Lost(n) => panic!("lost {n} bytes"),
        }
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
                got.extend(records_of(chunk));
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

    /// Write `log`, whose first byte is at logical offset `first`, as old segments cut at
    /// the record boundaries `cuts`, with the rest in `container.log`. Returns the start of
    /// every file.
    fn write_segments(dir: &Path, first: usize, log: &[u8], cuts: &[usize]) -> Vec<u64> {
        let mut from = 0;
        let mut starts = Vec::new();
        for &cut in cuts {
            starts.push((first + from) as u64);
            fs::write(dir.join(segment_name((first + from) as u64)), &log[from..cut]).unwrap();
            from = cut;
        }
        fs::write(dir.join("container.log"), &log[from..]).unwrap();
        starts.push((first + from) as u64);
        starts
    }

    /// Record boundaries of `log`, including 0 and its length.
    fn boundaries(log: &[u8]) -> Vec<usize> {
        let mut out = vec![0];
        for rec in read_records(log).0 {
            out.push(out.last().unwrap() + logfmt::HEADER_LEN + rec.data.len());
        }
        out
    }

    fn snapshot(path: &Path, offset: u64) -> (Vec<Record>, u64) {
        let mut reader = SnapshotReader::open(path, offset).unwrap();
        let mut records = Vec::new();
        while let Some(batch) = reader.next_batch().unwrap() {
            records.extend(batch);
        }
        (records, reader.end())
    }

    fn numbered(range: std::ops::Range<u32>) -> Vec<u8> {
        let mut buf = Vec::new();
        for i in range {
            logfmt::encode(Stream::Stdout, u64::from(i), format!("line {i}\n").as_bytes(), &mut buf);
        }
        buf
    }

    #[test]
    fn snapshot_across_segments_matches_concatenation() {
        let tmp = tempfile::tempdir().unwrap();
        // More than one read chunk, so a segment takes several reads.
        let mut log = numbered(0..40);
        logfmt::encode(Stream::Stderr, 40, &vec![b'x'; 100_000], &mut log);
        log.extend(numbered(41..80));
        let at = boundaries(&log);
        let path = tmp.path().join("container.log");
        // The first 5 records were rotated away.
        let oldest = at[5];
        let cuts = [at[12] - oldest, at[13] - oldest, at[50] - oldest];
        write_segments(tmp.path(), oldest, &log[oldest..], &cuts);

        let records = read_records(&log).0;
        for offset in [0, at[1], at[5], at[6], at[12], at[13], at[30], at[50], at[79], log.len(), log.len() + 100] {
            let first = at.iter().position(|&b| b == offset.clamp(oldest, log.len())).unwrap();
            let got = snapshot(&path, offset as u64);
            assert_eq!(got, (records[first..].to_vec(), log.len() as u64), "from {offset}");
        }
    }

    #[test]
    fn snapshot_skips_a_segment_deleted_after_listing() {
        let tmp = tempfile::tempdir().unwrap();
        let log = numbered(0..9);
        let at = boundaries(&log);
        let starts = write_segments(tmp.path(), 0, &log, &[at[3], at[6]]);
        let mut reader = SnapshotReader::open(&tmp.path().join("container.log"), 0).unwrap();
        fs::remove_file(tmp.path().join(segment_name(starts[1]))).unwrap();
        let mut got = Vec::new();
        while let Some(batch) = reader.next_batch().unwrap() {
            got.extend(batch);
        }
        let records = read_records(&log).0;
        assert_eq!(got, [&records[..3], &records[6..]].concat());
        assert_eq!(reader.end(), log.len() as u64);
    }

    #[test]
    fn tail_across_segments_matches_reference() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for case in 0..500 {
            let tmp = tempfile::tempdir().unwrap();
            let buf = random_log(&mut rng);
            let (records, used) = read_records(&buf);
            let at = boundaries(&buf);
            let mut cuts: Vec<usize> = at[1..].iter().copied().filter(|_| rng.below(3) == 0).collect();
            cuts.dedup();
            write_segments(tmp.path(), 0, &buf, &cuts);
            let path = tmp.path().join("container.log");
            let bytes: usize = records.iter().map(|r| r.data.len()).sum();
            for n in 0..=bytes + 1 {
                let got = read_tail(&path, n, |_| true).unwrap();
                assert_eq!(got, (tail_lines(&records, n), used as u64), "case {case}, cuts {cuts:?}, n {n}");
            }
        }
    }

    #[test]
    fn torn_old_segment_does_not_end_the_log() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("container.log");
        let first = numbered(0..2);
        let mut torn = first.clone();
        torn.extend_from_slice(&numbered(2..3)[..7]);
        let rest = numbered(3..5);
        fs::write(tmp.path().join(segment_name(0)), &torn).unwrap();
        fs::write(&path, &rest).unwrap();
        let want = [read_records(&first).0, read_records(&rest).0].concat();
        let end = (torn.len() + rest.len()) as u64;
        assert_eq!(snapshot(&path, 0), (want.clone(), end));
        // Torn bytes are not bytes rotated away, for either reader.
        let mut reader = SnapshotReader::open(&path, 0).unwrap();
        while reader.next_batch().unwrap().is_some() {
            assert_eq!(reader.take_lost(), 0);
        }
        let mut follower = LogFollower {
            path: path.clone(),
            file: None,
            offset: 0,
            lost: 0,
            buf: Vec::new(),
            inotify: None,
            exit_closed: false,
        };
        let mut got = Vec::new();
        while let Some(chunk) = follower.poll().unwrap() {
            got.extend(records_of(chunk));
        }
        assert_eq!(got, want);
        assert_eq!(read_tail(&path, 100, |_| true).unwrap(), (want, end));
    }

    /// What a follower yields next, while `change` happens to the log a little later.
    async fn follow_chunk(follower: &mut LogFollower, change: impl FnOnce()) -> Chunk {
        let (_tx, mut exited) = watch::channel(0u64);
        let (chunk, ()) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(10), follower.next_chunk(&mut exited, || false)),
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                change();
            }
        );
        chunk.expect("follower stalled").unwrap().unwrap()
    }

    async fn follow(follower: &mut LogFollower, change: impl FnOnce()) -> Vec<Record> {
        records_of(follow_chunk(follower, change).await)
    }

    fn append(path: &Path, data: &[u8]) {
        fs::OpenOptions::new().append(true).create(true).open(path).unwrap().write_all(data).unwrap();
    }

    /// As the shim does it.
    fn rotate(dir: &Path, base: &mut u64) {
        let current = dir.join("container.log");
        let len = fs::metadata(&current).unwrap().len();
        fs::rename(&current, dir.join(segment_name(*base))).unwrap();
        *base += len;
        File::create(&current).unwrap();
    }

    #[tokio::test]
    async fn follower_survives_rotation() {
        for (polling, delete_middle) in [(false, false), (false, true), (true, false), (true, true)] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let path = dir.join("container.log");
            let mut base = 0;
            let mut follower = LogFollower::open(dir, &path, 0).unwrap();
            if polling {
                follower.inotify = None;
            }
            let records = |range| read_records(&numbered(range)).0;

            let got = follow(&mut follower, || append(&path, &numbered(0..3))).await;
            assert_eq!(got, records(0..3));

            // Unread data stays behind in the renamed file.
            let got = follow(&mut follower, || {
                append(&path, &numbered(3..4));
                rotate(dir, &mut base);
                append(&path, &numbered(4..6));
            })
            .await;
            assert_eq!(got, records(3..4));
            assert_eq!(follow(&mut follower, || {}).await, records(4..6));
            assert_eq!(follower.offset, numbered(0..6).len() as u64);

            // Several rotations before the follower looks. (The newest old segment is never
            // deleted, so three are needed to lose one in the middle.)
            let mut got = follow(&mut follower, || {
                append(&path, &numbered(6..7));
                rotate(dir, &mut base);
                let middle = base;
                append(&path, &numbered(7..9));
                rotate(dir, &mut base);
                append(&path, &numbered(9..11));
                rotate(dir, &mut base);
                append(&path, &numbered(11..12));
                if delete_middle {
                    fs::remove_file(dir.join(segment_name(middle))).unwrap();
                }
            })
            .await;
            let want = if delete_middle { [records(6..7), records(9..12)].concat() } else { records(6..12) };
            let mut lost = 0;
            while got.len() < want.len() {
                match follow_chunk(&mut follower, || {}).await {
                    Chunk::Records(records) => got.extend(records),
                    Chunk::Lost(n) => lost += n,
                }
            }
            assert_eq!(lost, if delete_middle { numbered(7..9).len() as u64 } else { 0 });
            assert_eq!(got, want, "polling {polling}, delete_middle {delete_middle}");
            assert_eq!(follower.offset, numbered(0..12).len() as u64);
            assert_eq!(follower.read_new().unwrap(), []);
        }
    }

    #[test]
    fn follower_seeks_to_logical_offsets() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("container.log");
        let log = numbered(0..9);
        let at = boundaries(&log);
        write_segments(tmp.path(), 0, &log, &[at[3], at[6]]);
        let records = read_records(&log).0;
        // `open` needs a runtime for inotify.
        let mut follower =
            LogFollower { path, file: None, offset: 0, lost: 0, buf: Vec::new(), inotify: None, exit_closed: false };
        for first in [0, 2, 3, 5, 6, 8, 9] {
            follower.seek_to(at[first] as u64).unwrap();
            let mut got = Vec::new();
            loop {
                let batch = follower.read_new().unwrap();
                if batch.is_empty() {
                    break;
                }
                got.extend(batch);
            }
            assert_eq!(got, records[first..], "from record {first}");
            assert_eq!(follower.offset, log.len() as u64);
        }
    }

    #[test]
    fn follower_stays_on_a_renamed_file_still_being_written() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("container.log");
        fs::write(&path, numbered(0..2)).unwrap();
        let mut follower = LogFollower {
            path: path.clone(),
            file: None,
            offset: 0,
            lost: 0,
            buf: Vec::new(),
            inotify: None,
            exit_closed: false,
        };
        assert_eq!(follower.read_new().unwrap().len(), 2);
        // Rotation failed half way: the shim keeps appending to the renamed file.
        let renamed = tmp.path().join(segment_name(0));
        fs::rename(&path, &renamed).unwrap();
        assert_eq!(follower.read_new().unwrap(), []);
        append(&renamed, &numbered(2..3));
        assert_eq!(follower.read_new().unwrap(), read_records(&numbered(2..3)).0);
    }

    #[test]
    fn lagging_follower_reports_what_rotation_deleted_once() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let path = dir.join("container.log");
        append(&path, &numbered(0..3));
        let mut follower = LogFollower {
            path: path.clone(),
            file: None,
            offset: 0,
            lost: 0,
            buf: Vec::new(),
            inotify: None,
            exit_closed: false,
        };
        let records = |range| read_records(&numbered(range)).0;
        assert_eq!(follower.poll().unwrap(), Some(Chunk::Records(records(0..3))));

        // Three rotations while it does not look; the two oldest segments are pruned.
        let mut base = 0;
        rotate(dir, &mut base);
        let second = base;
        append(&path, &numbered(3..5));
        rotate(dir, &mut base);
        append(&path, &numbered(5..7));
        rotate(dir, &mut base);
        append(&path, &numbered(7..8));
        fs::remove_file(dir.join(segment_name(0))).unwrap();
        fs::remove_file(dir.join(segment_name(second))).unwrap();

        assert_eq!(follower.poll().unwrap(), Some(Chunk::Lost(numbered(3..5).len() as u64)));
        let mut got = Vec::new();
        while let Some(chunk) = follower.poll().unwrap() {
            got.extend(records_of(chunk));
        }
        assert_eq!(got, records(5..8));
        assert_eq!(follower.offset, numbered(0..8).len() as u64);
    }

    #[test]
    fn snapshot_reports_segments_deleted_under_it() {
        let tmp = tempfile::tempdir().unwrap();
        let log = numbered(0..9);
        let at = boundaries(&log);
        let starts = write_segments(tmp.path(), 0, &log, &[at[3], at[6]]);
        let mut reader = SnapshotReader::open(&tmp.path().join("container.log"), 0).unwrap();
        fs::remove_file(tmp.path().join(segment_name(starts[1]))).unwrap();
        let records = read_records(&log).0;
        assert_eq!((reader.next_batch().unwrap().unwrap(), reader.take_lost()), (records[..3].to_vec(), 0));
        assert_eq!(reader.next_batch().unwrap(), Some(Vec::new()));
        assert_eq!(reader.take_lost(), (at[6] - at[3]) as u64);
        assert_eq!(reader.next_batch().unwrap(), Some(records[6..].to_vec()));
    }

    #[tokio::test]
    async fn positioning_on_a_pruned_log_is_not_a_loss() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let path = dir.join("container.log");
        let log = numbered(0..6);
        let oldest = boundaries(&log)[2];
        write_segments(dir, oldest, &log[oldest..], &[boundaries(&log)[4] - oldest]);

        // `logs -f`: opened at the start, then moved to the snapshot's end.
        let (_, end) = snapshot(&path, 0);
        let mut follower = LogFollower::open(dir, &path, 0).unwrap();
        follower.seek_to(end).unwrap();
        assert_eq!(follower.poll().unwrap(), None);

        // `--tail` and attach stay where they open: there the gap is real.
        let mut follower = LogFollower::open(dir, &path, 0).unwrap();
        assert_eq!(follower.poll().unwrap(), Some(Chunk::Lost(oldest as u64)));
    }

    #[test]
    fn lost_notice_text_and_line_endings() {
        let text = |r: Record| String::from_utf8(r.data).unwrap();
        let want = "tug: 7 bytes of output were lost: the log rotated before they were read";
        assert_eq!(text(lost_notice(7, false)), format!("{want}\n"));
        assert_eq!(text(lost_notice(7, true)), format!("{want}\r\n"));
        assert_eq!(lost_notice(7, false).stream, Stream::Stderr);
    }
}
