//! The files of a rotated container log: old segments `container.log.<start>` and the current
//! `container.log` (see [`tug_runtime::logseg`]). Offsets are logical: record bytes written
//! since the container was created, across all files.
use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use tug_runtime::logseg::{CURRENT_NAME, parse_segment_name};

/// How often a listing is redone because the log rotated under it. Listing takes far less
/// time than filling a segment, so more than one retry is already unexpected.
const ATTEMPTS: usize = 100;

/// One file of a log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    /// Logical offset of the file's first byte.
    pub start: u64,
    pub path: PathBuf,
    /// Whether this is `container.log`, which may not exist (yet).
    pub current: bool,
}

/// Old segments by start, then the current one (if the file exists or old segments exist).
/// Old names that don't parse are ignored. The current segment's start is the base.
pub fn list(dir: &Path) -> io::Result<Vec<Segment>> {
    let scan = scan(dir)?;
    let base = scan.base();
    let current = scan.current.is_some() || !scan.old.is_empty();
    let mut out: Vec<Segment> =
        scan.old.into_iter().map(|o| Segment { start: o.start, path: o.path, current: false }).collect();
    if current {
        out.push(Segment { start: base, path: dir.join(CURRENT_NAME), current: true });
    }
    Ok(out)
}

/// A segment to read: a [`Segment`] with its length when listed.
#[derive(Debug)]
pub(crate) struct Part {
    pub start: u64,
    pub len: u64,
    pub current: bool,
    source: Source,
}

#[derive(Debug)]
enum Source {
    /// An old segment keeps its name and contents, so it is opened only when needed.
    Old(PathBuf),
    /// The current file is renamed by rotation, so it is opened while listing.
    Current(File),
}

impl Part {
    /// The logical offset just after the segment, as listed.
    pub fn end(&self) -> u64 {
        self.start + self.len
    }

    /// The file, positioned `skip` bytes in. `None` if it was deleted since it was listed.
    pub fn open(self, skip: u64) -> io::Result<Option<File>> {
        let mut file = match self.source {
            Source::Current(file) => file,
            Source::Old(path) => match File::open(path) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
            },
        };
        file.seek(SeekFrom::Start(skip))?;
        Ok(Some(file))
    }
}

/// The log in `dir`, oldest first. The last part is `current` only if `container.log` exists.
pub(crate) fn parts(dir: &Path) -> io::Result<Vec<Part>> {
    let scan = scan(dir)?;
    let base = scan.base();
    let mut parts: Vec<Part> = scan
        .old
        .into_iter()
        .map(|o| Part { start: o.start, len: o.len, current: false, source: Source::Old(o.path) })
        .collect();
    if let Some((file, len)) = scan.current {
        parts.push(Part { start: base, len, current: true, source: Source::Current(file) });
    }
    Ok(parts)
}

/// Device and inode: whether two names or handles are the same file.
pub(crate) fn identity(meta: &fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

/// [`identity`] of the file at `path`; `None` if there is none.
pub(crate) fn identity_at(path: &Path) -> io::Result<Option<(u64, u64)>> {
    match fs::metadata(path) {
        Ok(m) => Ok(Some(identity(&m))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

struct Old {
    start: u64,
    len: u64,
    path: PathBuf,
    id: (u64, u64),
}

struct Scan {
    /// By start.
    old: Vec<Old>,
    /// `container.log` and its length.
    current: Option<(File, u64)>,
}

impl Scan {
    /// The current segment's start: the end of the newest old segment.
    fn base(&self) -> u64 {
        self.old.last().map_or(0, |o| o.start + o.len)
    }
}

/// List the directory such that the current file and the old segments belong together: the
/// shim may rotate at any moment.
fn scan(dir: &Path) -> io::Result<Scan> {
    let path = dir.join(CURRENT_NAME);
    for _ in 0..ATTEMPTS {
        let current = match File::open(&path) {
            Ok(file) => Some(file),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let id = current.as_ref().map(|f| f.metadata().map(|m| identity(&m))).transpose()?;
        let mut old = old_segments(dir)?;
        // Rotated meanwhile: the old segments may not be the ones before `current`.
        if identity_at(&path)? != id {
            continue;
        }
        // The current file seen under a segment name: the shim undid a rotation.
        old.retain(|o| Some(o.id) != id);
        old.sort_by_key(|o| o.start);
        let current = match current {
            Some(file) => {
                let len = file.metadata()?.len();
                Some((file, len))
            }
            None => None,
        };
        return Ok(Scan { old, current });
    }
    Err(io::Error::other("the log kept rotating while it was listed"))
}

fn old_segments(dir: &Path) -> io::Result<Vec<Old>> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut old = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Some(start) = entry.file_name().to_str().and_then(parse_segment_name) else { continue };
        match entry.metadata() {
            Ok(m) if m.is_file() => old.push(Old { start, len: m.len(), path: entry.path(), id: identity(&m) }),
            Ok(_) => {}
            // Deleted while listing.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(old)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tug_runtime::logseg::segment_name;

    #[test]
    fn list_orders_segments_and_ignores_junk() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert_eq!(list(dir).unwrap(), []);
        assert_eq!(list(&dir.join("absent")).unwrap(), []);

        fs::write(dir.join(segment_name(30)), [0; 12]).unwrap();
        fs::write(dir.join(segment_name(10)), [0; 20]).unwrap();
        for junk in ["container.log.1", "container.log.bak", "other", "container.log.00000000000000000099.gz"] {
            fs::write(dir.join(junk), "x").unwrap();
        }
        fs::create_dir(dir.join(segment_name(77))).unwrap();
        let seg = |start, name: String, current| Segment { start, path: dir.join(name), current };
        let mut want = vec![
            seg(10, segment_name(10), false),
            seg(30, segment_name(30), false),
            seg(42, CURRENT_NAME.into(), true),
        ];
        // The current file is missing, then present.
        assert_eq!(list(dir).unwrap(), want);
        fs::write(dir.join(CURRENT_NAME), "abc").unwrap();
        assert_eq!(list(dir).unwrap(), want);

        // The current file also under a segment name counts once, as the current one.
        fs::hard_link(dir.join(CURRENT_NAME), dir.join(segment_name(42))).unwrap();
        assert_eq!(list(dir).unwrap(), want);

        for old in [10, 30, 42] {
            fs::remove_file(dir.join(segment_name(old))).unwrap();
        }
        want = vec![seg(0, CURRENT_NAME.into(), true)];
        assert_eq!(list(dir).unwrap(), want);
    }
}
