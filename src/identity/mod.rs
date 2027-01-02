//! Channel identity: opaque immutable `channel_id`s, legacy aliases and
//! pending-confirmation records that live independently of update generations.

pub mod ids;
pub mod policy;
pub mod registry;

pub use ids::generate_uuid_v4;
pub use policy::{AMBIGUOUS_LEGACY_POLICY_ENV, AmbiguousLegacyPolicy};
pub use registry::{
    AuditEvent, ChannelObservation, IDENTITY_AUDIT_FILE, IDENTITY_LOCK_FILE,
    IDENTITY_REGISTRY_FILE, IDENTITY_REGISTRY_SCHEMA, IdentityDocument, IdentityPayload,
    IdentityRecord, IdentityRegistry, IdentitySnapshotMeta, PendingConfirmation, PendingKind,
    Tombstone, UpdateIdentityResult, ambiguous_candidate_ids, candidate_id_owners, normalize_alias,
};

use anyhow::Result;

use crate::catalog::Catalog;

/// Builds channel observations from a loaded catalog snapshot.
///
/// This is the migration bridge from the existing `result.txt`/`hls.txt`
/// catalog model to the persistent identity registry. URL hashes are derived
/// from the loaded candidate URLs; the identity registry never stores the raw
/// URL itself.
pub fn observations_from_catalog(catalog: &Catalog) -> Vec<ChannelObservation> {
    let mut observations = Vec::with_capacity(catalog.channels().len());
    for channel in catalog.channels() {
        let mut candidate_ids = Vec::new();
        let mut url_hashes = Vec::new();
        for candidate in &channel.candidates {
            if !candidate_ids.contains(&candidate.id) {
                candidate_ids.push(candidate.id.clone());
            }
            url_hashes.push(crate::secrets::url_hash(&candidate.url));
        }
        observations.push(ChannelObservation::new(
            channel.key.as_str(),
            channel.name.clone(),
            channel.category.clone(),
            channel.name.clone(),
            candidate_ids,
            url_hashes,
        ));
    }
    observations
}

/// Migrates a catalog snapshot into the persistent identity registry of
/// `output_dir`, minting opaque channel ids for unambiguous channels.
pub fn migrate_catalog(
    output_dir: &std::path::Path,
    catalog: &Catalog,
) -> Result<UpdateIdentityResult> {
    let observations = observations_from_catalog(catalog);
    IdentityRegistry::apply_update(output_dir, &observations)
}
