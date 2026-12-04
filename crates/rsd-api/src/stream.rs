//! Framing for logs/attach/exec streams.
//!
//! Daemon→client bytes are a sequence of frames `[stream:u8][len:u32 BE][payload]`, with
//! stream 1 = stdout, 2 = stderr and 3 = exit (payload: the exit code as `i32` BE). TTY
//! streams are framed too, so they can carry the exit code.
use crate::ApiError;

pub const STDOUT: u8 = 1;
pub const STDERR: u8 = 2;
pub const EXIT: u8 = 3;
/// Bytes in a frame header.
pub const HEADER_LEN: usize = 5;
/// Largest payload of a single frame.
pub const MAX_FRAME: usize = 1 << 20;
/// `Content-Type` of a framed response.
pub const CONTENT_TYPE: &str = "application/vnd.rsd.stream";
/// `Upgrade` protocol token for attach/exec.
pub const UPGRADE_PROTO: &str = "rsd-stream";

/// Append `data` as one or more frames on `stream` (split at `MAX_FRAME`). Empty data
/// produces no frame.
pub fn encode_frame(stream: u8, data: &[u8], out: &mut Vec<u8>) {
    for chunk in data.chunks(MAX_FRAME) {
        push_header(stream, chunk.len(), out);
        out.extend_from_slice(chunk);
    }
}

/// Append an exit frame carrying `code`.
pub fn encode_exit(code: i32, out: &mut Vec<u8>) {
    push_header(EXIT, 4, out);
    out.extend_from_slice(&code.to_be_bytes());
}

fn push_header(stream: u8, len: usize, out: &mut Vec<u8>) {
    out.push(stream);
    // `len` is at most MAX_FRAME, which fits in u32.
    out.extend_from_slice(&(len as u32).to_be_bytes());
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Exit(i32),
}

/// Incremental decoder: feed bytes with `push`, then drain frames with `next`.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// The next complete frame, `Ok(None)` if more bytes are needed, or `invalid` for a
    /// malformed frame (unknown stream, oversized length, exit payload not 4 bytes).
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Frame>, ApiError> {
        let Some(header) = self.buf.get(..HEADER_LEN) else { return Ok(None) };
        let stream = header[0];
        let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
        if !matches!(stream, STDOUT | STDERR | EXIT) {
            return Err(ApiError::invalid(format!("unknown stream id {stream}")));
        }
        if len > MAX_FRAME {
            return Err(ApiError::invalid(format!("frame too large: {len} bytes")));
        }
        if stream == EXIT && len != 4 {
            return Err(ApiError::invalid(format!("exit frame payload is {len} bytes, want 4")));
        }
        if self.buf.len() < HEADER_LEN + len {
            return Ok(None);
        }
        let payload: Vec<u8> = self.buf.drain(..HEADER_LEN + len).skip(HEADER_LEN).collect();
        Ok(Some(match stream {
            STDOUT => Frame::Stdout(payload),
            STDERR => Frame::Stderr(payload),
            _ => Frame::Exit(i32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]])),
        }))
    }

    /// Bytes buffered but not yet returned as a frame.
    pub fn pending(&self) -> usize {
        self.buf.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain(dec: &mut FrameDecoder) -> Vec<Frame> {
        let mut frames = Vec::new();
        while let Some(f) = dec.next().unwrap() {
            frames.push(f);
        }
        frames
    }

    #[test]
    fn frames_roundtrip_across_arbitrary_chunking() {
        let mut wire = Vec::new();
        encode_frame(STDOUT, b"hello", &mut wire);
        encode_frame(STDERR, b"oops\n", &mut wire);
        encode_frame(STDOUT, b"", &mut wire);
        encode_exit(-3, &mut wire);
        let mut dec = FrameDecoder::new();
        let mut frames = Vec::new();
        for b in &wire {
            dec.push(std::slice::from_ref(b));
            frames.extend(drain(&mut dec));
        }
        assert_eq!(frames, vec![Frame::Stdout(b"hello".to_vec()), Frame::Stderr(b"oops\n".to_vec()), Frame::Exit(-3)]);
        assert_eq!(dec.pending(), 0);
    }

    #[test]
    fn large_payload_is_split() {
        let data: Vec<u8> = (0..MAX_FRAME * 2 + 10).map(|i| i as u8).collect();
        let mut wire = Vec::new();
        encode_frame(STDOUT, &data, &mut wire);
        assert_eq!(wire.len(), data.len() + 3 * HEADER_LEN);
        let mut dec = FrameDecoder::new();
        dec.push(&wire);
        let frames = drain(&mut dec);
        assert_eq!(frames.len(), 3);
        let mut joined = Vec::new();
        for f in frames {
            let Frame::Stdout(p) = f else { panic!("unexpected frame") };
            assert!(p.len() <= MAX_FRAME);
            joined.extend(p);
        }
        assert_eq!(joined, data);
    }

    #[test]
    fn rejects_unknown_stream_and_bad_exit_len() {
        let mut dec = FrameDecoder::new();
        dec.push(&[9, 0, 0, 0, 1, b'x']);
        assert_eq!(dec.next().unwrap_err().code, crate::ErrorCode::Invalid);

        let mut dec = FrameDecoder::new();
        dec.push(&[EXIT, 0, 0, 0, 2, 0, 1]);
        assert_eq!(dec.next().unwrap_err().code, crate::ErrorCode::Invalid);

        let mut dec = FrameDecoder::new();
        dec.push(&[STDOUT]);
        dec.push(&((MAX_FRAME as u32) + 1).to_be_bytes());
        assert_eq!(dec.next().unwrap_err().code, crate::ErrorCode::Invalid);

        let mut dec = FrameDecoder::new();
        dec.push(&[STDOUT, 0, 0]);
        assert_eq!(dec.next().unwrap(), None);
    }
}
