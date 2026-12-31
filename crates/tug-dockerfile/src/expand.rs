//! Docker's shell-word processing (BuildKit's `shell.Lex`): quotes, escapes and `$` substitution.
//!
//! The words are the parser's raw ones. Which instructions expand is the caller's rule, BuildKit's:
//! - FROM, COPY, ADD, EXPOSE, VOLUME, USER, WORKDIR and STOPSIGNAL go through here;
//! - ENV and LABEL, keys and values both. All the pairs of one ENV are expanded against the env from before the
//!   instruction, so `ENV A=1 B=$A` gives `B` the old `A`;
//! - ARG defaults, but not ARG names;
//! - the flags of COPY and ADD (flag values are raw too, so this also dequotes them), except COPY's `--from`, which
//!   the parser dequotes and never expands;
//! - not RUN, CMD, ENTRYPOINT, SHELL, HEALTHCHECK or ONBUILD.
//!
//! `$1`, `$10` and the special parameters `$@ $* $# $? $- $$ $! $0` are names that are never set, so they expand to
//! nothing, also as `${1}`.

use std::iter::Peekable;
use std::mem;
use std::str::Chars;

/// How deeply `${a:-${b:-…}}` may nest, so that a hostile Dockerfile can't overflow the stack.
const MAX_DEPTH: usize = 100;
const MISSING_BRACE: &str = "syntax error: missing '}'";

type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

/// Expands `raw` into one string: whitespace is kept.
pub fn word(raw: &str, escape: char, lookup: Lookup<'_>) -> Result<String, String> {
    Lex::new(raw, escape, lookup).run(false).map(|sink| sink.current)
}

/// Expands `raw` and splits it on unquoted whitespace, including what an unquoted expansion produced. As in
/// BuildKit, an empty word is dropped: `""` and an expansion of nothing give no word.
pub fn words(raw: &str, escape: char, lookup: Lookup<'_>) -> Result<Vec<String>, String> {
    let mut sink = Lex::new(raw, escape, lookup).run(true)?;
    sink.end_word();
    Ok(sink.done)
}

struct Sink {
    split: bool,
    done: Vec<String>,
    current: String,
}

impl Sink {
    fn new(split: bool) -> Self {
        Sink { split, done: Vec::new(), current: String::new() }
    }

    /// Text that was quoted or escaped: never split.
    fn quoted(&mut self, s: &str) {
        self.current.push_str(s);
    }

    /// Unquoted text.
    fn bare(&mut self, s: &str) {
        for c in s.chars() {
            if self.split && c.is_whitespace() {
                self.end_word();
            } else {
                self.current.push(c);
            }
        }
    }

    fn end_word(&mut self) {
        if !self.current.is_empty() {
            self.done.push(mem::take(&mut self.current));
        }
    }
}

struct Lex<'a> {
    chars: Peekable<Chars<'a>>,
    escape: char,
    lookup: Lookup<'a>,
    depth: usize,
}

impl<'a> Lex<'a> {
    fn new(raw: &'a str, escape: char, lookup: Lookup<'a>) -> Self {
        Lex { chars: raw.chars().peekable(), escape, lookup, depth: 0 }
    }

    fn run(&mut self, split: bool) -> Result<Sink, String> {
        let mut sink = Sink::new(split);
        while let Some(c) = self.chars.next() {
            self.unquoted(c, &mut sink)?;
        }
        Ok(sink)
    }

    fn unquoted(&mut self, c: char, sink: &mut Sink) -> Result<(), String> {
        match c {
            '\'' => sink.quoted(&self.single_quoted()?),
            '"' => sink.quoted(&self.double_quoted()?),
            '$' => sink.bare(&self.dollar()?),
            // An escape at the very end is dropped.
            c if c == self.escape => {
                if let Some(next) = self.chars.next() {
                    sink.quoted(next.encode_utf8(&mut [0; 4]));
                }
            }
            c => sink.bare(c.encode_utf8(&mut [0; 4])),
        }
        Ok(())
    }

    fn single_quoted(&mut self) -> Result<String, String> {
        let mut out = String::new();
        loop {
            match self.chars.next() {
                Some('\'') => return Ok(out),
                Some(c) => out.push(c),
                None => return Err("unexpected end of statement while looking for matching single-quote".into()),
            }
        }
    }

    fn double_quoted(&mut self) -> Result<String, String> {
        let mut out = String::new();
        loop {
            match self.chars.next() {
                Some('"') => return Ok(out),
                Some('$') => out.push_str(&self.dollar()?),
                // Only `"`, `$` and the escape itself can be escaped here; otherwise it stays.
                Some(c) if c == self.escape => {
                    let escape = self.escape;
                    match self.chars.peek() {
                        Some(&n) if n == '"' || n == '$' || n == escape => out.extend(self.chars.next()),
                        Some(_) => out.push(c),
                        None => {}
                    }
                }
                Some(c) => out.push(c),
                None => return Err("unexpected end of statement while looking for matching double-quote".into()),
            }
        }
    }

    /// A name after `$` or `${`, and its value. A leading digit run (`1`, `10`) or one of `@*#?-$!0` is a special
    /// parameter, which is never set.
    fn name(&mut self) -> (String, Option<String>) {
        let mut name = String::new();
        let special = match self.chars.peek() {
            Some(c) if c.is_ascii_digit() => {
                while let Some(c) = self.chars.next_if(char::is_ascii_digit) {
                    name.push(c);
                }
                true
            }
            Some(&c) if "@*#?-$!".contains(c) => {
                name.push(c);
                self.chars.next();
                true
            }
            _ => false,
        };
        if special {
            return (name, None);
        }
        while let Some(&c) = self.chars.peek() {
            let fits = c == '_' || c.is_alphabetic() || (!name.is_empty() && c.is_numeric());
            if !fits {
                break;
            }
            name.push(c);
            self.chars.next();
        }
        let value = if name.is_empty() { None } else { (self.lookup)(&name) };
        (name, value)
    }

    /// What follows a `$`. A `$` that no name or `{` follows is literal.
    fn dollar(&mut self) -> Result<String, String> {
        if self.chars.next_if_eq(&'{').is_none() {
            let (name, value) = self.name();
            return Ok(if name.is_empty() { "$".into() } else { value.unwrap_or_default() });
        }
        match self.chars.peek() {
            None => return Err(MISSING_BRACE.into()),
            Some('{' | '}' | ':') => return Err("syntax error: bad substitution".into()),
            Some(_) => {}
        }
        let (name, value) = self.name();
        if name.is_empty() {
            return Err("syntax error: bad substitution".into());
        }
        let mut op = self.chars.next();
        // With a colon, an empty value counts as unset.
        let colon = op == Some(':');
        if colon {
            op = self.chars.next();
        }
        match op {
            None => Err(MISSING_BRACE.into()),
            Some('}') if !colon => Ok(value.unwrap_or_default()),
            Some(op @ ('-' | '+')) => {
                let alternative = self.until_brace()?;
                let value = value.filter(|v| !(colon && v.is_empty()));
                Ok(match (op, value) {
                    ('-', Some(value)) => value,
                    ('-', None) | ('+', Some(_)) => alternative,
                    _ => String::new(),
                })
            }
            Some(other) => Err(format!("unsupported modifier ({other}) in substitution")),
        }
    }

    /// The word of `${name:-word}`, expanded, through the closing brace.
    fn until_brace(&mut self) -> Result<String, String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err("substitution is nested too deeply".into());
        }
        let mut sink = Sink::new(false);
        loop {
            let Some(c) = self.chars.next() else { return Err(MISSING_BRACE.into()) };
            if c == '}' {
                break;
            }
            if let Err(e) = self.unquoted(c, &mut sink) {
                // An unterminated quote in here has eaten the brace.
                return Err(if self.chars.peek().is_none() { MISSING_BRACE.into() } else { e });
            }
        }
        self.depth -= 1;
        Ok(sink.current)
    }
}

#[cfg(test)]
mod tests;
