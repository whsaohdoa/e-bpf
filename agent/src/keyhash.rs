//! `key_hash`: re-export of the contract implementation that now lives in the
//! `probe` crate (`probe::keyhash`).
//!
//! The digest is computed where the samples are produced, so the sample and its
//! aggregate row cannot disagree; `agent` is downstream of `probe`, hence the
//! one-way re-export here instead of a second implementation. Layout,
//! preconditions and the contract vectors are documented and tested in
//! `probe/src/keyhash.rs`.

pub use probe::keyhash::{MAGIC, key_hash, key_hash_hex, key_hash_input};
