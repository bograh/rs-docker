//! Dockerfile text to instructions, following BuildKit's parser.
//!
//! Words stay raw: quotes, escapes and `$` are kept, because expansion happens at build time. The exceptions are
//! the values that are never expanded (HEALTHCHECK's flags, `--link`, COPY's `--from`), which are dequoted here,
//! and the keyword of an ONBUILD trigger, which is uppercased.

use std::fmt;

const EMPTY_CONTINUATION: &str = "Empty continuation lines will become errors in a future release";
const NO_STAGE: &str = "no build stage in current context";
const FROM_EXPANSION: &str = "variable expansion is not supported for --from, define a new stage with FROM using ARG from \
                              global scope as a workaround";

const KEYWORDS: [&str; 18] = [
    "ADD",
    "ARG",
    "CMD",
    "COPY",
    "ENTRYPOINT",
    "ENV",
    "EXPOSE",
    "FROM",
    "HEALTHCHECK",
    "LABEL",
    "MAINTAINER",
    "ONBUILD",
    "RUN",
    "SHELL",
    "STOPSIGNAL",
    "USER",
    "VOLUME",
    "WORKDIR",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dockerfile {
    /// `\` unless the `escape` directive says `` ` ``.
    pub escape: char,
    /// The ARGs before the first FROM.
    pub meta_args: Vec<Instruction>,
    pub stages: Vec<Stage>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stage {
    pub from: Instruction,
    /// Lowercased.
    pub name: Option<String>,
    pub instructions: Vec<Instruction>,
}

impl Dockerfile {
    /// The stage named `target`, ignoring case.
    pub fn stage_index(&self, target: &str) -> Option<usize> {
        self.stages.iter().position(|s| s.name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(target)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instruction {
    /// The first line of the instruction, from 1.
    pub line: usize,
    /// The logical line: continuations joined, trimmed.
    pub text: String,
    pub kind: Kind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CmdLine {
    Exec(Vec<String>),
    Shell(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CopyArgs {
    pub sources: Vec<String>,
    pub dest: String,
    /// Dequoted, and never expanded (BuildKit's rule): a `$` in it is a parse error.
    pub from: Option<String>,
    pub chown: Option<String>,
    pub chmod: Option<String>,
    pub link: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthArgs {
    pub cmd: CmdLine,
    pub interval: Option<String>,
    pub timeout: Option<String>,
    pub start_period: Option<String>,
    pub start_interval: Option<String>,
    pub retries: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    From {
        image: String,
        name: Option<String>,
        platform: Option<String>,
    },
    Run(CmdLine),
    Cmd(CmdLine),
    Entrypoint(CmdLine),
    Shell(Vec<String>),
    Copy(CopyArgs),
    Add(CopyArgs),
    Env(Vec<(String, String)>),
    Label(Vec<(String, String)>),
    Arg(Vec<(String, Option<String>)>),
    Workdir(String),
    User(String),
    Expose(Vec<String>),
    Volume(Vec<String>),
    StopSignal(String),
    /// `None` is `HEALTHCHECK NONE`.
    Healthcheck(Option<HealthArgs>),
    /// The trigger's text.
    Onbuild(String),
    Maintainer(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    /// 0 when the error is about the file as a whole.
    pub line: usize,
    pub message: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Dockerfile parse error line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for ParseError {}

pub fn parse(text: &str) -> Result<Dockerfile, ParseError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let escape = directives(text)?;
    let (lines, warnings) = logical_lines(text, escape);
    if lines.is_empty() {
        return Err(ParseError { line: 0, message: "the Dockerfile cannot be empty".into() });
    }

    let mut file = Dockerfile { escape, meta_args: Vec::new(), stages: Vec::new(), warnings };
    for (line, text) in lines {
        let kind = instruction(&text, escape).map_err(|message| ParseError { line, message })?;
        let ins = Instruction { line, text, kind };
        if let Kind::From { name, .. } = &ins.kind {
            let name = name.clone();
            if let Some(n) = &name
                && file.stages.iter().any(|s| s.name.as_deref() == Some(n))
            {
                // BuildKit's text; names are already lowercased.
                return Err(ParseError { line, message: format!("duplicate stage name {n:?}") });
            }
            file.stages.push(Stage { from: ins, name, instructions: Vec::new() });
        } else if let Some(stage) = file.stages.last_mut() {
            stage.instructions.push(ins);
        } else if matches!(ins.kind, Kind::Arg(_)) {
            file.meta_args.push(ins);
        } else {
            return Err(ParseError { line, message: NO_STAGE.into() });
        }
    }
    if file.stages.is_empty() {
        let line = file.meta_args.first().map_or(0, |i| i.line);
        return Err(ParseError { line, message: NO_STAGE.into() });
    }
    Ok(file)
}

/// Reads the parser directives at the top of the file and returns the escape character. The directive lines are
/// comments, so the line splitter skips them on its own.
fn directives(text: &str) -> Result<char, ParseError> {
    let mut escape = '\\';
    let mut seen: Vec<String> = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let Some((key, value)) = line.trim_start().strip_prefix('#').and_then(|l| l.split_once('=')) else {
            break;
        };
        let (key, value) = (key.trim().to_ascii_lowercase(), value.trim());
        if !matches!(key.as_str(), "escape" | "syntax" | "check") || value.is_empty() {
            break;
        }
        let fail = |message| ParseError { line: i + 1, message };
        if seen.contains(&key) {
            return Err(fail(format!("only one {key} parser directive can be used")));
        }
        if key == "escape" {
            escape = match value {
                "\\" => '\\',
                "`" => '`',
                _ => return Err(fail(format!("invalid ESCAPE '{value}'. Must be ` or \\"))),
            };
        }
        seen.push(key);
    }
    Ok(escape)
}

/// Joins continued lines. Returns each logical line with the number of its first line, and the warnings.
fn logical_lines(text: &str, escape: char) -> (Vec<(usize, String)>, Vec<String>) {
    let is_comment = |l: &str| l.trim_start().starts_with('#');
    // The line without its continuation character (which may be followed by blanks), and whether it had one. As in
    // BuildKit, a doubled escape at the end (`c:\\`) does not continue the line.
    let split = |l: &str| match l.trim_end_matches([' ', '\t']).strip_suffix(escape) {
        Some(head) if !head.ends_with(escape) => (head.to_string(), true),
        _ => (l.to_string(), false),
    };

    let mut out = Vec::new();
    let mut warnings = Vec::new();
    let mut lines = text.lines().enumerate();
    while let Some((i, raw)) = lines.next() {
        if is_comment(raw) {
            continue;
        }
        let (mut line, mut more) = split(raw.trim_start());
        if !more && line.is_empty() {
            continue;
        }
        while more {
            let Some((_, raw)) = lines.next() else { break };
            if is_comment(raw) {
                continue;
            }
            if raw.trim().is_empty() {
                if warnings.is_empty() {
                    warnings.push(EMPTY_CONTINUATION.to_string());
                }
                continue;
            }
            let (next, again) = split(raw);
            line.push_str(&next);
            more = again;
        }
        let line = line.trim();
        if !line.is_empty() {
            out.push((i + 1, line.to_string()));
        }
    }
    (out, warnings)
}

fn is_blank(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\x0b' | '\x0c')
}

/// The first word of `s`, raw, and what follows it. Whitespace inside quotes or after the escape character doesn't
/// end a word.
fn next_word(s: &str, escape: char) -> Option<(&str, &str)> {
    let s = s.trim_start_matches(is_blank);
    if s.is_empty() {
        return None;
    }
    let mut quote = None;
    let mut chars = s.char_indices();
    while let Some((i, c)) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            // Nothing is escaped inside single quotes.
            _ if c == escape && quote != Some('\'') => {
                chars.next();
            }
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if is_blank(c) => return Some((&s[..i], &s[i..])),
            None => {}
        }
    }
    Some((s, ""))
}

fn words(mut s: &str, escape: char) -> Vec<&str> {
    let mut out = Vec::new();
    while let Some((word, rest)) = next_word(s, escape) {
        out.push(word);
        s = rest;
    }
    out
}

/// Removes quotes and escapes.
fn dequote(s: &str, escape: char) -> String {
    let mut out = String::new();
    let mut quote = None;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            _ if c == escape && quote != Some('\'') => out.extend(chars.next()),
            None if c == '"' || c == '\'' => quote = Some(c),
            _ => out.push(c),
        }
    }
    out
}

struct Flag<'a> {
    name: &'a str,
    value: Option<&'a str>,
}

/// Takes the leading `--name[=value]` words off `args`. `--` ends them.
fn take_flags(mut args: &str, escape: char) -> (Vec<Flag<'_>>, &str) {
    let mut flags = Vec::new();
    while let Some((word, rest)) = next_word(args, escape) {
        let Some(flag) = word.strip_prefix("--") else { break };
        args = rest;
        if flag.is_empty() {
            break;
        }
        flags.push(match flag.split_once('=') {
            Some((name, value)) => Flag { name, value: Some(value) },
            None => Flag { name: flag, value: None },
        });
    }
    (flags, args.trim_matches(is_blank))
}

fn unknown_flag(flag: &Flag<'_>) -> String {
    format!("Unknown flag: {}", flag.name)
}

fn no_flags(flags: &[Flag<'_>]) -> Result<(), String> {
    flags.first().map_or(Ok(()), |f| Err(unknown_flag(f)))
}

/// Stores the value of a flag that needs one and may be given once.
fn set_value(slot: &mut Option<String>, flag: &Flag<'_>) -> Result<(), String> {
    let Some(value) = flag.value else {
        return Err(format!("Missing a value on flag: --{}", flag.name));
    };
    if slot.replace(value.to_string()).is_some() {
        return Err(format!("Duplicate flag specified: --{}", flag.name));
    }
    Ok(())
}

/// The strings of a JSON array. `None` when `s` isn't a JSON array, which makes it the shell form.
fn json_array(s: &str) -> Result<Option<Vec<String>>, String> {
    if !s.starts_with('[') {
        return Ok(None);
    }
    let Ok(values) = serde_json::from_str::<Vec<serde_json::Value>>(s) else {
        return Ok(None);
    };
    values
        .into_iter()
        .map(|v| match v {
            serde_json::Value::String(s) => Ok(s),
            _ => Err("when using JSON array syntax, arrays must be comprised of strings only".to_string()),
        })
        .collect::<Result<_, _>>()
        .map(Some)
}

fn at_least_one(keyword: &str) -> String {
    format!("{keyword} requires at least one argument")
}

fn cmd_line(keyword: &str, args: &str) -> Result<CmdLine, String> {
    if args.is_empty() {
        return Err(at_least_one(keyword));
    }
    Ok(match json_array(args)? {
        Some(exec) => CmdLine::Exec(exec),
        None => CmdLine::Shell(args.to_string()),
    })
}

/// The JSON form, or the words split on whitespace.
fn list(args: &str) -> Result<Vec<String>, String> {
    Ok(match json_array(args)? {
        Some(v) => v,
        None => args.split(is_blank).filter(|w| !w.is_empty()).map(str::to_string).collect(),
    })
}

/// Whether a word of `args` opens a heredoc, such as `<<EOF`, `<<-"X"`, `2<<EOF` or `<< EOF`. BuildKit lets blanks
/// follow a bare `<<` (not `<<-`), so `<<` and the next word make one marker.
fn has_heredoc(args: &str, escape: char) -> bool {
    let all = words(args, escape);
    let is_name = |name: &str| !name.contains('<') && !dequote(name, escape).is_empty();
    all.iter().enumerate().any(|(i, word)| {
        word.trim_start_matches(|c: char| c.is_ascii_digit()).strip_prefix("<<").is_some_and(|name| {
            if name.is_empty() {
                return all.get(i + 1).is_some_and(|next| is_name(next));
            }
            is_name(name.strip_prefix('-').unwrap_or(name))
        })
    })
}

fn no_heredoc(args: &str, escape: char) -> Result<(), String> {
    if json_array(args)?.is_none() && has_heredoc(args, escape) {
        return Err("heredocs are not supported yet".into());
    }
    Ok(())
}

/// Splits a line into its uppercased keyword and the rest.
fn keyword(text: &str) -> Result<(String, &str), String> {
    let (word, rest) = text.split_once(is_blank).unwrap_or((text, ""));
    let word = word.to_ascii_uppercase();
    if !KEYWORDS.contains(&word.as_str()) {
        return Err(format!("unknown instruction: {word}"));
    }
    Ok((word, rest.trim_matches(is_blank)))
}

fn instruction(text: &str, escape: char) -> Result<Kind, String> {
    let (word, rest) = keyword(text)?;
    let word = word.as_str();
    let (flags, args) = take_flags(rest, escape);
    match word {
        "FROM" => from(&flags, args, escape),
        "RUN" => {
            if let Some(flag) = flags.first() {
                return Err(match flag.name {
                    "mount" | "network" | "security" => format!("RUN --{} is not supported yet", flag.name),
                    _ => unknown_flag(flag),
                });
            }
            no_heredoc(args, escape)?;
            let cmd = cmd_line(word, args)?;
            if matches!(&cmd, CmdLine::Exec(v) if v.is_empty()) {
                return Err(at_least_one(word));
            }
            Ok(Kind::Run(cmd))
        }
        "COPY" => {
            no_heredoc(args, escape)?;
            Ok(Kind::Copy(copy_args(word, &flags, args, escape)?))
        }
        "ADD" => {
            no_heredoc(args, escape)?;
            Ok(Kind::Add(copy_args(word, &flags, args, escape)?))
        }
        "HEALTHCHECK" => healthcheck(&flags, args, escape),
        _ => {
            no_flags(&flags)?;
            plain(word, args, escape)
        }
    }
}

/// The instructions that take no flags.
fn plain(word: &str, args: &str, escape: char) -> Result<Kind, String> {
    let one = || {
        if args.is_empty() { Err(format!("{word} requires exactly one argument")) } else { Ok(args.to_string()) }
    };
    Ok(match word {
        "CMD" => Kind::Cmd(cmd_line(word, args)?),
        "ENTRYPOINT" => Kind::Entrypoint(cmd_line(word, args)?),
        "SHELL" => match json_array(args)? {
            Some(v) if !v.is_empty() => Kind::Shell(v),
            Some(_) => return Err(at_least_one(word)),
            None if args.is_empty() => return Err(at_least_one(word)),
            None => return Err("SHELL requires the arguments to be in JSON form".into()),
        },
        "ENV" => Kind::Env(name_values(word, args, escape)?),
        "LABEL" => Kind::Label(name_values(word, args, escape)?),
        "ARG" => Kind::Arg(arg(args, escape)?),
        "WORKDIR" => Kind::Workdir(one()?),
        "USER" => Kind::User(one()?),
        "STOPSIGNAL" => Kind::StopSignal(one()?),
        "MAINTAINER" => Kind::Maintainer(one()?),
        "EXPOSE" => {
            let ports: Vec<String> = words(args, escape).into_iter().map(str::to_string).collect();
            if ports.is_empty() {
                return Err(at_least_one(word));
            }
            Kind::Expose(ports)
        }
        "VOLUME" => {
            let paths = list(args)?;
            if paths.is_empty() {
                return Err(at_least_one(word));
            }
            Kind::Volume(paths)
        }
        "ONBUILD" => Kind::Onbuild(onbuild(args, escape)?),
        // `keyword` let it through, so `instruction` or an arm above handles it.
        _ => return Err(format!("unknown instruction: {word}")),
    })
}

fn from(flags: &[Flag<'_>], args: &str, escape: char) -> Result<Kind, String> {
    let mut platform = None;
    for flag in flags {
        match flag.name {
            "platform" => set_value(&mut platform, flag)?,
            _ => return Err(unknown_flag(flag)),
        }
    }
    let (image, name) = match words(args, escape)[..] {
        [image] => (image, None),
        [image, as_, name] if as_.eq_ignore_ascii_case("as") => {
            let lower = name.to_ascii_lowercase();
            let valid = lower.starts_with(|c: char| c.is_ascii_lowercase())
                && lower.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "-_.".contains(c));
            if !valid {
                return Err(format!(
                    "invalid name for build stage: \"{name}\", name can't start with a number or contain symbols"
                ));
            }
            (image, Some(lower))
        }
        _ => return Err("FROM requires either one or three arguments".into()),
    };
    Ok(Kind::From { image: image.to_string(), name, platform })
}

fn copy_args(word: &str, flags: &[Flag<'_>], args: &str, escape: char) -> Result<CopyArgs, String> {
    let copy = word == "COPY";
    let mut out = CopyArgs::default();
    let mut link = None;
    for flag in flags {
        match flag.name {
            "from" if copy => set_value(&mut out.from, flag)?,
            "chown" => set_value(&mut out.chown, flag)?,
            "chmod" => set_value(&mut out.chmod, flag)?,
            "link" => {
                if link.is_some() {
                    return Err("Duplicate flag specified: --link".into());
                }
                link = Some(match flag.value.map(|v| dequote(v, escape).to_ascii_lowercase()).as_deref() {
                    None | Some("true") => true,
                    Some("false") => false,
                    Some(v) => return Err(format!("expecting boolean value for flag link, not: {v}")),
                });
            }
            "parents" | "exclude" if copy => return Err(format!("{word} --{} is not supported yet", flag.name)),
            "checksum" | "keep-git-dir" | "exclude" if !copy => {
                return Err(format!("{word} --{} is not supported yet", flag.name));
            }
            _ => return Err(unknown_flag(flag)),
        }
    }
    out.link = link.unwrap_or(false);
    // BuildKit doesn't expand `--from`: it is dequoted here, and a `$` in it is an error.
    if let Some(from) = &mut out.from {
        if from.contains('$') {
            return Err(FROM_EXPANSION.into());
        }
        *from = dequote(from, escape);
    }
    out.sources = list(args)?;
    match out.sources.pop() {
        Some(dest) if !out.sources.is_empty() => out.dest = dest,
        _ => return Err(format!("{word} requires at least two arguments")),
    }
    Ok(out)
}

/// ENV and LABEL, as Docker's `parseNameVal`: `KEY rest of line`, or `k=v` words.
fn name_values(word: &str, args: &str, escape: char) -> Result<Vec<(String, String)>, String> {
    let all = words(args, escape);
    let Some(first) = all.first() else {
        return Err(at_least_one(word));
    };
    let pairs: Vec<(String, String)> = if first.contains('=') {
        all.iter()
            .map(|w| match w.split_once('=') {
                Some((k, v)) => Ok((k.to_string(), v.to_string())),
                None => Err(format!("Syntax error - can't find = in \"{w}\". Must be of the form: name=value")),
            })
            .collect::<Result<_, _>>()?
    } else {
        let Some((key, value)) = args.split_once(is_blank) else {
            return Err(format!("{word} must have two arguments"));
        };
        vec![(key.to_string(), value.trim_start_matches(is_blank).to_string())]
    };
    if pairs.iter().any(|(k, _)| k.is_empty()) {
        return Err(format!("{word} names can not be blank"));
    }
    Ok(pairs)
}

fn arg(args: &str, escape: char) -> Result<Vec<(String, Option<String>)>, String> {
    let all = words(args, escape);
    if all.is_empty() {
        return Err(at_least_one("ARG"));
    }
    all.into_iter()
        .map(|w| {
            let (name, default) = match w.split_once('=') {
                Some((name, default)) => (name, Some(default.to_string())),
                None => (w, None),
            };
            if name.is_empty() {
                return Err("ARG names can not be blank".to_string());
            }
            Ok((name.to_string(), default))
        })
        .collect()
}

fn healthcheck(flags: &[Flag<'_>], args: &str, escape: char) -> Result<Kind, String> {
    let (mut interval, mut timeout, mut start_period, mut start_interval, mut retries) = Default::default();
    for flag in flags {
        let slot: &mut Option<String> = match flag.name {
            "interval" => &mut interval,
            "timeout" => &mut timeout,
            "start-period" => &mut start_period,
            "start-interval" => &mut start_interval,
            "retries" => &mut retries,
            _ => return Err(unknown_flag(flag)),
        };
        set_value(slot, flag)?;
    }
    let (kind, rest) = args.split_once(is_blank).unwrap_or((args, ""));
    let rest = rest.trim_start_matches(is_blank);
    match kind.to_ascii_uppercase().as_str() {
        "" => Err(at_least_one("HEALTHCHECK")),
        "NONE" if rest.is_empty() => Ok(Kind::Healthcheck(None)),
        "NONE" => Err("HEALTHCHECK NONE takes no arguments".into()),
        "CMD" => {
            let cmd = match json_array(rest)? {
                Some(v) if !v.is_empty() => CmdLine::Exec(v),
                None if !rest.is_empty() => CmdLine::Shell(rest.to_string()),
                _ => return Err("Missing command after HEALTHCHECK CMD".into()),
            };
            let value = |v: Option<String>| v.map(|v| dequote(&v, escape));
            Ok(Kind::Healthcheck(Some(HealthArgs {
                cmd,
                interval: value(interval),
                timeout: value(timeout),
                start_period: value(start_period),
                start_interval: value(start_interval),
                retries: value(retries),
            })))
        }
        other => Err(format!("Unknown type \"{other}\" in HEALTHCHECK (try CMD)")),
    }
}

/// The trigger, with its keyword uppercased. Its arguments are not checked.
fn onbuild(args: &str, escape: char) -> Result<String, String> {
    if args.is_empty() {
        return Err(at_least_one("ONBUILD"));
    }
    let (word, rest) = keyword(args)?;
    match word.as_str() {
        "ONBUILD" => return Err("Chaining ONBUILD via `ONBUILD ONBUILD` isn't allowed".into()),
        "FROM" | "MAINTAINER" => return Err(format!("{word} isn't allowed as an ONBUILD trigger")),
        "RUN" | "COPY" | "ADD" => no_heredoc(take_flags(rest, escape).1, escape)?,
        _ => {}
    }
    Ok(if rest.is_empty() { word } else { format!("{word} {rest}") })
}

#[cfg(test)]
mod tests;
