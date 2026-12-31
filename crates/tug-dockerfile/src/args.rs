//! ARG scoping, as Docker does it.
//!
//! An ARG before the first FROM (a meta-ARG) is visible to FROM lines, and in a stage only after `ARG NAME`
//! declares it again. In a stage, `--build-arg` beats the ARG's default, which beats the meta-ARG, and ENV beats
//! them all. Defaults are expanded by the caller before they are declared: a meta-ARG's with
//! [`BuildArgs::meta_lookup`], a stage's with [`lookup_env_then_args`].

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

    pub fn new_stage(&self) -> StageScope {
        StageScope::default()
    }

    /// The `--build-arg` names that no ARG declared, sorted. Proxy args are never listed.
    pub fn unconsumed(&self) -> Vec<String> {
        let unused = |name: &&String| !self.consumed.contains(*name) && !PROXY_ARGS.contains(&name.as_str());
        self.given.keys().filter(unused).cloned().collect()
    }
}

/// The ARGs a stage has declared, in order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StageScope {
    declared: Vec<(String, Option<String>)>,
}

impl StageScope {
    /// `ARG name[=default]` inside a stage. `default` is already expanded. Declaring a name again without any
    /// value keeps the one it had.
    pub fn declare(&mut self, args: &mut BuildArgs, name: &str, default: Option<String>) {
        let value = args.consume(name).or(default).or_else(|| args.meta_lookup(name));
        match self.declared.iter_mut().find(|(n, _)| n == name) {
            Some((_, old)) => *old = value.or(old.take()),
            None => self.declared.push((name.to_string(), value)),
        }
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.declared.iter().find(|(n, _)| n == name)?.1.as_deref()
    }

    /// The declared ARGs that have a value and that `env` doesn't shadow.
    fn visible<'a>(&'a self, env: &'a [String]) -> impl Iterator<Item = (&'a str, &'a str)> {
        self.declared
            .iter()
            .filter_map(|(name, value)| Some((name.as_str(), value.as_deref()?)))
            .filter(|(name, _)| env_value(env, name).is_none())
    }

    /// What RUN gets on top of `env`: the ARGs, and the proxy args given without an ARG.
    pub fn run_env(&self, args: &BuildArgs, env: &[String]) -> Vec<String> {
        let mut out: Vec<String> = self.visible(env).map(|(name, value)| format!("{name}={value}")).collect();
        for name in PROXY_ARGS {
            if let Some(value) = args.given.get(name)
                && self.get(name).is_none()
                && env_value(env, name).is_none()
            {
                out.push(format!("{name}={value}"));
            }
        }
        out
    }

    /// `|2 A=1 B=2`, which starts a RUN's history entry. Proxy args appear only if declared.
    pub fn history_prefix(&self, env: &[String]) -> Option<String> {
        let args: Vec<String> = self.visible(env).map(|(name, value)| format!("{name}={value}")).collect();
        (!args.is_empty()).then(|| format!("|{} {}", args.len(), args.join(" ")))
    }
}

fn env_value<'a>(env: &'a [String], name: &str) -> Option<&'a str> {
    env.iter().find_map(|entry| entry.strip_prefix(name)?.strip_prefix('='))
}

/// The scope a stage's instructions are expanded in: ENV (as `K=V`), then ARG.
pub fn lookup_env_then_args<'a>(env: &'a [String], scope: &'a StageScope) -> impl Fn(&str) -> Option<String> + 'a {
    move |name| env_value(env, name).or_else(|| scope.get(name)).map(str::to_string)
}

#[cfg(test)]
mod tests;
