//! A build stage's state: its image config, the config's bytes and ID, its layers, and its ARG scope. Pure: no I/O.
//!
//! Every instruction adds a history entry, so every step makes a new config and a new ID. [`StageState::finish_step`]
//! sets `created` to the step's history timestamp and re-serializes, and the ID is the digest of those bytes, as
//! for a pulled image. Until the first step, `bytes` are the base's raw config, so a stage that is only FROM keeps
//! the base's ID.
use std::collections::BTreeMap;

use tug_dockerfile::args::{BuildArgs, StageScope};
use tug_dockerfile::expand;
use tug_dockerfile::{CmdLine, HealthArgs, Instruction, Kind};
use tug_image::oci::{ImageConfigFile, ImageHealthcheck, RootFs};
use tug_image::{Digest, History, Platform};

use tug_runtime::spec::DEFAULT_PATH;

use crate::container::lifecycle::parse_signal;

/// The keys of a base config that describe the base's own build, dropped from a derived one.
const STALE_KEYS: [&str; 3] = ["container", "container_config", "docker_version"];
const DEFAULT_SHELL: [&str; 2] = ["/bin/sh", "-c"];
/// HEALTHCHECK's smallest non-zero duration.
const MIN_HEALTH_NS: u128 = 1_000_000;

#[derive(Debug, Clone)]
pub struct StageState {
    /// The whole config, with the keys tug doesn't model kept.
    pub config: ImageConfigFile,
    /// The config blob of this state: the base's raw bytes until the first step.
    pub bytes: Vec<u8>,
    /// Always `Digest::of(&bytes)`.
    pub id: Digest,
    /// Bottom to top: the base image's own, extended by [`next_chain`].
    pub chain_ids: Vec<Digest>,
    /// `config.rootfs.diff_ids`, kept in step.
    pub diff_ids: Vec<Digest>,
    /// The state env and the declared ARGs.
    pub scope: StageScope,
    /// CMD was set in this stage, so ENTRYPOINT keeps it.
    pub cmd_set: bool,
    pub name: Option<String>,
    /// The base's ONBUILD triggers, which BuildKit clears from a derived config: kept here, out of `config`, so the
    /// driver can warn about them.
    pub base_on_build: Vec<String>,
}

/// What metadata instructions need from the build.
pub struct EvalCtx<'a> {
    pub args: &'a mut BuildArgs,
    pub escape: char,
    pub warnings: &'a mut Vec<String>,
}

/// The chain ID of a layer `diff_id` on top of `last`: `diff_id` at the bottom, else `sha256("<last> <diff_id>")`.
/// It always extends the stored chain ID, because a base's chain IDs need not be derived from its diff IDs.
pub fn next_chain(last: Option<&Digest>, diff_id: &Digest) -> Digest {
    match last {
        None => diff_id.clone(),
        Some(last) => Digest::of(format!("{last} {diff_id}").as_bytes()),
    }
}

impl StageState {
    /// `FROM scratch`: the host's platform, no layers, and BuildKit's empty image config (the default PATH and
    /// `WorkingDir` `/`).
    pub fn scratch(platform: &Platform) -> Result<Self, serde_json::Error> {
        let mut config = ImageConfigFile {
            architecture: platform.architecture.clone(),
            os: platform.os.clone(),
            rootfs: RootFs::default(),
            ..ImageConfigFile::default()
        };
        config.config.env = Some(vec![format!("PATH={DEFAULT_PATH}")]);
        config.config.working_dir = Some("/".to_string());
        if let Some(variant) = &platform.variant {
            config.extra.insert("variant".to_string(), serde_json::Value::String(variant.clone()));
        }
        let bytes = serde_json::to_vec(&config)?;
        Ok(StageState {
            id: Digest::of(&bytes),
            bytes,
            chain_ids: Vec::new(),
            diff_ids: Vec::new(),
            scope: StageScope::from_image(config.config.env.as_deref().unwrap_or_default()),
            config,
            cmd_set: false,
            name: None,
            base_on_build: Vec::new(),
        })
    }

    /// A stage FROM an image whose config blob is `raw` and whose ID is `id`. `bytes` stay `raw` until the first
    /// step. In `config` only, as BuildKit does: the stale keys are dropped, `OnBuild` moves to `base_on_build`,
    /// and a missing PATH gets the default (in the state env too).
    pub fn from_image(id: Digest, raw: Vec<u8>, chain_ids: Vec<Digest>) -> Result<Self, serde_json::Error> {
        let mut config: ImageConfigFile = serde_json::from_slice(&raw)?;
        for key in STALE_KEYS {
            config.extra.remove(key);
        }
        let base_on_build = config.config.on_build.take().unwrap_or_default();
        let env = config.config.env.get_or_insert_with(Vec::new);
        if !env.iter().any(|e| e.split_once('=').map_or(e.as_str(), |(k, _)| k) == "PATH") {
            env.push(format!("PATH={DEFAULT_PATH}"));
        }
        let scope = StageScope::from_image(config.config.env.as_deref().unwrap_or_default());
        Ok(StageState {
            diff_ids: config.rootfs.diff_ids.clone(),
            config,
            bytes: raw,
            id,
            chain_ids,
            scope,
            cmd_set: false,
            name: None,
            base_on_build,
        })
    }

    /// A stage FROM an earlier stage: its final state, ARG scope included, with this stage's own flags reset and
    /// the parent's ONBUILD triggers moved from `config` to `base_on_build`.
    pub fn from_stage(parent: &StageState) -> Self {
        let mut child =
            StageState { scope: StageScope::from_stage(&parent.scope), cmd_set: false, name: None, ..parent.clone() };
        child.base_on_build = child.config.config.on_build.take().unwrap_or_default();
        child
    }

    /// SHELL, or `["/bin/sh", "-c"]`.
    pub fn shell(&self) -> Vec<String> {
        match &self.config.config.shell {
            Some(shell) if !shell.is_empty() => shell.clone(),
            _ => DEFAULT_SHELL.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// A command line's argv: the exec form as is, the shell form after SHELL.
    pub fn run_args(&self, cmd: &CmdLine) -> Vec<String> {
        match cmd {
            CmdLine::Exec(args) => args.clone(),
            CmdLine::Shell(line) => {
                let mut args = self.shell();
                args.push(line.clone());
                args
            }
        }
    }

    /// The history `created_by` of a filesystem instruction, in Docker classic's format, computed from the state
    /// before it. Metadata instructions get theirs from [`StageState::apply_metadata`].
    /// - RUN: its argv joined, after the `|N K=V …` prefix of the declared ARGs; `expanded` is not used.
    /// - COPY and ADD: `expanded` is `"<KEYWORD> <sources> in <dest>"`, which gets a trailing space.
    pub fn created_by(&self, i: &Instruction, expanded: &str) -> String {
        match &i.kind {
            Kind::Run(cmd) => {
                let line = self.run_args(cmd).join(" ");
                match self.scope.history_prefix() {
                    Some(prefix) => format!("{prefix} {line}"),
                    None => line,
                }
            }
            _ => format!("{} #(nop) {expanded} ", self.shell().join(" ")),
        }
    }

    pub fn push_history(&mut self, created: &str, created_by: String, empty_layer: bool) {
        self.config.history.push(History {
            created: Some(created.to_string()),
            created_by: Some(created_by),
            empty_layer: empty_layer.then_some(true),
            ..History::default()
        });
    }

    /// Adds a layer on top, and returns its chain ID.
    pub fn push_layer(&mut self, diff_id: Digest) -> Digest {
        let chain = next_chain(self.chain_ids.last(), &diff_id);
        self.chain_ids.push(chain.clone());
        self.config.rootfs.diff_ids.push(diff_id.clone());
        self.diff_ids.push(diff_id);
        chain
    }

    /// Sets `config.created = created`, re-serializes, and sets `bytes` and `id = Digest::of(&bytes)`.
    pub fn finish_step(&mut self, created: &str) -> Result<Digest, serde_json::Error> {
        self.config.created = Some(created.to_string());
        self.bytes = serde_json::to_vec(&self.config)?;
        self.id = Digest::of(&self.bytes);
        Ok(self.id.clone())
    }

    fn word(&self, raw: &str, escape: char) -> Result<String, String> {
        let scope = &self.scope;
        expand::word(raw, escape, &|name| scope.lookup(name))
    }

    fn words(&self, raw: &str, escape: char) -> Result<Vec<String>, String> {
        let scope = &self.scope;
        expand::words(raw, escape, &|name| scope.lookup(name))
    }

    /// Applies a metadata instruction (every kind but FROM, RUN, COPY and ADD; WORKDIR sets only the config here)
    /// and returns its history `created_by`. Arguments are expanded against the state from before the instruction,
    /// where BuildKit expands them.
    pub fn apply_metadata(&mut self, i: &Instruction, ctx: &mut EvalCtx<'_>) -> Result<String, String> {
        let esc = ctx.escape;
        // The history line uses the shell from before the instruction, which SHELL changes.
        let shell = self.shell().join(" ");
        let text = match &i.kind {
            Kind::Env(pairs) => {
                let pairs = self.expand_pairs("ENV", pairs, esc)?;
                for (key, value) in &pairs {
                    set_env_entry(self.config.config.env.get_or_insert_with(Vec::new), key, value);
                    self.scope.set_env(key, value);
                }
                format!("ENV {}", join_pairs(&pairs))
            }
            Kind::Label(pairs) => {
                let pairs = self.expand_pairs("LABEL", pairs, esc)?;
                let labels = self.config.config.labels.get_or_insert_with(BTreeMap::new);
                for (key, value) in &pairs {
                    labels.insert(key.clone(), value.clone());
                }
                format!("LABEL {}", join_pairs(&pairs))
            }
            Kind::Arg(decls) => {
                // One after another, as BuildKit: `ARG A=1 B=$A` gives B=1.
                let mut shown = Vec::new();
                for (name, default) in decls {
                    let default = default.as_deref().map(|d| self.word(d, esc)).transpose()?;
                    shown.push(match &default {
                        Some(d) => format!("{name}={d}"),
                        None => name.clone(),
                    });
                    self.scope.declare(ctx.args, name, default);
                }
                format!("ARG {}", shown.join(" "))
            }
            Kind::User(raw) => {
                let user = self.word(raw, esc)?;
                self.config.config.user = Some(user.clone());
                format!("USER {user}")
            }
            Kind::Workdir(raw) => {
                let requested = self.word(raw, esc)?;
                let current = self.config.config.working_dir.as_deref().unwrap_or("");
                let dir = workdir(current, &requested);
                self.config.config.working_dir = Some(dir.clone());
                format!("WORKDIR {dir}")
            }
            Kind::Cmd(cmd) => {
                let argv = self.run_args(cmd);
                self.config.config.cmd = Some(argv.clone());
                self.cmd_set = true;
                format!("CMD {}", go_list(&argv))
            }
            Kind::Entrypoint(cmd) => {
                let argv = self.run_args(cmd);
                self.config.config.entrypoint = Some(argv.clone());
                if !self.cmd_set {
                    self.config.config.cmd = None;
                }
                format!("ENTRYPOINT {}", go_list(&argv))
            }
            Kind::Shell(shell) => {
                self.config.config.shell = Some(shell.clone());
                format!("SHELL [{}]", shell.join(" "))
            }
            Kind::Expose(raw) => {
                let mut specs = Vec::new();
                for word in raw {
                    specs.extend(self.words(word, esc)?);
                }
                let mut ports = Vec::new();
                for spec in &specs {
                    ports.extend(expose_ports(spec)?);
                }
                let exposed_list = ports.clone();
                let exposed = self.config.config.exposed_ports.get_or_insert_with(BTreeMap::new);
                for port in ports {
                    exposed.insert(port, serde_json::json!({}));
                }
                format!("EXPOSE {}", exposed_list.join(" "))
            }
            Kind::Volume(raw) => {
                let paths = raw.iter().map(|p| self.word(p, esc)).collect::<Result<Vec<_>, _>>()?;
                if paths.iter().any(|p| p.trim().is_empty()) {
                    return Err("VOLUME specified can not be an empty string".into());
                }
                let volumes = self.config.config.volumes.get_or_insert_with(BTreeMap::new);
                for path in &paths {
                    volumes.insert(path.clone(), serde_json::json!({}));
                }
                format!("VOLUME [{}]", paths.join(" "))
            }
            Kind::StopSignal(raw) => {
                let signal = self.word(raw, esc)?;
                parse_signal(&signal).map_err(|_| format!("invalid signal: {signal}"))?;
                self.config.config.stop_signal = Some(signal.clone());
                format!("STOPSIGNAL {signal}")
            }
            Kind::Healthcheck(args) => {
                self.config.config.healthcheck = Some(healthcheck(args.as_ref())?);
                upper_keyword(&i.text)
            }
            Kind::Onbuild(trigger) => {
                self.config.config.on_build.get_or_insert_with(Vec::new).push(trigger.clone());
                format!("ONBUILD {trigger}")
            }
            Kind::Maintainer(author) => {
                self.config.author = Some(author.clone());
                format!("MAINTAINER {author}")
            }
            Kind::From { .. } | Kind::Run(_) | Kind::Copy(_) | Kind::Add(_) => {
                return Err(format!("{} is not a metadata instruction", upper_keyword(&i.text)));
            }
        };
        Ok(format!("{shell} #(nop)  {text}"))
    }

    /// ENV and LABEL pairs, keys and values expanded against the state before the instruction.
    fn expand_pairs(
        &self,
        keyword: &str,
        pairs: &[(String, String)],
        esc: char,
    ) -> Result<Vec<(String, String)>, String> {
        let pairs = pairs
            .iter()
            .map(|(k, v)| Ok((self.word(k, esc)?, self.word(v, esc)?)))
            .collect::<Result<Vec<_>, String>>()?;
        if pairs.iter().any(|(k, _)| k.is_empty()) {
            return Err(format!("{keyword} names can not be blank"));
        }
        Ok(pairs)
    }
}

/// Replaces `key`'s entry in a config Env in place, or appends it.
fn set_env_entry(env: &mut Vec<String>, key: &str, value: &str) {
    let entry = format!("{key}={value}");
    let same = |e: &String| e.split_once('=').map_or(e.as_str(), |(k, _)| k) == key;
    match env.iter_mut().find(|e| same(e)) {
        Some(old) => *old = entry,
        None => env.push(entry),
    }
}

fn join_pairs(pairs: &[(String, String)]) -> String {
    pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" ")
}

/// A string list as Go's `%q` prints it: `["a" "b"]`.
fn go_list(items: &[String]) -> String {
    format!("[{}]", items.iter().map(|s| format!("{s:?}")).collect::<Vec<_>>().join(" "))
}

/// The instruction's text with its keyword uppercased.
fn upper_keyword(text: &str) -> String {
    match text.split_once([' ', '\t']) {
        Some((word, rest)) => format!("{} {}", word.to_ascii_uppercase(), rest.trim_start()),
        None => text.to_ascii_uppercase(),
    }
}

/// WORKDIR: relative to the current one, then cleaned, as Go's `filepath.Join("/", current, requested)`.
fn workdir(current: &str, requested: &str) -> String {
    let base = if requested.starts_with('/') { "" } else { current };
    let mut parts: Vec<&str> = Vec::new();
    for part in base.split('/').chain(requested.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}

/// One EXPOSE word, `[[ip:]hostPort:]port[-end][/proto]`, to `port/proto` keys, as BuildKit's `parsePort`: the IP
/// and host port are checked and then dropped.
fn expose_ports(spec: &str) -> Result<Vec<String>, String> {
    let parts: Vec<&str> = spec.split(':').collect();
    let n = parts.len();
    let (ip, host, container) = match n {
        1 => (String::new(), "", parts[0]),
        _ => (parts[..n - 2].join(":"), parts[n - 2], parts[n - 1]),
    };
    let (port, proto) = container.split_once('/').unwrap_or((container, ""));
    if port.is_empty() {
        return Err(format!("invalid port: {spec:?}: no port specified"));
    }
    let proto = match proto.to_ascii_lowercase().as_str() {
        "" => "tcp".to_string(),
        p @ ("tcp" | "udp" | "sctp") => p.to_string(),
        _ => return Err(format!("invalid port: {spec:?}: invalid proto: {proto}")),
    };
    let ip = match ip.strip_prefix('[') {
        Some(inner) => inner.strip_suffix(']').ok_or_else(|| format!("invalid IP address {ip}"))?.to_string(),
        None => ip,
    };
    if !ip.is_empty() && ip.parse::<std::net::IpAddr>().is_err() {
        return Err(format!("invalid IP address: {ip}"));
    }
    let (start, end) = port_range(port).ok_or_else(|| format!("invalid containerPort: {port}"))?;
    if !host.is_empty() {
        let (host_start, host_end) = port_range(host).ok_or_else(|| format!("invalid hostPort: {host}"))?;
        if end - start != host_end - host_start && end != start {
            return Err(format!("invalid ranges specified for container and host Ports: {port} and {host}"));
        }
    }
    Ok((start..=end).map(|p| format!("{p}/{proto}")).collect())
}

/// `80` or `8000-8002`, each port in 0–65535 (Go's `ParseInt`, so a leading `+` is accepted).
fn port_range(ports: &str) -> Option<(u32, u32)> {
    let number = |p: &str| p.parse::<i64>().ok().filter(|n| (0..=65535).contains(n)).map(|n| n as u32);
    match ports.split_once('-') {
        None => number(ports).map(|p| (p, p)),
        Some((a, b)) if a == b => number(a).map(|p| (p, p)),
        Some((a, b)) => {
            let (start, end) = (number(a)?, number(b)?);
            (start <= end).then_some((start, end))
        }
    }
}

/// HEALTHCHECK's config: `NONE` is `Test: ["NONE"]`, durations in ns (0 when not given).
fn healthcheck(args: Option<&HealthArgs>) -> Result<ImageHealthcheck, String> {
    let Some(args) = args else {
        return Ok(ImageHealthcheck { test: Some(vec!["NONE".to_string()]), ..ImageHealthcheck::default() });
    };
    let test = match &args.cmd {
        CmdLine::Shell(line) => vec!["CMD-SHELL".to_string(), line.clone()],
        CmdLine::Exec(argv) => std::iter::once("CMD".to_string()).chain(argv.iter().cloned()).collect(),
    };
    let retries = match &args.retries {
        None => 0,
        Some(raw) if raw.is_empty() => 0,
        Some(raw) => match raw.parse::<i32>() {
            Ok(n) if n < 0 => return Err(format!("--retries cannot be negative ({n})")),
            Ok(n) => i64::from(n),
            Err(e) => {
                let why = match e.kind() {
                    std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => "value out of range",
                    _ => "invalid syntax",
                };
                return Err(format!("strconv.ParseInt: parsing {raw:?}: {why}"));
            }
        },
    };
    Ok(ImageHealthcheck {
        test: Some(test),
        interval: interval("interval", args.interval.as_deref())?,
        timeout: interval("timeout", args.timeout.as_deref())?,
        start_period: interval("start-period", args.start_period.as_deref())?,
        start_interval: interval("start-interval", args.start_interval.as_deref())?,
        retries,
    })
}

/// A HEALTHCHECK duration flag in ns: 0 when not given or empty, else at least 1ms.
fn interval(flag: &str, raw: Option<&str>) -> Result<i64, String> {
    let Some(raw) = raw.filter(|r| !r.is_empty()) else { return Ok(0) };
    let ns = tug_api::duration::parse_duration(raw)?.as_nanos();
    if ns != 0 && ns < MIN_HEALTH_NS {
        return Err(format!("Interval {flag:?} cannot be less than 1ms"));
    }
    i64::try_from(ns).map_err(|_| format!("time: invalid duration {raw:?}"))
}

#[cfg(test)]
mod tests;
