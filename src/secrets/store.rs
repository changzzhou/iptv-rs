//! Restricted candidate secret store.
//!
//! Raw upstream URLs and request headers live here instead of in the
//! generation directory, candidate pool, logs or public APIs. The store lives
//! outside `output/generations` (by default in the runtime directory), is
//! written atomically with mode `0600` and keeps old entries so that a
//! rollback to an older generation still resolves its `secret_ref`s.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const SECRET_STORE_SCHEMA: &str = "candidate-secrets@1";
pub const SECRET_STORE_FILENAME: &str = "candidate-secrets.v1.json";
pub const SECRET_REF_PREFIX: &str = "cand:";

/// One restricted secret entry: raw upstream URL plus request headers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretEntry {
    pub channel_key: String,
    pub candidate_id: String,
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    pub created_at: String,
    pub updated_at: String,
}

/// Checksum-protected payload stored in `candidate-secrets.v1.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecretPayload {
    pub schema: String,
    pub revision: u64,
    pub updated_at: String,
    #[serde(default)]
    pub entries: BTreeMap<String, SecretEntry>,
}

impl Default for SecretPayload {
    fn default() -> Self {
        Self {
            schema: SECRET_STORE_SCHEMA.to_string(),
            revision: 0,
            updated_at: String::new(),
            entries: BTreeMap::new(),
        }
    }
}

/// On-disk document including the payload checksum.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecretStoreDocument {
    #[serde(flatten)]
    pub payload: SecretPayload,
    pub checksum: String,
}

/// Public metadata about the secret store recorded in a generation manifest.
///
/// It deliberately contains no secret material: only schema, a path hint
/// relative to the output directory, revision and checksum.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretStoreMeta {
    pub schema: String,
    pub path_hint: String,
    pub revision: u64,
    pub checksum: String,
}

/// In-memory view of the secret store.
#[derive(Debug, Clone, Default)]
pub struct SecretStore {
    payload: SecretPayload,
    checksum: String,
}

impl SecretStore {
    /// Returns the conventional secret store path for a runtime directory.
    pub fn path(runtime_dir: &Path) -> PathBuf {
        runtime_dir.join(SECRET_STORE_FILENAME)
    }

    /// Builds the secret reference for a legacy candidate id.
    pub fn secret_ref(candidate_id: &str) -> String {
        format!("{SECRET_REF_PREFIX}{candidate_id}")
    }

    /// Creates an empty store.
    pub fn empty() -> Self {
        let payload = SecretPayload::default();
        let checksum = payload_checksum(&payload);
        Self { payload, checksum }
    }

    /// Loads the store, returning an empty store when the file is missing.
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self::empty()),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to read secret store {}", path.display()));
            }
        };
        Self::from_bytes(&bytes).with_context(|| format!("invalid secret store {}", path.display()))
    }

    /// Loads the store but degrades to an empty store on corrupt content.
    ///
    /// Callers record a warning and every candidate is then reported as
    /// `secret_missing`; raw plaintext never becomes a fallback.
    pub fn load_lossy(path: &Path) -> (Self, Option<String>) {
        match Self::load(path) {
            Ok(store) => (store, None),
            Err(error) => (Self::empty(), Some(format!("{error:#}"))),
        }
    }

    /// Parses and verifies a store document.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let document: SecretStoreDocument = serde_json::from_slice(bytes)?;
        let checksum = payload_checksum(&document.payload);
        if document.checksum != checksum {
            bail!(
                "secret store checksum mismatch: document has {}, payload computes {}",
                document.checksum,
                checksum
            );
        }
        if document.payload.schema != SECRET_STORE_SCHEMA {
            bail!(
                "unsupported secret store schema {:?} (expected {:?})",
                document.payload.schema,
                SECRET_STORE_SCHEMA
            );
        }
        Ok(Self {
            payload: document.payload,
            checksum,
        })
    }

    /// Returns the current revision.
    pub fn revision(&self) -> u64 {
        self.payload.revision
    }

    /// Returns the payload checksum.
    pub fn checksum(&self) -> &str {
        &self.checksum
    }

    /// Returns the number of stored entries.
    pub fn len(&self) -> usize {
        self.payload.entries.len()
    }

    /// Returns true when no entries are stored.
    pub fn is_empty(&self) -> bool {
        self.payload.entries.is_empty()
    }

    /// Looks up an entry by secret reference.
    pub fn get(&self, secret_ref: &str) -> Option<&SecretEntry> {
        self.payload.entries.get(secret_ref)
    }

    /// Returns all stored secret references.
    pub fn refs(&self) -> Vec<String> {
        self.payload.entries.keys().cloned().collect()
    }

    /// Inserts or updates an entry. Returns true when the store changed.
    pub fn upsert(&mut self, secret_ref: &str, mut entry: SecretEntry) -> bool {
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        match self.payload.entries.get(secret_ref) {
            Some(existing)
                if existing.url == entry.url
                    && existing.headers == entry.headers
                    && existing.candidate_id == entry.candidate_id =>
            {
                false
            }
            Some(existing) => {
                entry.created_at = existing.created_at.clone();
                entry.updated_at = now;
                self.payload.entries.insert(secret_ref.to_string(), entry);
                true
            }
            None => {
                if entry.created_at.is_empty() {
                    entry.created_at = now.clone();
                }
                entry.updated_at = now;
                self.payload.entries.insert(secret_ref.to_string(), entry);
                true
            }
        }
    }

    /// Atomically persists the store with mode `0600` and records `path_hint`.
    ///
    /// `path_hint` is stored only in the returned metadata, not in the file.
    pub fn save_atomic(&mut self, path: &Path, path_hint: &str) -> Result<SecretStoreMeta> {
        self.payload.schema = SECRET_STORE_SCHEMA.to_string();
        self.payload.revision = self.payload.revision.saturating_add(1);
        self.payload.updated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        self.checksum = payload_checksum(&self.payload);
        let document = SecretStoreDocument {
            payload: self.payload.clone(),
            checksum: self.checksum.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&document)?;
        write_restricted_atomic(path, &bytes)?;
        Ok(SecretStoreMeta {
            schema: SECRET_STORE_SCHEMA.to_string(),
            path_hint: path_hint.to_string(),
            revision: self.payload.revision,
            checksum: self.checksum.clone(),
        })
    }

    /// Verifies that every referenced secret is present.
    pub fn validate_refs<'a>(&self, refs: impl IntoIterator<Item = &'a str>) -> Result<()> {
        let mut missing: Vec<&str> = refs
            .into_iter()
            .filter(|secret_ref| !self.payload.entries.contains_key(*secret_ref))
            .collect();
        missing.sort_unstable();
        missing.dedup();
        if missing.is_empty() {
            return Ok(());
        }
        bail!(
            "secret store is missing {} referenced entries: {}",
            missing.len(),
            missing.join(", ")
        )
    }

    /// Expands `{{secret:<ref>}}` and `{{secret_header:<ref>:<name>}}`
    /// placeholders in a generated compatibility file.
    ///
    /// Error messages contain only the public `secret_ref` and header name,
    /// never a raw URL or header value.
    pub fn expand_placeholders(&self, content: &str) -> Result<String> {
        let mut output = String::with_capacity(content.len());
        let mut rest = content;
        while let Some(start) = rest.find("{{secret") {
            output.push_str(&rest[..start]);
            let after = &rest[start..];
            let Some(end) = after.find("}}") else {
                output.push_str(after);
                return Ok(output);
            };
            let placeholder = &after[2..end];
            output.push_str(&self.expand_one(placeholder)?);
            rest = &after[end + 2..];
        }
        output.push_str(rest);
        Ok(output)
    }

    fn expand_one(&self, placeholder: &str) -> Result<String> {
        if let Some(secret_ref) = placeholder.strip_prefix("secret:") {
            let entry = self
                .payload
                .entries
                .get(secret_ref.trim())
                .with_context(|| format!("secret_missing: {}", secret_ref.trim()))?;
            return Ok(entry.url.clone());
        }
        if let Some(body) = placeholder.strip_prefix("secret_header:") {
            let Some((secret_ref, header_name)) = body.rsplit_once(':') else {
                bail!("invalid secret header placeholder");
            };
            let entry = self
                .payload
                .entries
                .get(secret_ref.trim())
                .with_context(|| format!("secret_missing: {}", secret_ref.trim()))?;
            let value = entry
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(header_name.trim()))
                .map(|(_, value)| value.clone())
                .with_context(|| {
                    format!(
                        "secret_missing: {} has no header {}",
                        secret_ref.trim(),
                        header_name.trim()
                    )
                })?;
            return Ok(value);
        }
        bail!("unknown secret placeholder");
    }

    /// Returns metadata for a generation manifest.
    pub fn meta(&self, path_hint: &str) -> SecretStoreMeta {
        SecretStoreMeta {
            schema: SECRET_STORE_SCHEMA.to_string(),
            path_hint: path_hint.to_string(),
            revision: self.payload.revision,
            checksum: self.checksum.clone(),
        }
    }
}

/// Computes the checksum of the secret payload.
pub fn payload_checksum(payload: &SecretPayload) -> String {
    let bytes = serde_json::to_vec(payload).unwrap_or_default();
    format!("sha256:{}", hex::encode(Sha256::digest(&bytes)))
}

/// Writes `bytes` to `path` atomically with mode `0600`, fsyncing file and
/// parent directory.
pub fn write_restricted_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("cannot determine parent directory for {}", path.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("failed to create {}", parent.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("secrets");
    let temp_path = parent.join(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        unique_suffix()
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temp_path)
        .with_context(|| format!("failed to create {}", temp_path.display()))?;
    if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&temp_path);
        return Err(error).with_context(|| format!("failed to write {}", temp_path.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    }
    drop(file);
    if let Err(error) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(error)
            .with_context(|| format!("failed to atomically replace {}", path.display()));
    }
    fsync_dir(parent);
    Ok(())
}

fn fsync_dir(dir: &Path) {
    if let Ok(handle) = File::open(dir) {
        let _ = handle.sync_all();
    }
}

fn unique_suffix() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos())
}

#[cfg(test)]
mod tests {
    use super::{SECRET_REF_PREFIX, SecretEntry, SecretStore, write_restricted_atomic};

    fn entry() -> SecretEntry {
        SecretEntry {
            channel_key: "channel-key".to_string(),
            candidate_id: "abc".to_string(),
            url: "http://user:pass@host/live.m3u8?token=SECRET".to_string(),
            headers: [("User-Agent".to_string(), "secret-agent".to_string())]
                .into_iter()
                .collect(),
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn upsert_save_load_roundtrip_and_expansion() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("candidate-secrets.v1.json");
        let mut store = SecretStore::empty();
        let secret_ref = format!("{SECRET_REF_PREFIX}abc");
        assert!(store.upsert(&secret_ref, entry()));
        let meta = store
            .save_atomic(&path, "../runtime/candidate-secrets.v1.json")
            .expect("save");

        let reloaded = SecretStore::load(&path).expect("load");
        assert_eq!(reloaded.get(&secret_ref).expect("entry").url, entry().url);
        assert_eq!(meta.revision, 1);

        let template = "CCTV-1,{{secret:cand:abc}}\n#EXTVLCOPT:http-user-agent={{secret_header:cand:abc:User-Agent}}\n";
        let expanded = reloaded.expand_placeholders(template).expect("expand");
        assert!(expanded.contains(entry().url.as_str()));
        assert!(expanded.contains("secret-agent"));
    }

    #[test]
    fn expand_reports_only_secret_ref_when_missing() {
        let store = SecretStore::empty();
        let error = store
            .expand_placeholders("x,{{secret:cand:missing}}")
            .expect_err("must fail");
        let message = format!("{error:#}");
        assert!(message.contains("secret_missing: cand:missing"));
    }

    #[test]
    fn detects_tampered_store() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("candidate-secrets.v1.json");
        let mut store = SecretStore::empty();
        store.upsert(&format!("{SECRET_REF_PREFIX}abc"), entry());
        store.save_atomic(&path, "hint").expect("save");
        let mut document: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
        document["entries"]["cand:abc"]["url"] = serde_json::json!("http://evil/other");
        std::fs::write(&path, serde_json::to_vec(&document).expect("serialize")).expect("write");
        assert!(SecretStore::load(&path).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn writes_with_0600_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("secrets.json");
        write_restricted_atomic(&path, b"{}").expect("write");
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
