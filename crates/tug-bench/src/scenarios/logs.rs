//! Throughput of reading back a large container log.
use std::time::Duration;

use crate::cmd::{BenchError, DEFAULT_TIMEOUT};
use crate::engine::Engine;
use crate::scenarios::{ContainerGuard, Measurement, Opts, Scenario, container_name};
use crate::stats::Summary;

const LOG_BYTES: u64 = 64 << 20;
/// Writes [`LOG_BYTES`] of `a`, in lines.
const WRITE_LOG: &str = r#"head -c 67108864 /dev/zero | tr "\0" "a" | fold -w 1023"#;

const LINES: u64 = 100_000;
const LINE_BYTES: u64 = 64;
/// Writes [`LINES`] lines of [`LINE_BYTES`], one write each, as services log. The engine then
/// stores many small records, where [`WRITE_LOG`] gives it a few large ones.
const WRITE_LINES: &str = r#"l=$(printf %063d 0); i=0; while [ $i -lt 100000 ]; do echo "$l"; i=$((i+1)); done"#;
/// Timed reads of the line-by-line log, which is quick to read.
const LINE_READS: usize = 5;

pub struct Logs;

impl Scenario for Logs {
    fn name(&self) -> &'static str {
        "logs"
    }

    fn run(&self, engine: &Engine, opts: &Opts) -> Result<Vec<Measurement>, BenchError> {
        let mut guard = ContainerGuard::new(engine);
        let bulk = write_log(engine, opts, &mut guard, 0, WRITE_LOG)?;
        let (elapsed, bytes) = read_log(engine, &bulk, LOG_BYTES)?;

        let lines = write_log(engine, opts, &mut guard, 1, WRITE_LINES)?;
        let samples = (0..LINE_READS)
            .map(|_| read_log(engine, &lines, LINES * LINE_BYTES).map(|(elapsed, _)| elapsed))
            .collect::<Result<Vec<_>, _>>()?;
        let summary = Summary::new(&samples).ok_or_else(|| BenchError::Unexpected("no timed reads".to_owned()))?;
        guard.remove()?;
        Ok(vec![
            Measurement {
                metric: "logs read 64 MiB".to_owned(),
                unit: "MiB/s",
                value: bytes as f64 / (1 << 20) as f64 / elapsed.as_secs_f64(),
            },
            Measurement { metric: "bytes read".to_owned(), unit: "", value: bytes as f64 },
            Measurement {
                metric: "logs read 100k lines p50".to_owned(),
                unit: "ms",
                value: summary.p50.as_secs_f64() * 1000.0,
            },
        ])
    }
}

/// Run `script` in a new container until it exits; returns the container's name.
fn write_log(
    engine: &Engine,
    opts: &Opts,
    guard: &mut ContainerGuard,
    n: u32,
    script: &str,
) -> Result<String, BenchError> {
    let name = container_name("logs", n);
    guard.register(&name);
    engine.cmd(&["run", "-d", "--name", &name, &opts.image, "sh", "-c", script], DEFAULT_TIMEOUT)?;
    let output = engine.cmd(&["wait", &name], DEFAULT_TIMEOUT)?;
    let code = String::from_utf8_lossy(&output.stdout);
    if code.trim() != "0" {
        return Err(BenchError::Unexpected(format!("the log writer exited with {:?}", code.trim())));
    }
    Ok(name)
}

/// Time `logs`, which must return at least `want` bytes.
fn read_log(engine: &Engine, name: &str, want: u64) -> Result<(Duration, u64), BenchError> {
    let (elapsed, bytes) = engine.cmd_counted(&["logs", name], DEFAULT_TIMEOUT)?;
    if bytes < want {
        return Err(BenchError::Unexpected(format!("`logs` returned {bytes} of at least {want} bytes")));
    }
    Ok((elapsed, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scenarios::testing::FakeEngine;

    #[test]
    fn logs_scenario_fails_on_short_output() {
        let body = r#"case "$1" in wait) echo 0 ;; logs) echo 123456789 ;; esac"#;
        let fake = FakeEngine::with_script("logs", body);
        let opts = Opts {
            runs: 1,
            containers: 1,
            image: "img".to_owned(),
            pull_images: Vec::new(),
            replace_present: false,
            tug_root: Default::default(),
        };
        let err = Logs.run(&fake.engine, &opts).unwrap_err();
        assert!(err.to_string().contains("returned 10 of"), "{err}");
        let log = std::fs::read_to_string(&fake.log).unwrap();
        assert!(log.lines().last().is_some_and(|l| l.starts_with("rm -f tugbench-logs-")));
    }
}
