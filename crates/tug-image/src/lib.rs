//! Image distribution and storage for tug: registry pulls, the on-disk
//! content store, and overlay-ready layer unpacking.
pub mod auth;
mod chain;
mod digest;
mod error;
pub mod layer;
pub mod oci;
mod platform;
mod reference;
pub mod registry;
mod store;

pub use auth::load_credentials;
pub use chain::chain_ids;
pub use digest::{Digest, Hasher, HashingReader};
pub use error::{ImageError, Result};
pub use oci::History;
pub use platform::Platform;
pub use reference::Reference;
pub use registry::{Credentials, RegistryClient};
pub use store::{BuiltImage, GcReport, Image, ImageRecord, LayerMeta, RemoveOutcome, Store};

pub mod unpack;
pub use unpack::{UnpackOptions, WhiteoutKind};

mod pull;
pub use pull::{ProgressTx, PullOptions, Puller};
