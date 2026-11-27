//! Image distribution and storage for rsd: registry pulls, the on-disk
//! content store, and overlay-ready layer unpacking.
mod chain;
mod digest;
mod error;
pub mod oci;
mod platform;
pub mod registry;
mod reference;
mod store;

pub use chain::chain_ids;
pub use digest::{Digest, Hasher, HashingReader};
pub use error::{ImageError, Result};
pub use platform::Platform;
pub use reference::Reference;
pub use registry::{Credentials, RegistryClient};
pub use store::{GcReport, ImageRecord, LayerMeta, Store};

pub mod unpack;
pub use unpack::{UnpackOptions, WhiteoutKind};

mod pull;
pub use pull::{ProgressTx, PullOptions, Puller};
