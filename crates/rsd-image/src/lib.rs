//! Image distribution and storage for rsd: registry pulls, the on-disk
//! content store, and overlay-ready layer unpacking.
mod digest;
mod error;
mod reference;

pub use digest::{Digest, Hasher, HashingReader};
pub use error::{ImageError, Result};
pub use reference::Reference;
