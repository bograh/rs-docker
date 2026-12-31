//! The filesystems of build steps: one overlay per step over the stage's layers, whose upper
//! dir becomes the step's layer, and the read-only view of a `COPY --from` source.
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::path::{Path, PathBuf};

use tug_api::ApiError;
use tug_image::{Digest, LayerMeta, layer};
use tug_runtime::overlay;

use super::state::{StageState, next_chain};
use super::{BuildDir, SRC, STEP, fsops, make_dir, unmount_and_remove};
use crate::daemon::AppState;

/// Mount points the runtime creates in a rootfs when they are missing, with whether each is a
/// directory. The init layer makes them first, so they never reach a RUN's upper.
pub const RUNTIME_PATHS: [(&str, bool); 6] = [
    ("/proc", true),
    ("/sys", true),
    ("/dev", true),
    ("/etc/hostname", false),
    ("/etc/hosts", false),
    ("/etc/resolv.conf", false),
];

fn internal(what: &str, e: impl std::fmt::Display) -> ApiError {
    ApiError::internal(format!("{what}: {e}"))
}

/// `lowers`, or the build's empty dir for a stage without layers.
fn lowers_or_empty(dir: &BuildDir, lowers: &[PathBuf]) -> Vec<PathBuf> {
    if lowers.is_empty() { vec![dir.empty()] } else { lowers.to_vec() }
}

/// Unmount whatever an earlier user left under `path`, remove it, and make it again, 0700.
fn fresh_dir(path: &Path) -> Result<(), ApiError> {
    unmount_and_remove(path, overlay::unmount_sync)
        .map_err(|e| internal(&format!("clearing {}", path.display()), e))?;
    make_dir(path, 0o700).map_err(|e| internal(&format!("creating {}", path.display()), e))
}

/// Mount a build overlay of `lowers` at `<base>/merged`, with `<base>/upper` (0755: it becomes
/// the root directory) and `<base>/work`. `<base>` must exist and be empty.
fn mount_at(base: &Path, upper: &str, work: &str, merged: &str, lowers: &[PathBuf]) -> Result<(), ApiError> {
    let (upper, work, merged) = (base.join(upper), base.join(work), base.join(merged));
    for (p, mode) in [(&upper, 0o755), (&work, 0o700), (&merged, 0o700)] {
        make_dir(p, mode).map_err(|e| internal(&format!("creating {}", p.display()), e))?;
    }
    overlay::mount_overlay_with(lowers, &upper, &work, &merged, overlay::BUILD_OPTIONS)
        .map_err(|e| internal("mounting the step filesystem", e))
}

/// The overlay of one filesystem step at `<build>/step/merged`. Dropping it without `commit`
/// lazily unmounts it; the dirs go with the next step or the build's cleanup.
#[derive(Debug)]
pub struct StepFs {
    merged: PathBuf,
    upper: PathBuf,
    mounted: bool,
}

impl StepFs {
    fn new(step: &Path) -> Self {
        Self { merged: step.join("merged"), upper: step.join("upper"), mounted: true }
    }

    /// Mount a fresh step overlay over `lowers_top_first` (the stage's layer dirs, or the
    /// build's empty dir when there are none). Blocking.
    pub fn mount(dir: &BuildDir, lowers_top_first: &[PathBuf]) -> Result<Self, ApiError> {
        let step = dir.path.join(STEP);
        fresh_dir(&step)?;
        mount_at(&step, "upper", "work", "merged", &lowers_or_empty(dir, lowers_top_first))?;
        Ok(Self::new(&step))
    }

    /// `mount` for a RUN whose working directory is `cwd`: first an init layer, holding the
    /// mount points the runtime needs (`RUNTIME_PATHS` and `cwd`) that the image lacks, which
    /// becomes the topmost lower. The runtime then creates nothing in the upper. Blocking.
    pub fn mount_for_run(dir: &BuildDir, lowers: &[PathBuf], cwd: &str) -> Result<Self, ApiError> {
        let step = dir.path.join(STEP);
        fresh_dir(&step)?;
        let lowers = lowers_or_empty(dir, lowers);
        mount_at(&step, "init", "init-work", "init-merged", &lowers)?;
        let init_merged = step.join("init-merged");
        let made = (|| {
            let root = fsops::open_root(&init_merged)?;
            let mut paths = RUNTIME_PATHS.to_vec();
            paths.push((cwd, true));
            fsops::ensure_runtime_paths(root.as_fd(), &paths)
        })();
        // Synchronous: the init dir is read next.
        let unmounted = overlay::unmount_sync(&init_merged);
        made.map_err(|e| internal("preparing the RUN's mount points", e))?;
        unmounted.map_err(|e| internal("unmounting the init layer", e))?;
        let init = step.join("init");
        layer::sanitize(&init).map_err(|e| internal("sanitizing the init layer", e))?;

        let mut run_lowers = Vec::with_capacity(lowers.len() + 1);
        run_lowers.push(init);
        run_lowers.extend(lowers);
        mount_at(&step, "upper", "work", "merged", &run_lowers)?;
        Ok(Self::new(&step))
    }

    /// The step's root filesystem.
    pub fn merged(&self) -> &Path {
        &self.merged
    }

    /// Unmount and turn the upper into a layer.
    ///
    /// `Ok(None)`: the upper is empty, so the step makes no layer. `Ok(Some(diff_id))`: committed as
    /// `next_chain(state's last chain, diff_id)`, which the caller then records with `state.push_layer(diff_id)`.
    /// `unmount_sync`, sanitize, `diff_id` and `syncfs` run on a blocking thread before the gate is taken.
    /// The gate is then held (owned, moved into the blocking commit) until the layer is in the
    /// store, even if this future is dropped, so a `gc` never sees a half-committed layer.
    ///
    /// The parent chain comes from `state.chain_ids.last()`: the caller must have mounted this
    /// step over exactly `state`'s layers (topmost being that chain), or the layer is recorded
    /// on the wrong parent.
    pub async fn commit(mut self, d: &AppState, build: &str, state: &StageState) -> Result<Option<Digest>, ApiError> {
        self.mounted = false;
        let (merged, upper) = (self.merged.clone(), self.upper.clone());
        let prepared = tokio::task::spawn_blocking(move || prepare_upper(&merged, &upper))
            .await
            .map_err(|e| internal("committing the step", e))??;
        let Some(info) = prepared else { return Ok(None) };

        let parent = state.chain_ids.last().cloned();
        let chain_id = next_chain(parent.as_ref(), &info.diff_id);
        let meta =
            LayerMeta { chain_id: chain_id.clone(), diff_id: info.diff_id.clone(), parent, size: info.file_bytes };
        let gate = d.image_gate.clone().read_owned().await;
        d.build_leases.hold(&gate, build, [chain_id]);
        let (store, upper) = (d.store.clone(), self.upper.clone());
        tokio::task::spawn_blocking(move || {
            // Released only once the commit is done, whatever happens to this future.
            let _gate = gate;
            // `prepare_upper` already flushed the upper's filesystem.
            store.commit_layer_synced(&upper, &meta)
        })
        .await
        .map_err(|e| internal("committing the step", e))?
        .map_err(ApiError::from)?;
        Ok(Some(info.diff_id))
    }
}

/// `commit`'s blocking part: unmount, sanitize, and, unless the upper is empty, hash it and
/// flush it to disk.
fn prepare_upper(merged: &Path, upper: &Path) -> Result<Option<layer::DiffInfo>, ApiError> {
    overlay::unmount_sync(merged).map_err(|e| internal("unmounting the step filesystem", e))?;
    layer::sanitize(upper).map_err(|e| internal("sanitizing the step's changes", e))?;
    if layer::is_empty(upper).map_err(|e| internal("reading the step's changes", e))? {
        return Ok(None);
    }
    let info = layer::diff_id(upper).map_err(|e| internal("hashing the step's changes", e))?;
    syncfs(upper).map_err(|e| internal("flushing the step's changes", e))?;
    Ok(Some(info))
}

fn syncfs(path: &Path) -> io::Result<()> {
    let f = File::open(path)?;
    // SAFETY: `f` is an open descriptor for the duration of the call.
    if unsafe { libc::syncfs(f.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl Drop for StepFs {
    fn drop(&mut self) {
        if self.mounted
            && let Err(e) = overlay::unmount(&self.merged)
        {
            tracing::warn!("unmounting {}: {e}", self.merged.display());
        }
    }
}

/// A `COPY --from` source: its layers at `<build>/src/merged`, with a throwaway upper.
#[derive(Debug)]
pub struct SourceFs {
    base: PathBuf,
    merged: PathBuf,
    mounted: bool,
}

impl SourceFs {
    pub fn merged(&self) -> &Path {
        &self.merged
    }

    /// Unmount (synchronously) and remove the source's dirs. Blocking.
    pub fn release(mut self) -> Result<(), ApiError> {
        self.mounted = false;
        // Refuses to remove the dirs while anything is still mounted under them.
        unmount_and_remove(&self.base, overlay::unmount_sync)
            .map_err(|e| internal(&format!("releasing the copy source {}", self.base.display()), e))
    }
}

impl Drop for SourceFs {
    fn drop(&mut self) {
        if self.mounted
            && let Err(e) = overlay::unmount(&self.merged)
        {
            tracing::warn!("unmounting {}: {e}", self.merged.display());
        }
    }
}

/// Mount `lowers` (topmost first; the empty dir when there are none) at `<build>/src/merged`.
/// Blocking.
pub fn mount_source(dir: &BuildDir, lowers: &[PathBuf]) -> Result<SourceFs, ApiError> {
    let base = dir.path.join(SRC);
    fresh_dir(&base)?;
    mount_at(&base, "upper", "work", "merged", &lowers_or_empty(dir, lowers))?;
    Ok(SourceFs { merged: base.join("merged"), base, mounted: true })
}
