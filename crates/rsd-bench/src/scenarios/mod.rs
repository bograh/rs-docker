//! Benchmark scenarios and their registry.
mod disk;
mod latency;
mod logs;
mod memory;
mod pull;

use crate::cmd::{BenchError, DEFAULT_TIMEOUT, PULL_TIMEOUT};
use crate::engine::Engine;

/// Command line settings shared by the scenarios.
#[derive(Debug, Clone)]
pub struct Opts {
    /// Timed runs of the latency scenario.
    pub runs: u32,
    /// Containers started by the per-container scenario.
    pub containers: u32,
    /// Image the containers run.
    pub image: String,
    /// Images for the pull and disk scenarios, pulled in this order.
    pub pull_images: Vec<String>,
    /// Let `pull` remove and re-download images that are already present.
    pub replace_present: bool,
    /// rsdd's `--root`, sized by the disk scenario.
    pub rsd_root: std::path::PathBuf,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Measurement {
    pub metric: String,
    pub unit: &'static str,
    pub value: f64,
}

pub trait Scenario {
    /// The name accepted by `--scenarios`.
    fn name(&self) -> &'static str;
    fn run(&self, engine: &Engine, opts: &Opts) -> Result<Vec<Measurement>, BenchError>;
}

/// Every scenario, in the order they run.
pub fn all() -> Vec<Box<dyn Scenario>> {
    // Shared by pull and disk: the images they added are removed once both are dropped.
    let added = pull::AddedImages::default();
    vec![
        Box::new(latency::Run),
        Box::new(memory::Idle),
        Box::new(memory::PerContainer),
        Box::new(pull::Pull::new(added.clone())),
        Box::new(disk::Disk::new(added)),
        Box::new(logs::Logs),
    ]
}

/// Whether the named scenario runs `opts.image`, which must then be pulled first.
pub fn needs_image(name: &str) -> bool {
    matches!(name, "run" | "per-container" | "logs")
}

/// Pull the image the containers run, so that no scenario times a download.
pub fn prepare_image(engine: &Engine, image: &str) -> Result<(), BenchError> {
    engine.cmd(&["pull", image], PULL_TIMEOUT).map(drop)
}

/// The name of the `i`th container this process creates for `scenario`.
fn container_name(scenario: &str, i: u32) -> String {
    format!("rsdbench-{scenario}-{}-{i}", std::process::id())
}

/// Force-removes the registered containers when dropped, so that no error path leaks them.
struct ContainerGuard<'a> {
    engine: &'a Engine,
    names: Vec<String>,
}

impl<'a> ContainerGuard<'a> {
    fn new(engine: &'a Engine) -> Self {
        ContainerGuard { engine, names: Vec::new() }
    }

    /// Call before creating the container: a failed or timed-out command may still have created it.
    fn register(&mut self, name: &str) {
        self.names.push(name.to_owned());
    }

    /// Remove everything now. The names stay registered if this fails, so `drop` tries again.
    fn remove(&mut self) -> Result<(), BenchError> {
        if self.names.is_empty() {
            return Ok(());
        }
        let mut args = vec!["rm", "-f"];
        args.extend(self.names.iter().map(String::as_str));
        self.engine.cmd(&args, DEFAULT_TIMEOUT)?;
        self.names.clear();
        Ok(())
    }
}

impl Drop for ContainerGuard<'_> {
    fn drop(&mut self) {
        // Best effort: names already removed by `run --rm` make this fail.
        let _ = self.remove();
    }
}

#[cfg(test)]
mod testing {
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;

    use crate::engine::{Engine, EngineKind};

    /// An engine whose CLI is a shell script that appends its argv to `log`.
    pub struct FakeEngine {
        dir: PathBuf,
        pub log: PathBuf,
        pub engine: Engine,
    }

    impl FakeEngine {
        pub fn new(tag: &str) -> FakeEngine {
            FakeEngine::with_script(tag, "")
        }

        /// A fake engine that runs `body` after logging. It must not contain `'` or `%`.
        pub fn with_script(tag: &str, body: &str) -> FakeEngine {
            let dir = std::env::temp_dir().join(format!("rsd-bench-{tag}-{}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            let (cli, log) = (dir.join("cli"), dir.join("log"));
            // A child writes the script: a write descriptor held here could be inherited by another
            // test's fork and make the exec fail with ETXTBSY.
            let status = Command::new("sh")
                .args([
                    "-c",
                    r#"printf '#!/bin/sh\necho "$*" >> "$FAKE_LOG"\n%s\n' "$2" > "$1" && chmod 755 "$1""#,
                    "sh",
                ])
                .arg(&cli)
                .arg(body)
                .status()
                .unwrap();
            assert!(status.success());
            let env = vec![("FAKE_LOG".to_owned(), log.clone().into_os_string())];
            FakeEngine { engine: Engine { kind: EngineKind::Rsd, cli, env }, dir, log }
        }
    }

    impl Drop for FakeEngine {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::FakeEngine;
    use super::*;

    #[test]
    fn guard_removes_registered_names() {
        let fake = FakeEngine::new("guard");
        let mut guard = ContainerGuard::new(&fake.engine);
        guard.register("one");
        guard.register("two");
        drop(guard);
        assert_eq!(std::fs::read_to_string(&fake.log).unwrap(), "rm -f one two\n");
    }
}
