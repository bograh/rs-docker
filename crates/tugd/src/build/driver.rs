//! The build driver: the plan of a build, checked before the stream starts, and its
//! execution, stage by stage.
use std::collections::BTreeMap;

use tokio::sync::mpsc;
use tug_api::ApiError;
use tug_api::build::{BuildEvent, BuildRequest};
use tug_api::container::NetworkSetting;
use tug_dockerfile::Dockerfile;
use tug_image::{Digest, Reference};

use super::BuildDir;
use super::run::RunError;
use crate::daemon::{AppState, Daemon};

/// What a build request asks for, validated: everything behind the 400s.
#[derive(Debug, Clone)]
pub struct Plan {
    pub file: Dockerfile,
    /// The index of the last stage built: `--target`, or the last stage.
    pub target: usize,
    /// The `N` of `Step i/N`: the meta-ARGs, and every instruction (FROM included) of the
    /// stages up to `target`.
    pub total_steps: usize,
    /// Normalized, in the order given.
    pub tags: Vec<Reference>,
    /// The RUN steps' network, resolved.
    pub network: NetworkSetting,
}

/// Check `req`: the Dockerfile parses, the tags, the network and the target. The errors are
/// `invalid`, with Docker's wording.
pub fn plan(d: &Daemon, req: &BuildRequest) -> Result<Plan, ApiError> {
    let file = tug_dockerfile::parse(&req.dockerfile)
        .map_err(|e| ApiError::invalid(if e.line == 0 { e.message.clone() } else { e.to_string() }))?;
    let tags = req.tags.iter().map(|t| parse_tag(t)).collect::<Result<Vec<_>, _>>()?;
    let network = match req.network.as_deref() {
        None | Some("" | "default" | "bridge") => d.network.default_setting(),
        Some("none") => NetworkSetting::None,
        Some(other) => return Err(ApiError::invalid(format!("network mode {other:?} not supported"))),
    };
    if file.stages.is_empty() {
        return Err(ApiError::invalid("dockerfile contains no stages to build"));
    }
    let target = match &req.target {
        Some(t) if !t.is_empty() => file
            .stage_index(t)
            .ok_or_else(|| ApiError::invalid(format!("failed to reach build target {t} in Dockerfile")))?,
        _ => file.stages.len() - 1,
    };
    let total_steps =
        file.meta_args.len() + file.stages[..=target].iter().map(|s| 1 + s.instructions.len()).sum::<usize>();
    Ok(Plan { file, target, total_steps, tags, network })
}

/// `-t`'s value, as the Docker CLI checks it.
fn parse_tag(tag: &str) -> Result<Reference, ApiError> {
    let invalid = |why: String| ApiError::invalid(format!("invalid argument {tag:?} for \"-t, --tag\" flag: {why}"));
    match Reference::parse(tag) {
        Ok(r) if r.digest.is_none() => Ok(r),
        Ok(_) => Err(invalid("invalid reference format".into())),
        Err(_) => Err(invalid(match uppercase_repository(tag) {
            Some(repo) => format!("invalid reference format: repository name ({repo}) must be lowercase"),
            None => "invalid reference format".into(),
        })),
    }
}

/// The repository part of `tag` if it has upper case letters, split as Docker's
/// `ParseNormalizedNamed` does (a first component with upper case is a registry host).
fn uppercase_repository(tag: &str) -> Option<&str> {
    let rest = match tag.split_once('/') {
        Some((first, rest)) if first.contains(['.', ':']) || first == "localhost" || first.to_lowercase() != first => {
            rest
        }
        _ => tag,
    };
    let repo = rest.split_once(':').map_or(rest, |(r, _)| r);
    (repo.to_lowercase() != repo).then_some(repo)
}

/// Run `plan`: Task 10b's driver. Until it lands, every build fails here.
pub async fn execute(
    _d: &AppState,
    _dir: &BuildDir,
    _plan: Plan,
    _args: BTreeMap<String, String>,
    _out: mpsc::Sender<BuildEvent>,
) -> Result<Digest, RunError> {
    Err(RunError::new("not implemented"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(dockerfile: &str) -> BuildRequest {
        BuildRequest { dockerfile: dockerfile.into(), dockerfile_name: "Dockerfile".into(), ..Default::default() }
    }

    fn plan_of(r: &BuildRequest) -> Result<Plan, ApiError> {
        let root = tempfile::tempdir().unwrap();
        plan(&Daemon::for_tests(root.path()), r)
    }

    #[test]
    fn steps_count_meta_args_and_stages_up_to_the_target() {
        let text =
            "ARG A=1\nFROM scratch AS one\nENV X=1\nFROM one AS two\nCMD [\"x\"]\nLABEL a=b\nFROM two\nENV Y=2\n";
        let p = plan_of(&req(text)).unwrap();
        assert_eq!((p.target, p.total_steps), (2, 1 + 2 + 3 + 2));
        let p = plan_of(&BuildRequest { target: Some("ONE".into()), ..req(text) }).unwrap();
        assert_eq!((p.target, p.total_steps), (0, 1 + 2));
    }

    #[test]
    fn tags_are_normalized() {
        let p = plan_of(&BuildRequest { tags: vec!["demo".into(), "ghcr.io/o/r:v1".into()], ..req("FROM scratch") })
            .unwrap();
        let tags: Vec<String> = p.tags.iter().map(|t| t.to_string()).collect();
        assert_eq!(tags, ["docker.io/library/demo:latest", "ghcr.io/o/r:v1"]);
    }

    #[test]
    fn errors_have_dockers_text() {
        let cases = [
            (req("FROM scratch\nFOO bar\n"), "Dockerfile parse error line 2: unknown instruction: FOO"),
            (req(""), "the Dockerfile cannot be empty"),
            (
                BuildRequest { tags: vec!["Bad/UPPER".into()], ..req("FROM scratch") },
                "invalid argument \"Bad/UPPER\" for \"-t, --tag\" flag: invalid reference format: repository name \
                 (UPPER) must be lowercase",
            ),
            (
                BuildRequest { tags: vec!["Upper".into()], ..req("FROM scratch") },
                "invalid argument \"Upper\" for \"-t, --tag\" flag: invalid reference format: repository name \
                 (Upper) must be lowercase",
            ),
            (
                BuildRequest { tags: vec!["a:b:c".into()], ..req("FROM scratch") },
                "invalid argument \"a:b:c\" for \"-t, --tag\" flag: invalid reference format",
            ),
            (
                BuildRequest { tags: vec![format!("a@sha256:{}", "0".repeat(64))], ..req("FROM scratch") },
                &format!(
                    "invalid argument \"a@sha256:{}\" for \"-t, --tag\" flag: invalid reference format",
                    "0".repeat(64)
                ),
            ),
            (
                BuildRequest { network: Some("host".into()), ..req("FROM scratch") },
                "network mode \"host\" not supported",
            ),
            (
                BuildRequest { target: Some("nope".into()), ..req("FROM scratch AS a") },
                "failed to reach build target nope in Dockerfile",
            ),
        ];
        for (r, want) in cases {
            let e = plan_of(&r).unwrap_err();
            assert_eq!(e.code, tug_api::ErrorCode::Invalid, "{want}");
            assert_eq!(e.message, want);
        }
    }

    #[test]
    fn network_settings() {
        let net = |n: Option<&str>| plan_of(&BuildRequest { network: n.map(Into::into), ..req("FROM scratch") });
        // The test daemon's default network is none.
        for n in [None, Some("default"), Some("bridge"), Some("none")] {
            assert_eq!(net(n).unwrap().network, NetworkSetting::None, "{n:?}");
        }
    }
}
