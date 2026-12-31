//! The build driver: the plan of a build, checked before the stream starts, and its
//! execution, stage by stage.
use std::collections::BTreeMap;
use std::path::PathBuf;

use tokio::sync::{OwnedRwLockReadGuard, mpsc};
use tug_api::ApiError;
use tug_api::build::{BuildEvent, BuildRequest};
use tug_api::container::{EventType, NetworkSetting};
use tug_api::image::PullProgress;
use tug_dockerfile::args::{BuildArgs, PlatformArgs};
use tug_dockerfile::{CmdLine, Dockerfile, Instruction, Kind, expand};
use tug_image::{BuiltImage, Digest, ImageError, Platform, Reference};

use super::BuildDir;
use super::copy::{self, CopyKind};
use super::run::{self, RunError, RunStep};
use super::state::{EvalCtx, StageState};
use super::stepfs::StepFs;
use crate::container::config::now_ns;
use crate::daemon::{AppState, Daemon};
use crate::logs;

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

/// The repository part of `tag` if it has upper case letters, split as distribution's
/// `ParseNormalizedNamed` (`splitDockerDomain`) does: a first component with upper case is a
/// registry host, and a single-component Docker Hub name gets `library/`, as in Docker's text.
fn uppercase_repository(tag: &str) -> Option<String> {
    let (domain, rest) = match tag.split_once('/') {
        Some((first, rest)) if first.contains(['.', ':']) || first == "localhost" || first.to_lowercase() != first => {
            (Some(first), rest)
        }
        _ => (None, tag),
    };
    let repo = rest.split_once(':').map_or(rest, |(r, _)| r);
    let hub = matches!(domain, None | Some("docker.io" | "index.docker.io"));
    let repo = if hub && !repo.contains('/') { format!("library/{repo}") } else { repo.to_string() };
    (repo.to_lowercase() != repo).then_some(repo)
}

/// Run `plan`: every stage up to the target, step by step, then record the target's final
/// state as an image tagged with `plan.tags`. Returns the image ID.
///
/// Must be driven to completion: it never drops work that holds the image gate, a lease or a
/// blocking task. It cancels when `out` closes: that is checked before each step and the final
/// record (a RUN checks it while it runs), and a cancelled build records nothing.
pub async fn execute(
    d: &AppState,
    dir: &BuildDir,
    plan: Plan,
    args: BTreeMap<String, String>,
    out: mpsc::Sender<BuildEvent>,
) -> Result<Digest, RunError> {
    let state = build(d, dir, &plan, args, &out).await?;
    record(d, &state, &plan.tags, &out).await
}

/// Every stage up to the target; the target's final state.
pub(crate) async fn build(
    d: &AppState,
    dir: &BuildDir,
    plan: &Plan,
    args: BTreeMap<String, String>,
    out: &mpsc::Sender<BuildEvent>,
) -> Result<StageState, RunError> {
    let host = Platform::host();
    let platform = PlatformArgs { os: host.os.clone(), arch: host.architecture.clone(), variant: host.variant.clone() };
    let mut b = Builder {
        d,
        dir,
        out,
        network: plan.network,
        escape: plan.file.escape,
        total: plan.total_steps,
        step: 0,
        args: BuildArgs::new(args, &platform),
        names: plan.file.stages.iter().map(|s| s.name.clone()).collect(),
    };
    for w in &plan.file.warnings {
        b.warn(w.clone()).await;
    }
    for i in &plan.file.meta_args {
        b.begin(i).await?;
        b.meta_arg(i)?;
    }
    let mut built: Vec<StageState> = Vec::with_capacity(plan.target + 1);
    for stage in &plan.file.stages[..=plan.target] {
        b.begin(&stage.from).await?;
        let mut state = b.from(&stage.from, &built).await?;
        state.name = stage.name.clone();
        for i in &stage.instructions {
            b.begin(i).await?;
            b.instruction(&mut state, i, &built).await?;
            b.status(format!(" ---> {}\n", state.id.short())).await;
        }
        built.push(state);
    }
    let unused = b.args.unconsumed();
    if !unused.is_empty() {
        b.warn(format!("One or more build-args [{}] were not consumed", unused.join(" "))).await;
    }
    built.pop().ok_or_else(|| RunError::new("dockerfile contains no stages to build"))
}

/// Store `state` as an image tagged `tags`, under the image gate: its config blob (the stage's
/// own bytes, so a base removed mid-build is stored again), then the index entry. Then the
/// tag events and the `Successfully` lines.
pub(crate) async fn record(
    d: &AppState,
    state: &StageState,
    tags: &[Reference],
    out: &mpsc::Sender<BuildEvent>,
) -> Result<Digest, RunError> {
    if out.is_closed() {
        return Err(RunError::cancelled());
    }
    let gate = d.image_gate.clone().read_owned().await;
    let store = d.store.clone();
    let canonical: Vec<String> = tags.iter().map(|t| t.to_string()).collect();
    let (bytes, id, chain_ids, created) =
        (state.bytes.clone(), state.id.clone(), state.chain_ids.clone(), state.config.created.clone());
    tokio::task::spawn_blocking(move || {
        // Held until the image is in the index, so a gc can't take the blob first.
        let _gate = gate;
        let stored = store.put_blob(&bytes)?;
        if stored != id {
            return Err(ApiError::internal(format!("the image config {stored} doesn't match the state {id}")));
        }
        let mut size = 0;
        for chain in &chain_ids {
            size += store.layer_meta(chain)?.size;
        }
        store.put_built_image(BuiltImage { config_digest: id, chain_ids, size, created }, &canonical)?;
        Ok(())
    })
    .await
    .map_err(|e| RunError::new(format!("recording the image: {e}")))??;

    let id = state.id.to_string();
    let mut lines = vec![format!("Successfully built {}\n", state.id.short())];
    for tag in tags {
        let name = tag.familiar();
        d.events.emit(EventType::Image, "tag", &id, BTreeMap::from([("name".to_string(), name.clone())]));
        lines.push(format!("Successfully tagged {name}\n"));
    }
    for text in lines {
        let _ = out.send(BuildEvent::Status { text }).await;
    }
    Ok(state.id.clone())
}

/// One build's progress through its steps.
struct Builder<'a> {
    d: &'a AppState,
    dir: &'a BuildDir,
    out: &'a mpsc::Sender<BuildEvent>,
    network: NetworkSetting,
    escape: char,
    /// The `N` of `Step i/N`.
    total: usize,
    /// The last step printed.
    step: usize,
    args: BuildArgs,
    /// Every stage's name, for `COPY --from`.
    names: Vec<Option<String>>,
}

impl Builder<'_> {
    async fn status(&self, text: String) {
        // A client that has gone is noticed before the next step.
        let _ = self.out.send(BuildEvent::Status { text }).await;
    }

    async fn warn(&self, message: String) {
        let _ = self.out.send(BuildEvent::Warning { message }).await;
    }

    /// Start a step: cancel if the client has gone, else print `Step i/N : <text>`.
    async fn begin(&mut self, i: &Instruction) -> Result<(), RunError> {
        if self.out.is_closed() {
            return Err(RunError::cancelled());
        }
        self.step += 1;
        self.status(format!("Step {}/{} : {}\n", self.step, self.total, i.text)).await;
        Ok(())
    }

    /// A meta-ARG: its defaults are expanded in the global scope, which it then extends.
    fn meta_arg(&mut self, i: &Instruction) -> Result<(), RunError> {
        let Kind::Arg(decls) = &i.kind else {
            return Err(RunError::new(format!("{} is not an ARG", i.text)));
        };
        for (name, default) in decls {
            let default = match default {
                Some(raw) => {
                    let args = &self.args;
                    Some(expand::word(raw, self.escape, &|n| args.meta_lookup(n)).map_err(RunError::new)?)
                }
                None => None,
            };
            self.args.declare_meta(name, default);
        }
        Ok(())
    }

    /// A stage's FROM: an earlier stage, `scratch`, or an image (pulled if missing). Prints the
    /// base's ID, except for `scratch`, and warns about the base's ONBUILD triggers.
    async fn from(&mut self, i: &Instruction, built: &[StageState]) -> Result<StageState, RunError> {
        let Kind::From { image: raw, platform, .. } = &i.kind else {
            return Err(RunError::new(format!("{} is not a FROM", i.text)));
        };
        let (image, platform) = {
            let args = &self.args;
            let lookup = |n: &str| args.meta_lookup(n);
            let image = expand::word(raw, self.escape, &lookup).map_err(RunError::new)?;
            let platform = platform.as_deref().map(|p| expand::word(p, self.escape, &lookup)).transpose();
            (image, platform.map_err(RunError::new)?)
        };
        if let Some(p) = platform.filter(|p| !p.is_empty()) {
            check_platform(&p, &Platform::host())?;
        }
        if image.is_empty() {
            return Err(RunError::new(format!("base name ({raw}) should not be blank")));
        }
        let parent = built.iter().find(|s| s.name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(&image)));
        let state = match parent {
            Some(parent) => StageState::from_stage(parent),
            None if image.eq_ignore_ascii_case("scratch") => StageState::scratch(&Platform::host())
                .map_err(|e| RunError::new(format!("the scratch image config: {e}")))?,
            None => self.base_image(&image).await?,
        };
        if parent.is_some() || !image.eq_ignore_ascii_case("scratch") {
            self.status(format!(" ---> {}\n", state.id.short())).await;
        }
        if !state.base_on_build.is_empty() {
            let n = state.base_on_build.len();
            self.warn(format!("{image} has {n} ONBUILD triggers; tug does not run them yet")).await;
        }
        Ok(state)
    }

    async fn base_image(&self, name: &str) -> Result<StageState, RunError> {
        resolve_image(self.d, &self.dir.id, self.out, name).await
    }

    /// One instruction of a stage, after its FROM: a new state, one history entry more.
    async fn instruction(
        &mut self,
        state: &mut StageState,
        i: &Instruction,
        built: &[StageState],
    ) -> Result<(), RunError> {
        match &i.kind {
            Kind::Run(cmd) => return self.run(state, i, cmd).await,
            Kind::Copy(args) => {
                return copy::copy_step(
                    self.d,
                    self.dir,
                    state,
                    args,
                    CopyKind::Copy,
                    built,
                    &self.names,
                    self.escape,
                    self.out,
                )
                .await;
            }
            Kind::Add(args) => {
                return copy::copy_step(
                    self.d,
                    self.dir,
                    state,
                    args,
                    CopyKind::Add,
                    built,
                    &self.names,
                    self.escape,
                    self.out,
                )
                .await;
            }
            Kind::From { .. } => return Err(RunError::new(format!("{} is not a stage instruction", i.text))),
            _ => {}
        }
        let mut warnings = Vec::new();
        let created_by = {
            let mut ctx = EvalCtx { args: &mut self.args, escape: self.escape, warnings: &mut warnings };
            state.apply_metadata(i, &mut ctx).map_err(RunError::new)
        };
        for w in warnings {
            self.warn(w).await;
        }
        let created_by = created_by?;
        if let Kind::Workdir(_) = i.kind {
            // The directory, as its own layer (none if it was there already).
            let empty = copy::workdir_step(self.d, self.dir, state).await?;
            return finish(state, created_by, empty);
        }
        finish(state, created_by, true)
    }

    /// A RUN: its own overlay over the stage's layers, the container, then the commit of the
    /// upper (no layer if it is empty).
    async fn run(&mut self, state: &mut StageState, i: &Instruction, cmd: &CmdLine) -> Result<(), RunError> {
        let created_by = state.created_by(i, "");
        let argv = state.run_args(cmd);
        let cwd = state.config.config.working_dir.clone().filter(|w| !w.is_empty()).unwrap_or_else(|| "/".into());
        let step = RunStep {
            display: argv.join(" "),
            args: argv,
            env: state.scope.run_env(&self.args),
            user: state.config.config.user.clone().unwrap_or_default(),
            cwd: cwd.clone(),
            // `plan` resolved default and bridge with `network.default_setting()`.
            network: self.network,
        };
        let lowers: Vec<PathBuf> = state.chain_ids.iter().rev().map(|c| self.d.store.layer_dir(c)).collect();
        let dir = self.dir.clone();
        let fs = tokio::task::spawn_blocking(move || StepFs::mount_for_run(&dir, &lowers, &cwd))
            .await
            .map_err(|e| RunError::new(format!("mounting the step filesystem: {e}")))??;
        if let Err(e) = run::run(self.d, self.dir, &fs, step, self.out).await {
            // Unmounted lazily; the dirs go with the next step or the build's cleanup.
            let _ = tokio::task::spawn_blocking(move || drop(fs)).await;
            return Err(e);
        }
        let diff_id = fs.commit(self.d, &self.dir.id, state).await?;
        let empty = diff_id.is_none();
        if let Some(diff_id) = diff_id {
            state.push_layer(diff_id);
        }
        finish(state, created_by, empty)
    }
}

/// The image `name`, pulled if the store doesn't have it, with its layers leased to the
/// build `build`. Holds the image gate (shared) from the lookup until the lease is taken.
pub(super) async fn resolve_image(
    d: &AppState,
    build: &str,
    out: &mpsc::Sender<BuildEvent>,
    name: &str,
) -> Result<StageState, RunError> {
    let gate = d.image_gate.clone().read_owned().await;
    let (gate, found) = lookup(d, build, gate, name).await?;
    let found = match found {
        Some(found) => found,
        None => {
            let reference = Reference::parse(name).map_err(|e| RunError::new(e.to_string()))?;
            pull(d, out, &reference).await?;
            let (_gate, found) = lookup(d, build, gate, &reference.to_string()).await?;
            found.ok_or_else(|| RunError::new(format!("no such image: {name}")))?
        }
    };
    let (id, raw, chain_ids) = found;
    StageState::from_image(id.clone(), raw, chain_ids)
        .map_err(|e| RunError::new(format!("image {id} has an invalid config: {e}")))
}

/// Look `name` up in the store and, if it is there, read its config and lease its layers.
/// Blocking work, with the gate moved in and handed back.
async fn lookup(
    d: &AppState,
    build: &str,
    gate: OwnedRwLockReadGuard<()>,
    name: &str,
) -> Result<(OwnedRwLockReadGuard<()>, Found), RunError> {
    let (d, build, name) = (d.clone(), build.to_string(), name.to_string());
    let (gate, found) = tokio::task::spawn_blocking(move || {
        let found = (|| {
            let image = match d.store.get_image(&name) {
                Ok(image) => image,
                Err(ImageError::NotFound(_)) => return Ok(None),
                Err(e) => return Err(ApiError::from(e)),
            };
            let raw = d.store.get_blob(&image.id).map_err(ApiError::from)?;
            d.build_leases.hold(&gate, &build, image.chain_ids.iter().cloned());
            Ok(Some((image.id, raw, image.chain_ids)))
        })();
        (gate, found)
    })
    .await
    .map_err(|e| RunError::new(format!("looking up the base image: {e}")))?;
    Ok((gate, found?))
}

/// Pull `reference`, its progress as `Status` lines in `tug pull`'s shape. The caller holds
/// the image gate.
async fn pull(d: &AppState, out: &mpsc::Sender<BuildEvent>, reference: &Reference) -> Result<(), RunError> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let out = out.clone();
    let familiar = reference.familiar();
    let forward = tokio::spawn(async move {
        let (mut manifest, mut downloaded) = (None, false);
        while let Some(p) = rx.recv().await {
            let text = match p {
                PullProgress::Resolved { reference, manifest_digest, .. } => {
                    manifest = Some(manifest_digest);
                    format!("Pulling from {reference}")
                }
                PullProgress::LayerExists { digest } => format!("{}: Already exists", short_hex(&digest)),
                PullProgress::LayerDownloading { .. } | PullProgress::Error { .. } => continue,
                PullProgress::LayerDone { digest } => {
                    downloaded = true;
                    format!("{}: Pull complete", short_hex(&digest))
                }
                PullProgress::Done { image_id } => {
                    let digest = manifest.take().unwrap_or(image_id);
                    let status = if downloaded { "Downloaded newer image for" } else { "Image is up to date for" };
                    format!("Digest: {digest}\nStatus: {status} {familiar}")
                }
            };
            let _ = out.send(BuildEvent::Status { text: text + "\n" }).await;
        }
    });
    let pulled = d.puller.pull(reference, &tx).await;
    drop(tx);
    let _ = forward.await;
    let rec = pulled.map_err(|e| RunError::new(e.to_string()))?;
    d.events.emit(
        EventType::Image,
        "pull",
        &rec.config_digest.to_string(),
        BTreeMap::from([("name".to_string(), reference.familiar())]),
    );
    Ok(())
}

/// What `lookup` finds: the image ID, its config blob and its chain IDs.
type Found = Option<(Digest, Vec<u8>, Vec<Digest>)>;

/// The end of every step: its history entry, then the new config, bytes and ID, all with the
/// same `created`.
pub(super) fn finish(state: &mut StageState, created_by: String, empty_layer: bool) -> Result<(), RunError> {
    let created = logs::rfc3339_nanos(now_ns());
    state.push_history(&created, created_by, empty_layer);
    state.finish_step(&created).map_err(|e| RunError::new(format!("serializing the image config: {e}")))?;
    Ok(())
}

/// `FROM --platform=<p>`: only the host's platform; a missing variant matches any.
fn check_platform(p: &str, host: &Platform) -> Result<(), RunError> {
    let mut parts = p.split('/');
    let (os, arch, variant) = (parts.next(), parts.next(), parts.next());
    let matches = parts.next().is_none()
        && os == Some(host.os.as_str())
        && arch == Some(host.architecture.as_str())
        && variant.is_none_or(|v| host.variant.as_deref() == Some(v));
    if matches {
        return Ok(());
    }
    let host = match &host.variant {
        Some(v) => format!("{}/{}/{v}", host.os, host.architecture),
        None => format!("{}/{}", host.os, host.architecture),
    };
    Err(RunError::new(format!("FROM --platform={p}: tug builds only for {host}")))
}

/// The first 12 hex of `sha256:<hex>`, as `tug pull` prints layer digests.
fn short_hex(digest: &str) -> &str {
    let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
    hex.get(..12).unwrap_or(hex)
}

#[cfg(test)]
mod tests;
