//! Immutable update generations, atomic pointer commits and forced rollback.
//!
//! Layout under `<output_dir>`:
//!
//! ```text
//! current.json                         JSON pointer (atomic rename)
//! generations/<run_id>/                immutable generation directory
//!   manifest.v1.json                   schema, run_id, checksums, mirror list
//!   result.txt / result.m3u            legacy outputs (secret placeholders)
//!   hls.txt / hls.m3u                  relay URLs only
//!   ipv4/..., ipv6/...                 per-family legacy outputs
//!   data/candidate-pool.v1.json        public, secret-free candidate pool
//!   data/candidate-metadata.json       public codec/resolution metadata
//! ```
//!
//! The pointer is a JSON manifest (not a symlink) so it can be swapped with a
//! single `rename` anywhere. Top-level `result/hls/metadata` files are mirrors
//! written only after the pointer commit (or before the pointer in a forced
//! rollback), and `data/catalog.reload` is always written last.

pub mod manifest;
pub mod store;

pub use manifest::{
    DEFAULT_RETAIN_GENERATIONS, FileChecksum, GENERATION_MANIFEST_SCHEMA,
    GENERATION_POINTER_SCHEMA, GENERATIONS_DIR, GenerationArtifacts, GenerationManifest,
    GenerationPointer, MANIFEST_FILE, MirrorSpec, POINTER_FILE,
};
pub(crate) use store::acquire_update_lock;
pub use store::{
    CommitOutcome, GenerationDraft, GenerationFile, LoadedGeneration, RollbackOutcome,
    commit_generation, generation_dir, generation_secret_refs, load_pointer,
    load_secrets_for_generation, load_secrets_for_generation_with_override, pointer_path,
    read_generation_file, read_required_generation_file, relative_path, repair_mirrors,
    repair_mirrors_with_runtime_dir, resolve_secret_store_path, rollback_to_generation,
    rollback_to_generation_with_runtime_dir, try_load_current, verify_file_bytes,
    verify_generation, write_file_atomic,
};
