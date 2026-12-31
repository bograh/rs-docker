//! A bound on the tar entries that the `tar` crate reads whole into memory.
//!
//! `tar` 0.4 reads the body of each GNU long-name (`L`) and long-link (`K`) entry, and of
//! each PAX (`x`, `g`) entry, into a `Vec` with no cap: one header claiming a 64 GiB name
//! makes the daemon allocate as fast as the client sends. [`HeaderLimit`] sits under
//! `tar::Archive` and walks the archive's headers the way the `tar` crate does: it follows
//! each header's `size` (octal or base-256), a PAX `size` record, and GNU sparse extension
//! blocks. At a header of those kinds whose size is over [`MAX_EXTENSION`], the read fails
//! before any of the header is handed out. Entry data passes through as it comes.
//!
//! If the walk can't follow the archive (a size it can't parse, an overflow), it stops
//! checking: the `tar` crate fails on the same header.
use std::io::{self, Read};

/// The largest `L`, `K`, `x` or `g` entry accepted.
pub const MAX_EXTENSION: u64 = 1 << 20;

const BLOCK: usize = 512;

/// What the block being read is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Header,
    /// A GNU sparse extension block, after a sparse entry's header.
    SparseExt,
}

/// What comes after the block being handed out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
    /// `n` bytes of entry data and padding, then a header.
    Data(u64),
    /// A GNU sparse extension block, then `n` bytes of data and padding.
    SparseExt(u64),
    /// Stop checking: the end marker, the end of the stream, or a header `tar` refuses.
    Pass,
}

/// A reader that fails at an oversized `L`, `K`, `x` or `g` entry. See the module doc.
pub struct HeaderLimit<R> {
    inner: R,
    block: Box<[u8; BLOCK]>,
    kind: BlockKind,
    /// Bytes of `block` read from `inner`.
    filled: usize,
    /// Bytes of a read block handed out; the block is handed out once it is read.
    out: usize,
    /// The block is read (`filled` is its length); what comes after it.
    ready: Option<Next>,
    /// Entry data and padding left to pass through, before the next header.
    data: u64,
    /// The body of a PAX `x` entry being collected, and how much of it is left.
    pax: Option<(Vec<u8>, u64)>,
    /// The PAX `size` record of the last `x` entry, for the entry it describes: `Some(None)`
    /// for an `x` entry with no `size`.
    pax_size: Option<Option<u64>>,
    /// The data after the sparse extension blocks being read.
    after_ext: u64,
    /// Pass everything through.
    pass: bool,
    /// An entry was refused: every read fails.
    refused: Option<String>,
}

impl<R: Read> HeaderLimit<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            block: Box::new([0; BLOCK]),
            kind: BlockKind::Header,
            filled: 0,
            out: 0,
            ready: None,
            data: 0,
            pax: None,
            pax_size: None,
            after_ext: 0,
            pass: false,
            refused: None,
        }
    }

    /// Pass `n` bytes of `buf` through as entry data.
    fn took_data(&mut self, buf: &[u8]) {
        self.data -= buf.len() as u64;
        if let Some((body, left)) = &mut self.pax {
            let n = (*left).min(buf.len() as u64) as usize;
            body.extend_from_slice(&buf[..n]);
            *left -= n as u64;
            if *left == 0 {
                self.finish_pax();
            }
        }
    }

    fn finish_pax(&mut self) {
        if let Some((body, _)) = self.pax.take() {
            self.pax_size = Some(pax_size(&body));
        }
    }

    /// The block is read: check it, and work out what follows it.
    fn classify(&mut self) -> io::Result<Next> {
        let b = *self.block;
        let b = &b[..];
        if self.kind == BlockKind::SparseExt {
            let after = self.after_ext;
            return Ok(if b[504] == 1 { Next::SparseExt(after) } else { Next::Data(after) });
        }
        // `tar` stops at the first zero block.
        if b.iter().all(|&x| x == 0) {
            return Ok(Next::Pass);
        }
        let Some(size) = parse_number(&b[124..136]) else {
            return Ok(Next::Pass);
        };
        let kind = b[156];
        let gnu = &b[257..265] == b"ustar  \0";
        let recognized = gnu || &b[257..265] == b"ustar\x0000";
        let extension = matches!(kind, b'L' | b'K' | b'x' | b'g');
        if extension && size > MAX_EXTENSION {
            let what = match kind {
                b'L' => "GNU long name",
                b'K' => "GNU long link name",
                _ => "PAX",
            };
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("a {what} entry of {size} bytes, over the limit of {MAX_EXTENSION}"),
            ));
        }
        // As in `tar`'s `next_entry`: a PAX entry describes the next entry that is not an
        // `L` or `K` entry; its `size` applies unless that is an extension entry too.
        let size = if recognized && matches!(kind, b'L' | b'K') {
            size
        } else if recognized && kind == b'x' {
            self.pax_size = None;
            self.pax = Some((Vec::with_capacity(size as usize), size));
            if size == 0 {
                self.finish_pax();
            }
            size
        } else if extension {
            self.pax_size = None;
            size
        } else {
            self.pax_size.take().flatten().unwrap_or(size)
        };
        let Some(padded) = size.checked_add(BLOCK as u64 - 1).map(|n| n & !(BLOCK as u64 - 1)) else {
            return Ok(Next::Pass);
        };
        if kind == b'S' && gnu && b[482] == 1 {
            return Ok(Next::SparseExt(padded));
        }
        Ok(Next::Data(padded))
    }
}

impl<R: Read> Read for HeaderLimit<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if let Some(e) = &self.refused {
            return Err(io::Error::new(io::ErrorKind::InvalidData, e.clone()));
        }
        loop {
            if self.pass {
                return self.inner.read(buf);
            }
            if let Some(next) = self.ready {
                if self.out < self.filled {
                    let n = buf.len().min(self.filled - self.out);
                    buf[..n].copy_from_slice(&self.block[self.out..self.out + n]);
                    self.out += n;
                    return Ok(n);
                }
                self.ready = None;
                self.filled = 0;
                self.out = 0;
                match next {
                    Next::Data(n) => {
                        self.kind = BlockKind::Header;
                        self.data = n;
                    }
                    Next::SparseExt(n) => {
                        self.kind = BlockKind::SparseExt;
                        self.after_ext = n;
                    }
                    Next::Pass => self.pass = true,
                }
                continue;
            }
            if self.data > 0 {
                let want = (buf.len() as u64).min(self.data) as usize;
                let n = self.inner.read(&mut buf[..want])?;
                self.took_data(&buf[..n]);
                return Ok(n);
            }
            let n = self.inner.read(&mut self.block[self.filled..])?;
            if n == 0 {
                if self.filled == 0 {
                    return Ok(0);
                }
                // A short block at the end: hand it out; `tar` fails on it.
                self.ready = Some(Next::Pass);
                continue;
            }
            self.filled += n;
            if self.filled == BLOCK {
                match self.classify() {
                    Ok(next) => self.ready = Some(next),
                    Err(e) => {
                        self.refused = Some(e.to_string());
                        return Err(e);
                    }
                }
            }
        }
    }
}

/// A header number field: octal text, or base-256 with the top bit of the first byte set.
/// As `tar` reads it; `None` where `tar` fails.
fn parse_number(field: &[u8]) -> Option<u64> {
    if field[0] & 0x80 != 0 {
        // The last 8 bytes, big-endian (`tar`'s `numeric_extended_from` for a 12-byte field).
        let tail = &field[field.len() - 8..];
        return Some(tail.iter().fold(0u64, |n, &b| (n << 8) | b as u64));
    }
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    let text = std::str::from_utf8(&field[..end]).ok()?;
    u64::from_str_radix(text.trim(), 8).ok()
}

/// The first `size` record of a PAX body, as `tar`'s `pax_extensions_value` finds it.
fn pax_size(body: &[u8]) -> Option<u64> {
    for ext in tar::PaxExtensions::new(body) {
        let ext = ext.ok()?;
        if ext.key() != Ok("size") {
            continue;
        }
        return ext.value().ok()?.parse().ok();
    }
    None
}
