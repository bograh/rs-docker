//! Container log records, shared by the shim (writer) and the daemon (reader).
//!
//! A record is `[stream:u8][ts_nanos:u64][len:u32][bytes]`, integers big-endian. The same
//! encoding is used on attach and exec sockets, where a final `Exit` record carries the
//! process's exit code as a big-endian `i32`.
use std::io::{self, Read};
use std::time::{SystemTime, UNIX_EPOCH};

pub const HEADER_LEN: usize = 13;
/// Longer payloads are split across several records.
pub const MAX_RECORD_LEN: usize = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Stream {
    Stdin = 0,
    Stdout = 1,
    Stderr = 2,
    /// Only on attach/exec sockets: the process exited; payload is its exit code.
    Exit = 3,
}

impl Stream {
    pub fn from_u8(b: u8) -> Option<Self> {
        match b {
            0 => Some(Self::Stdin),
            1 => Some(Self::Stdout),
            2 => Some(Self::Stderr),
            3 => Some(Self::Exit),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub stream: Stream,
    /// Nanoseconds since the Unix epoch.
    pub ts_nanos: u64,
    pub data: Vec<u8>,
}

impl Record {
    /// The exit code carried by an `Exit` record.
    pub fn exit_code(&self) -> Option<i32> {
        match (self.stream, <[u8; 4]>::try_from(self.data.as_slice())) {
            (Stream::Exit, Ok(b)) => Some(i32::from_be_bytes(b)),
            _ => None,
        }
    }
}

pub fn now_nanos() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0)
}

/// Append `data` to `out` as one or more records (one record if `data` is empty).
pub fn encode(stream: Stream, ts_nanos: u64, data: &[u8], out: &mut Vec<u8>) {
    if data.is_empty() {
        push_record(stream, ts_nanos, data, out);
    }
    for chunk in data.chunks(MAX_RECORD_LEN) {
        push_record(stream, ts_nanos, chunk, out);
    }
}

/// Append an `Exit` record for `code`.
pub fn encode_exit(code: i32, out: &mut Vec<u8>) {
    encode(Stream::Exit, now_nanos(), &code.to_be_bytes(), out);
}

fn push_record(stream: Stream, ts_nanos: u64, data: &[u8], out: &mut Vec<u8>) {
    out.reserve(HEADER_LEN + data.len());
    out.push(stream as u8);
    out.extend_from_slice(&ts_nanos.to_be_bytes());
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
}

/// Decode the first record in `buf`. `Ok(None)` means more bytes are needed.
pub fn decode(buf: &[u8]) -> io::Result<Option<(Record, usize)>> {
    let Some(header) = buf.first_chunk::<HEADER_LEN>() else { return Ok(None) };
    let (stream, ts_nanos, len) = decode_header(header)?;
    let Some(data) = buf.get(HEADER_LEN..HEADER_LEN + len) else { return Ok(None) };
    Ok(Some((Record { stream, ts_nanos, data: data.to_vec() }, HEADER_LEN + len)))
}

/// Parse a record header: `(stream, ts_nanos, payload length)`. Rejects unknown stream
/// bytes and payloads over `MAX_RECORD_LEN`.
pub fn decode_header(h: &[u8; HEADER_LEN]) -> io::Result<(Stream, u64, usize)> {
    let stream = Stream::from_u8(h[0])
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("bad log stream byte {}", h[0])))?;
    let mut ts = [0u8; 8];
    ts.copy_from_slice(&h[1..9]);
    let mut len = [0u8; 4];
    len.copy_from_slice(&h[9..13]);
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_RECORD_LEN {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("log record of {len} bytes exceeds limit")));
    }
    Ok((stream, u64::from_be_bytes(ts), len))
}

/// Iterates the records of a log file or socket. A truncated final record (the writer died
/// mid-write) is reported as EOF, so tailers (`logs -f`) must use [`decode`] on their own
/// buffer instead. Callers of attach/exec streams must treat EOF without an `Exit` record
/// as abnormal. After yielding an error the iterator is fused and returns `None` forever.
pub struct Reader<R> {
    inner: R,
    done: bool,
}

impl<R: Read> Reader<R> {
    pub fn new(inner: R) -> Self {
        Self { inner, done: false }
    }

    pub fn into_inner(self) -> R {
        self.inner
    }
}

impl<R: Read> Iterator for Reader<R> {
    type Item = io::Result<Record>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let item = self.next_record();
        if !matches!(item, Some(Ok(_))) {
            self.done = true;
        }
        item
    }
}

impl<R: Read> Reader<R> {
    fn next_record(&mut self) -> Option<io::Result<Record>> {
        let mut header = [0u8; HEADER_LEN];
        match read_full(&mut self.inner, &mut header) {
            Ok(n) if n < HEADER_LEN => return None,
            Ok(_) => {}
            Err(e) => return Some(Err(e)),
        }
        let (stream, ts_nanos, len) = match decode_header(&header) {
            Ok(v) => v,
            Err(e) => return Some(Err(e)),
        };
        let mut data = vec![0u8; len];
        match read_full(&mut self.inner, &mut data) {
            Ok(n) if n < len => None,
            Ok(_) => Some(Ok(Record { stream, ts_nanos, data })),
            Err(e) => Some(Err(e)),
        }
    }
}

/// Read until `buf` is full or EOF; returns the number of bytes read.
fn read_full(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_layout_is_big_endian() {
        let mut out = Vec::new();
        encode(Stream::Stderr, 0x0102030405060708, b"hi", &mut out);
        assert_eq!(out, [2, 1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 2, b'h', b'i']);
    }

    #[test]
    fn roundtrip_and_partial() {
        let mut out = Vec::new();
        encode(Stream::Stdout, 42, b"hello", &mut out);
        encode(Stream::Stderr, 43, b"", &mut out);
        let (r1, n1) = decode(&out).unwrap().unwrap();
        assert_eq!(r1, Record { stream: Stream::Stdout, ts_nanos: 42, data: b"hello".to_vec() });
        let (r2, n2) = decode(&out[n1..]).unwrap().unwrap();
        assert_eq!(r2, Record { stream: Stream::Stderr, ts_nanos: 43, data: vec![] });
        assert_eq!(n1 + n2, out.len());
        assert!(decode(&out[..5]).unwrap().is_none());
        assert!(decode(&out[..n1 - 1]).unwrap().is_none());
    }

    #[test]
    fn rejects_bad_stream_and_oversize() {
        let mut bad = vec![9u8];
        bad.extend_from_slice(&[0; 12]);
        assert_eq!(decode(&bad).unwrap_err().kind(), io::ErrorKind::InvalidData);
        let mut big = vec![1u8];
        big.extend_from_slice(&[0; 8]);
        big.extend_from_slice(&((MAX_RECORD_LEN as u32) + 1).to_be_bytes());
        assert_eq!(decode(&big).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn splits_large_payloads() {
        let data = vec![7u8; MAX_RECORD_LEN + 10];
        let mut out = Vec::new();
        encode(Stream::Stdout, 1, &data, &mut out);
        let recs: Vec<Record> = Reader::new(&out[..]).map(Result::unwrap).collect();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].data.len(), MAX_RECORD_LEN);
        assert_eq!(recs[1].data.len(), 10);
    }

    #[test]
    fn reader_stops_at_truncated_tail() {
        let mut out = Vec::new();
        encode(Stream::Stdout, 1, b"one", &mut out);
        encode(Stream::Stdout, 2, b"two", &mut out);
        out.truncate(out.len() - 1);
        let recs: Vec<Record> = Reader::new(&out[..]).map(Result::unwrap).collect();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].data, b"one");
    }

    #[test]
    fn exit_record_carries_code() {
        let mut out = Vec::new();
        encode_exit(137, &mut out);
        let (r, _) = decode(&out).unwrap().unwrap();
        assert_eq!(r.stream, Stream::Exit);
        assert_eq!(r.exit_code(), Some(137));
        assert!(r.ts_nanos > 0);
        let not_exit = Record { stream: Stream::Stdout, ts_nanos: 0, data: 1i32.to_be_bytes().to_vec() };
        assert_eq!(not_exit.exit_code(), None);
    }

    #[test]
    fn reader_is_fused_after_error() {
        let mut bad = vec![9u8];
        bad.extend_from_slice(&[0; 12]);
        let mut r = Reader::new(&bad[..]);
        assert!(r.next().unwrap().is_err());
        assert!(r.next().is_none());
        assert!(r.next().is_none());
    }

    struct Trickle {
        data: Vec<u8>,
        pos: usize,
        interrupted: bool,
    }

    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if !self.interrupted && self.pos == 3 {
                self.interrupted = true;
                return Err(io::ErrorKind::Interrupted.into());
            }
            if self.pos >= self.data.len() || buf.is_empty() {
                return Ok(0);
            }
            buf[0] = self.data[self.pos];
            self.pos += 1;
            Ok(1)
        }
    }

    #[test]
    fn reader_handles_short_reads_and_eintr() {
        let mut out = Vec::new();
        encode(Stream::Stdout, 1, b"one", &mut out);
        encode(Stream::Stderr, 2, b"two", &mut out);
        let r = Reader::new(Trickle { data: out, pos: 0, interrupted: false });
        let recs: Vec<Record> = r.map(Result::unwrap).collect();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].data, b"one");
        assert_eq!(recs[1].stream, Stream::Stderr);
    }
}
