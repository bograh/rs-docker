//! Benchmark scenarios and their registry.
use crate::cmd::BenchError;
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
    Vec::new()
}
