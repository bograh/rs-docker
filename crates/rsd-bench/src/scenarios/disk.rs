//! Image sizes as the engines report them, and the space their storage roots take.
use std::collections::HashSet;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::cmd::{BenchError, DEFAULT_TIMEOUT, PULL_TIMEOUT};
use crate::engine::{Engine, EngineKind};
use crate::scenarios::pull::{self, AddedImages};
use crate::scenarios::{Measurement, Opts, Scenario};

const MIB: f64 = 1024.0 * 1024.0;
/// Where `rsdd` keeps its state unless told otherwise.
const RSD_ROOT: &str = "/var/lib/rsd";

pub struct Disk {
    added: AddedImages,
}

impl Disk {
    pub fn new(added: AddedImages) -> Self {
        Disk { added }
    }
}

impl Scenario for Disk {
    fn name(&self) -> &'static str {
        "disk"
    }

    fn run(&self, engine: &Engine, opts: &Opts) -> Result<Vec<Measurement>, BenchError> {
        let mut measurements = Vec::new();
        for image in &opts.pull_images {
            let reference = pull::normalize(image);
            // The pull scenario may not have run.
            if !pull::is_present(engine, &reference)? {
                self.added.register(engine, &reference);
                engine.cmd(&["pull", &reference], PULL_TIMEOUT)?;
            }
            measurements.push(Measurement {
                metric: format!("image size {image}"),
                unit: "MiB",
                value: image_size_mib(engine, &reference)?,
            });
        }
        measurements.push(Measurement {
            metric: "storage root".to_owned(),
            unit: "MiB",
            // NaN renders as `n/a`.
            value: storage_root_mib(engine).unwrap_or_else(|e| {
                eprintln!("warning: storage root of {}: {e}", engine.name());
                f64::NAN
            }),
        });
        Ok(measurements)
    }
}

fn image_size_mib(engine: &Engine, reference: &str) -> Result<f64, BenchError> {
    match engine.kind {
        EngineKind::Docker => {
            let output = engine.cmd(&["image", "inspect", "-f", "{{.Size}}", reference], DEFAULT_TIMEOUT)?;
            let text = String::from_utf8_lossy(&output.stdout);
            let bytes: u64 =
                text.trim().parse().map_err(|_| BenchError::Parse(format!("image size {:?}", text.trim())))?;
            Ok(bytes as f64 / MIB)
        }
        EngineKind::Rsd => {
            let size = pull::rsd_size(engine, reference)?
                .ok_or_else(|| BenchError::Unexpected(format!("`rsd images` does not list {reference}")))?;
            parse_rsd_human_size(&size)
        }
    }
}

/// MiB from the SIZE column of `rsd images`, which is decimal: `999B`, `1.5kB`, `7.8MB`, `1.2GB`.
fn parse_rsd_human_size(size: &str) -> Result<f64, BenchError> {
    let err = || BenchError::Parse(format!("image size {size:?}"));
    let split = size.find(|c: char| !(c.is_ascii_digit() || c == '.')).ok_or_else(err)?;
    let (number, unit) = size.split_at(split);
    let power = ["B", "kB", "MB", "GB", "TB", "PB", "EB"].iter().position(|u| *u == unit).ok_or_else(err)?;
    let number: f64 = number.parse().map_err(|_| err())?;
    Ok(number * 1000f64.powi(power as i32) / MIB)
}

fn storage_root_mib(engine: &Engine) -> Result<f64, BenchError> {
    // Both roots are only readable by root; a partial walk would under-report.
    if !is_root() {
        return Err(BenchError::Unexpected("run as root to measure it".to_owned()));
    }
    let root = match engine.kind {
        EngineKind::Rsd => PathBuf::from(RSD_ROOT),
        EngineKind::Docker => {
            let output = engine.cmd(&["info", "-f", "{{.DockerRootDir}}"], DEFAULT_TIMEOUT)?;
            PathBuf::from(String::from_utf8_lossy(&output.stdout).trim())
        }
    };
    let bytes = du(&root).map_err(|source| BenchError::Io { context: format!("sizing {}", root.display()), source })?;
    Ok(bytes as f64 / MIB)
}

/// Whether the effective uid is 0: the second value of the `Uid:` line.
fn is_root() -> bool {
    fs::read_to_string("/proc/self/status").is_ok_and(|status| {
        status.lines().find_map(|line| line.strip_prefix("Uid:")).and_then(|ids| ids.split_whitespace().nth(1))
            == Some("0")
    })
}

/// Allocated bytes under `root`, counting each hardlinked inode once. Other filesystems mounted
/// below it, such as the merged directories of running containers, are skipped.
fn du(root: &Path) -> io::Result<u64> {
    let top = fs::symlink_metadata(root)?;
    let mut total = top.blocks() * 512;
    let mut linked = HashSet::new();
    let mut dirs = if top.is_dir() { vec![root.to_path_buf()] } else { Vec::new() };
    // The engine may delete files during the walk.
    let vanished = |e: &io::Error| e.kind() == ErrorKind::NotFound;
    while let Some(dir) = dirs.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if vanished(&e) => continue,
            Err(e) => return Err(e),
        };
        for entry in entries {
            let path = entry?.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(e) if vanished(&e) => continue,
                Err(e) => return Err(e),
            };
            if meta.dev() != top.dev() || (!meta.is_dir() && meta.nlink() > 1 && !linked.insert(meta.ino())) {
                continue;
            }
            total += meta.blocks() * 512;
            if meta.is_dir() {
                dirs.push(path);
            }
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rsd_human_size_gives_mib() {
        let close = |text: &str, bytes: f64| (parse_rsd_human_size(text).unwrap() - bytes / MIB).abs() < 1e-9;
        assert!(close("999B", 999.0));
        assert!(close("512kB", 512e3));
        assert!(close("7.8MB", 7.8e6));
        assert!(close("1.2GB", 1.2e9));
        for bad in ["", "12", "MB", "1.2GiB", "1..2MB"] {
            assert!(parse_rsd_human_size(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn du_counts_hardlinks_once() {
        let dir = std::env::temp_dir().join(format!("rsd-bench-du-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("file");
        fs::write(&file, vec![1u8; 1 << 16]).unwrap();
        fs::File::open(&file).unwrap().sync_all().unwrap();
        let file_bytes = fs::metadata(&file).unwrap().blocks() * 512;
        fs::hard_link(&file, dir.join("link")).unwrap();
        let total = du(&dir).unwrap();
        let dir_bytes = fs::metadata(&dir).unwrap().blocks() * 512;
        fs::remove_dir_all(&dir).unwrap();
        assert!(file_bytes >= 1 << 16);
        assert_eq!(total, dir_bytes + file_bytes);
    }
}
