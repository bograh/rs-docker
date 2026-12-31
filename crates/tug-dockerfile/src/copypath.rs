//! Where COPY and ADD put their sources, as data in and data out.

/// Cleans a source path relative to the root of the context (or of `--from`); `""` is the root. A path that
/// would leave the root is an error.
pub fn clean_source(src: &str) -> Result<String, String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in src.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(format!("forbidden path outside the build context: {src}"));
                }
            }
            _ => parts.push(part),
        }
    }
    Ok(parts.join("/"))
}

/// The destination of a COPY or ADD.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dest {
    /// Absolute and cleaned.
    pub path: String,
    /// Written as a directory: it ends in `/`, `.` or `..`.
    pub is_dir: bool,
}

/// Resolves a destination against WORKDIR (empty for `/`). `..` stops at the root of the image.
pub fn dest(raw: &str, workdir: &str) -> Dest {
    let is_dir = raw.ends_with('/') || matches!(raw.rsplit('/').next(), Some("." | ".."));
    let base = if raw.starts_with('/') { "" } else { workdir };
    let mut parts: Vec<&str> = Vec::new();
    for part in base.split('/').chain(raw.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    Dest { path: format!("/{}", parts.join("/")), is_dir }
}

/// One source path that exists, after wildcards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    /// Relative to the source root; `""` is the root.
    pub path: String,
    pub is_dir: bool,
    /// A tar archive, by content.
    pub archive: bool,
}

/// What to do with one match. The path is in the image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Write the file at this path.
    File(String),
    /// Copy what the source directory holds into this directory, creating it.
    DirContents(String),
    /// Unpack the archive into this directory.
    Extract(String),
}

/// The error for a source without wildcards that doesn't exist; `kind` is `COPY` or `ADD`, `from` is for
/// `COPY --from`. A wildcard source that matches nothing is not an error (BuildKit's `AllowEmptyWildcard`): it
/// adds no match.
pub fn not_found(kind: &str, src: &str, from: bool) -> String {
    let context = if from { "" } else { "file not found in build context or excluded by .dockerignore: " };
    format!("{kind} failed: {context}stat {src}: file does not exist")
}

/// One target for each match, in order. `dest_exists_as_dir` tells whether a path is a directory in the image;
/// `kind` is `COPY` or `ADD`. No matches (every source a wildcard that matched nothing) is an empty plan: the step
/// writes nothing, not even the destination.
pub fn plan(
    matches: &[Match],
    dest: &Dest,
    dest_exists_as_dir: &dyn Fn(&str) -> bool,
    kind: &str,
) -> Result<Vec<Target>, String> {
    if matches.len() > 1 && !dest.is_dir {
        return Err(format!(
            "When using {kind} with more than one source file, the destination must be a directory and end with a /"
        ));
    }
    let into_dir = dest.is_dir || dest_exists_as_dir(&dest.path);
    let target = |m: &Match| {
        if m.is_dir {
            Target::DirContents(dest.path.clone())
        } else if m.archive && kind == "ADD" {
            Target::Extract(dest.path.clone())
        } else if into_dir {
            let name = m.path.rsplit('/').next().unwrap_or(&m.path);
            Target::File(format!("{}/{name}", dest.path.trim_end_matches('/')))
        } else {
            Target::File(dest.path.clone())
        }
    };
    Ok(matches.iter().map(target).collect())
}

#[cfg(test)]
mod tests;
