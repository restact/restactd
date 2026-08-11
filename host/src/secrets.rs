//! External secrets backend seam (ADR-0087, tranche a — the backend seam only; no
//! HTTP/mediation surface yet).
//!
//! Mirrors the shipped `trait Store` (`store.rs`) / `trait EventTransport`
//! (`events.rs`) idiom: a host-internal, `Send + Sync`, synchronous `io::Result`
//! trait with a fail-fast `ping()` and a `label()` for logs. The trait exists so a
//! user/app-level secret (a Stripe key, a service token) can be a named, governed,
//! rotatable resource whose VALUE never lands in the object store, a backup, an
//! event payload, or a log line — see ADR-0087's Context for the full case.
//!
//! **This module has no caller reachable from a verb or an HTTP response.**
//! `resolve()` exists for the future egress ADR's point-of-use resolution; nothing
//! calls it at this rev. The mediated mount (D4), the discovery token (D7), and the
//! audit records (D8) are a later tranche — this tranche ships only the trait, the
//! file backend (D2), env selection + the D3 boot interlocks, and the D2b
//! conformance suite.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::store::now_unix;

/// Metadata about a stored secret — **never a value, never a value length**
/// (ADR-0087 D1). `version` is monotonic, bumped on every `put` (create counts as
/// version 1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretMeta {
    pub version: u64,
    pub created_at_unix: u64,
    pub updated_at_unix: u64,
}

/// A backend for external secret values (ADR-0087 D1). Backend keys are derived
/// mechanically from the reference object's full concrete path — injective, not
/// user-visible, no per-deployment naming knob (that derivation is a later
/// tranche's job; this trait just takes the derived `key` as a string).
///
/// No method here returns a value to anything reachable from a verb or an HTTP
/// response — `resolve()` is host-internal only, for the future egress ADR.
pub trait SecretsBackend: Send + Sync {
    /// Create or rotate `key` to `value`: every put bumps the version. Returns
    /// metadata only — never echoes the value back.
    fn put(&self, key: &str, value: &[u8]) -> io::Result<SecretMeta>;
    /// Metadata for `key`, or `None` if it has never been put (or was deleted).
    fn meta(&self, key: &str) -> io::Result<Option<SecretMeta>>;
    /// Purge `key`. Idempotent: deleting an absent key is not an error (a crashed
    /// half-delete can complete on retry — the R5 posture this trait supports).
    fn delete(&self, key: &str) -> io::Result<()>;
    /// Resolve `key`'s current value. **Host-internal only** — no caller reaches
    /// this at the current rev; the future egress consumer will. The returned
    /// buffer zeroizes on drop.
    fn resolve(&self, key: &str) -> io::Result<Option<Zeroizing<Vec<u8>>>>;
    /// Fail-fast readiness/connectivity check, run at boot (D3): open/parse (file
    /// backend) or an authenticated round-trip (OpenBao, tranche b).
    fn ping(&self) -> io::Result<()>;
    /// Human label for logs (matches the `Store`/`Coordinator` convention).
    fn label(&self) -> &'static str;
}

// ---------------------------------------------------------------------------
// The file backend (ADR-0087 D2): a single JSON map at an operator-configured
// path, refusing permissions looser than owner-only, written with the atomic
// write-temp-fsync-rename discipline this host already uses for durable state
// (`store::write_atomic`) — except the temp file is CREATED at 0600 rather than
// chmod'd after the fact, so there is no window where a looser-permissioned file
// is visible under the final name.
// ---------------------------------------------------------------------------

/// One secret's on-disk record. The value is base64-encoded so the whole map is
/// plain JSON; storing it in cleartext-at-rest under a root-owned 0600 file is the
/// stated, accepted posture (ADR-0087 D2) — exactly the trust domain an
/// `RESTACT_JWT_SECRET` env-file already occupies.
#[derive(Clone, Serialize, Deserialize)]
struct StoredSecret {
    version: u64,
    created_at_unix: u64,
    updated_at_unix: u64,
    value_b64: String,
}

impl From<&StoredSecret> for SecretMeta {
    fn from(s: &StoredSecret) -> Self {
        SecretMeta {
            version: s.version,
            created_at_unix: s.created_at_unix,
            updated_at_unix: s.updated_at_unix,
        }
    }
}

type SecretsMap = BTreeMap<String, StoredSecret>;

/// Zero every stored value's plaintext bytes before the map holding them is
/// dropped — defense in depth for the read-modify-write window every operation
/// below opens (ADR-0087 D2's zeroization ask). `String::zeroize` clears the
/// buffer's contents in place.
fn zeroize_map(map: &mut SecretsMap) {
    for secret in map.values_mut() {
        secret.value_b64.zeroize();
    }
}

/// The file backend (ADR-0087 D2): the default, and what dev + every CI leg use.
/// Deterministic, credential-free, no daemon — every operation re-reads the whole
/// map, mutates, and rewrites it atomically. A `Mutex` serializes read-modify-write
/// cycles against in-process callers (the file itself has a single writer by
/// design: one host process holds this backend).
#[derive(Debug)]
pub struct FileSecretsBackend {
    path: PathBuf,
    lock: Mutex<()>,
}

impl FileSecretsBackend {
    /// Open the JSON-map secrets file at `path`, creating an empty one (0600) if
    /// absent. Refuses (D3: fatal via the caller) if the file, once present, or
    /// its containing directory have permissions looser than owner-only — the
    /// directory check is this implementation's own defense-in-depth beyond the
    /// ADR's literal file-mode text: a group/world-writable directory lets another
    /// local user replace a correctly-permissioned 0600 file out from under it.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if !path.exists() {
            let empty = SecretsMap::new();
            let bytes = serde_json::to_vec(&empty).map_err(io::Error::other)?;
            write_atomic_secure(&path, &bytes)?;
        }
        check_secure_permissions(&path)?;
        Ok(Self { path, lock: Mutex::new(()) })
    }

    fn read_map(&self) -> io::Result<SecretsMap> {
        let bytes = fs::read(&self.path)?;
        serde_json::from_slice(&bytes).map_err(io::Error::other)
    }

    fn write_map(&self, map: &SecretsMap) -> io::Result<()> {
        let mut bytes = Zeroizing::new(serde_json::to_vec(map).map_err(io::Error::other)?);
        let result = write_atomic_secure(&self.path, &bytes);
        bytes.zeroize();
        result
    }
}

impl SecretsBackend for FileSecretsBackend {
    fn put(&self, key: &str, value: &[u8]) -> io::Result<SecretMeta> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut map = self.read_map()?;
        let now = now_unix();
        let mut value_b64 = Zeroizing::new(base64_encode(value));
        let version = map.get(key).map(|s| s.version + 1).unwrap_or(1);
        let created_at_unix = map.get(key).map(|s| s.created_at_unix).unwrap_or(now);
        let rec = StoredSecret {
            version,
            created_at_unix,
            updated_at_unix: now,
            value_b64: std::mem::take(&mut *value_b64),
        };
        let meta = SecretMeta::from(&rec);
        map.insert(key.to_string(), rec);
        let result = self.write_map(&map);
        zeroize_map(&mut map);
        result?;
        Ok(meta)
    }

    fn meta(&self, key: &str) -> io::Result<Option<SecretMeta>> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut map = self.read_map()?;
        let out = map.get(key).map(SecretMeta::from);
        zeroize_map(&mut map);
        Ok(out)
    }

    fn delete(&self, key: &str) -> io::Result<()> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut map = self.read_map()?;
        // Idempotent: an absent key counts as already-purged (R5).
        if map.remove(key).is_some() {
            let result = self.write_map(&map);
            zeroize_map(&mut map);
            result?;
        } else {
            zeroize_map(&mut map);
        }
        Ok(())
    }

    fn resolve(&self, key: &str) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut map = self.read_map()?;
        let out = match map.get(key) {
            Some(s) => Some(Zeroizing::new(
                base64_decode(&s.value_b64).map_err(io::Error::other)?,
            )),
            None => None,
        };
        zeroize_map(&mut map);
        Ok(out)
    }

    fn ping(&self) -> io::Result<()> {
        check_secure_permissions(&self.path)?;
        let mut map = self.read_map()?;
        zeroize_map(&mut map);
        Ok(())
    }

    fn label(&self) -> &'static str {
        "file (ADR-0087 D2)"
    }
}

/// Standard-alphabet, padded base64 — reuses the `base64` crate already in the
/// dependency tree (it backs HS256/JWK decoding elsewhere in this host), so
/// storing a value as JSON-safe text adds no new supply-chain surface.
fn base64_encode(bytes: &[u8]) -> String {
    base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes)
}

fn base64_decode(s: &str) -> Result<Vec<u8>, base64::DecodeError> {
    base64::Engine::decode(&base64::engine::general_purpose::STANDARD, s)
}

#[cfg(unix)]
fn set_owner_only_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn set_owner_only_permissions(_path: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the secrets file backend requires unix filesystem permissions (ADR-0087 D2)",
    ))
}

/// Refuse (D3: the caller treats this as fatal) if `path`, or its containing
/// directory, admit group/other access. `path` must already exist.
#[cfg(unix)]
fn check_secure_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let file_mode = fs::metadata(path)?.permissions().mode();
    if file_mode & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} has permissions {:o}, looser than 0600 (ADR-0087 D2 refuses \
                 group/other access to a secrets file)",
                path.display(),
                file_mode & 0o777
            ),
        ));
    }
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        let dir_mode = fs::metadata(dir)?.permissions().mode();
        if dir_mode & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} (the secrets file's containing directory) is group- or \
                     world-writable (mode {:o}) — a writable directory lets another \
                     local user replace the secrets file even though it is itself \
                     0600 (ADR-0087 D2)",
                    dir.display(),
                    dir_mode & 0o777
                ),
            ));
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_secure_permissions(_path: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the secrets file backend requires unix filesystem permissions (ADR-0087 D2)",
    ))
}

/// Monotonic per-process counter making each temp filename unique — the
/// `store::write_atomic` precedent (ADR-0072), reproduced here rather than reused
/// because THIS temp file must be created at 0600 from its very first byte on
/// disk; `store::write_atomic`'s temp file inherits the process umask (typically
/// 0644), which would publish a secrets file at a looser mode than this backend
/// ever allows to become visible under its final name.
static SECRETS_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Write `bytes` to `path` atomically (temp file created at 0600 + rename +
/// fsync), matching `store::write_atomic`'s write-temp-fsync-rename discipline.
#[cfg(unix)]
fn write_atomic_secure(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let stem = path.file_name().and_then(|s| s.to_str()).unwrap_or("restact-secrets");
    let tmp_name = format!(
        "{stem}.{}.{}.tmp",
        std::process::id(),
        SECRETS_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let tmp = match path.parent().filter(|d| !d.as_os_str().is_empty()) {
        Some(dir) => dir.join(tmp_name),
        None => PathBuf::from(tmp_name),
    };
    let staged = (|| -> io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()
    })();
    if let Err(e) = staged {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        if let Ok(d) = fs::File::open(dir) {
            let _ = d.sync_all();
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn write_atomic_secure(_path: &Path, _bytes: &[u8]) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the secrets file backend requires unix filesystem permissions (ADR-0087 D2)",
    ))
}

// ---------------------------------------------------------------------------
// Selection + boot interlocks (ADR-0087 D3).
// ---------------------------------------------------------------------------

fn env_opt(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|s| !s.is_empty())
}

/// The pure D3 decision: given the two env values and whether the `openbao`
/// Cargo feature is compiled in, what selection outcome is demanded? Factored out
/// from the `process::exit` side effects (`open_secrets_backend_from_env`) so the
/// fail/pass matrix is unit-testable in-process — a fatal boot check can't
/// otherwise be exercised without spawning a subprocess, which this repo's
/// existing boot interlocks (`open_backends`'s bad `RESTACT_DATABASE_URL`, the
/// governed-creation gate in `lib.rs::serve`) also leave to the embedding
/// consumer's own smoke suite rather than a host unit test.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Selection {
    /// Both env vars unset: the feature does not exist. Byte-identical host.
    Off,
    /// `file:` (or `file://`) scheme: the path to open.
    File(String),
    /// Exactly one of URL/mount set — never half-on.
    FatalPartialConfig,
    /// `http(s)://` scheme selects OpenBao (tranche b). At this rev there is no
    /// adapter regardless of whether the `openbao` feature is compiled; `compiled`
    /// only changes which explanation is fatal.
    FatalOpenBao { compiled: bool },
    /// Neither `file:`/`file://` nor `http(s)://`.
    FatalUnknownScheme(String),
}

fn decide(url: Option<&str>, mount: Option<&str>, openbao_compiled: bool) -> Selection {
    match (url, mount) {
        (None, None) => Selection::Off,
        (Some(u), Some(_)) => {
            if let Some(rest) = u.strip_prefix("file://").or_else(|| u.strip_prefix("file:")) {
                Selection::File(rest.to_string())
            } else if u.starts_with("http://") || u.starts_with("https://") {
                Selection::FatalOpenBao { compiled: openbao_compiled }
            } else {
                Selection::FatalUnknownScheme(u.to_string())
            }
        }
        _ => Selection::FatalPartialConfig,
    }
}

/// Select + boot-verify the secrets backend from `RESTACT_SECRETS_URL` /
/// `RESTACT_SECRETS_MOUNT` (ADR-0087 D3). `None` means the feature does not exist
/// (both unset — byte-identical host). Every other outcome either returns a
/// backend that has already passed its fail-fast `ping()`, or is FATAL: prints to
/// **stderr** (this may run before the parent/worker split in a future tranche
/// threads it through `ExecCtx`, but today it is called from `serve()` only — see
/// `lib.rs`) and exits the process, matching the `open_backends` /
/// governed-creation precedents' posture.
pub(crate) fn open_secrets_backend_from_env() -> Option<Arc<dyn SecretsBackend>> {
    let url = env_opt("RESTACT_SECRETS_URL");
    let mount = env_opt("RESTACT_SECRETS_MOUNT");
    match decide(url.as_deref(), mount.as_deref(), cfg!(feature = "openbao")) {
        Selection::Off => None,
        Selection::File(path) => {
            let backend = FileSecretsBackend::open(&path).unwrap_or_else(|e| {
                eprintln!("fatal: cannot open RESTACT_SECRETS_URL={path}: {e}");
                std::process::exit(1);
            });
            if let Err(e) = backend.ping() {
                eprintln!("fatal: RESTACT_SECRETS_URL secrets file failed its boot check: {e}");
                std::process::exit(1);
            }
            println!("secrets: file backend at {path} (ADR-0087)");
            Some(Arc::new(backend))
        }
        Selection::FatalPartialConfig => {
            eprintln!(
                "fatal: RESTACT_SECRETS_URL and RESTACT_SECRETS_MOUNT must be set \
                 together (ADR-0087 D3) — set both, or neither"
            );
            std::process::exit(1);
        }
        Selection::FatalOpenBao { compiled: true } => {
            eprintln!(
                "fatal: RESTACT_SECRETS_URL selects the OpenBao backend, but this build's \
                 adapter is not implemented yet (ADR-0087 tranche b)"
            );
            std::process::exit(1);
        }
        Selection::FatalOpenBao { compiled: false } => {
            eprintln!(
                "fatal: RESTACT_SECRETS_URL selects the OpenBao backend (an http(s):// \
                 scheme), but this binary was built without the `openbao` Cargo feature \
                 (ADR-0087). Deliberately fatal rather than a warning-and-fallback \
                 (the RESTACT_DATABASE_URL precedent): there is no functional fallback \
                 here — continuing would leave the configured mount an ordinary object \
                 prefix, where a client's {{\"value\":…}} PUT persists the secret in the \
                 object store, exactly the class this feature exists to remove. Rebuild \
                 with `--features openbao`, or point RESTACT_SECRETS_URL at a `file:` path."
            );
            std::process::exit(1);
        }
        Selection::FatalUnknownScheme(u) => {
            eprintln!(
                "fatal: RESTACT_SECRETS_URL='{u}' has an unrecognized scheme (expected \
                 file: or http(s)://, ADR-0087)"
            );
            std::process::exit(1);
        }
    }
}

// ---------------------------------------------------------------------------
// D2b: the shared backend-conformance suite. Written once against the trait;
// tranche (b) calls `conformance::run` again over the OpenBao adapter (under the
// out-of-CI compose harness) — unchanged.
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod conformance {
    use super::SecretsBackend;

    /// Run the D2b conformance rows against `backend`. Each row uses its own
    /// unique key so they can all run against ONE shared, stateful backend
    /// instance without interfering with each other.
    pub(crate) fn run(backend: &dyn SecretsBackend) {
        put_meta_delete_round_trip(backend);
        version_monotonicity_across_rotation(backend);
        delete_then_meta_is_absent(backend);
        resolve_returns_last_put_bytes(backend);
        delete_of_absent_key_is_idempotent(backend);
        ping_succeeds_on_a_healthy_backend(backend);
    }

    fn put_meta_delete_round_trip(backend: &dyn SecretsBackend) {
        let key = "conformance/round-trip";
        assert!(backend.meta(key).unwrap().is_none(), "unwritten key must have no meta");
        let put_meta = backend.put(key, b"first-value").unwrap();
        assert_eq!(put_meta.version, 1);
        let read_meta = backend.meta(key).unwrap().expect("meta after put");
        assert_eq!(read_meta.version, 1);
        assert_eq!(read_meta.created_at_unix, put_meta.created_at_unix);
        backend.delete(key).unwrap();
        assert!(backend.meta(key).unwrap().is_none(), "meta after delete must be absent");
    }

    fn version_monotonicity_across_rotation(backend: &dyn SecretsBackend) {
        let key = "conformance/rotation";
        let v1 = backend.put(key, b"v1").unwrap();
        assert_eq!(v1.version, 1);
        let v2 = backend.put(key, b"v2").unwrap();
        assert_eq!(v2.version, 2, "a rotate must bump the version");
        assert_eq!(v2.created_at_unix, v1.created_at_unix, "created_at is birth-only");
        let v3 = backend.put(key, b"v3").unwrap();
        assert_eq!(v3.version, 3, "version keeps monotonically increasing");
        backend.delete(key).unwrap();
    }

    fn delete_then_meta_is_absent(backend: &dyn SecretsBackend) {
        let key = "conformance/delete-then-meta";
        backend.put(key, b"value").unwrap();
        assert!(backend.meta(key).unwrap().is_some());
        backend.delete(key).unwrap();
        assert!(backend.meta(key).unwrap().is_none());
    }

    fn resolve_returns_last_put_bytes(backend: &dyn SecretsBackend) {
        let key = "conformance/resolve";
        assert!(backend.resolve(key).unwrap().is_none(), "resolve of an unwritten key");
        backend.put(key, b"alpha").unwrap();
        let resolved = backend.resolve(key).unwrap().expect("resolve after put");
        assert_eq!(&resolved[..], b"alpha");
        backend.put(key, b"beta").unwrap();
        let resolved = backend.resolve(key).unwrap().expect("resolve after rotate");
        assert_eq!(&resolved[..], b"beta", "resolve must return the LAST put's bytes");
        backend.delete(key).unwrap();
        assert!(backend.resolve(key).unwrap().is_none(), "resolve after delete");
    }

    fn delete_of_absent_key_is_idempotent(backend: &dyn SecretsBackend) {
        let key = "conformance/never-existed";
        // Deleting a key that was never put must succeed silently (R5: a crashed
        // half-delete can complete on retry).
        backend.delete(key).unwrap();
        backend.delete(key).unwrap();
    }

    fn ping_succeeds_on_a_healthy_backend(backend: &dyn SecretsBackend) {
        backend.ping().unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_path() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets.json");
        (dir, path)
    }

    #[test]
    fn file_backend_open_creates_an_owner_only_file() {
        let (_dir, path) = scratch_path();
        assert!(!path.exists());
        let backend = FileSecretsBackend::open(&path).unwrap();
        assert!(path.exists());
        backend.ping().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "a freshly created secrets file must be 0600");
        }
    }

    #[test]
    fn file_backend_refuses_a_group_readable_file() {
        let (_dir, path) = scratch_path();
        FileSecretsBackend::open(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
            let err = FileSecretsBackend::open(&path).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        }
    }

    #[test]
    fn file_backend_refuses_a_world_writable_containing_directory() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o777)).unwrap();
            let path = dir.path().join("secrets.json");
            let err = FileSecretsBackend::open(&path).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        }
    }

    #[test]
    fn file_backend_survives_reopen() {
        let (_dir, path) = scratch_path();
        {
            let backend = FileSecretsBackend::open(&path).unwrap();
            backend.put("k", b"v1").unwrap();
        }
        let backend2 = FileSecretsBackend::open(&path).unwrap();
        let resolved = backend2.resolve("k").unwrap().unwrap();
        assert_eq!(&resolved[..], b"v1");
    }

    #[test]
    fn file_backend_conformance_suite() {
        let (_dir, path) = scratch_path();
        let backend = FileSecretsBackend::open(&path).unwrap();
        conformance::run(&backend);
    }

    #[test]
    fn file_backend_label_names_the_backend() {
        let (_dir, path) = scratch_path();
        let backend = FileSecretsBackend::open(&path).unwrap();
        assert!(backend.label().contains("file"));
    }

    // --- D3 selection matrix (pure decision, no process::exit) ---

    #[test]
    fn decide_is_off_when_both_env_vars_are_unset() {
        assert_eq!(decide(None, None, false), Selection::Off);
        assert_eq!(decide(None, None, true), Selection::Off);
    }

    #[test]
    fn decide_is_fatal_when_exactly_one_env_var_is_set() {
        assert_eq!(
            decide(Some("file:/tmp/x.json"), None, false),
            Selection::FatalPartialConfig
        );
        assert_eq!(decide(None, Some("ws/{ws}/secrets/{name}"), false), Selection::FatalPartialConfig);
    }

    #[test]
    fn decide_selects_the_file_backend_for_a_file_scheme_url() {
        assert_eq!(
            decide(Some("file:/var/lib/secrets.json"), Some("ws/{ws}/secrets/{name}"), false),
            Selection::File("/var/lib/secrets.json".to_string())
        );
        // The two-slash form also strips cleanly.
        assert_eq!(
            decide(Some("file:///var/lib/secrets.json"), Some("ws/{ws}/secrets/{name}"), false),
            Selection::File("/var/lib/secrets.json".to_string())
        );
    }

    #[test]
    fn decide_is_fatal_for_an_http_scheme_url_regardless_of_the_openbao_feature() {
        assert_eq!(
            decide(Some("https://vault.internal"), Some("ws/{ws}/secrets/{name}"), false),
            Selection::FatalOpenBao { compiled: false }
        );
        assert_eq!(
            decide(Some("http://127.0.0.1:8200"), Some("ws/{ws}/secrets/{name}"), true),
            Selection::FatalOpenBao { compiled: true }
        );
    }

    #[test]
    fn decide_is_fatal_for_an_unrecognized_scheme() {
        assert_eq!(
            decide(Some("s3://bucket/key"), Some("ws/{ws}/secrets/{name}"), false),
            Selection::FatalUnknownScheme("s3://bucket/key".to_string())
        );
    }

    #[test]
    fn open_secrets_backend_from_env_is_none_when_unset() {
        // Isolated from the process environment on purpose: clear both vars (they
        // are unset by default in this test process) rather than relying on
        // ambient state.
        std::env::remove_var("RESTACT_SECRETS_URL");
        std::env::remove_var("RESTACT_SECRETS_MOUNT");
        assert!(open_secrets_backend_from_env().is_none());
    }
}
