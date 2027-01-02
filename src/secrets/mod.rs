//! Secret store and shared redaction helpers.
//!
//! Public metadata (generation manifests, candidate pools, logs and runtime
//! snapshots) must never carry raw upstream URLs or request headers. Raw
//! values live in [`SecretStore`] and are resolved in memory by
//! `Catalog::load` (or expanded into legacy compatibility outputs at mirror
//! time).

pub mod redact;
pub mod store;

pub use redact::{
    REDACTED, display_url, opaque_url_token, redact_headers, redact_json, redact_text,
    redact_values, source_fingerprint, url_hash,
};
pub use store::{
    SECRET_STORE_FILENAME, SECRET_STORE_SCHEMA, SecretEntry, SecretPayload, SecretStore,
    SecretStoreDocument, SecretStoreMeta, write_restricted_atomic,
};
