//! `.dockerignore`, after moby's `patternmatcher`.

use crate::glob;

#[derive(Debug, Clone)]
struct Pattern {
    exception: bool,
    segments: Vec<String>,
}

/// The parsed patterns of a `.dockerignore`. The default ignores nothing.
#[derive(Debug, Clone, Default)]
pub struct Ignore {
    patterns: Vec<Pattern>,
}

impl Ignore {
    /// One pattern per line. A line starting with `#` is a comment; `!` marks an exception.
    pub fn parse(text: &str) -> Result<Ignore, String> {
        let mut patterns = Vec::new();
        for line in text.strip_prefix('\u{feff}').unwrap_or(text).lines() {
            if line.starts_with('#') {
                continue;
            }
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let (exception, raw) = match line.strip_prefix('!') {
                Some(rest) => (true, rest.trim()),
                None => (false, line),
            };
            if raw.is_empty() {
                return Err("illegal exclusion pattern: \"!\"".into());
            }
            let cleaned = clean(raw);
            let pattern = cleaned.strip_prefix('/').unwrap_or(&cleaned);
            let segments: Vec<String> = pattern.split('/').map(str::to_string).collect();
            for p in std::iter::once(pattern).chain(segments.iter().map(String::as_str)) {
                glob::matches(p, ".").map_err(|e| format!("{e}: {line}"))?;
            }
            patterns.push(Pattern { exception, segments });
        }
        Ok(Ignore { patterns })
    }

    /// Whether `rel` (like `a/b`, relative to the context root) is left out of the context. A pattern applies to a
    /// path if it matches the path or one of its parents, and the last pattern that applies wins.
    pub fn excluded(&self, rel: &str) -> bool {
        let path: Vec<&str> = rel.split('/').collect();
        let mut excluded = false;
        for p in &self.patterns {
            // Only a pattern that could change the answer needs matching.
            if p.exception == excluded && p.applies(&path) {
                excluded = !p.exception;
            }
        }
        excluded
    }

    /// Whether an exception could match something below `dir`, so that a walk must enter it although it is excluded.
    pub fn may_include_under(&self, dir: &str) -> bool {
        let dirs: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
        self.patterns.iter().filter(|p| p.exception).any(|p| {
            for (segment, name) in p.segments.iter().zip(&dirs) {
                if segment == "**" {
                    return true;
                }
                if glob::matches(segment, name) != Ok(true) {
                    return false;
                }
            }
            true
        })
    }
}

impl Pattern {
    /// Whether the pattern matches `path` or a leading part of it. A `**` segment stands for any number of segments,
    /// but at the end for at least one: `a/**` is everything under `a`, not `a` itself.
    fn applies(&self, path: &[&str]) -> bool {
        // reach[n]: the segments so far can match the first n components.
        let mut reach = vec![false; path.len() + 1];
        reach[0] = true;
        for (i, segment) in self.segments.iter().enumerate() {
            let mut next = vec![false; path.len() + 1];
            if segment == "**" {
                let at_least = usize::from(i + 1 == self.segments.len());
                if let Some(first) = reach.iter().position(|&r| r) {
                    next.iter_mut().skip(first + at_least).for_each(|n| *n = true);
                }
            } else {
                for (n, name) in path.iter().enumerate() {
                    next[n + 1] = reach[n] && glob::matches(segment, name) == Ok(true);
                }
            }
            reach = next;
        }
        reach.iter().skip(1).any(|&r| r)
    }
}

/// Go's `filepath.Clean`.
fn clean(path: &str) -> String {
    let rooted = path.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if out.last().is_some_and(|&l| l != "..") => {
                out.pop();
            }
            ".." if rooted => {}
            _ => out.push(part),
        }
    }
    match (rooted, out.is_empty()) {
        (true, _) => format!("/{}", out.join("/")),
        (false, true) => ".".into(),
        (false, false) => out.join("/"),
    }
}

#[cfg(test)]
mod tests;
