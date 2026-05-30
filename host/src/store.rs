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
        self.blobs.lock().unwrap().entry(sha256.to_string()).or_insert_with(|| bytes.to_vec());
        Ok(())
    }
    fn get_blob(&self, sha256: &str) -> io::Result<Option<Vec<u8>>> {
        Ok(self.blobs.lock().unwrap().get(sha256).cloned())
    }
    fn put_deployment(&self, rec: &DeploymentRecord) -> io::Result<()> {
        self.deployments.lock().unwrap().insert(rec.route.clone(), rec.clone());
        Ok(())
    }
    fn deployments(&self) -> io::Result<Vec<DeploymentRecord>> {
        Ok(self.deployments.lock().unwrap().values().cloned().collect())
    }
    fn delete_deployment(&self, route: &str) -> io::Result<()> {
        self.deployments.lock().unwrap().remove(route);
        Ok(())
    }
    fn label(&self) -> &'static str {
        "in-memory (ephemeral)"
    }
    fn get_attrs(&self, object_path: &str) -> io::Result<BTreeMap<String, String>> {
        Ok(self.attrs.lock().unwrap().get(object_path).cloned().unwrap_or_default())
    }
    fn put_attrs(&self, object_path: &str, attrs: &BTreeMap<String, String>) -> io::Result<()> {
        self.attrs.lock().unwrap().insert(object_path.to_string(), attrs.clone());
        Ok(())
    }
}

/// Filesystem store: `blobs/<sha>.wasm` (content-addressed, write-once) plus a
/// `deployments.json` manifest. Durable across restarts (ADR-0016).
pub struct FsStore {
    blobs_dir: PathBuf,
    manifest_path: PathBuf,
    manifest: Mutex<HashMap<String, DeploymentRecord>>,
    /// Per-object attribute state: `state/<sha256(object_path)>.json`. A lock
    /// serializes read-modify-write so concurrent mutations don't lose updates.
    state_dir: PathBuf,
    state_lock: Mutex<()>,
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
            state_lock: Mutex::new(()),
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
        let mut map = self.manifest.lock().unwrap();
        map.insert(rec.route.clone(), rec.clone());
        self.write_manifest(&map)
    }
    fn deployments(&self) -> io::Result<Vec<DeploymentRecord>> {
        Ok(self.manifest.lock().unwrap().values().cloned().collect())
    }
    fn delete_deployment(&self, route: &str) -> io::Result<()> {
        let mut map = self.manifest.lock().unwrap();
        if map.remove(route).is_some() {
            self.write_manifest(&map)?;
        }
        Ok(())
    }
    fn label(&self) -> &'static str {
        "filesystem (durable)"
    }
    fn get_attrs(&self, object_path: &str) -> io::Result<BTreeMap<String, String>> {
        let _guard = self.state_lock.lock().unwrap();
        match fs::read(self.state_path(object_path)) {
            Ok(data) => Ok(serde_json::from_slice(&data).unwrap_or_default()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(e),
        }
    }
    fn put_attrs(&self, object_path: &str, attrs: &BTreeMap<String, String>) -> io::Result<()> {
        let _guard = self.state_lock.lock().unwrap();
        let data = serde_json::to_vec_pretty(attrs).map_err(io::Error::other)?;
        write_atomic(&self.state_path(object_path), &data)
    }
}

/// Write `bytes` to `path` atomically (temp file + rename).
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)
}
