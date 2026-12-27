//! `tug-bench`: compare tug with Docker by driving both CLIs.

mod cmd;
mod engine;
mod procfs;
mod report;
mod scenarios;
mod stats;

use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, ValueEnum};

use crate::cmd::{BenchError, DEFAULT_TIMEOUT};
use crate::engine::{Engine, EngineKind};
use crate::scenarios::Opts;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Selection {
    All,
    Run,
    Idle,
    PerContainer,
    Pull,
    Disk,
    Logs,
}

#[derive(Debug, Parser)]
#[command(name = "tug-bench", version, about = "Benchmark tug against Docker")]
struct Cli {
    /// Engines to measure.
    #[arg(long, value_enum, value_delimiter = ',', default_value = "tug,docker")]
    engines: Vec<EngineKind>,
    /// Scenarios to run.
    #[arg(long, value_enum, value_delimiter = ',', default_value = "all")]
    scenarios: Vec<Selection>,
    /// Timed runs of the latency scenario.
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..))]
    runs: u32,
    /// Containers started by the per-container scenario.
    #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..))]
    containers: u32,
    /// Image the containers run.
    #[arg(long, default_value = "alpine:latest")]
    image: String,
    /// Images for the pull and disk scenarios.
    #[arg(long, value_delimiter = ',', default_value = "nginx:latest,python:3-slim")]
    pull_images: Vec<String>,
    /// Let `pull` remove (`rmi -f`) and re-download pull images you already have. Without this,
    /// images already present are skipped, so your existing images are never touched.
    #[arg(long)]
    replace_present_images: bool,
    /// tugd's storage root (its `--root`), sized by the disk scenario.
    #[arg(long, default_value = "/var/lib/tug")]
    tug_root: PathBuf,
    /// Path of the tug CLI (default: `tug` on PATH).
    #[arg(long)]
    tug_cli: Option<PathBuf>,
    /// Path of the docker CLI (default: `docker` on PATH).
    #[arg(long)]
    docker_cli: Option<PathBuf>,
    /// tugd socket, passed to tug as TUG_HOST.
    #[arg(long)]
    tug_host: Option<String>,
    /// Also write the result rows to this file as JSON.
    #[arg(long)]
    json: Option<PathBuf>,
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Returns `false` if any scenario failed; its cells are then `n/a`.
fn run(cli: Cli) -> Result<bool, BenchError> {
    let mut columns: Vec<&'static str> = Vec::new();
    let mut engines = Vec::new();
    for &kind in &cli.engines {
        if columns.contains(&kind.name()) {
            continue;
        }
        columns.push(kind.name());
        let cli_override = match kind {
            EngineKind::Tug => cli.tug_cli.clone(),
            EngineKind::Docker => cli.docker_cli.clone(),
        };
        match Engine::detect(kind, cli_override, cli.tug_host.clone()) {
            Ok(engine) => engines.push(engine),
            Err(e) => eprintln!("warning: {} is unavailable: {e}", kind.name()),
        }
    }
    if engines.is_empty() {
        return Err(BenchError::NotFound("no usable engine".to_owned()));
    }

    let opts = Opts {
        runs: cli.runs,
        containers: cli.containers,
        image: cli.image,
        pull_images: cli.pull_images,
        replace_present: cli.replace_present_images,
        tug_root: cli.tug_root,
    };
    let mut rows = Vec::new();
    let mut ok = true;
    let chosen: Vec<_> = scenarios::all().into_iter().filter(|s| selected(&cli.scenarios, s.name())).collect();
    if chosen.iter().any(|s| scenarios::needs_image(s.name())) {
        for engine in &engines {
            eprintln!("pulling {} on {}", opts.image, engine.name());
            // Not fatal: the image may already be there, and if not the scenarios say so.
            if let Err(e) = scenarios::prepare_image(engine, &opts.image) {
                eprintln!("warning: pulling {} on {} failed: {e}", opts.image, engine.name());
            }
        }
    }
    for scenario in chosen {
        for engine in &engines {
            eprintln!("running {} on {}", scenario.name(), engine.name());
            match scenario.run(engine, &opts) {
                Ok(measurements) => report::merge(&mut rows, scenario.name(), engine.name(), measurements),
                Err(e) => {
                    eprintln!("warning: {} on {} failed: {e}", scenario.name(), engine.name());
                    ok = false;
                }
            }
        }
    }

    print!("{}", host_info(&engines));
    print!("{}", report::markdown(&rows, &columns));
    if let Some(path) = &cli.json {
        let context = format!("writing {}", path.display());
        let json = serde_json::to_vec_pretty(&rows).map_err(|e| BenchError::Parse(e.to_string()))?;
        fs::write(path, json).map_err(|source| BenchError::Io { context, source })?;
    }
    Ok(ok)
}

fn selected(selections: &[Selection], name: &str) -> bool {
    selections.iter().any(|s| *s == Selection::All || s.to_possible_value().is_some_and(|v| v.get_name() == name))
}

/// Kernel, CPU and engine versions, as Markdown.
fn host_info(engines: &[Engine]) -> String {
    let kernel = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let cpuinfo = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let cpu = cpuinfo
        .lines()
        .find_map(|line| line.strip_prefix("model name")?.split_once(':'))
        .map_or("unknown", |(_, model)| model.trim());
    let mut out = format!("- Kernel: {}\n- CPU: {cpu}\n\n", kernel.trim());
    for engine in engines {
        let version = match engine.cmd(&["version"], DEFAULT_TIMEOUT) {
            Ok(output) => String::from_utf8_lossy(&output.stdout).trim_end().to_owned(),
            Err(e) => e.to_string(),
        };
        out.push_str(&format!("{} version:\n\n```\n{version}\n```\n\n", engine.name()));
    }
    out
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn cli_parses_and_selects_scenarios() {
        Cli::command().debug_assert();
        let cli = Cli::try_parse_from(["tug-bench", "--scenarios", "run,per-container"]).unwrap();
        assert!(selected(&cli.scenarios, "per-container"));
        assert!(!selected(&cli.scenarios, "logs"));
        assert!(selected(&[Selection::All], "logs"));
        assert_eq!(cli.engines, [EngineKind::Tug, EngineKind::Docker]);
        assert!(Cli::try_parse_from(["tug-bench", "--runs", "0"]).is_err());
    }
}
