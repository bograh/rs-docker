//! ARG scoping, as BuildKit does it.
//!
//! An ARG before the first FROM (a meta-ARG) is visible to FROM lines, and in a stage only after `ARG NAME`
//! declares it again. In a stage, `--build-arg` beats the ARG's default, which beats the meta-ARG.
//!
//! A stage keeps one ordered *state env* ([`StageScope`]) that ENV and ARG both write to, so the last write wins:
//! `ENV V=env` then `ARG V=arg` gives `arg`, and the other order gives `env`. Expansion in a stage and RUN's
//! environment both read it. The image config's Env is separate: only ENV goes there. A stage FROM an image starts
//! with the image's Env and no ARGs; a stage FROM an earlier stage starts with that stage's whole scope, its ARGs
//! and their values included.
//!
//! Defaults and ENV values are expanded by the caller before they are written: a meta-ARG's with
//! [`BuildArgs::meta_lookup`], a stage's with [`StageScope::lookup`].

use std::collections::{BTreeMap, BTreeSet};

/// The build args that reach RUN without an ARG, and are then left out of history.
pub const PROXY_ARGS: [&str; 10] = [
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "FTP_PROXY",
    "ftp_proxy",
    "NO_PROXY",
    "no_proxy",
    "ALL_PROXY",
    "all_proxy",
];

/// The host's platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformArgs {
    pub os: String,
    pub arch: String,
    pub variant: Option<String>,
}

/// A build's `--build-arg` values, which of them were consumed, and the global scope.
#[derive(Debug, Clone)]
pub struct BuildArgs {
    given: BTreeMap<String, String>,
    consumed: BTreeSet<String>,
    /// The automatic platform args, then the meta-ARGs that have a value.
    global: BTreeMap<String, String>,
}

impl BuildArgs {
    pub fn new(given: BTreeMap<String, String>, platform: &PlatformArgs) -> Self {
        let PlatformArgs { os, arch, variant } = platform;
        let variant = variant.as_deref().unwrap_or("");
        let full = if variant.is_empty() { format!("{os}/{arch}") } else { format!("{os}/{arch}/{variant}") };

        let mut consumed = BTreeSet::new();
        let mut global = BTreeMap::new();
        for side in ["TARGET", "BUILD"] {
            for (suffix, value) in [("PLATFORM", full.as_str()), ("OS", os), ("ARCH", arch), ("VARIANT", variant)] {
                let name = format!("{side}{suffix}");
                // `--build-arg` overrides these without an ARG.
                let value = match given.get(&name) {
                    Some(given) => {
                        consumed.insert(name.clone());
                        given.clone()
                    }
                    None => value.to_string(),
                };
                global.insert(name, value);
            }
        }
        BuildArgs { given, consumed, global }
    }

    /// The `--build-arg` value for a declared ARG, which consumes it.
    fn consume(&mut self, name: &str) -> Option<String> {
        let value = self.given.get(name)?.clone();
        self.consumed.insert(name.to_string());
        Some(value)
    }

    /// An ARG before FROM. `default` is already expanded.
    pub fn declare_meta(&mut self, name: &str, default: Option<String>) {
        if let Some(value) = self.consume(name).or(default) {
            self.global.insert(name.to_string(), value);
        }
    }

    /// The scope that FROM lines are expanded in.
    pub fn meta_lookup(&self, name: &str) -> Option<String> {
        self.global.get(name).cloned()
    }

    /// The `--build-arg` names that no ARG declared, sorted. Proxy args are never listed.
    pub fn unconsumed(&self) -> Vec<String> {
        let unused = |name: &&String| !self.consumed.contains(*name) && !PROXY_ARGS.contains(&name.as_str());
        self.given.keys().filter(unused).cloned().collect()
    }
}

/// A stage's state env and the ARGs it has declared.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StageScope {
    /// The base's Env, then what ENV and ARG wrote. A name written again keeps its place.
    env: Vec<(String, String)>,
    /// The declared ARG names, each once, in order.
    declared: Vec<String>,
}

impl StageScope {
    /// A stage FROM an image, whose config Env (`K=V` entries) this takes; `&[]` for `scratch`.
    pub fn from_image(env: &[String]) -> Self {
        let mut scope = StageScope::default();
        for entry in env {
            let (name, value) = entry.split_once('=').unwrap_or((entry, ""));
            scope.set_env(name, value);
        }
        scope
    }

    /// A stage FROM an earlier stage: it inherits that stage's state env and ARGs, as BuildKit does.
    pub fn from_stage(parent: &StageScope) -> Self {
        parent.clone()
    }

    /// `ENV name=value`, with `value` already expanded. The caller also updates the image config's Env.
    pub fn set_env(&mut self, name: &str, value: &str) {
        match self.env.iter_mut().find(|(n, _)| n == name) {
            Some((_, old)) => *old = value.to_string(),
            None => self.env.push((name.to_string(), value.to_string())),
        }
    }

    /// `ARG name[=default]` inside a stage, with `default` already expanded. The value (a `--build-arg`, else the
    /// default, else the meta-ARG's) is written to the state env; with no value, the state env is left alone.
    pub fn declare(&mut self, args: &mut BuildArgs, name: &str, default: Option<String>) {
        if let Some(value) = args.consume(name).or(default).or_else(|| args.meta_lookup(name)) {
            self.set_env(name, &value);
        }
        if !self.declared.iter().any(|n| n == name) {
            self.declared.push(name.to_string());
        }
    }

    /// A name's value in the state env.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.env.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    /// The scope a stage's instructions are expanded in, for [`crate::expand`].
    pub fn lookup(&self, name: &str) -> Option<String> {
        self.get(name).map(str::to_string)
    }

    /// RUN's whole environment, before `finalize_env`: the state env, then the proxy args given with
    /// `--build-arg` that it doesn't hold.
    pub fn run_env(&self, args: &BuildArgs) -> Vec<String> {
        let mut out: Vec<String> = self.env.iter().map(|(name, value)| format!("{name}={value}")).collect();
        for name in PROXY_ARGS {
            if let Some(value) = args.given.get(name)
                && self.get(name).is_none()
            {
                out.push(format!("{name}={value}"));
            }
        }
        out
    }

    /// `|2 A=1 B=`, which starts a RUN's history entry (BuildKit's `runCommandString`): every declared ARG, sorted
    /// by name, with its value in the state env (an ENV's if one wrote later) or empty. Undeclared proxy args are
    /// left out.
    pub fn history_prefix(&self) -> Option<String> {
        let mut names: Vec<&String> = self.declared.iter().collect();
        names.sort();
        let args: Vec<String> =
            names.iter().map(|name| format!("{name}={}", self.get(name).unwrap_or_default())).collect();
        (!args.is_empty()).then(|| format!("|{} {}", args.len(), args.join(" ")))
    }
}

#[cfg(test)]
mod tests;
