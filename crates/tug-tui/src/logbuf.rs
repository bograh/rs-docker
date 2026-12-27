//! Turns untrusted text, above all container output, into lines that are safe to draw and
//! bounded in size and number.

use std::cell::OnceCell;
use std::collections::VecDeque;

use tug_api::stream::Frame;
use unicode_width::UnicodeWidthChar;

/// Finished lines kept by a [`LogBuf`].
pub const MAX_LINES: usize = 10_000;
/// Longest line kept by a [`LogBuf`], both as received and as drawn.
pub const MAX_LINE_BYTES: usize = 16 * 1024;

const TAB_STOP: usize = 8;
const ESC: char = '\x1b';
const BEL: char = '\x07';

/// Makes one line of untrusted text safe to draw: invalid UTF-8 is replaced, tabs are expanded,
/// and escape sequences, control characters (newlines included) and text direction overrides are
/// removed.
pub fn clean(raw: &[u8]) -> String {
    clean_up_to(raw, usize::MAX)
}

/// [`clean`], stopping before the result would grow past `max` bytes.
fn clean_up_to(raw: &[u8], max: usize) -> String {
    let text = String::from_utf8_lossy(raw);
    let mut chars = text.chars().peekable();
    let mut out = String::with_capacity(raw.len().min(max));
    let mut column = 0;
    while let Some(c) = chars.next() {
        match c {
            ESC => skip_escape(&mut chars),
            '\t' => {
                let spaces = TAB_STOP - column % TAB_STOP;
                if out.len() + spaces > max {
                    break;
                }
                out.extend(std::iter::repeat_n(' ', spaces));
                column += spaces;
            }
            // C0, DEL and C1.
            c if c.is_control() => {}
            // Line and paragraph separators, and marks that reorder the text around them.
            '\u{2028}'..='\u{202E}' | '\u{2066}'..='\u{2069}' => {}
            c => {
                if out.len() + c.len_utf8() > max {
                    break;
                }
                out.push(c);
                column += c.width().unwrap_or(0);
            }
        }
    }
    out
}

/// Consumes the rest of an escape sequence, the `ESC` having been read already. A character that
/// cannot belong to the sequence is left for the caller.
fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.peek() {
        // CSI: parameter and intermediate bytes, then a final byte.
        Some('[') => {
            chars.next();
            while chars.next_if(|c| matches!(c, ' '..='?')).is_some() {}
            chars.next_if(|c| matches!(c, '@'..='~'));
        }
        // OSC, DCS, SOS, PM and APC strings run to BEL or `ESC \`.
        Some(']' | 'P' | 'X' | '^' | '_') => {
            chars.next();
            while let Some(c) = chars.next() {
                if c == BEL || (c == ESC && chars.next_if_eq(&'\\').is_some()) {
                    break;
                }
            }
        }
        _ => {
            while chars.next_if(|c| matches!(c, ' '..='/')).is_some() {}
            chars.next_if(|c| matches!(c, '0'..='~'));
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    Stdout,
    Stderr,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Line {
    pub source: Source,
    pub text: String,
}

impl Line {
    fn new(source: Source, raw: &[u8]) -> Self {
        let mut text = clean_up_to(raw, MAX_LINE_BYTES);
        // Thousands of these are kept.
        text.shrink_to_fit();
        Line { source, text }
    }
}

/// The line one stream is still writing.
#[derive(Clone, Debug, Default)]
struct Partial {
    raw: Vec<u8>,
    /// A carriage return was read and the byte after it is not known yet.
    carriage_return: bool,
    /// The line reached the limit; everything up to its newline is dropped.
    full: bool,
    /// `raw` cleaned, made only when somebody looks at the line.
    shown: OnceCell<Line>,
}

impl Partial {
    /// Takes one byte of the stream. Returns the line if the byte finishes it.
    fn take(&mut self, byte: u8, source: Source) -> Option<Line> {
        match byte {
            b'\n' => {
                let line = Line::new(source, &self.raw);
                self.raw.clear();
                self.carriage_return = false;
                self.full = false;
                self.shown.take();
                return Some(line);
            }
            _ if self.full => {}
            // Repeated returns count as one, so `\r\r\n` still ends the line it follows.
            b'\r' => self.carriage_return = true,
            _ => {
                if std::mem::take(&mut self.carriage_return) {
                    self.raw.clear();
                    self.shown.take();
                }
                if self.raw.len() < MAX_LINE_BYTES {
                    self.raw.push(byte);
                    self.shown.take();
                } else {
                    self.full = true;
                }
            }
        }
        None
    }

    fn line(&self, source: Source) -> Option<&Line> {
        (!self.raw.is_empty()).then(|| self.shown.get_or_init(|| Line::new(source, &self.raw)))
    }
}

/// The newest output of one container, as lines.
///
/// Line numbers are absolute: a finished line keeps its number when older lines are dropped.
/// Unfinished lines come after the finished ones, stdout before stderr.
#[derive(Clone, Debug, Default)]
pub struct LogBuf {
    lines: VecDeque<Line>,
    /// Number of the line at the front of `lines`.
    first: u64,
    stdout: Partial,
    stderr: Partial,
}

impl LogBuf {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a frame of output. `Exit` frames are ignored.
    pub fn push(&mut self, frame: &Frame) {
        let (partial, source, bytes) = match frame {
            Frame::Stdout(bytes) => (&mut self.stdout, Source::Stdout, bytes),
            Frame::Stderr(bytes) => (&mut self.stderr, Source::Stderr, bytes),
            Frame::Exit(_) => return,
        };
        for &byte in bytes {
            if let Some(line) = partial.take(byte, source) {
                if self.lines.len() == MAX_LINES {
                    self.lines.pop_front();
                    self.first += 1;
                }
                self.lines.push_back(line);
            }
        }
    }

    /// Number of the oldest kept line.
    pub fn first(&self) -> u64 {
        self.first
    }

    /// One past the number of the newest line, unfinished ones included.
    pub fn end(&self) -> u64 {
        // Counted without cleaning the lines: this is called for every frame of output.
        let unfinished = [&self.stdout, &self.stderr].into_iter().filter(|partial| !partial.raw.is_empty()).count();
        self.first + (self.lines.len() + unfinished) as u64
    }

    pub fn get(&self, n: u64) -> Option<&Line> {
        let index = usize::try_from(n.checked_sub(self.first)?).ok()?;
        match index.checked_sub(self.lines.len()) {
            None => self.lines.get(index),
            Some(past) => self.unfinished().nth(past),
        }
    }

    fn unfinished(&self) -> impl Iterator<Item = &Line> {
        [(&self.stdout, Source::Stdout), (&self.stderr, Source::Stderr)]
            .into_iter()
            .filter_map(|(partial, source)| partial.line(source))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(buf: &mut LogBuf, bytes: &[u8]) {
        buf.push(&Frame::Stdout(bytes.to_vec()));
    }

    fn err(buf: &mut LogBuf, bytes: &[u8]) {
        buf.push(&Frame::Stderr(bytes.to_vec()));
    }

    fn texts(buf: &LogBuf) -> Vec<&str> {
        (buf.first()..buf.end()).filter_map(|n| buf.get(n)).map(|line| line.text.as_str()).collect()
    }

    #[test]
    fn clean_strips_colours_titles_and_controls() {
        let cases: &[(&[u8], &str)] = &[
            (b"\x1b[1;31mred\x1b[0m plain", "red plain"),
            (b"a\x1b[2J\x1b[?25lb", "ab"),
            (b"\x1b]0;title\x07after", "after"),
            (b"\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\", "link"),
            (b"a\x1bPdcs\x1b\\b\x1bXsos\x07c\x1b^pm\x07d\x1b_apc\x07e", "abcde"),
            (b"before\x1b]0;never ends", "before"),
            (b"a\x1b(Bb\x1b7c\x1b\\d", "abcd"),
            (b"lone\x1b", "lone"),
            ("a\u{202E}b\u{2066}c\u{2069}\u{2028}d".as_bytes(), "abcd"),
            (b"a\x00\x07\x08\x0b\x0c\r\n\x7fb", "ab"),
            ("a\u{80}\u{9b}\u{9f}b é".as_bytes(), "ab é"),
            (b"bad \xff byte", "bad \u{fffd} byte"),
            // A sequence cut short does not swallow what follows it.
            ("\x1b[3é \x1bé".as_bytes(), "é é"),
            (b"\x1b\x1b[31mx\x1b[1\x1b[0my", "xy"),
        ];
        for (raw, expected) in cases {
            assert_eq!(clean(raw), *expected, "{raw:?}");
        }
    }

    #[test]
    fn clean_output_never_contains_a_control_character() {
        for first in 0..=u8::MAX {
            for second in 0..=u8::MAX {
                for raw in [&[first, second][..], &[0x1b, first, second][..]] {
                    let text = clean(raw);
                    assert!(!text.chars().any(char::is_control), "{raw:?} gave {text:?}");
                }
            }
        }
    }

    #[test]
    fn tabs_expand_by_column_with_wide_characters() {
        assert_eq!(clean(b"\tx"), "        x");
        assert_eq!(clean(b"ab\tc\td"), "ab      c       d");
        assert_eq!(clean(b"12345678\tx"), "12345678        x");
        assert_eq!(clean("漢字\tx".as_bytes()), "漢字    x");
        assert_eq!(clean("e\u{301}\tx".as_bytes()), "e\u{301}       x");
        assert_eq!(clean(b"\x1b[31mab\x1b[0m\tc"), "ab      c");
    }

    #[test]
    fn escape_and_utf8_split_across_frames() {
        let mut buf = LogBuf::new();
        out(&mut buf, b"a\x1b[3");
        assert_eq!(texts(&buf), ["a"]);
        out(&mut buf, b"1mb \xe6\xbc");
        out(&mut buf, b"\xa2\n");
        assert_eq!(texts(&buf), ["ab 漢"]);
    }

    #[test]
    fn carriage_return_keeps_the_last_text() {
        let mut buf = LogBuf::new();
        out(&mut buf, b"10%\r");
        assert_eq!(texts(&buf), ["10%"]);
        out(&mut buf, b"20%\r100%\n");
        assert_eq!(texts(&buf), ["100%"]);

        // A progress bar far longer than the limit never gets cut.
        let mut buf = LogBuf::new();
        for i in 0..MAX_LINE_BYTES {
            out(&mut buf, format!("\rstep {i}").as_bytes());
        }
        assert_eq!(texts(&buf), [format!("step {}", MAX_LINE_BYTES - 1)]);
    }

    #[test]
    fn crlf_is_a_plain_newline() {
        let mut buf = LogBuf::new();
        out(&mut buf, b"one\r\ntwo\r");
        out(&mut buf, b"\nthree\r\r\n\r\n");
        assert_eq!(texts(&buf), ["one", "two", "three", ""]);
    }

    #[test]
    fn streams_never_mix_within_a_line() {
        let mut buf = LogBuf::new();
        err(&mut buf, b"warn");
        out(&mut buf, b"prompt> ");
        assert_eq!(texts(&buf), ["prompt> ", "warn"]);
        assert_eq!(buf.get(0).map(|l| l.source), Some(Source::Stdout));
        assert_eq!(buf.get(1).map(|l| l.source), Some(Source::Stderr));

        err(&mut buf, b"ing\n");
        assert_eq!(texts(&buf), ["warning", "prompt> "]);
        buf.push(&Frame::Exit(1));
        out(&mut buf, b"yes\n");
        assert_eq!(texts(&buf), ["warning", "prompt> yes"]);
        assert_eq!((buf.first(), buf.end()), (0, 2));
        assert_eq!(buf.get(2), None);
    }

    #[test]
    fn long_line_is_cut_and_the_next_line_is_intact() {
        let mut buf = LogBuf::new();
        out(&mut buf, &vec![b'x'; MAX_LINE_BYTES]);
        out(&mut buf, b"dropped\ralso dropped");
        assert_eq!(texts(&buf), ["x".repeat(MAX_LINE_BYTES)]);
        out(&mut buf, b"\nnext\n");
        assert_eq!(texts(&buf), ["x".repeat(MAX_LINE_BYTES).as_str(), "next"]);

        // Expansion by tabs or replacement characters stays within the limit too.
        for byte in [b'\t', 0xff] {
            let mut buf = LogBuf::new();
            out(&mut buf, &vec![byte; MAX_LINE_BYTES]);
            out(&mut buf, b"\n");
            let len = buf.get(0).map_or(0, |l| l.text.len());
            assert!(len > MAX_LINE_BYTES - TAB_STOP && len <= MAX_LINE_BYTES, "{len}");
        }
    }

    #[test]
    fn old_lines_drop_and_numbers_stay_valid() {
        let mut buf = LogBuf::new();
        for i in 0..MAX_LINES {
            out(&mut buf, format!("{i}\n").as_bytes());
        }
        assert_eq!((buf.first(), buf.end()), (0, MAX_LINES as u64));
        let held = buf.get(100).cloned();

        out(&mut buf, b"a\nb\ntail");
        assert_eq!(buf.first(), 2);
        assert_eq!(buf.end(), MAX_LINES as u64 + 3);
        assert_eq!(buf.get(1), None);
        assert_eq!(buf.get(100).cloned(), held);
        assert_eq!(buf.get(2).map(|l| l.text.as_str()), Some("2"));
        assert_eq!(buf.get(buf.end() - 1).map(|l| l.text.as_str()), Some("tail"));
    }
}
