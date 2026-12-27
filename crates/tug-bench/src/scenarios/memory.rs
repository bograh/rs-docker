//! Resident memory of the engines' own processes. Container processes are left out, as the
//! workload is the same for both engines.
use std::collections::HashSet;
use std::thread;
use std::time::{Duration, Instant};

use crate::cmd::{BenchError, DEFAULT_TIMEOUT};
use crate::engine::Engine;
use crate::procfs;
use crate::scenarios::{ContainerGuard, Measurement, Opts, Scenario, container_name};

/// How long detached containers may take to show up in `ps`.
const RUNNING_DEADLINE: Duration = Duration::from_secs(30);
const RUNNING_POLL: Duration = Duration::from_millis(200);
/// Time for memory use to level off after the containers are up.
const SETTLE: Duration = Duration::from_secs(2);

pub struct Idle;

impl Scenario for Idle {
    fn name(&self) -> &'static str {
        "idle"
    }

    fn run(&self, engine: &Engine, _opts: &Opts) -> Result<Vec<Measurement>, BenchError> {
        if running_names(engine)?.iter().any(|name| name.starts_with("tugbench-")) {
            return Err(BenchError::Unexpected("tugbench- containers are running; remove them first".to_owned()));
        }
        let (daemon, _) = engine.process_names();
        let processes = daemon_pids(daemon)?.len();
        let rss = procfs::total_rss_kib(daemon);
        Ok(vec![
            measurement("daemon RSS", "MiB", rss as f64 / 1024.0),
            measurement("daemon processes", "", processes as f64),
        ])
    }
}

pub struct PerContainer;

impl Scenario for PerContainer {
    fn name(&self) -> &'static str {
        "per-container"
    }

    fn run(&self, engine: &Engine, opts: &Opts) -> Result<Vec<Measurement>, BenchError> {
        let (daemon, shim) = engine.process_names();
        daemon_pids(daemon)?;
        let engine_names = [daemon, shim].concat();
        // Shims of containers that are not ours must not count towards the mean.
        let old_shims: HashSet<u32> = procfs::pids_by_comm(shim).into_iter().collect();
        // Let shims of earlier scenarios finish exiting so they don't count in the baseline.
        thread::sleep(SETTLE);
        let before = procfs::total_rss_kib(&engine_names);

        let mut guard = ContainerGuard::new(engine);
        for i in 0..opts.containers {
            let name = container_name("per-container", i);
            guard.register(&name);
            engine.cmd(&["run", "-d", "--name", &name, &opts.image, "sleep", "3600"], DEFAULT_TIMEOUT)?;
        }
        wait_running(engine, &guard.names)?;
        thread::sleep(SETTLE);

        let after = procfs::total_rss_kib(&engine_names);
        let shims: Vec<u64> = procfs::pids_by_comm(shim)
            .into_iter()
            .filter(|pid| !old_shims.contains(pid))
            .filter_map(procfs::rss_kib)
            .collect();
        if shims.is_empty() {
            return Err(BenchError::Unexpected(format!("no new process named {} is visible", shim.join(" or "))));
        }

        let start = Instant::now();
        guard.remove()?;
        let removal = start.elapsed();

        let count = f64::from(opts.containers);
        Ok(vec![
            measurement("engine RSS per container", "KiB", (after as f64 - before as f64) / count),
            measurement("shim RSS (mean)", "KiB", shims.iter().sum::<u64>() as f64 / shims.len() as f64),
            measurement(&format!("rm -f {} containers", opts.containers), "s", removal.as_secs_f64()),
        ])
    }
}

fn measurement(metric: &str, unit: &'static str, value: f64) -> Measurement {
    Measurement { metric: metric.to_owned(), unit, value }
}

/// The daemon's pids. None means it cannot be measured (for example it runs in another VM), not
/// that it uses no memory.
fn daemon_pids(names: &[&str]) -> Result<Vec<u32>, BenchError> {
    let pids = procfs::pids_by_comm(names);
    if pids.is_empty() {
        return Err(BenchError::Unexpected(format!("no process named {} is visible", names.join(" or "))));
    }
    Ok(pids)
}

/// Names of the running containers: the last column of `ps`, for both CLIs.
fn running_names(engine: &Engine) -> Result<HashSet<String>, BenchError> {
    let output = engine.cmd(&["ps"], DEFAULT_TIMEOUT)?;
    Ok(parse_ps_names(&String::from_utf8_lossy(&output.stdout)))
}

fn parse_ps_names(table: &str) -> HashSet<String> {
    table.lines().skip(1).filter_map(|line| line.split_whitespace().last()).map(str::to_owned).collect()
}

fn wait_running(engine: &Engine, names: &[String]) -> Result<(), BenchError> {
    let start = Instant::now();
    loop {
        let running = running_names(engine)?;
        let up = names.iter().filter(|name| running.contains(*name)).count();
        if up == names.len() {
            return Ok(());
        }
        if start.elapsed() >= RUNNING_DEADLINE {
            return Err(BenchError::Unexpected(format!(
                "only {up} of {} containers running after {}s",
                names.len(),
                RUNNING_DEADLINE.as_secs()
            )));
        }
        thread::sleep(RUNNING_POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps_names_are_the_last_column() {
        let table = "CONTAINER ID   IMAGE    COMMAND        CREATED   STATUS   PORTS   NAMES\n\
                     0123456789ab   alpine   \"sleep 3600\"   1s ago    Up 1s            a\n\
                     ba9876543210   alpine   \"sleep 3600\"   1s ago    Up 1s    80/tcp  b\n";
        assert_eq!(parse_ps_names(table), HashSet::from(["a".to_owned(), "b".to_owned()]));
        assert!(parse_ps_names("CONTAINER ID   NAMES\n").is_empty());
    }
}
