//! Wall time of `run --rm <image> true`, from the client's point of view.
use std::time::Duration;

use crate::cmd::{BenchError, DEFAULT_TIMEOUT};
use crate::engine::Engine;
use crate::scenarios::{ContainerGuard, Measurement, Opts, Scenario, container_name};
use crate::stats::Summary;

/// Untimed runs before the timed ones, to warm caches.
const WARMUP_RUNS: u32 = 5;

/// Network variants, measured apart so that the cost of bridge setup shows.
/// Bridge is named explicitly: rsdd falls back to `none` when bridge networking is
/// unavailable, which would silently compare no-network rsd with bridged Docker.
const VARIANTS: [(&str, &[&str]); 2] = [("bridge net", &["--network", "bridge"]), ("no net", &["--network", "none"])];

pub struct Run;

impl Scenario for Run {
    fn name(&self) -> &'static str {
        "run"
    }

    fn run(&self, engine: &Engine, opts: &Opts) -> Result<Vec<Measurement>, BenchError> {
        let mut guard = ContainerGuard::new(engine);
        let mut next = 0;
        let mut measurements = Vec::new();
        for (label, network) in VARIANTS {
            let mut run_once = || -> Result<Duration, BenchError> {
                let name = container_name("run", next);
                next += 1;
                guard.register(&name);
                let mut args = vec!["run", "--rm", "--name", name.as_str()];
                args.extend_from_slice(network);
                args.extend([opts.image.as_str(), "true"]);
                engine.cmd_timed(&args, DEFAULT_TIMEOUT).map(|(elapsed, _)| elapsed)
            };
            for _ in 0..WARMUP_RUNS {
                run_once()?;
            }
            let samples = (0..opts.runs).map(|_| run_once()).collect::<Result<Vec<_>, _>>()?;
            let summary = Summary::new(&samples).ok_or_else(|| BenchError::Unexpected("no timed runs".to_owned()))?;
            for (stat, value) in [("p50", summary.p50), ("p95", summary.p95), ("mean", summary.mean)] {
                measurements.push(Measurement {
                    metric: format!("run --rm true ({label}) {stat}"),
                    unit: "ms",
                    value: value.as_secs_f64() * 1000.0,
                });
            }
        }
        Ok(measurements)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scenarios::testing::FakeEngine;

    #[test]
    fn latency_scenario_with_fake_engine_reports_three_metrics() {
        let fake = FakeEngine::new("latency");
        let opts = Opts {
            runs: 3,
            containers: 1,
            image: "img".to_owned(),
            pull_images: Vec::new(),
            replace_present: false,
            rsd_root: Default::default(),
        };
        let measurements = Run.run(&fake.engine, &opts).unwrap();

        // Three metrics for each of the two network variants.
        let metrics: Vec<_> = measurements.iter().map(|m| m.metric.as_str()).collect();
        assert_eq!(
            metrics,
            [
                "run --rm true (bridge net) p50",
                "run --rm true (bridge net) p95",
                "run --rm true (bridge net) mean",
                "run --rm true (no net) p50",
                "run --rm true (no net) p95",
                "run --rm true (no net) mean",
            ]
        );
        assert!(measurements.iter().all(|m| m.unit == "ms" && m.value >= 0.0));

        let log = std::fs::read_to_string(&fake.log).unwrap();
        let runs: Vec<_> = log.lines().filter(|l| l.starts_with("run --rm --name rsdbench-run-")).collect();
        assert_eq!(runs.len(), 16);
        assert_eq!(runs.iter().filter(|l| l.ends_with(" --network none img true")).count(), 8);
        assert!(log.lines().last().is_some_and(|l| l.starts_with("rm -f rsdbench-run-")));
    }
}
