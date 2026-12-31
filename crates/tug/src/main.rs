//! `tug`: the Docker-style command line client for tugd.
use std::collections::HashSet;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use futures::StreamExt;
use hyper::Method;
use tug_api::container::{
    ContainerCreate, ContainerInspect, ContainerSummary, CreateResponse, ExecCreate, ExecStarted, HealthConfig,
    ImageDeleteResponse, LogOptions, MountSpec, NetworkSetting, PortMapping, RestartPolicy, RestartPolicyName,
    StatsSample, WaitResponse,
};
use tug_api::duration::parse_duration;
use tug_api::image::{ImageSummary, PullProgress, PullRequest};
use tug_api::size::parse_log_size;
use tug_api::stream::{Frame, FrameDecoder};
use tug_api::system::VersionInfo;
use tug_api::{ApiError, ErrorCode};
use tug_client::client::{self, Client, ClientError, encode_segment, image_path, ndjson};
use tug_client::format::{
    self, human_ago, human_size, human_size_binary, ports_column, repo_and_tag, short_id, status_text, table, truncate,
};
use tug_client::run::{forward_resize, pump};
use tug_client::tty::{self, RawMode};

/// Write to stdout, exiting quietly when it is closed (`tug ps | head`) instead of
/// panicking like `print!`.
fn emit(args: std::fmt::Arguments<'_>) {
    let mut out = io::stdout().lock();
    if let Err(e) = out.write_fmt(args).and_then(|()| out.flush()) {
        if e.kind() != io::ErrorKind::BrokenPipe {
            eprintln!("Error: writing to stdout: {e}");
            std::process::exit(1);
        }
        std::process::exit(0);
    }
}

macro_rules! out {
    ($($arg:tt)*) => { emit(format_args!($($arg)*)) };
}

macro_rules! outln {
    () => { emit(format_args!("\n")) };
    ($($arg:tt)*) => { emit(format_args!("{}\n", format_args!($($arg)*))) };
}

// After the macros, which `volume` uses.
mod build;
mod volume;

/// No request body, for `Client::post`.
const NO_BODY: Option<&()> = None;

#[derive(Debug, Parser)]
#[command(name = "tug", version, about = "A small Docker-like container engine client")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Build an image from a Dockerfile.
    Build(build::BuildArgs),
    /// Pull an image from a registry.
    Pull { image: String },
    /// List images.
    Images {
        /// Only show image IDs.
        #[arg(short, long)]
        quiet: bool,
        #[arg(long, value_enum)]
        format: Option<OutputFormat>,
    },
    /// Remove images.
    Rmi {
        /// Remove the image even if stopped containers use it.
        #[arg(short, long)]
        force: bool,
        #[arg(required = true)]
        images: Vec<String>,
    },
    /// Create a container without starting it.
    #[command(disable_help_flag = true)]
    Create(CreateArgs),
    /// Create and start a container, streaming its output.
    #[command(disable_help_flag = true)]
    Run(RunArgs),
    /// Run a command in a running container.
    Exec(ExecArgs),
    /// Start containers.
    Start {
        #[arg(required = true)]
        containers: Vec<String>,
    },
    /// Stop containers (SIGTERM, then SIGKILL after the timeout).
    Stop {
        /// Seconds to wait before killing.
        #[arg(short = 't', long = "time")]
        time: Option<u64>,
        #[arg(required = true)]
        containers: Vec<String>,
    },
    /// Restart containers.
    Restart {
        /// Seconds to wait before killing.
        #[arg(short = 't', long = "time")]
        time: Option<u64>,
        #[arg(required = true)]
        containers: Vec<String>,
    },
    /// Send a signal to containers.
    Kill {
        /// Signal name or number (default KILL).
        #[arg(short, long)]
        signal: Option<String>,
        #[arg(required = true)]
        containers: Vec<String>,
    },
    /// Remove containers.
    Rm {
        /// Kill and remove running containers.
        #[arg(short, long)]
        force: bool,
        /// Also remove the containers' anonymous volumes.
        #[arg(short, long)]
        volumes: bool,
        #[arg(required = true)]
        containers: Vec<String>,
    },
    /// List containers.
    Ps {
        /// Show all containers, not only running ones.
        #[arg(short, long)]
        all: bool,
        /// Only show container IDs.
        #[arg(short, long)]
        quiet: bool,
        #[arg(long, value_enum)]
        format: Option<OutputFormat>,
    },
    /// Show a container's output.
    Logs {
        /// Follow the output until the container exits.
        #[arg(short, long)]
        follow: bool,
        /// Number of lines from the end to show (or `all`).
        #[arg(long)]
        tail: Option<String>,
        /// Prefix each line with its timestamp.
        #[arg(short, long)]
        timestamps: bool,
        container: String,
    },
    /// Show low-level information on containers or images, as a JSON array.
    Inspect {
        #[arg(required = true)]
        targets: Vec<String>,
    },
    /// Show a container's resource usage.
    Stats {
        /// Print one sample and exit.
        #[arg(long)]
        no_stream: bool,
        container: String,
    },
    /// Wait for containers to exit and print their exit codes.
    Wait {
        #[arg(required = true)]
        containers: Vec<String>,
    },
    /// Manage volumes.
    Volume {
        #[command(subcommand)]
        command: volume::VolumeCommand,
    },
    /// Show client and daemon versions.
    Version,
    /// Manage containers and images in a full-screen terminal interface
    Tui,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum NetworkArg {
    None,
    Host,
    Bridge,
}

/// Flags shared by `create` and `run`.
#[derive(Debug, Clone, Args)]
pub struct CreateFlags {
    /// Set an environment variable (`KEY=VALUE`, or `KEY` to copy it from this shell).
    #[arg(short = 'e', long = "env")]
    pub env: Vec<String>,
    /// Mount a volume or bind a host path
    /// (`container`, `name:container[:ro|:rw]` or `path:container[:ro|:rw]`).
    #[arg(short = 'v', long = "volume")]
    pub volume: Vec<String>,
    /// Container name.
    #[arg(long)]
    pub name: Option<String>,
    /// Override the image entrypoint (`""` clears it).
    #[arg(long)]
    pub entrypoint: Option<String>,
    /// Working directory inside the container.
    #[arg(short = 'w', long)]
    pub workdir: Option<String>,
    /// User (`name`, `uid` or `uid:gid`).
    #[arg(short = 'u', long)]
    pub user: Option<String>,
    /// Memory limit (`512m`, `1g`, …).
    #[arg(short = 'm', long)]
    pub memory: Option<String>,
    /// Number of CPUs.
    #[arg(long)]
    pub cpus: Option<f64>,
    /// Maximum number of processes.
    #[arg(long)]
    pub pids_limit: Option<u64>,
    /// Network mode: bridge (default when available), host, none.
    #[arg(long, value_enum)]
    pub network: Option<NetworkArg>,
    /// Publish a port (`[hostip:]hostport:containerport[/tcp|udp]`), repeatable.
    #[arg(short = 'p', long = "publish")]
    pub publish: Vec<String>,
    /// Container hostname.
    #[arg(short = 'h', long)]
    pub hostname: Option<String>,
    /// Remove the container when it exits.
    #[arg(long)]
    pub rm: bool,
    /// Log limit: `max-size=SIZE` (`0` for none) or `max-file=N`, repeatable.
    #[arg(long = "log-opt", value_name = "KEY=VALUE")]
    pub log_opt: Vec<String>,
    /// Security option: `seccomp=unconfined` turns the system call filter off. Repeatable.
    #[arg(long = "security-opt", value_name = "OPT")]
    pub security_opt: Vec<String>,
    /// Restart policy: `no`, `on-failure[:N]`, `always` or `unless-stopped`.
    #[arg(long, value_name = "POLICY")]
    pub restart: Option<String>,
    /// Command to run to check health, by `/bin/sh -c`.
    #[arg(long, value_name = "CMD")]
    pub health_cmd: Option<String>,
    /// Time between health checks (`30s`, `1m30s`, …).
    #[arg(long, value_name = "DURATION", allow_hyphen_values = true)]
    pub health_interval: Option<String>,
    /// Longest a health check may run.
    #[arg(long, value_name = "DURATION", allow_hyphen_values = true)]
    pub health_timeout: Option<String>,
    /// Startup time in which failed checks don't count.
    #[arg(long, value_name = "DURATION", allow_hyphen_values = true)]
    pub health_start_period: Option<String>,
    /// Time between health checks during the start period.
    #[arg(long, value_name = "DURATION", allow_hyphen_values = true)]
    pub health_start_interval: Option<String>,
    /// Consecutive failures that make the container unhealthy.
    #[arg(long, value_name = "N", allow_hyphen_values = true)]
    pub health_retries: Option<i64>,
    /// Turn off the image's healthcheck.
    #[arg(long)]
    pub no_healthcheck: bool,
    /// Run an init as PID 1 that forwards signals and reaps zombies (`--init=false` overrides the daemon default).
    #[arg(long, value_name = "BOOL", num_args = 0..=1, require_equals = true, default_missing_value = "true")]
    pub init: Option<bool>,
    /// Keep stdin open.
    #[arg(short = 'i', long)]
    pub interactive: bool,
    /// Allocate a pseudo-terminal.
    #[arg(short = 't', long)]
    pub tty: bool,
    /// Print help (`-h` is `--hostname`).
    #[arg(long, action = ArgAction::Help)]
    pub help: Option<bool>,
}

impl CreateFlags {
    /// The `--log-opt` flags; `None` when there are none.
    fn log_options(&self) -> Result<Option<LogOptions>, String> {
        let mut log = LogOptions::default();
        for opt in &self.log_opt {
            let (key, value) =
                opt.split_once('=').ok_or_else(|| format!("invalid log option {opt:?} (use KEY=VALUE)"))?;
            match key {
                "max-size" => {
                    let size = parse_log_size(value).map_err(|e| format!("invalid log option max-size: {e}"))?;
                    log.max_size = Some(size);
                }
                "max-file" => {
                    let files =
                        value.parse().map_err(|_| format!("invalid log option max-file: {value:?} is not a number"))?;
                    log.max_files = Some(files);
                }
                _ => return Err(format!("unknown log option {key:?} (want max-size or max-file)")),
            }
        }
        Ok((!self.log_opt.is_empty()).then_some(log))
    }

    /// The `--restart` flag; `None` when it was not given.
    fn restart_policy(&self) -> Result<Option<RestartPolicy>, String> {
        let Some(value) = &self.restart else { return Ok(None) };
        let invalid = || format!("invalid restart policy {value:?}");
        let (name, count) = match value.split_once(':') {
            Some((name, count)) => (name, Some(count)),
            None => (value.as_str(), None),
        };
        let name = match name {
            "no" => RestartPolicyName::No,
            "on-failure" => RestartPolicyName::OnFailure,
            "always" => RestartPolicyName::Always,
            "unless-stopped" => RestartPolicyName::UnlessStopped,
            _ => return Err(invalid()),
        };
        let maximum_retry_count = match count {
            None => 0,
            // Digits only: `parse` alone would take `+3`.
            Some(n) if name == RestartPolicyName::OnFailure && n.bytes().all(|b| b.is_ascii_digit()) => {
                n.parse().map_err(|_| invalid())?
            }
            Some(_) => return Err(invalid()),
        };
        Ok(Some(RestartPolicy { name, maximum_retry_count }))
    }

    /// The `--health-*` and `--no-healthcheck` flags, as Docker reads them: a flag counts when its
    /// value is not empty or zero. `None` when nothing asks for a change to the image's healthcheck.
    fn healthcheck(&self) -> Result<Option<HealthConfig>, String> {
        let negative = |flag: &str| format!("--health-{flag} cannot be negative");
        let duration = |flag: &str, value: &Option<String>| -> Result<u64, String> {
            let Some(value) = value else { return Ok(0) };
            if value.starts_with('-') {
                return Err(negative(flag));
            }
            let parsed = parse_duration(value)
                .map_err(|e| format!("invalid argument {value:?} for \"--health-{flag}\" flag: {e}"))?;
            // `parse_duration` rejects anything over `i64::MAX` ns.
            Ok(u64::try_from(parsed.as_nanos()).unwrap_or(u64::MAX))
        };
        let interval = duration("interval", &self.health_interval)?;
        let timeout = duration("timeout", &self.health_timeout)?;
        let start_period = duration("start-period", &self.health_start_period)?;
        let start_interval = duration("start-interval", &self.health_start_interval)?;
        let retries = self.health_retries.unwrap_or(0);
        if retries < 0 {
            return Err(negative("retries"));
        }
        let retries = u32::try_from(retries).unwrap_or(u32::MAX);
        let test = match self.health_cmd.as_deref() {
            Some(cmd) if !cmd.is_empty() => vec!["CMD-SHELL".to_string(), cmd.to_string()],
            _ => Vec::new(),
        };
        let config = HealthConfig { test, interval, timeout, start_period, start_interval, retries };
        let given = config != HealthConfig::default();
        if self.no_healthcheck {
            if given {
                return Err("--no-healthcheck conflicts with --health-* options".to_string());
            }
            return Ok(Some(HealthConfig { test: vec!["NONE".to_string()], ..config }));
        }
        Ok(given.then_some(config))
    }

    pub fn to_request(&self, image: String, cmd: Vec<String>) -> Result<ContainerCreate, String> {
        let mut env = Vec::with_capacity(self.env.len());
        for e in &self.env {
            if e.is_empty() || e.starts_with('=') {
                return Err(format!("invalid environment variable: {e:?}"));
            }
            if e.contains('=') {
                env.push(e.clone());
            } else if let Some(v) = std::env::var_os(e) {
                env.push(format!("{e}={}", v.to_string_lossy()));
            }
        }
        let cwd = || std::env::current_dir().map_err(|e| format!("reading the current directory: {e}"));
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let mut mounts = Vec::with_capacity(self.volume.len());
        for v in &self.volume {
            mounts.push(parse_volume(v, cwd, home.as_deref())?);
        }
        let memory = self.memory.as_deref().map(format::parse_memory).transpose()?;
        let entrypoint = self.entrypoint.as_ref().map(|e| if e.is_empty() { Vec::new() } else { vec![e.clone()] });
        let network = self.network.map(|n| match n {
            NetworkArg::None => NetworkSetting::None,
            NetworkArg::Host => NetworkSetting::Host,
            NetworkArg::Bridge => NetworkSetting::Bridge,
        });
        let ports = self
            .publish
            .iter()
            .map(|p| p.parse::<PortMapping>().map_err(|e| format!("invalid publish {e}")))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ContainerCreate {
            image,
            name: self.name.clone(),
            cmd: if cmd.is_empty() { None } else { Some(cmd) },
            entrypoint,
            env,
            working_dir: self.workdir.clone(),
            user: self.user.clone(),
            tty: self.tty,
            stdin: self.interactive,
            mounts,
            memory,
            cpus: self.cpus,
            pids_limit: self.pids_limit,
            network,
            ports,
            hostname: self.hostname.clone(),
            auto_remove: self.rm,
            log: self.log_options()?,
            security_opt: self.security_opt.clone(),
            restart_policy: self.restart_policy()?,
            healthcheck: self.healthcheck()?,
            init: self.init,
        })
    }
}

/// `[source:]container[:ro|:rw]`, by Docker's rule: a source starting with `/`, `.` or `~`,
/// or containing `/`, is a host path to bind (made absolute against `cwd`, `~` being `home`);
/// anything else names a volume. Without a source the volume is anonymous (an empty `source`).
fn parse_volume(
    spec: &str,
    cwd: impl Fn() -> Result<PathBuf, String>,
    home: Option<&Path>,
) -> Result<MountSpec, String> {
    let bad = |why: &str| {
        format!("invalid volume {spec:?}: {why} (use container, name:container[:ro|:rw] or path:container[:ro|:rw])")
    };
    let parts: Vec<&str> = spec.split(':').collect();
    let (source, dest, readonly) = match parts.as_slice() {
        [d] => (None, *d, false),
        [s, d] => (Some(*s), *d, false),
        [s, d, "ro"] => (Some(*s), *d, true),
        [s, d, "rw"] => (Some(*s), *d, false),
        [_, _, mode] => return Err(bad(&format!("unknown mode {mode:?}"))),
        _ => return Err(bad("too many ':'-separated fields")),
    };
    if source == Some("") || dest.is_empty() {
        return Err(bad("empty path"));
    }
    if !dest.starts_with('/') {
        return Err(bad("the container path must be absolute"));
    }
    let source = match source {
        None => String::new(),
        Some(s) if s.starts_with(['.', '~']) || s.contains('/') => {
            let path = if let Some(rest) = s.strip_prefix('~') {
                let rest = match rest.strip_prefix('/') {
                    Some(rest) => rest.trim_start_matches('/'),
                    None if rest.is_empty() => rest,
                    None => return Err(bad("only '~' and '~/...' are expanded")),
                };
                let home = home.filter(|h| h.is_absolute()).ok_or_else(|| bad("HOME is not set"))?;
                if rest.is_empty() { home.to_path_buf() } else { home.join(rest) }
            } else if s.starts_with('/') {
                PathBuf::from(s)
            } else {
                cwd()?.join(s)
            };
            path.to_string_lossy().into_owned()
        }
        Some(name) => name.to_string(),
    };
    Ok(MountSpec { source, destination: dest.to_string(), readonly })
}

#[derive(Debug, Clone, Args)]
pub struct CreateArgs {
    #[command(flatten)]
    pub flags: CreateFlags,
    pub image: String,
    /// Command and arguments.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub cmd: Vec<String>,
}

#[derive(Debug, Clone, Args)]
pub struct RunArgs {
    /// Run in the background and print the container ID.
    #[arg(short = 'd', long)]
    pub detach: bool,
    #[command(flatten)]
    pub create: CreateArgs,
}

#[derive(Debug, Clone, Args)]
pub struct ExecArgs {
    /// Keep stdin open.
    #[arg(short = 'i', long)]
    pub interactive: bool,
    /// Allocate a pseudo-terminal.
    #[arg(short = 't', long)]
    pub tty: bool,
    /// Run in the background.
    #[arg(short = 'd', long)]
    pub detach: bool,
    /// Set an environment variable (`KEY=VALUE`, or `KEY` to copy it from this shell).
    #[arg(short = 'e', long = "env")]
    pub env: Vec<String>,
    /// Working directory inside the container.
    #[arg(short = 'w', long)]
    pub workdir: Option<String>,
    /// User (`name`, `uid` or `uid:gid`).
    #[arg(short = 'u', long)]
    pub user: Option<String>,
    pub container: String,
    /// Command and arguments.
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    pub cmd: Vec<String>,
}

impl ExecArgs {
    fn to_request(&self) -> Result<ExecCreate, String> {
        let mut env = Vec::with_capacity(self.env.len());
        for e in &self.env {
            if e.is_empty() || e.starts_with('=') {
                return Err(format!("invalid environment variable: {e:?}"));
            }
            if e.contains('=') {
                env.push(e.clone());
            } else if let Some(v) = std::env::var_os(e) {
                env.push(format!("{e}={}", v.to_string_lossy()));
            }
        }
        Ok(ExecCreate {
            cmd: self.cmd.clone(),
            env,
            working_dir: self.workdir.clone(),
            user: self.user.clone(),
            tty: self.tty,
            stdin: self.interactive,
            detach: self.detach,
        })
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("Error: starting the async runtime: {e}");
            return ExitCode::from(1);
        }
    };
    let client = Client::new(client::socket_path());
    let code = rt.block_on(run_command(&client, cli.command));
    let _ = io::stdout().flush();
    // Exit without dropping the runtime: a blocked stdin read (`run -i`) would hold it open.
    std::process::exit(code & 0xff)
}

fn print_err(e: &dyn std::fmt::Display) {
    eprintln!("Error: {e}");
}

/// Report a client error and return the exit code for it.
fn fail(e: &ClientError, engine: bool) -> i32 {
    print_err(e);
    e.exit_code(engine)
}

async fn run_command(client: &Client, command: Command) -> i32 {
    match command {
        Command::Build(args) => build::run(client, args).await,
        Command::Pull { image } => {
            let mut out = io::stdout();
            let tty = out.is_terminal();
            match pull(client, &image, &mut out, tty).await {
                Ok(()) => 0,
                Err(e) => fail(&e, false),
            }
        }
        Command::Images { quiet, format } => images(client, quiet, format).await,
        Command::Rmi { force, images } => {
            let q = if force { "?force=true" } else { "" };
            for_each(&images, |r| async move {
                let resp: ImageDeleteResponse = client.delete(&format!("{}{q}", image_path(&r))).await?;
                let mut lines = Vec::new();
                lines.extend(resp.untagged.iter().map(|u| format!("Untagged: {u}")));
                lines.extend(resp.deleted.iter().map(|d| format!("Deleted: {d}")));
                Ok(lines.join("\n"))
            })
            .await
        }
        Command::Create(args) => match create(client, &args).await {
            Ok(resp) => {
                outln!("{}", resp.id);
                0
            }
            Err(code) => code,
        },
        Command::Run(args) => run(client, &args).await,
        Command::Exec(args) => exec(client, &args).await,
        Command::Start { containers } => {
            for_each(&containers, |c| async move {
                client.post::<(), ()>(&format!("/containers/{}/start", encode_segment(&c)), NO_BODY).await?;
                Ok(c)
            })
            .await
        }
        Command::Stop { time, containers } => {
            let q = time.map(|t| format!("?t={t}")).unwrap_or_default();
            let q = &q;
            for_each(&containers, |c| async move {
                client.post::<(), ()>(&format!("/containers/{}/stop{q}", encode_segment(&c)), NO_BODY).await?;
                Ok(c)
            })
            .await
        }
        Command::Restart { time, containers } => {
            let q = time.map(|t| format!("?t={t}")).unwrap_or_default();
            let q = &q;
            for_each(&containers, |c| async move {
                client.post::<(), ()>(&format!("/containers/{}/restart{q}", encode_segment(&c)), NO_BODY).await?;
                Ok(c)
            })
            .await
        }
        Command::Kill { signal, containers } => {
            let q = signal.map(|s| format!("?signal={}", encode_segment(&s))).unwrap_or_default();
            let q = &q;
            for_each(&containers, |c| async move {
                client.post::<(), ()>(&format!("/containers/{}/kill{q}", encode_segment(&c)), NO_BODY).await?;
                Ok(c)
            })
            .await
        }
        Command::Rm { force, volumes, containers } => {
            let q = rm_query(force, volumes);
            for_each(&containers, |c| async move {
                client.delete::<()>(&format!("/containers/{}{q}", encode_segment(&c))).await?;
                Ok(c)
            })
            .await
        }
        Command::Ps { all, quiet, format } => ps(client, all, quiet, format).await,
        Command::Logs { follow, tail, timestamps, container } => {
            match logs(client, &container, follow, tail.as_deref(), timestamps).await {
                Ok(()) => 0,
                Err(e) => fail(&e, false),
            }
        }
        Command::Inspect { targets } => inspect(client, &targets).await,
        Command::Stats { no_stream, container } => match stats(client, &container, no_stream).await {
            Ok(()) => 0,
            Err(e) => fail(&e, false),
        },
        Command::Wait { containers } => {
            for_each(&containers, |c| async move {
                let w: WaitResponse = client.post(&format!("/containers/{}/wait", encode_segment(&c)), NO_BODY).await?;
                Ok(w.status_code.to_string())
            })
            .await
        }
        Command::Volume { command } => volume::run(client, command).await,
        Command::Version => version(client).await,
        Command::Tui => tui(client).await,
    }
}

/// The query of `DELETE /containers/{id}`.
fn rm_query(force: bool, volumes: bool) -> &'static str {
    match (force, volumes) {
        (false, false) => "",
        (true, false) => "?force=true",
        (false, true) => "?volumes=true",
        (true, true) => "?force=true&volumes=true",
    }
}

/// Run `op` on each target in turn, printing its output (if any) on success and the
/// error on failure. Returns 1 if any target failed.
async fn for_each<F, Fut>(targets: &[String], op: F) -> i32
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<String, ClientError>>,
{
    let mut failed = false;
    for t in targets {
        match op(t.clone()).await {
            Ok(out) => {
                if !out.is_empty() {
                    outln!("{out}");
                }
            }
            Err(e) => {
                print_err(&e);
                failed = true;
            }
        }
    }
    i32::from(failed)
}

/// Pull `reference`, writing progress to `out`. Download progress is rewritten in place
/// only when `tty`; otherwise only per-layer completion lines are printed.
async fn pull(client: &Client, reference: &str, out: &mut dyn Write, tty: bool) -> Result<(), ClientError> {
    let body = serde_json::to_vec(&PullRequest { reference: reference.to_string() })
        .map_err(|e| ClientError::Decode(e.to_string()))?;
    let lines = client.stream_lines(Method::POST, "/images/pull", Some(body)).await?;
    let mut events = Box::pin(ndjson::<PullProgress, _>(lines));
    // Whether the cursor sits at the end of an unterminated progress line.
    let mut inline = false;
    let mut downloaded = false;
    let mut manifest = None;
    while let Some(event) = events.next().await {
        match event? {
            PullProgress::Resolved { reference, manifest_digest, .. } => {
                manifest = Some(manifest_digest);
                line(out, &format!("Pulling from {reference}"), &mut inline);
            }
            PullProgress::LayerExists { digest } => {
                line(out, &format!("{}: Already exists", short_id(&digest)), &mut inline);
            }
            PullProgress::LayerDownloading { digest, current, total } => {
                if tty {
                    let _ = write!(
                        out,
                        "\r\x1b[K{}: Downloading {}/{}",
                        short_id(&digest),
                        human_size(current),
                        human_size(total)
                    );
                    let _ = out.flush();
                    inline = true;
                }
            }
            PullProgress::LayerDone { digest } => {
                downloaded = true;
                line(out, &format!("{}: Pull complete", short_id(&digest)), &mut inline);
            }
            PullProgress::Done { image_id } => {
                let digest = manifest.take().unwrap_or(image_id);
                line(out, &format!("Digest: {digest}"), &mut inline);
                let status = if downloaded { "Downloaded newer image for" } else { "Image is up to date for" };
                line(out, &format!("Status: {status} {reference}"), &mut inline);
                return Ok(());
            }
            PullProgress::Error { message } => {
                if inline {
                    let _ = writeln!(out);
                }
                return Err(ClientError::Api(ApiError::internal(message)));
            }
        }
    }
    if inline {
        let _ = writeln!(out);
    }
    Err(ClientError::Http("the pull ended without a final status".to_string()))
}

/// One progress line, replacing an unterminated in-place progress line if there is one.
fn line(out: &mut dyn Write, text: &str, inline: &mut bool) {
    let clear = if *inline { "\r\x1b[K" } else { "" };
    let _ = writeln!(out, "{clear}{text}");
    let _ = out.flush();
    *inline = false;
}

/// The create request, or the error message and exit code. A bad `--log-opt`, `--restart`
/// or `--health-*` flag exits 125.
fn create_request(args: &CreateArgs) -> Result<ContainerCreate, (String, i32)> {
    args.flags.log_options().map_err(|e| (e, 125))?;
    args.flags.restart_policy().map_err(|e| (e, 125))?;
    args.flags.healthcheck().map_err(|e| (e, 125))?;
    args.flags.to_request(args.image.clone(), args.cmd.clone()).map_err(|e| (e, 1))
}

/// `create`, pulling the image once if the daemon does not have it. Errors are printed;
/// the `Err` is the exit code.
async fn create(client: &Client, args: &CreateArgs) -> Result<CreateResponse, i32> {
    let req = create_request(args).map_err(|(e, code)| {
        print_err(&e);
        code
    })?;
    match client.post::<_, CreateResponse>("/containers", Some(&req)).await {
        Ok(r) => Ok(r),
        Err(ClientError::Api(e)) if e.code == ErrorCode::NotFound && e.message.starts_with("no such image") => {
            eprintln!("Unable to find image '{}' locally", args.image);
            let mut err = io::stderr();
            let tty = err.is_terminal();
            pull(client, &args.image, &mut err, tty).await.map_err(|e| fail(&e, true))?;
            client.post::<_, CreateResponse>("/containers", Some(&req)).await.map_err(|e| fail(&e, true))
        }
        Err(e) => Err(fail(&e, true)),
    }
}

/// Remove a `run --rm` container and its anonymous volumes, ignoring errors.
async fn force_remove(client: &Client, seg: &str) {
    let _ = client.delete::<()>(&format!("/containers/{seg}{}", rm_query(true, true))).await;
}

async fn run(client: &Client, args: &RunArgs) -> i32 {
    // An attached `--rm` is removed by us after the exit has been read: with daemon-side
    // auto-remove a fast command can be gone before our attach connects (404 → 125).
    // Detached runs keep daemon-side auto-remove. Cost: if this client is killed, the
    // container is left behind (as with Docker before 1.13).
    let client_side_rm = args.create.flags.rm && !args.detach;
    let mut create_args = args.create.clone();
    if client_side_rm {
        create_args.flags.rm = false;
    }
    let id = match create(client, &create_args).await {
        Ok(r) => r.id,
        Err(code) => return code,
    };
    let seg = encode_segment(&id);
    let flags = &args.create.flags;
    let start = |client: &Client| {
        let path = format!("/containers/{seg}/start");
        let client = client.clone();
        async move { client.post::<(), ()>(&path, NO_BODY).await }
    };
    if args.detach {
        return match start(client).await {
            Ok(()) => {
                outln!("{id}");
                0
            }
            Err(e) => {
                if flags.rm {
                    force_remove(client, &seg).await;
                }
                fail(&e, true)
            }
        };
    }
    let raw = if flags.tty && tty::is_tty(0) {
        match RawMode::enable(0) {
            Ok(g) => Some(g),
            Err(e) => {
                print_err(&format!("setting the terminal to raw mode: {e}"));
                if flags.rm {
                    force_remove(client, &seg).await;
                }
                return 125;
            }
        }
    } else {
        None
    };
    if let Err(e) = start(client).await {
        drop(raw); // restore the terminal before printing
        if flags.rm {
            force_remove(client, &seg).await;
        }
        return fail(&e, true);
    }
    let outcome = attach_and_wait(client, &seg, flags.interactive, flags.tty).await;
    drop(raw);
    if client_side_rm {
        force_remove(client, &seg).await;
    }
    match outcome {
        Ok(code) => code,
        Err(e) => fail(&e, true),
    }
}

/// Attach to a started container, stream its output, and return its exit code.
async fn attach_and_wait(client: &Client, seg: &str, stdin: bool, tty: bool) -> Result<i32, ClientError> {
    let path = format!("/containers/{seg}/attach?logs=true&stdin={stdin}");
    let (_headers, io) = client.upgrade(&path, None).await?;
    let resize = tty.then(|| tokio::spawn(forward_resize(client.clone(), format!("/containers/{seg}/resize"))));
    let code = pump(io, stdin).await;
    if let Some(r) = resize {
        r.abort();
    }
    match code? {
        Some(code) => Ok(code),
        None => {
            let w: WaitResponse = client.post(&format!("/containers/{seg}/wait"), NO_BODY).await?;
            Ok(w.status_code)
        }
    }
}

async fn exec(client: &Client, args: &ExecArgs) -> i32 {
    let req = match args.to_request() {
        Ok(r) => r,
        Err(e) => {
            print_err(&e);
            return 1;
        }
    };
    let seg = encode_segment(&args.container);
    let path = format!("/containers/{seg}/exec");
    if args.detach {
        return match client.post::<_, ExecStarted>(&path, Some(&req)).await {
            Ok(_) => 0,
            Err(e) => fail(&e, true),
        };
    }
    let body = match serde_json::to_vec(&req) {
        Ok(b) => b,
        Err(e) => {
            print_err(&e);
            return 125;
        }
    };
    let raw = if args.tty && tty::is_tty(0) {
        match RawMode::enable(0) {
            Ok(g) => Some(g),
            Err(e) => {
                print_err(&format!("setting the terminal to raw mode: {e}"));
                return 125;
            }
        }
    } else {
        None
    };
    let upgraded = client.upgrade(&path, Some(body)).await;
    let (headers, io) = match upgraded {
        Ok(v) => v,
        Err(e) => {
            drop(raw);
            return fail(&e, true);
        }
    };
    let resize = if args.tty {
        let exec_id = headers.get("x-tug-exec-id").and_then(|v| v.to_str().ok()).map(str::to_string);
        exec_id.map(|id| {
            let p = format!("{path}/{}/resize", encode_segment(&id));
            tokio::spawn(forward_resize(client.clone(), p))
        })
    } else {
        None
    };
    let code = pump(io, args.interactive).await;
    if let Some(r) = resize {
        r.abort();
    }
    drop(raw);
    match code {
        Ok(Some(code)) => code,
        Ok(None) => {
            eprintln!("exec ended without exit status");
            125
        }
        Err(e) => fail(&e, true),
    }
}

fn print_json<T: serde::Serialize>(value: &T) -> i32 {
    match serde_json::to_string_pretty(value) {
        Ok(s) => {
            outln!("{s}");
            0
        }
        Err(e) => {
            print_err(&e);
            1
        }
    }
}

async fn images(client: &Client, quiet: bool, format: Option<OutputFormat>) -> i32 {
    let images: Vec<ImageSummary> = match client.get("/images").await {
        Ok(i) => i,
        Err(e) => return fail(&e, false),
    };
    if format == Some(OutputFormat::Json) {
        return print_json(&images);
    }
    if quiet {
        let mut seen = HashSet::new();
        for i in &images {
            if seen.insert(&i.id) {
                outln!("{}", short_id(&i.id));
            }
        }
        return 0;
    }
    let now = format::now_ns();
    let mut rows = Vec::new();
    for i in &images {
        let created = match i.created.as_deref() {
            Some(c) => format::parse_rfc3339(c).map_or_else(|| c.to_string(), |t| human_ago(t, now)),
            None => "N/A".to_string(),
        };
        for tag in &i.repo_tags {
            let (repo, tag) = repo_and_tag(tag);
            rows.push(vec![repo, tag, short_id(&i.id).to_string(), created.clone(), human_size(i.size)]);
        }
    }
    out!("{}", table(&["REPOSITORY", "TAG", "IMAGE ID", "CREATED", "SIZE"], &rows));
    0
}

async fn ps(client: &Client, all: bool, quiet: bool, format: Option<OutputFormat>) -> i32 {
    let path = if all { "/containers?all=true" } else { "/containers" };
    let list: Vec<ContainerSummary> = match client.get(path).await {
        Ok(l) => l,
        Err(e) => return fail(&e, false),
    };
    if format == Some(OutputFormat::Json) {
        return print_json(&list);
    }
    if quiet {
        for c in &list {
            outln!("{}", short_id(&c.id));
        }
        return 0;
    }
    let now = format::now_ns();
    let rows: Vec<Vec<String>> = list
        .iter()
        .map(|c| {
            vec![
                short_id(&c.id).to_string(),
                c.image.clone(),
                format!("\"{}\"", truncate(&c.command, 20)),
                human_ago(c.created, now),
                status_text(&c.state, now),
                ports_column(&c.ports),
                c.name.clone(),
            ]
        })
        .collect();
    out!("{}", table(&["CONTAINER ID", "IMAGE", "COMMAND", "CREATED", "STATUS", "PORTS", "NAMES"], &rows));
    0
}

async fn logs(
    client: &Client,
    container: &str,
    follow: bool,
    tail: Option<&str>,
    timestamps: bool,
) -> Result<(), ClientError> {
    let mut q = Vec::new();
    if follow {
        q.push("follow=true".to_string());
    }
    if let Some(t) = tail {
        q.push(format!("tail={}", encode_segment(t)));
    }
    if timestamps {
        q.push("timestamps=true".to_string());
    }
    let query = if q.is_empty() { String::new() } else { format!("?{}", q.join("&")) };
    let mut body = client
        .stream_lines(Method::GET, &format!("/containers/{}/logs{query}", encode_segment(container)), None)
        .await?;
    let mut dec = FrameDecoder::new();
    let (mut stdout, mut stderr) = (io::stdout(), io::stderr());
    while let Some(chunk) = body.next().await {
        dec.push(&chunk?);
        while let Some(frame) = dec.next_run().map_err(|e| ClientError::Decode(e.message))? {
            let written = match frame {
                Frame::Stdout(b) => stdout.write_all(&b).and_then(|()| stdout.flush()),
                Frame::Stderr(b) => stderr.write_all(&b).and_then(|()| stderr.flush()),
                Frame::Exit(_) => Ok(()),
            };
            // A closed stdout (e.g. `| head`) ends the command quietly.
            if written.is_err() {
                return Ok(());
            }
        }
    }
    Ok(())
}

async fn inspect(client: &Client, targets: &[String]) -> i32 {
    let mut found = Vec::new();
    let mut failed = false;
    for t in targets {
        match client.get::<serde_json::Value>(&format!("/containers/{}", encode_segment(t))).await {
            Ok(v) => found.push(v),
            Err(ClientError::Api(e)) if e.code == ErrorCode::NotFound => {
                match client.get::<serde_json::Value>(&image_path(t)).await {
                    Ok(v) => found.push(v),
                    Err(ClientError::Api(e)) if e.code == ErrorCode::NotFound => {
                        eprintln!("Error: no such object: {t}");
                        failed = true;
                    }
                    Err(e) => {
                        print_err(&e);
                        failed = true;
                    }
                }
            }
            Err(e) => {
                print_err(&e);
                failed = true;
            }
        }
    }
    let code = print_json(&found);
    if failed { 1 } else { code }
}

fn stats_row(id: &str, name: &str, s: &StatsSample) -> Vec<String> {
    let (limit, mem_pct) = match s.memory_limit {
        Some(l) if l > 0 => (human_size_binary(l), format!("{:.2}%", s.memory_usage as f64 / l as f64 * 100.0)),
        _ => ("unlimited".to_string(), "--".to_string()),
    };
    vec![
        short_id(id).to_string(),
        name.to_string(),
        format!("{:.2}%", s.cpu_percent),
        format!("{} / {limit}", human_size_binary(s.memory_usage)),
        mem_pct,
        format!("{} / {}", human_size(s.io_read_bytes), human_size(s.io_write_bytes)),
        format!("{} / {}", human_size(s.net_rx_bytes), human_size(s.net_tx_bytes)),
        s.pids.to_string(),
    ]
}

const STATS_HEADERS: [&str; 8] =
    ["CONTAINER ID", "NAME", "CPU %", "MEM USAGE / LIMIT", "MEM %", "BLOCK I/O", "NET I/O", "PIDS"];

async fn stats(client: &Client, container: &str, no_stream: bool) -> Result<(), ClientError> {
    let path = format!("/containers/{}", encode_segment(container));
    let info: ContainerInspect = client.get(&path).await?;
    // Ask by full ID from here on, so a name reused meanwhile can't switch containers.
    let path = format!("/containers/{}/stats", encode_segment(&info.id));
    if no_stream {
        let sample: StatsSample = client.get(&format!("{path}?stream=false")).await?;
        out!("{}", table(&STATS_HEADERS, &[stats_row(&info.id, &info.name, &sample)]));
        return Ok(());
    }
    let tty = io::stdout().is_terminal();
    let body = client.stream_lines(Method::GET, &format!("{path}?stream=true"), None).await?;
    let mut samples = Box::pin(ndjson::<StatsSample, _>(body));
    while let Some(sample) = samples.next().await {
        let sample = sample?;
        let clear = if tty { "\x1b[2J\x1b[H" } else { "" };
        out!("{clear}{}", table(&STATS_HEADERS, &[stats_row(&info.id, &info.name, &sample)]));
        if io::stdout().flush().is_err() {
            break;
        }
    }
    Ok(())
}

async fn tui(client: &Client) -> i32 {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            print_err(&format!("finding the tug binary: {e}"));
            return 1;
        }
    };
    match tug_tui::run(client.clone(), exe).await {
        Ok(code) => code,
        Err(e) => {
            print_err(&e);
            1
        }
    }
}

async fn version(client: &Client) -> i32 {
    outln!("Client:");
    outln!(" Version:     {}", env!("CARGO_PKG_VERSION"));
    outln!(" API version: {}", tug_api::API_VERSION);
    outln!(" OS/Arch:     {}/{}", std::env::consts::OS, std::env::consts::ARCH);
    match client.get::<VersionInfo>("/version").await {
        Ok(v) => {
            outln!();
            outln!("Server:");
            outln!(" Version:     {}", v.version);
            outln!(" API version: {}", v.api_version);
            outln!(" Kernel:      {}", v.kernel);
            outln!(" OS/Arch:     {}/{}", v.os, v.arch);
            0
        }
        Err(e) => fail(&e, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_args(argv: &[&str]) -> CreateArgs {
        match Cli::try_parse_from(argv).unwrap().command {
            Command::Create(a) => a,
            other => panic!("expected create, got {other:?}"),
        }
    }

    fn request(argv: &[&str]) -> Result<ContainerCreate, String> {
        let a = create_args(argv);
        a.flags.to_request(a.image, a.cmd)
    }

    #[test]
    fn run_flags_parse_trailing_command_with_hyphens() {
        let a = create_args(&["tug", "create", "--name", "web", "-e", "A=1", "alpine", "ls", "-la", "--name", "x"]);
        assert_eq!(a.image, "alpine");
        assert_eq!(a.cmd, vec!["ls", "-la", "--name", "x"]);
        assert_eq!(a.flags.name.as_deref(), Some("web"));
        let req = a.flags.to_request(a.image.clone(), a.cmd.clone()).unwrap();
        assert_eq!(req.cmd, Some(vec!["ls".to_string(), "-la".into(), "--name".into(), "x".into()]));
        assert_eq!(req.env, vec!["A=1"]);
        assert_eq!(req.network, None);

        let req = request(&["tug", "create", "alpine"]).unwrap();
        assert_eq!(req.cmd, None);
        assert_eq!(req.entrypoint, None);

        let req = request(&[
            "tug",
            "create",
            "-it",
            "--rm",
            "-h",
            "box",
            "-m",
            "16m",
            "--cpus",
            "0.5",
            "--pids-limit",
            "20",
            "-w",
            "/tmp",
            "-u",
            "1000",
            "--network",
            "host",
            "alpine",
        ])
        .unwrap();
        assert!(req.tty && req.stdin && req.auto_remove);
        assert_eq!(req.hostname.as_deref(), Some("box"));
        assert_eq!(req.memory, Some(16 << 20));
        assert_eq!(req.cpus, Some(0.5));
        assert_eq!(req.pids_limit, Some(20));
        assert_eq!(req.working_dir.as_deref(), Some("/tmp"));
        assert_eq!(req.user.as_deref(), Some("1000"));
        assert_eq!(req.network, Some(NetworkSetting::Host));
        assert!(request(&["tug", "create", "-m", "lots", "alpine"]).is_err());
    }

    #[test]
    fn log_opts_build_the_request() {
        let log = |argv: &[&str]| request(argv).unwrap().log;
        assert_eq!(log(&["tug", "create", "alpine"]), None);
        assert_eq!(
            log(&["tug", "create", "--log-opt", "max-size=1m", "--log-opt", "max-file=4", "alpine"]),
            Some(LogOptions { max_size: Some(1 << 20), max_files: Some(4) })
        );
        assert_eq!(
            log(&["tug", "create", "--log-opt", "max-size=0", "alpine"]),
            Some(LogOptions { max_size: Some(0), max_files: None })
        );
        assert_eq!(
            log(&["tug", "create", "--log-opt=max-file=2", "alpine"]),
            Some(LogOptions { max_size: None, max_files: Some(2) })
        );
    }

    #[test]
    fn security_opts_are_passed_through() {
        let opts = |argv: &[&str]| request(argv).unwrap().security_opt;
        assert!(opts(&["tug", "create", "alpine"]).is_empty());
        assert_eq!(
            opts(&["tug", "create", "--security-opt", "seccomp=unconfined", "--security-opt=anything", "alpine"]),
            ["seccomp=unconfined", "anything"]
        );
        match Cli::try_parse_from(["tug", "run", "--security-opt", "seccomp=default", "alpine"]).unwrap().command {
            Command::Run(a) => assert_eq!(a.create.flags.security_opt, ["seccomp=default"]),
            other => panic!("expected run, got {other:?}"),
        }
    }

    #[test]
    fn init_flag_builds_the_request() {
        let init = |argv: &[&str]| request(argv).unwrap().init;
        assert_eq!(init(&["tug", "create", "alpine"]), None);
        assert_eq!(init(&["tug", "create", "--init", "alpine"]), Some(true));
        assert_eq!(init(&["tug", "create", "--init=false", "alpine"]), Some(false));
        // The bare flag must not take the image as its value.
        match Cli::try_parse_from(["tug", "run", "--init", "alpine", "sh"]).unwrap().command {
            Command::Run(a) => {
                assert_eq!(a.create.flags.init, Some(true));
                assert_eq!(a.create.image, "alpine");
                assert_eq!(a.create.cmd, ["sh"]);
            }
            other => panic!("expected run, got {other:?}"),
        }
        assert!(Cli::try_parse_from(["tug", "create", "--init=maybe", "alpine"]).is_err());
    }

    #[test]
    fn bad_log_opts_exit_125() {
        let cases = [
            ("compress=true", r#"unknown log option "compress" (want max-size or max-file)"#),
            ("max-size=lots", "invalid log option max-size: invalid size"),
            ("max-size=0.5", r#"invalid log option max-size: invalid size: "0.5" is less than one byte"#),
            ("max-size=0.00001k", "invalid log option max-size: invalid size"),
            ("max-file=few", r#"invalid log option max-file: "few" is not a number"#),
            ("max-size", r#"invalid log option "max-size" (use KEY=VALUE)"#),
        ];
        for (opt, message) in cases {
            let (e, code) = create_request(&create_args(&["tug", "create", "--log-opt", opt, "alpine"])).unwrap_err();
            assert_eq!(code, 125, "{opt}");
            assert!(e.starts_with(message), "{e}");
        }
    }

    #[test]
    fn restart_flag_builds_the_request() {
        use RestartPolicyName::{Always, No, OnFailure, UnlessStopped};
        assert_eq!(request(&["tug", "create", "alpine"]).unwrap().restart_policy, None);
        for (value, name, maximum_retry_count) in [
            ("no", No, 0),
            ("always", Always, 0),
            ("unless-stopped", UnlessStopped, 0),
            ("on-failure", OnFailure, 0),
            ("on-failure:0", OnFailure, 0),
            ("on-failure:5", OnFailure, 5),
        ] {
            let req = request(&["tug", "create", "--restart", value, "alpine"]).unwrap();
            assert_eq!(req.restart_policy, Some(RestartPolicy { name, maximum_retry_count }), "{value}");
        }
        match Cli::try_parse_from(["tug", "run", "--restart=always", "alpine"]).unwrap().command {
            Command::Run(a) => assert_eq!(a.create.flags.restart.as_deref(), Some("always")),
            other => panic!("expected run, got {other:?}"),
        }
    }

    #[test]
    fn bad_restart_policies_exit_125() {
        for value in [
            "",
            "sometimes",
            "Always",
            "no:1",
            "always:0",
            "unless-stopped:2",
            "on-failure:",
            "on-failure:x",
            "on-failure:-1",
            "on-failure:+1",
            "on-failure:1:2",
            "on-failure:4294967296",
        ] {
            let args = create_args(&["tug", "create", "--restart", value, "alpine"]);
            let (e, code) = create_request(&args).unwrap_err();
            assert_eq!((e, code), (format!("invalid restart policy \"{value}\""), 125));
        }
    }

    #[test]
    fn health_flags_build_the_request() {
        let health = |flags: &[&str]| {
            let argv = [&["tug", "create"], flags, &["alpine"]].concat();
            create_request(&create_args(&argv)).unwrap().healthcheck
        };
        let shell = |cmd: &str| vec!["CMD-SHELL".to_string(), cmd.to_string()];
        let flags = ["--health-cmd", "test -f /tmp/ok", "--health-interval", "1s", "--health-retries", "2"];
        let want =
            HealthConfig { test: shell("test -f /tmp/ok"), interval: 1_000_000_000, retries: 2, ..Default::default() };
        assert_eq!(health(&flags), Some(want.clone()));
        let flags = [
            "--health-interval=1m30s",
            "--health-timeout=500ms",
            "--health-start-period=2s",
            "--health-start-interval=3ms",
        ];
        let want_durations = HealthConfig {
            interval: 90_000_000_000,
            timeout: 500_000_000,
            start_period: 2_000_000_000,
            start_interval: 3_000_000,
            ..Default::default()
        };
        assert_eq!(health(&flags), Some(want_durations));
        let none = HealthConfig { test: vec!["NONE".to_string()], ..Default::default() };
        assert_eq!(health(&["--no-healthcheck"]), Some(none.clone()));
        assert_eq!(health(&["--no-healthcheck", "--health-cmd", "", "--health-retries", "0"]), Some(none));
        assert_eq!(health(&[]), None);
        assert_eq!(health(&["--health-interval", "0s"]), None);

        let argv = [&["tug", "run"], &["--health-cmd", "test -f /tmp/ok"][..], &["alpine"]].concat();
        match Cli::try_parse_from(argv).unwrap().command {
            Command::Run(a) => assert_eq!(a.create.flags.healthcheck().unwrap().unwrap().test, want.test),
            other => panic!("expected run, got {other:?}"),
        }
    }

    #[test]
    fn bad_health_flags_exit_125() {
        let cases: [(&[&str], &str); 4] = [
            (&["--no-healthcheck", "--health-cmd", "x"], "--no-healthcheck conflicts with --health-* options"),
            (&["--health-timeout", "-1s"], "--health-timeout cannot be negative"),
            (&["--health-retries", "-1"], "--health-retries cannot be negative"),
            (
                &["--health-interval", "abc"],
                r#"invalid argument "abc" for "--health-interval" flag: time: invalid duration "abc""#,
            ),
        ];
        for (flags, message) in cases {
            let argv = [&["tug", "create"], flags, &["alpine"]].concat();
            let (e, code) = create_request(&create_args(&argv)).unwrap_err();
            assert_eq!((e.as_str(), code), (message, 125));
        }
    }

    #[test]
    fn env_without_value_reads_environment() {
        let path = std::env::var("PATH").expect("PATH is set in the test environment");
        let req =
            request(&["tug", "create", "-e", "PATH", "-e", "TUG_TEST_SURELY_UNSET_VAR", "-e", "X=", "alpine"]).unwrap();
        assert_eq!(req.env, vec![format!("PATH={path}"), "X=".to_string()]);
        assert!(request(&["tug", "create", "-e", "=v", "alpine"]).is_err());
    }

    #[test]
    fn volume_spec_parsing_and_ro() {
        let cwd = std::env::current_dir().unwrap();
        let req =
            request(&["tug", "create", "-v", "/data:/d", "-v", "rel/dir:/r:ro", "-v", "/x:/y:rw", "alpine"]).unwrap();
        assert_eq!(
            req.mounts,
            vec![
                MountSpec { source: "/data".into(), destination: "/d".into(), readonly: false },
                MountSpec {
                    source: cwd.join("rel/dir").to_string_lossy().into_owned(),
                    destination: "/r".into(),
                    readonly: true
                },
                MountSpec { source: "/x".into(), destination: "/y".into(), readonly: false },
            ]
        );
        for bad in ["", "a", "/a:ro", "/a:/b:rx", ":/b", "/a:", "/a:rel", "/a:/b:ro:x"] {
            assert!(request(&["tug", "create", "-v", bad, "alpine"]).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn volume_spec_separates_binds_from_volumes() {
        let cwd = || Ok(PathBuf::from("/work"));
        let home = Some(Path::new("/home/u"));
        for (spec, source, destination, readonly) in [
            ("data:/d", "data", "/d", false),
            ("data:/d:ro", "data", "/d", true),
            ("my_db.v2-x:/d:rw", "my_db.v2-x", "/d", false),
            ("./data:/d", "/work/./data", "/d", false),
            (".:/d", "/work/.", "/d", false),
            ("..:/d", "/work/..", "/d", false),
            (".hidden:/d", "/work/.hidden", "/d", false),
            ("a/b:/d", "/work/a/b", "/d", false),
            ("data/:/d", "/work/data/", "/d", false),
            ("/srv:/d", "/srv", "/d", false),
            ("~:/d", "/home/u", "/d", false),
            ("~/x:/d", "/home/u/x", "/d", false),
            ("~//x:/d:ro", "/home/u/x", "/d", true),
            ("/d", "", "/d", false),
        ] {
            let want = MountSpec { source: source.into(), destination: destination.into(), readonly };
            assert_eq!(parse_volume(spec, cwd, home), Ok(want), "{spec}");
        }
        assert!(parse_volume("~bob/x:/d", cwd, home).is_err());
        assert!(parse_volume("~/x:/d", cwd, None).is_err());
        assert!(parse_volume("~/x:/d", cwd, Some(Path::new(""))).is_err());
        // Only a relative path needs the current directory.
        let no_cwd = || Err("gone".to_string());
        assert!(parse_volume("data:/d", no_cwd, home).is_ok());
        assert_eq!(parse_volume("./x:/d", no_cwd, home), Err("gone".to_string()));
    }

    #[test]
    fn rm_volumes_flag() {
        let parse = |argv: &[&str]| match Cli::try_parse_from(argv).unwrap().command {
            Command::Rm { force, volumes, .. } => rm_query(force, volumes),
            other => panic!("expected rm, got {other:?}"),
        };
        assert_eq!(parse(&["tug", "rm", "a"]), "");
        assert_eq!(parse(&["tug", "rm", "-f", "a"]), "?force=true");
        assert_eq!(parse(&["tug", "rm", "-v", "a"]), "?volumes=true");
        assert_eq!(parse(&["tug", "rm", "--volumes", "a"]), "?volumes=true");
        assert_eq!(parse(&["tug", "rm", "-fv", "a"]), "?force=true&volumes=true");
    }

    #[test]
    fn empty_entrypoint_clears() {
        let req = request(&["tug", "create", "--entrypoint", "", "alpine"]).unwrap();
        assert_eq!(req.entrypoint, Some(vec![]));
        let req = request(&["tug", "create", "--entrypoint", "a b", "alpine", "c"]).unwrap();
        assert_eq!(req.entrypoint, Some(vec!["a b".to_string()]));
        assert_eq!(req.cmd, Some(vec!["c".to_string()]));
    }

    #[test]
    fn network_bridge_accepted() {
        let req = request(&["tug", "create", "--network", "bridge", "alpine"]).unwrap();
        assert_eq!(req.network, Some(NetworkSetting::Bridge));
        assert!(Cli::try_parse_from(["tug", "create", "--network", "none", "alpine"]).is_ok());
    }

    #[test]
    fn publish_flags_parse_into_ports() {
        let req = request(&["tug", "create", "-p", "8080:80", "--publish", "127.0.0.1:53:53/udp", "alpine"]).unwrap();
        assert_eq!(req.ports.len(), 2);
        assert_eq!(req.ports[0].to_string(), "0.0.0.0:8080->80/tcp");
        assert_eq!(req.ports[1].host_ip.as_deref(), Some("127.0.0.1"));
        assert!(request(&["tug", "create", "alpine"]).unwrap().ports.is_empty());
    }

    #[test]
    fn publish_invalid_is_client_error() {
        let err = request(&["tug", "create", "-p", "80", "alpine"]).unwrap_err();
        assert!(err.starts_with("invalid publish \"80\": "), "{err}");
        assert!(err.contains("random host ports are not supported"), "{err}");
    }

    #[test]
    fn default_network_is_left_to_the_daemon() {
        assert_eq!(request(&["tug", "create", "alpine"]).unwrap().network, None);
        assert_eq!(
            request(&["tug", "create", "--network", "none", "alpine"]).unwrap().network,
            Some(NetworkSetting::None)
        );
    }

    #[test]
    fn other_commands_parse() {
        let cli = Cli::try_parse_from(["tug", "stop", "-t", "3", "a", "b"]).unwrap();
        assert!(matches!(cli.command, Command::Stop { time: Some(3), ref containers } if containers.len() == 2));
        let cli = Cli::try_parse_from(["tug", "logs", "-f", "--tail", "5", "-t", "web"]).unwrap();
        assert!(matches!(cli.command, Command::Logs { follow: true, timestamps: true, .. }));
        let cli = Cli::try_parse_from(["tug", "images", "--format", "json"]).unwrap();
        assert!(matches!(cli.command, Command::Images { format: Some(OutputFormat::Json), .. }));
        assert!(Cli::try_parse_from(["tug", "start"]).is_err());
        assert!(Cli::try_parse_from(["tug", "ps", "--format", "yaml"]).is_err());
        Cli::command_for_tests().debug_assert();
    }

    #[test]
    fn exec_flags_parse() {
        let cli = Cli::try_parse_from([
            "tug", "exec", "-it", "-e", "A=1", "-w", "/tmp", "-u", "1000", "web", "ls", "-la", "-d",
        ])
        .unwrap();
        let Command::Exec(a) = cli.command else { panic!("expected exec") };
        assert!(a.interactive && a.tty && !a.detach);
        assert_eq!(a.container, "web");
        assert_eq!(a.cmd, vec!["ls", "-la", "-d"]);
        let req = a.to_request().unwrap();
        assert_eq!(req.env, vec!["A=1"]);
        assert_eq!(req.working_dir.as_deref(), Some("/tmp"));
        assert_eq!(req.user.as_deref(), Some("1000"));
        assert!(req.tty && req.stdin && !req.detach);
        assert!(Cli::try_parse_from(["tug", "exec", "web"]).is_err());
        let cli = Cli::try_parse_from(["tug", "exec", "-d", "web", "true"]).unwrap();
        assert!(matches!(cli.command, Command::Exec(ref a) if a.detach));
    }

    #[test]
    fn run_flags_parse() {
        let cli = Cli::try_parse_from(["tug", "run", "-d", "-h", "box", "--rm", "alpine", "echo", "-n", "x"]).unwrap();
        let Command::Run(a) = cli.command else { panic!("expected run") };
        assert!(a.detach && a.create.flags.rm);
        assert_eq!(a.create.flags.hostname.as_deref(), Some("box"));
        assert_eq!(a.create.image, "alpine");
        assert_eq!(a.create.cmd, vec!["echo", "-n", "x"]);
    }

    impl Cli {
        fn command_for_tests() -> clap::Command {
            <Cli as clap::CommandFactory>::command()
        }
    }
}
