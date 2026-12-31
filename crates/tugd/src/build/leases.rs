//! Layer leases of running builds: the chain IDs a build uses (its bases) or has committed,
//! which `gc` must keep until the build ends.
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};

use tokio::sync::OwnedRwLockReadGuard;
use tug_image::Digest;

#[derive(Debug, Default)]
pub struct Leases {
    by_build: Mutex<HashMap<String, HashSet<Digest>>>,
}

impl Leases {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, HashSet<Digest>>> {
        // Every update is a single insert or remove, so a poisoned map is still consistent.
        self.by_build.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Add `chains` to `build`'s lease. Only under `image_gate` (shared), so a `gc`, which
    /// runs under the exclusive gate, sees either none of the layers or the lease too.
    pub fn hold(&self, _gate: &OwnedRwLockReadGuard<()>, build: &str, chains: impl IntoIterator<Item = Digest>) {
        self.lock().entry(build.to_string()).or_default().extend(chains);
    }

    /// Drop `build`'s lease.
    pub fn release(&self, build: &str) {
        self.lock().remove(build);
    }

    /// Every leased chain ID, of all builds.
    pub fn chains(&self) -> HashSet<Digest> {
        self.lock().values().flat_map(|s| s.iter().cloned()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::call;
    use crate::daemon::Daemon;
    use axum::http::{Method, StatusCode};
    use tokio::sync::RwLock;
    use tug_image::{ImageRecord, LayerMeta, Store};

    fn d(s: &str) -> Digest {
        Digest::of(s.as_bytes())
    }

    #[tokio::test]
    async fn hold_release_and_chains() {
        let gate = std::sync::Arc::new(RwLock::new(()));
        let leases = Leases::default();
        assert!(leases.chains().is_empty());
        {
            let g = gate.clone().read_owned().await;
            leases.hold(&g, "a", [d("1"), d("2")]);
            leases.hold(&g, "a", [d("2"), d("3")]);
            leases.hold(&g, "b", [d("3"), d("4")]);
        }
        assert_eq!(leases.chains(), HashSet::from([d("1"), d("2"), d("3"), d("4")]));
        leases.release("a");
        assert_eq!(leases.chains(), HashSet::from([d("3"), d("4")]));
        leases.release("a");
        leases.release("b");
        assert!(leases.chains().is_empty());
    }

    /// A committed layer, as a build or a pull leaves it.
    fn layer(store: &Store, name: &str) -> Digest {
        let staged = store.temp_dir().unwrap().keep();
        std::fs::write(staged.join("f"), name).unwrap();
        let chain_id = d(name);
        let meta = LayerMeta { chain_id: chain_id.clone(), diff_id: chain_id.clone(), parent: None, size: 1 };
        store.commit_layer(&staged, &meta).unwrap();
        assert!(store.has_layer(&chain_id));
        chain_id
    }

    fn image(store: &Store, reference: &str, chain: &Digest) {
        let config_digest = store.put_blob(format!("config {reference}").as_bytes()).unwrap();
        let manifest_digest = store.put_blob(format!("manifest {reference}").as_bytes()).unwrap();
        let rec = ImageRecord {
            reference: reference.to_string(),
            manifest_digest,
            config_digest,
            chain_ids: vec![chain.clone()],
            size: 1,
            created: None,
        };
        store.put_image(rec).unwrap();
    }

    #[tokio::test]
    async fn rmi_and_prune_keep_leased_layers() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let base = layer(&state.store, "base");
        let built = layer(&state.store, "built");
        image(&state.store, "docker.io/library/base:1", &base);
        {
            let g = state.image_gate.clone().read_owned().await;
            state.build_leases.hold(&g, "b1", [base.clone(), built.clone()]);
        }
        let in_use = state.in_use_chains();
        assert!(in_use.contains(&base) && in_use.contains(&built), "{in_use:?}");

        // The base image goes mid-build, and a prune runs: both layers stay.
        let (status, body) = call(state.clone(), Method::DELETE, "/v1/images/base:1", None).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert!(state.store.list_images().unwrap().is_empty());
        let (status, body) = call(state.clone(), Method::POST, "/v1/images/prune", None).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert!(state.store.has_layer(&base) && state.store.has_layer(&built));

        // Once the build ends, the next gc collects them.
        state.build_leases.release("b1");
        let (status, body) = call(state.clone(), Method::POST, "/v1/images/prune", None).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert!(!state.store.has_layer(&base) && !state.store.has_layer(&built));
    }
}
