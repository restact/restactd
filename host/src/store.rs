//! Persistence: a content-addressed blob store + a verb-deployment manifest.
//!
//! Two backends behind the `Store` trait (ADR-0016): `MemStore` (in-memory,
//! ephemeral — the default, for tests and the spike) and `FsStore` (a
//! content-addressed directory + a JSON manifest, durable across restarts).
//! Component bytes are addressed by SHA-256, so identical modules are stored
//! once.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::policy::{PropAcl, PropScope, PropertyDef, Subject};
use crate::sync::LockExt;

/// Lowercase hex SHA-256 of `bytes` — the content-address key.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Seconds since the Unix epoch (0 if the clock is before it).
pub fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// A persisted verb deployment: provenance plus everything needed to rebuild
/// the in-memory resolution index on restart. The component bytes live in the
/// blob store, referenced by `sha256`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeploymentRecord {
    pub route: String,
    pub kind: String, // "function" | "action"
    pub sha256: String,
    pub fuel: u64,
    pub memory_bytes: usize,
    pub wall_clock_ms: u64,
    #[serde(default)]
    pub allowed_calls: Vec<String>,
    /// Interface ids the verb imports (its capability manifest), captured at
    /// deploy time so the verb can be indexed WITHOUT recompiling on load
    /// (PERF-C2). Absent in pre-existing manifests → recovered by compiling once.
    #[serde(default)]
    pub imports: Vec<String>,
    #[serde(default = "default_media_type")]
    pub source_media_type: String,
    #[serde(default)]
    pub created_at_unix: u64,
    // Authorization (MOO subset; values "public" | "owner"). ADR-0017.
    #[serde(default = "anon_owner")]
    pub owner: String,
    #[serde(default = "vis_public")]
    pub read: String,
    #[serde(default = "vis_public")]
    pub execute: String,
    #[serde(default = "vis_owner")]
    pub write: String,
    // Capability grant (E-3): whether the host grants compose (⊆ declared).
    #[serde(default = "grant_true")]
    pub granted_compose: bool,
    // Capability grant: whether the host grants object-data access (⊆ declared;
    // ADR-0023). Default true so pre-existing manifests that later gain an
    // `object` import are granted; a verb that never imports `object` is
    // unaffected (granted_data is AND-ed with declares_data at index time).
    #[serde(default = "grant_true")]
    pub granted_data: bool,
    // Output media type the invocation response carries (e.g. `text/html`);
    // absent → default `application/octet-stream` (ADR-0023).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub produces: Option<String>,
    // Content hash of the SOURCE representation for a verb deployed from a source
    // language interpreted by a shared runtime (ADR-0024). `sha256` then points at
    // the shared runner component; this points at the stored source. `None` for an
    // ordinary wasm verb (so framing/interpretation is keyed on its presence).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sha256: Option<String>,
    // Declared data properties on this verb's object (ADR-0020). Empty = none
    // declared → all attributes default to instance-scoped, mutable, public.
    #[serde(default)]
    pub data_properties: Vec<PropertyDefRecord>,
}

/// Persisted form of a declared data property (policy::PropertyDef). ACL subjects
/// are stored as their wire tokens (`public`, `owner`, `role:x`, …).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AclRecord {
    #[serde(default)]
    pub read: Vec<String>,
    #[serde(default)]
    pub write: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PropertyDefRecord {
    pub name: String,
    #[serde(default = "scope_instance")]
    pub scope: String, // "instance" | "shared"
    #[serde(rename = "final", default)]
    pub final_: bool,
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub ty: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default)]
    pub acl: AclRecord,
}

fn scope_instance() -> String {
    "instance".to_string()
}

impl PropertyDefRecord {
    /// Resolve into the in-memory model, applying ACL defaults (world-read,
    /// owner-write) when a list is omitted.
    pub fn to_def(&self) -> PropertyDef {
        let parse = |v: &[String]| -> Vec<Subject> { v.iter().map(|s| Subject::parse(s)).collect() };
        let defaults = PropAcl::default_acl();
        let acl = PropAcl {
            read: if self.acl.read.is_empty() { defaults.read } else { parse(&self.acl.read) },
            write: if self.acl.write.is_empty() { defaults.write } else { parse(&self.acl.write) },
        };
        PropertyDef {
            name: self.name.clone(),
            scope: PropScope::from_str(&self.scope),
            final_: self.final_,
            ty: self.ty.clone(),
            default: self.default.clone(),
            acl,
        }
    }

    pub fn from_def(d: &PropertyDef) -> Self {
        Self {
            name: d.name.clone(),
            scope: d.scope.as_str().to_string(),
            final_: d.final_,
            ty: d.ty.clone(),
            default: d.default.clone(),
            acl: AclRecord {
                read: d.acl.read.iter().map(|s| s.as_token()).collect(),
                write: d.acl.write.iter().map(|s| s.as_token()).collect(),
            },
        }
    }
}

fn default_media_type() -> String {
    "application/wasm".to_string()
}
fn anon_owner() -> String {
    "anonymous".to_string()
}
fn vis_public() -> String {
    "public".to_string()
}
fn vis_owner() -> String {
    "owner".to_string()
}
fn grant_true() -> bool {
    true
}

/// Durable storage for verb components (content-addressed) and their deployment
/// records. Implementations must be thread-safe.
pub trait Store: Send + Sync {
    /// Store component bytes under their content hash (write-once; idempotent).
    fn put_blob(&self, sha256: &str, bytes: &[u8]) -> io::Result<()>;
    /// Fetch component bytes by content hash.
    fn get_blob(&self, sha256: &str) -> io::Result<Option<Vec<u8>>>;
    /// Record (or replace) a verb deployment, keyed by route.
    fn put_deployment(&self, rec: &DeploymentRecord) -> io::Result<()>;
    /// All deployment records (to rebuild the in-memory index on startup).
    fn deployments(&self) -> io::Result<Vec<DeploymentRecord>>;
    /// Remove a deployment record by route (the content-addressed blob is left
    /// in place — it may be shared by other verbs).
    fn delete_deployment(&self, route: &str) -> io::Result<()>;
    /// Human label for logs.
    fn label(&self) -> &'static str;

    /// Read the attribute map for a CONCRETE object path (e.g. `counters/42`).
    /// Empty if the object has no state yet. This is the per-object state that a
    /// core (`restact`-ABI) verb reads and mutates; keyed by the concrete path,
    /// so two entities under one `{id}` definition keep independent state.
    fn get_attrs(&self, object_path: &str) -> io::Result<BTreeMap<String, String>>;
    /// Replace the attribute map for a concrete object path.
    fn put_attrs(&self, object_path: &str, attrs: &BTreeMap<String, String>) -> io::Result<()>;
}

/// In-memory, ephemeral store (default). Nothing survives a restart.
#[derive(Default)]
pub struct MemStore {
    blobs: Mutex<HashMap<String, Vec<u8>>>,
    deployments: Mutex<HashMap<String, DeploymentRecord>>,
    attrs: Mutex<HashMap<String, BTreeMap<String, String>>>,
}

impl MemStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Store for MemStore {
    fn put_blob(&self, sha256: &str, bytes: &[u8]) -> io::Result<()> {
        self.blobs.lock_safe().entry(sha256.to_string()).or_insert_with(|| bytes.to_vec());
        Ok(())
    }
    fn get_blob(&self, sha256: &str) -> io::Result<Option<Vec<u8>>> {
        Ok(self.blobs.lock_safe().get(sha256).cloned())
    }
    fn put_deployment(&self, rec: &DeploymentRecord) -> io::Result<()> {
        self.deployments.lock_safe().insert(rec.route.clone(), rec.clone());
        Ok(())
    }
    fn deployments(&self) -> io::Result<Vec<DeploymentRecord>> {
        Ok(self.deployments.lock_safe().values().cloned().collect())
    }
    fn delete_deployment(&self, route: &str) -> io::Result<()> {
        self.deployments.lock_safe().remove(route);
        Ok(())
    }
    fn label(&self) -> &'static str {
        "in-memory (ephemeral)"
    }
    fn get_attrs(&self, object_path: &str) -> io::Result<BTreeMap<String, String>> {
        Ok(self.attrs.lock_safe().get(object_path).cloned().unwrap_or_default())
    }
    fn put_attrs(&self, object_path: &str, attrs: &BTreeMap<String, String>) -> io::Result<()> {
        self.attrs.lock_safe().insert(object_path.to_string(), attrs.clone());
        Ok(())
    }
}

/// Filesystem store: `blobs/<sha>.wasm` (content-addressed, write-once) plus a
/// `deployments.json` manifest. Durable across restarts (ADR-0016).
pub struct FsStore {
    blobs_dir: PathBuf,
    manifest_path: PathBuf,
    manifest: Mutex<HashMap<String, DeploymentRecord>>,
    /// Per-object attribute state: `state/<sha256(object_path)>.json`. Each write
    /// is atomic (temp + rename) and each object maps to its own file, so a torn
    /// read/write is impossible; the read-modify-write *cycle* is serialized by
    /// the executor's per-storage-key lock (`ExecCtx::lock_for`). No store-level
    /// global lock is needed — one would only serialize unrelated objects (PERF-H3).
    state_dir: PathBuf,
}

impl FsStore {
    /// Open (creating if needed) a store rooted at `root`, loading any existing
    /// manifest.
    pub fn open(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into();
        let blobs_dir = root.join("blobs");
        let state_dir = root.join("state");
        let manifest_path = root.join("deployments.json");
        fs::create_dir_all(&blobs_dir)?;
        fs::create_dir_all(&state_dir)?;
        let manifest = if manifest_path.exists() {
            let data = fs::read(&manifest_path)?;
            let recs: Vec<DeploymentRecord> = serde_json::from_slice(&data).unwrap_or_default();
            recs.into_iter().map(|r| (r.route.clone(), r)).collect()
        } else {
            HashMap::new()
        };
        Ok(Self {
            blobs_dir,
            manifest_path,
            manifest: Mutex::new(manifest),
            state_dir,
        })
    }

    fn blob_path(&self, sha256: &str) -> PathBuf {
        self.blobs_dir.join(format!("{sha256}.wasm"))
    }

    fn state_path(&self, object_path: &str) -> PathBuf {
        self.state_dir.join(format!("{}.json", sha256_hex(object_path.as_bytes())))
    }

    fn write_manifest(&self, map: &HashMap<String, DeploymentRecord>) -> io::Result<()> {
        let mut recs: Vec<&DeploymentRecord> = map.values().collect();
        recs.sort_by(|a, b| a.route.cmp(&b.route));
        let data = serde_json::to_vec_pretty(&recs).map_err(io::Error::other)?;
        write_atomic(&self.manifest_path, &data)
    }
}

impl Store for FsStore {
    fn put_blob(&self, sha256: &str, bytes: &[u8]) -> io::Result<()> {
        let path = self.blob_path(sha256);
        if path.exists() {
            return Ok(()); // content-addressed: identical bytes, write once
        }
        write_atomic(&path, bytes)
    }
    fn get_blob(&self, sha256: &str) -> io::Result<Option<Vec<u8>>> {
        match fs::read(self.blob_path(sha256)) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    fn put_deployment(&self, rec: &DeploymentRecord) -> io::Result<()> {
        let mut map = self.manifest.lock_safe();
        map.insert(rec.route.clone(), rec.clone());
        self.write_manifest(&map)
    }
    fn deployments(&self) -> io::Result<Vec<DeploymentRecord>> {
        Ok(self.manifest.lock_safe().values().cloned().collect())
    }
    fn delete_deployment(&self, route: &str) -> io::Result<()> {
        let mut map = self.manifest.lock_safe();
        if map.remove(route).is_some() {
            self.write_manifest(&map)?;
        }
        Ok(())
    }
    fn label(&self) -> &'static str {
        "filesystem (durable)"
    }
    fn get_attrs(&self, object_path: &str) -> io::Result<BTreeMap<String, String>> {
        match fs::read(self.state_path(object_path)) {
            // Propagate a parse failure rather than defaulting to an empty map: a
            // corrupt/truncated state file is an error, not "no data" — masking
            // it lets the next write truncate the object (review H2).
            Ok(data) => serde_json::from_slice(&data).map_err(io::Error::other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(e),
        }
    }
    fn put_attrs(&self, object_path: &str, attrs: &BTreeMap<String, String>) -> io::Result<()> {
        // Compact (not pretty): per-object attribute state is machine-only and
        // rewritten on every property write — avoid the pretty-printer's cost and
        // bytes (review M-perf4). The deployments manifest stays pretty.
        let data = serde_json::to_vec(attrs).map_err(io::Error::other)?;
        write_atomic(&self.state_path(object_path), &data)
    }
}

/// Write `bytes` to `path` atomically (temp file + rename).
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_hex_is_deterministic_content_address() {
        // Same bytes → same key (the content-address invariant); different bytes
        // → different key.
        assert_eq!(sha256_hex(b"hello"), sha256_hex(b"hello"));
        assert_ne!(sha256_hex(b"hello"), sha256_hex(b"world"));
        // 32-byte digest rendered as 64 lowercase hex chars.
        let h = sha256_hex(b"hello");
        assert_eq!(h.len(), 64);
        assert!(h.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    }

    #[test]
    fn memstore_blob_round_trip_and_write_once() {
        let s = MemStore::new();
        assert!(s.get_blob("abc").unwrap().is_none());
        s.put_blob("abc", b"first").unwrap();
        assert_eq!(s.get_blob("abc").unwrap().as_deref(), Some(&b"first"[..]));
        // content-addressed: write-once, a second put under the same key is a no-op
        s.put_blob("abc", b"second").unwrap();
        assert_eq!(s.get_blob("abc").unwrap().as_deref(), Some(&b"first"[..]));
    }

    #[test]
    fn memstore_attrs_round_trip_per_object() {
        let s = MemStore::new();
        assert!(s.get_attrs("counters/1").unwrap().is_empty());
        let mut a = BTreeMap::new();
        a.insert("count".to_string(), "7".to_string());
        s.put_attrs("counters/1", &a).unwrap();
        assert_eq!(s.get_attrs("counters/1").unwrap().get("count").map(String::as_str), Some("7"));
        // distinct object path keeps independent state
        assert!(s.get_attrs("counters/2").unwrap().is_empty());
    }
}
