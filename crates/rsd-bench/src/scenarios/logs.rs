//! Throughput of reading back a large container log.
use crate::cmd::{BenchError, DEFAULT_TIMEOUT};
use crate::engine::Engine;
use crate::scenarios::{ContainerGuard, Measurement, Opts, Scenario, container_name};

const LOG_BYTES: u64 = 64 << 20;
/// Writes [`LOG_BYTES`] of `a`, in lines.
const WRITE_LOG: &str = r#"head -c 67108864 /dev/zero | tr "\0" "a" | fold -w 1023"#;

pub struct Logs;

impl Scenario for Logs {
    fn name(&self) -> &'static str {
        "logs"
    }

    fn run(&self, engine: &Engine, opts: &Opts) -> Result<Vec<Measurement>, BenchError> {
        let mut guard = ContainerGuard::new(engine);
        let name = container_name("logs", 0);
        guard.register(&name);
        engine.cmd(&["run", "-d", "--name", &name, &opts.image, "sh", "-c", WRITE_LOG], DEFAULT_TIMEOUT)?;
        let output = engine.cmd(&["wait", &name], DEFAULT_TIMEOUT)?;
        let code = String::from_utf8_lossy(&output.stdout);
        if code.trim() != "0" {
            return Err(BenchError::Unexpected(format!("the log writer exited with {:?}", code.trim())));
        }
        let (elapsed, bytes) = engine.cmd_counted(&["logs", &name], DEFAULT_TIMEOUT)?;
        if bytes < LOG_BYTES {
            return Err(BenchError::Unexpected(format!("`logs` returned {bytes} of at least {LOG_BYTES} bytes")));
        }
        guard.remove()?;
        Ok(vec![
            Measurement {
                metric: "logs read 64 MiB".to_owned(),
                unit: "MiB/s",
                value: bytes as f64 / (1 << 20) as f64 / elapsed.as_secs_f64(),
            },
            Measurement { metric: "bytes read".to_owned(), unit: "", value: bytes as f64 },
        ])
    }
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
            rsd_root: Default::default(),
        };
        let err = Logs.run(&fake.engine, &opts).unwrap_err();
        assert!(err.to_string().contains("returned 10 of"), "{err}");
        let log = std::fs::read_to_string(&fake.log).unwrap();
        assert!(log.lines().last().is_some_and(|l| l.starts_with("rm -f rsdbench-logs-")));
    }
}
