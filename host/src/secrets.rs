//! External secrets backend seam (two adapters) + its mediation (ADR-0087).
//!
//! Mirrors the shipped `trait Store` (`store.rs`) / `trait EventTransport`
//! (`events.rs`) idiom: a host-internal, `Send + Sync`, synchronous `io::Result`
//! trait with a fail-fast `ping()` and a `label()` for logs. The trait exists so a
//! user/app-level secret (a Stripe key, a service token) can be a named, governed,
//! rotatable resource whose VALUE never lands in the object store, a backup, an
//! event payload, or a log line — see ADR-0087's Context for the full case.
//!
//! **No guest verb, and no method on this module's own trait reachable from a
//! verb or an HTTP response, ever resolves a value.** `resolve()` exists for the
//! the mediated-egress splice's point-of-use resolution (ADR-0094), the deploy-time
//! length check of a verify secret (ADR-0161 D22) and the webhook key cache (ADR-0161 D17); each holds the
//! value in a `SecretValue`.
//! `put`/`delete`/`ping`/`label` DO have live production callers now — the
//! mediated mount (D4: `wasm_exec::data`'s `secret_seal`/
//! `secret_mount_delete`), whose own authorization/creation-gate/lock
//! logic lives in `wasm_exec::data` (it needs the per-object write lock and the
//! governed-creation/manage-tightening gates that live there); this module
//! carries the two backend adapters (the file backend here (D2, tranche a); the
//! OpenBao adapter in the feature-gated `secrets_openbao.rs`, tranche b) plus the
//! mediation's STANDALONE, engine-free pieces the mediation and the data plane
//! (`data_plane.rs`) both call: mount-pattern matching (`mount_matches`), the R1
//! reserved-member predicate (`is_mount_reserved_member`), the D6 birth `$policy`
//! stamp (`birth_policy_json`), RFC 3339 rendering (`rfc3339_utc`), and the D8
//! audit line (`audit`).

use crate::BootError;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::store::now_unix;

/// One resolved secret value, alive only while a request is being built.
///
/// Zeroizes on drop ([ADR-0087] D1). Its `Debug` prints a fixed marker, so a
/// `{:?}` on any structure that transitively holds one — a tracing span, a
/// panic message, an `unwrap` on a `Result` carrying it — cannot leak material.
/// There is deliberately NO `Display`, no `Serialize`, and no public accessor: the
/// accessors are crate-private and borrow, so a value is never copied out.
pub(crate) struct SecretValue(zeroize::Zeroizing<Vec<u8>>);

impl SecretValue {
    pub(crate) fn new(bytes: Zeroizing<Vec<u8>>) -> Self {
        Self(bytes)
    }

    /// The value's raw bytes, BORROWED — for the D7.1 scrubber, which needs the
    /// bytes as they went on the wire (an upstream echoes bytes, not `str`).
    pub(crate) fn expose_bytes(&self) -> &[u8] {
        &self.0
    }

    /// The value as `&str`, BORROWED — never a copy, never a lossy conversion.
    /// `None` when the material is not valid UTF-8, which the splicer refuses by
    /// name (`secret-not-utf8`) rather than mangling: "whole-value substitution,
    /// never interpretation" (D4.5) forbids sending U+FFFD in place of a
    /// credential byte, and `from_utf8_lossy` would additionally allocate a
    /// non-zeroized copy of the material to do it. Callers: the
    /// untyped connector's template substitutor (`substitute`, in `egress.rs`) and
    /// ADR-0095's typed `llm` splice, which writes the resolved value into its
    /// ONE fixed credential header slot directly (no template — D2 forbids a
    /// typed connector from carrying `splice` at all).
    pub(crate) fn expose_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.0).ok()
    }
}

impl std::fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the value, never its LENGTH (D9: "never values, never lengths").
        f.write_str("[redacted:secret]")
    }
}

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
/// response — `resolve()` is host-internal only: the mediated-egress splice (ADR-0094), the
/// deploy-time check of a verify secret (ADR-0161 D22) and the webhook key cache (ADR-0161 D17) call it.
pub trait SecretsBackend: Send + Sync {
    /// Create or rotate `key` to `value`: every put bumps the version. Returns
    /// metadata only — never echoes the value back.
    fn put(&self, key: &str, value: &[u8]) -> io::Result<SecretMeta>;
    /// Metadata for `key`, or `None` if it has never been put (or was deleted).
    fn meta(&self, key: &str) -> io::Result<Option<SecretMeta>>;
    /// Purge `key`. Idempotent: deleting an absent key is not an error (a crashed
    /// half-delete can complete on retry — the R5 posture this trait supports).
    fn delete(&self, key: &str) -> io::Result<()>;
    /// Resolve `key`'s current value. **Host-internal only** — its callers are
    /// the mediated-egress splice (ADR-0094), the deploy-time check of a
    /// verify secret (ADR-0161 D22) and the webhook key cache (ADR-0161 D17). The returned buffer zeroizes on drop.
    fn resolve(&self, key: &str) -> io::Result<Option<Zeroizing<Vec<u8>>>>;
    /// Fail-fast readiness/connectivity check, run at boot (D3): open/parse (file
    /// backend) or an authenticated round-trip (OpenBao, tranche b).
    fn ping(&self) -> io::Result<()>;
    /// Human label for logs (matches the `Store`/`Coordinator` convention).
    fn label(&self) -> &'static str;
}

/// A backend whose writes drop the webhook key cache's entry for the key (ADR-0161 D17), so a
/// rotated or deleted verify key stops serving on this node at once. Reads pass straight through:
/// the cache resolves through the inner backend.
pub(crate) struct InvalidatingBackend {
    inner: Arc<dyn SecretsBackend>,
    cache: Arc<crate::http_verb::webhook::keys::KeyCache>,
}

impl InvalidatingBackend {
    pub(crate) fn new(inner: Arc<dyn SecretsBackend>, cache: Arc<crate::http_verb::webhook::keys::KeyCache>) -> Self {
        Self { inner, cache }
    }
}

impl SecretsBackend for InvalidatingBackend {
    fn put(&self, key: &str, value: &[u8]) -> io::Result<SecretMeta> {
        // Invalidate whatever the write's outcome: a failed write may still have landed.
        let r = self.inner.put(key, value);
        self.cache.invalidate(key);
        r
    }
    fn meta(&self, key: &str) -> io::Result<Option<SecretMeta>> {
        self.inner.meta(key)
    }
    fn delete(&self, key: &str) -> io::Result<()> {
        let r = self.inner.delete(key);
        self.cache.invalidate(key);
        r
    }
    fn resolve(&self, key: &str) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        self.inner.resolve(key)
    }
    fn ping(&self) -> io::Result<()> {
        self.inner.ping()
    }
    fn label(&self) -> &'static str {
        self.inner.label()
    }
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
        SecretMeta { version: s.version, created_at_unix: s.created_at_unix, updated_at_unix: s.updated_at_unix }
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
        serde_json::from_slice(&bytes).map_err(|e| {
            // A `Category::Data` error (`invalid type`/`invalid value`/`missing
            // field`) Displays the offending JSON content VERBATIM -- so a
            // hand-seeded record of the wrong shape (a bare string instead of
            // the `{version,...,value_b64}` struct, say) would otherwise quote
            // the stored secret's own bytes into this fn's `io::Error`, which
            // reaches both stderr (`fatal:`, TARGET_SECRETS) and, on a live
            // backend error, an HTTP 503 `detail` (S-1).
            // Substitute a position-only message here; `Category::Syntax`/
            // `Category::Eof` never quote input (`"EOF while parsing a value at
            // line 1 column 0"`, `"expected value"`, ...), so those keep
            // `serde_json`'s own `Display` unchanged -- every existing byte pin
            // for an empty/malformed-syntax file stays byte-identical.
            if e.classify() == serde_json::error::Category::Data {
                io::Error::other(format!("invalid secrets-file record at line {} column {}", e.line(), e.column()))
            } else {
                io::Error::other(e)
            }
        })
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
        let rec =
            StoredSecret { version, created_at_unix, updated_at_unix: now, value_b64: std::mem::take(&mut *value_b64) };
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
            Some(s) => Some(Zeroizing::new(base64_decode(&s.value_b64).map_err(io::Error::other)?)),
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
        "file"
    }
}

/// Standard-alphabet, padded base64 — reuses the `base64` crate already in the
/// dependency tree (it backs HS256/JWK decoding elsewhere in this host), so
/// storing a value as JSON-safe text adds no new supply-chain surface.
///
/// `pub(crate)` (not private): the OpenBao adapter (`secrets_openbao.rs`, tranche
/// b) uses the exact same `value_b64` convention over KV v2's JSON body, so both
/// backends encode/decode identically — one source of truth, not two copies that
/// could drift (D2b's whole point).
pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes)
}

pub(crate) fn base64_decode(s: &str) -> Result<Vec<u8>, base64::DecodeError> {
    base64::Engine::decode(&base64::engine::general_purpose::STANDARD, s)
}

#[cfg(unix)]
fn set_owner_only_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn set_owner_only_permissions(_path: &Path) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "the secrets file backend requires unix filesystem permissions"))
}

/// Refuse (D3: the caller treats this as fatal) if `path`, or its containing
/// directory, admit group/other access. `path` must already exist.
///
/// `pub(crate)` (not private): the OpenBao adapter's token-file check
/// (`secrets_openbao.rs`, tranche b) reuses this exact function rather than a
/// second copy — ADR-0087 D2 states the token file gets "the same refusal the
/// file backend carries".
#[cfg(unix)]
pub(crate) fn check_secure_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let file_mode = fs::metadata(path)?.permissions().mode();
    if file_mode & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} has permissions {:o}, looser than 0600 (group/other access to a secrets file \
                 is refused)",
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
                     0600",
                    dir.display(),
                    dir_mode & 0o777
                ),
            ));
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn check_secure_permissions(_path: &Path) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "the secrets file backend requires unix filesystem permissions"))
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
    let tmp_name = format!("{stem}.{}.{}.tmp", std::process::id(), SECRETS_TMP_SEQ.fetch_add(1, Ordering::Relaxed));
    let tmp = match path.parent().filter(|d| !d.as_os_str().is_empty()) {
        Some(dir) => dir.join(tmp_name),
        None => PathBuf::from(tmp_name),
    };
    let staged = (|| -> io::Result<()> {
        let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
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
    Err(io::Error::new(io::ErrorKind::Unsupported, "the secrets file backend requires unix filesystem permissions"))
}

// ---------------------------------------------------------------------------
// Selection + boot interlocks (ADR-0087 D3).
// ---------------------------------------------------------------------------

fn env_opt(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|s| !s.is_empty())
}

/// The pure D3 decision: given the two env values and whether the `openbao`
/// Cargo feature is compiled in, what selection outcome is demanded? Factored out
/// from the refusal side effects (`open_secrets_backend_from_env`) so the
/// fail/pass matrix is unit-testable in-process — a fatal boot check can't
/// otherwise be exercised without spawning a subprocess, which this repo's
/// existing boot interlocks (`open_backends`'s bad `RESTACT_DATABASE_URL`, the
/// governed-creation gate in `server/serve.rs::serve`) also leave to the embedding
/// consumer's own smoke suite rather than a host unit test.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Selection {
    /// Both env vars unset: the feature does not exist. Byte-identical host.
    Off,
    /// `file:` (or `file://`) scheme: the path to open.
    File(String),
    /// Exactly one of URL/mount set — never half-on.
    FatalPartialConfig,
    /// `http(s)://` scheme, and the `openbao` Cargo feature IS compiled: the raw
    /// URL to open the OpenBao adapter against (tranche b). Whether the resulting
    /// open/ping actually succeeds is NOT decided here — `decide` stays pure and
    /// free of side effects (see the doc comment above); `open_secrets_backend_from_env`
    /// performs the (fallible, fatal-on-error) construction.
    OpenBao(String),
    /// `http(s)://` scheme, but the `openbao` Cargo feature is NOT compiled.
    /// Deliberately fatal rather than a warning-and-fallback — see the message at
    /// the call site.
    FatalOpenBaoNotCompiled,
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
                if openbao_compiled {
                    Selection::OpenBao(u.to_string())
                } else {
                    Selection::FatalOpenBaoNotCompiled
                }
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
/// backend that has already passed its fail-fast `ping()`, or is FATAL: emits a
/// [`crate::telemetry::facade::TARGET_SECRETS`] `error` event (which reaches
/// stderr, conditional on `RESTACT_LOG` — ADR-0100 B.6 cluster 7a; this may run
/// before the parent/worker split in a future tranche threads it through
/// `ExecCtx`, but today it is called from `serve()` only — see `server/serve.rs`) and
/// refuses to start with a `BootError`, matching the `open_backends` / governed-creation
/// precedents' posture.
pub(crate) fn open_secrets_backend_from_env() -> Result<Option<Arc<dyn SecretsBackend>>, BootError> {
    let url = env_opt("RESTACT_SECRETS_URL");
    let mount = env_opt("RESTACT_SECRETS_MOUNT");
    match decide(url.as_deref(), mount.as_deref(), cfg!(feature = "openbao")) {
        Selection::Off => Ok(None),
        Selection::File(path) => {
            let backend = match FileSecretsBackend::open(&path) {
                Ok(b) => b,
                Err(e) => {
                    tracing::error!(
                        target: crate::telemetry::facade::TARGET_SECRETS,
                        "fatal: cannot open RESTACT_SECRETS_URL={path}: {e}"
                    );
                    return Err(BootError::refused(format!("cannot open RESTACT_SECRETS_URL={path}: {e}")));
                }
            };
            if let Err(e) = backend.ping() {
                tracing::error!(
                    target: crate::telemetry::facade::TARGET_SECRETS,
                    "fatal: RESTACT_SECRETS_URL secrets file failed its boot check: {e}"
                );
                return Err(BootError::refused(format!("RESTACT_SECRETS_URL secrets file failed its boot check: {e}")));
            }
            println!("secrets: file backend at {path}");
            Ok(Some(Arc::new(backend)))
        }
        Selection::FatalPartialConfig => {
            tracing::error!(
                target: crate::telemetry::facade::TARGET_SECRETS,
                "fatal: RESTACT_SECRETS_URL and RESTACT_SECRETS_MOUNT must be set together — set both, or neither"
            );
            Err(BootError::refused(
                "RESTACT_SECRETS_URL and RESTACT_SECRETS_MOUNT must be set together — set both, or neither",
            ))
        }
        Selection::OpenBao(url) => open_openbao_backend(url),
        Selection::FatalOpenBaoNotCompiled => {
            tracing::error!(
                target: crate::telemetry::facade::TARGET_SECRETS,
                "fatal: RESTACT_SECRETS_URL selects the OpenBao backend (an http(s):// scheme), but this binary was built without the `openbao` Cargo feature. Deliberately fatal rather than a warning-and-fallback (the RESTACT_DATABASE_URL precedent): there is no functional fallback here — continuing would leave the configured mount an ordinary object prefix, where a client's {{\"value\":…}} PUT persists the secret in the object store, exactly the class this feature exists to remove. Rebuild with `--features openbao`, or point RESTACT_SECRETS_URL at a `file:` path."
            );
            Err(BootError::refused("RESTACT_SECRETS_URL selects the OpenBao backend (an http(s):// scheme), but this binary was built without the `openbao` Cargo feature. Deliberately fatal rather than a warning-and-fallback (the RESTACT_DATABASE_URL precedent): there is no functional fallback here — continuing would leave the configured mount an ordinary object prefix, where a client's {\"value\":…} PUT persists the secret in the object store, exactly the class this feature exists to remove. Rebuild with `--features openbao`, or point RESTACT_SECRETS_URL at a `file:` path."))
        }
        Selection::FatalUnknownScheme(u) => {
            // ADR-0100 D10: defence in depth — an
            // operator-chosen `RESTACT_SECRETS_URL` can carry a userinfo even
            // on a scheme this host doesn't recognize.
            //
            // ADR-0100 D10: `redact_secrets_url`
            // (not plain `redact_url`) so a query string riding along an
            // unrecognized-scheme URL (e.g. `ftp://host/secret?tok=...`)
            // never reaches this fatal line either.
            let u = crate::telemetry::redact_secrets_url(&u);
            tracing::error!(
                target: crate::telemetry::facade::TARGET_SECRETS,
                "fatal: RESTACT_SECRETS_URL='{u}' has an unrecognized scheme (expected file: or http(s)://)"
            );
            Err(BootError::refused(format!(
                "RESTACT_SECRETS_URL='{u}' has an unrecognized scheme (expected file: or http(s)://)"
            )))
        }
    }
}

/// Construct + boot-verify the OpenBao adapter (ADR-0087 D2/D3, tranche b) for a
/// `Selection::OpenBao(url)`. Split out from `open_secrets_backend_from_env`'s
/// match arm so the `#[cfg(feature = "openbao")]` / `#[cfg(not(...))]` split is
/// contained to one small function — the `open_backends` `postgres`-feature
/// precedent in `boot.rs`.
///
/// Reads `RESTACT_SECRETS_TOKEN_FILE` here (not in `decide`, which stays pure and
/// env-var-free beyond its explicit parameters) — an unset, unreadable, or
/// looser-than-0600 token file is FATAL (D3's dedicated row), exactly like a
/// bad/unreachable OpenBao endpoint.
///
/// ADR-0100 D2 plus hardening fix round 1's
/// I-1 addendum (2026-09-28), checked here BEFORE any parsing/network call
/// `OpenBaoSecretsBackend::open` would otherwise attempt, and on the RAW
/// string (never gated on a successful `url::Url::parse` — review m-1):
/// - **A2, userinfo is refused.** A `user:password@` authority in
///   `RESTACT_SECRETS_URL` is FATAL, naming the variable and never the value —
///   the backend credential is the token FILE (`RESTACT_SECRETS_TOKEN_FILE`),
///   never inline in the URL.
/// - **I-1, a query string or fragment is refused.** `?`/`#` anywhere in
///   `RESTACT_SECRETS_URL` is FATAL, naming the variable and never the
///   value — a query or fragment would otherwise leak through
///   `map_ureq_err`'s Transport arm, the boot-check fatal and an anonymous
///   runtime 503 `detail` (none of which `redact_secrets_url` reaches), and
///   is never functional for a KV v2 mount path (review I-1).
/// - **A1, plaintext http to a non-loopback host WARNs but still boots.**
///   OpenBao/Vault behind a private, unencrypted network segment is a real
///   (if discouraged) deployment shape, so this is a `warning:`, not a
///   refusal — unlike A2, which has no legitimate use. The loopback test
///   reuses [`host_is_loopback`], the SAME `url::Url`-parsed definition
///   [`jwks_url_is_secure`] uses, rather than a second hand-rolled scan (the
///   `http://evil.invalid#@127.0.0.1/…` smuggled-fragment class that defeated
///   a naive `/`-splitting check before the JWKS fix applies here too — a
///   fragment ends the authority, so `url::Url` reads the REAL host,
///   `evil.invalid`, not the smuggled loopback literal after `#@`).
///   The warning names ONLY `RESTACT_SECRETS_URL`, the scheme and the parsed
///   host — never a query string or the configured mount/path.
#[cfg(feature = "openbao")]
fn open_openbao_backend(url: String) -> Result<Option<Arc<dyn SecretsBackend>>, BootError> {
    // ADR-0100 hardening fix round 1 (I-1, 2026-09-28): both
    // checks below run on the RAW string, before `url::Url::parse` is ever
    // attempted. The previous shape gated the userinfo check on a
    // successful `url::Url::parse`, which an out-of-range port (e.g.
    // `http://c7suser:SENTINELPW@127.0.0.1:99999`) fails — silently
    // skipping A2 (review m-1). A raw scan of the authority can't be
    // skipped this way. Precedent: the identical shape at `telemetry.rs`'s
    // OTLP endpoint refusal (`has_userinfo`, `EndpointUserinfo`/
    // `EndpointQuery`, C.7a review M-2) — not shared code (that helper
    // lives inside the `otel`-feature-gated `exporting` submodule and is
    // unavailable to this cfg), but the same conservative rule.
    //
    // A2, applied to the raw authority: ANY `@` before the first `/`, `?`
    // or `#` after `://` (or anywhere in a scheme-less value) refuses. This
    // is also what stops the `#@127.0.0.1`-style smuggled-fragment shape
    // from reaching A1's loopback check below with a userinfo intact — a
    // fragment marker found before the `@` means the `@` never lands in
    // the raw authority at all.
    let raw_authority = url.split_once("://").map_or(url.as_str(), |(_, rest)| rest);
    let raw_authority_end = raw_authority.find(['/', '?', '#']).unwrap_or(raw_authority.len());
    if raw_authority[..raw_authority_end].contains('@') {
        tracing::error!(
            target: crate::telemetry::facade::TARGET_SECRETS,
            "fatal: RESTACT_SECRETS_URL carries userinfo (a user:password@ authority), which is refused — configure the OpenBao credential via RESTACT_SECRETS_TOKEN_FILE instead"
        );
        return Err(BootError::refused("RESTACT_SECRETS_URL carries userinfo (a user:password@ authority), which is refused — configure the OpenBao credential via RESTACT_SECRETS_TOKEN_FILE instead"));
    }
    // I-1: a query string or fragment is refused outright, checked on the
    // RAW string as a whole (not just the authority) so it can't be routed
    // around by putting one past the mount path either. Before this fix, a
    // query/fragment reached `map_ureq_err`'s Transport arm, the boot-check
    // fatal (which embeds that same `io::Error`), and an anonymous runtime
    // 503 `detail` verbatim — `redact_url_in` there strips userinfo only —
    // and A3's `redact_secrets_url` only covered two of those five echo
    // sites (`parse_openbao_url`'s own fatals and the cannot-open closure
    // below). Refusing at the front door closes all five at once: the same
    // precedent as the OTLP endpoint refusal (`EndpointQuery` above) — a
    // KV v2 mount path is a plain URL, a query before the first `/` sends
    // the boot ping to `/`, and a query appended after the mount mangles
    // every KV path the request line would otherwise carry, so nothing
    // functional is lost.
    if url.contains(['?', '#']) {
        tracing::error!(
            target: crate::telemetry::facade::TARGET_SECRETS,
            "fatal: RESTACT_SECRETS_URL carries a query string or fragment (`?`/`#`), which is refused — an OpenBao KV v2 mount path is a plain URL"
        );
        return Err(BootError::refused("RESTACT_SECRETS_URL carries a query string or fragment (`?`/`#`), which is refused — an OpenBao KV v2 mount path is a plain URL"));
    }
    if let Ok(parsed) = url::Url::parse(&url) {
        if parsed.scheme() == "http" {
            if let Some(host) = parsed.host() {
                if !crate::host_is_loopback(&host) {
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_SECRETS,
                        "warning: RESTACT_SECRETS_URL uses plaintext http to a non-loopback host ({host}) — OpenBao traffic (tokens and secret values) crosses the network unencrypted; use https or restrict the endpoint to loopback"
                    );
                }
            }
        }
    }
    let Some(token_file) = env_opt("RESTACT_SECRETS_TOKEN_FILE") else {
        tracing::error!(
            target: crate::telemetry::facade::TARGET_SECRETS,
            "fatal: RESTACT_SECRETS_URL selects the OpenBao backend, but RESTACT_SECRETS_TOKEN_FILE is not set — the backend credential is a token FILE, never inline env"
        );
        return Err(BootError::refused("RESTACT_SECRETS_URL selects the OpenBao backend, but RESTACT_SECRETS_TOKEN_FILE is not set — the backend credential is a token FILE, never inline env"));
    };
    let backend = match crate::secrets_openbao::OpenBaoSecretsBackend::open(&url, &token_file) {
        Ok(b) => b,
        Err(e) => {
            // `url` may carry userinfo or a query if a caller skipped the raw-string check at the top
            // of `open_openbao_backend`, so redact it before logging (ADR-0100 D10).
            let url = crate::telemetry::redact_secrets_url(&url);
            tracing::error!(
                target: crate::telemetry::facade::TARGET_SECRETS,
                "fatal: cannot open the OpenBao secrets backend at RESTACT_SECRETS_URL={url} (RESTACT_SECRETS_TOKEN_FILE={token_file}): {e}"
            );
            return Err(BootError::refused(format!("cannot open the OpenBao secrets backend at RESTACT_SECRETS_URL={url} (RESTACT_SECRETS_TOKEN_FILE={token_file}): {e}")));
        }
    };
    if let Err(e) = backend.ping() {
        tracing::error!(
            target: crate::telemetry::facade::TARGET_SECRETS,
            "fatal: RESTACT_SECRETS_URL OpenBao backend failed its boot check: {e}"
        );
        return Err(BootError::refused(format!("RESTACT_SECRETS_URL OpenBao backend failed its boot check: {e}")));
    }
    // ADR-0100 D10: shadow with the
    // redacted form so this boot banner's userinfo never reaches stdout, while
    // keeping the named-capture format string's literal source text (and this
    // site's `STDOUT_RESIDUAL_D3` allowlist fragment) unchanged.
    //
    // ADR-0100 D10: `redact_secrets_url` so a
    // query string never reaches this success banner either.
    let url = crate::telemetry::redact_secrets_url(&url);
    println!("secrets: openbao backend at {url}");
    Ok(Some(Arc::new(backend)))
}

/// `decide` only returns `Selection::OpenBao` when it was called with
/// `openbao_compiled: true` (see its match arm), and the sole caller,
/// `open_secrets_backend_from_env`, always passes `cfg!(feature = "openbao")` —
/// so this arm is unreachable in a build where the feature is off. Kept as a real
/// function (not inlined into the match) so both cfg variants have the identical
/// shape or the compiler catches drift.
#[cfg(not(feature = "openbao"))]
fn open_openbao_backend(_url: String) -> Result<Option<Arc<dyn SecretsBackend>>, BootError> {
    unreachable!("Selection::OpenBao is only constructed when the `openbao` feature is compiled")
}

// ---------------------------------------------------------------------------
// The mediated mount (ADR-0087 D4-D8, tranche c). Pure/standalone pieces live
// here so they are unit-testable without the engine; the mediation's
// authority-bearing logic (the per-object write lock, the creation gate, the
// backend forward) lives in `wasm_exec::data` (`ExecCtx`/`WasmtimeExecutor`),
// which is the only place that already holds the per-object write lock and the
// governed-creation/manage-tightening gates this reuses rather than
// reimplements (D5: "arrive from the founding spec for free").
// ---------------------------------------------------------------------------

/// ADR-0087 D3: `RESTACT_SECRETS_MOUNT`'s value, but ONLY when
/// `RESTACT_SECRETS_URL` is ALSO set (the same both-or-neither rule `decide`
/// enforces for the backend). Read from ONE source by every consumer that needs
/// the mount PATTERN without needing the backend itself:
/// `ExecCtx::secrets_mount_pattern` (R1's verb-tier `value`/`version` refusal)
/// and `AppState::secrets_mount` (D7's discovery token + the data-plane
/// mediation's own mount check). A `RESTACT_ISOLATION=process` worker's
/// environment holds neither variable (the URL can name the credentials file),
/// so the parent hands it the resolved pattern in the request
/// (`WireRequest::secrets_mount_pattern`). A caller never re-validates the
/// URL scheme or backend reachability here: `serve()`'s boot check has already
/// exited on any misconfiguration.
pub(crate) fn secrets_mount_pattern_from_env() -> Option<String> {
    secrets_mount_pattern(env_opt("RESTACT_SECRETS_URL").as_deref(), env_opt("RESTACT_SECRETS_MOUNT").as_deref())
}

/// The pure half of [`secrets_mount_pattern_from_env`]: the mount pattern when BOTH values are
/// set, `None` otherwise (restact#1030: tests call this, never mutating the process environment).
pub(crate) fn secrets_mount_pattern(url: Option<&str>, mount: Option<&str>) -> Option<String> {
    match (url, mount) {
        (Some(_), Some(mount)) => Some(mount.to_string()),
        _ => None,
    }
}

/// ADR-0131 D5: the mount pattern `restactd reown` skips, from the server's own decision
/// function and without opening a backend. `Ok(None)` when both variables are unset; `Err` is the
/// reason a server would refuse to start with the pair.
pub(crate) fn mount_pattern_for_command(url: Option<&str>, mount: Option<&str>) -> Result<Option<String>, String> {
    match decide(url, mount, cfg!(feature = "openbao")) {
        Selection::Off => Ok(None),
        Selection::File(_) | Selection::OpenBao(_) => Ok(mount.map(str::to_string)),
        Selection::FatalPartialConfig => {
            Err("RESTACT_SECRETS_URL and RESTACT_SECRETS_MOUNT must be set together; set both, or neither".into())
        }
        Selection::FatalOpenBaoNotCompiled => Err(
            "RESTACT_SECRETS_URL names an http(s) OpenBao backend, but this binary was built without the `openbao` feature".into(),
        ),
        Selection::FatalUnknownScheme(_) => {
            Err("RESTACT_SECRETS_URL must start with file:, http:// or https://".into())
        }
    }
}

/// ADR-0087 D4: does concrete object path `path` match mount PATTERN `pattern`
/// (the founding route-pattern grammar this host uses everywhere else: a
/// `{...}`-wrapped segment matches any single non-empty segment, every other
/// segment matches literally, and segment COUNTS must match exactly — a mount
/// names one addressable object shape, e.g. `ws/{ws}/secrets/{name}`, never a
/// subtree)? A standalone reimplementation rather than reusing
/// `registry::pattern_matches` — that function's `Seg`/parsing types are
/// private to the registry module, and the grammar itself is one well-
/// established host convention, not new surface.
pub(crate) fn mount_matches(pattern: &str, path: &str) -> bool {
    let pat: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let seg: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    pat.len() == seg.len() && pat.iter().zip(seg.iter()).all(|(p, s)| is_wild_segment(p) || p == s)
}

/// What every write below a secrets mount path is told. It names neither the path nor the pattern.
pub(crate) const BELOW_MOUNT_REFUSAL: &str = "an object cannot be written below a secrets mount path; \
     a secret's name has no '/', and its value is sent to the 'seal' verb";

/// Is `path` below a slot: does a proper prefix of it match the mount? Nothing is written there (restactd#2531).
pub(crate) fn below_mount(pattern: &str, path: &str) -> bool {
    let slot = pattern.split('/').filter(|s| !s.is_empty()).count();
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    // A mount of no segments has nothing below it: its empty prefix would match every path.
    slot > 0 && segments.len() > slot && mount_matches(pattern, &segments[..slot].join("/"))
}

pub(crate) fn is_wild_segment(seg: &str) -> bool {
    seg.len() > 2 && seg.starts_with('{') && seg.ends_with('}')
}

/// ADR-0087 R1: is `name` one of the two mount-reserved members (`value`,
/// `version`) AND does `object_path` fall under the configured mount? Shared by
/// every verb-tier write site (`object.set`'s bound path, `object.set-at`,
/// `object.set-at-if`, and the atomic-invocation buffered foreign write) so the
/// refusal is defined once and reads identically on every executor backend.
/// `mount_pattern: None` (the feature not configured) makes this always
/// `false` — byte-identical to before this ADR.
pub(crate) fn is_mount_reserved_member(mount_pattern: Option<&str>, object_path: &str, name: &str) -> bool {
    (name == "value" || name == "version")
        && mount_pattern.map(|pattern| mount_matches(pattern, object_path)).unwrap_or(false)
}

/// The boot log: one warning per stored definition the server's `seal` shadows.
pub(crate) fn warn_shadowed_seal(shadowed: &[crate::registry::Shadowed]) {
    // Stored routes are tenant text and unbounded in number, so the lines are capped.
    const LINES: usize = 20;
    for s in shadowed.iter().take(LINES) {
        let rest = if s.wholly { "" } else { " for paths on the mount; it still serves its other paths" };
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_BOOT,
            "warning: on the secrets mount the server-provided seal answers in place of the verb {}{rest}",
            crate::egress::escape_field(&s.route)
        );
    }
    if shadowed.len() > LINES {
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_BOOT,
            "warning: on the secrets mount the server-provided seal answers in place of {} more stored verbs, not listed",
            shadowed.len() - LINES
        );
    }
}

/// Is `object_path` under the host's configured secrets mount? The one answer the
/// HTTP layer asks (accessor dispatch, `OPTIONS`/`Allow`, the `seal` edge, the data plane's `PUT`
/// refusal and `DELETE`), so those sites cannot drift apart. Always `false` with no mount configured.
pub(crate) fn is_mount_path(state: &crate::app_state::AppState, object_path: &str) -> bool {
    state.secrets_mount.as_deref().is_some_and(|pattern| mount_matches(pattern, object_path))
}

/// [`below_mount`] under the configured mount, as the HTTP layer asks it.
pub(crate) fn is_below_mount_path(state: &crate::app_state::AppState, object_path: &str) -> bool {
    state.secrets_mount.as_deref().is_some_and(|pattern| below_mount(pattern, object_path))
}

/// Is `name` the `value` member of an object under the configured mount? A slot's value
/// lives only in the backend, so no read path may surface a stored `value` member there.
pub(crate) fn is_mount_value_member(mount_pattern: Option<&str>, object_path: &str, name: &str) -> bool {
    name == "value" && mount_pattern.is_some_and(|pattern| mount_matches(pattern, object_path))
}

/// Is `name` one of the lists a secret reference keeps of who may use it (`connectors`, `verifiers`)? Only the
/// reference's own stored value counts, so no read fills one in from an ancestor or a declared default.
pub(crate) fn is_mount_list_member(mount_pattern: Option<&str>, object_path: &str, name: &str) -> bool {
    matches!(name, "connectors" | "verifiers")
        && mount_pattern.is_some_and(|pattern| mount_matches(pattern, object_path))
}

/// ADR-0087 D6/R4: the born-owner-only, UNMARKED `$policy` stamp every
/// mediated CREATION injects into its own creating write (never a second
/// step) — `read`/`write`/`delete`: `["owner"]`. Unmarked (D6.4): a reference
/// governs only itself, never a subtree. Serialized through the SAME
/// `ObjectPolicyRecord` shape the ordinary client `$policy` write path uses
/// (`data_plane.rs`), so the stored value round-trips through `?meta=policy`
/// exactly like any other stored policy.
pub(crate) fn birth_policy_json() -> String {
    let rec = crate::store::ObjectPolicyRecord {
        read: vec!["owner".to_string()],
        write: vec!["owner".to_string()],
        delete: vec!["owner".to_string()],
        inherit: false,
    };
    serde_json::to_string(&rec).unwrap_or_default()
}

/// ADR-0087 R1 (amended): the refusal detail for a creating write at the mount whose own `$policy`
/// grants more than the owner, or `None` when it is owner-only. Judged by what the stored record would
/// grant: an omitted or empty `read` list falls back to the object default (public read), so it is
/// broader too; an unparseable value fails closed. An `inherit` mark widens no access to the reference itself.
/// The detail names the rule, never a principal.
pub(crate) fn birth_policy_refusal(raw: Option<&str>) -> Option<String> {
    use crate::policy::Subject;
    let raw = raw?;
    let only_owner = |l: &[Subject]| !l.is_empty() && l.iter().all(|s| *s == Subject::Owner);
    let owner_only = serde_json::from_str::<crate::store::ObjectPolicyRecord>(raw).is_ok_and(|rec| {
        let p = rec.to_policy();
        only_owner(&p.read) && only_owner(&p.write) && only_owner(&p.delete)
    });
    (!owner_only).then(|| "a secret reference is born owner-only; widen its policy after creating it".to_string())
}

/// ADR-0087 R1/D5: an RFC 3339 (UTC, second precision, `Z` suffix) rendering of
/// a unix-seconds timestamp — the founding draft's `$create_time`/
/// `$update_time` system-field format (draft §Representations). Dependency-
/// free: the host has no date/time crate in its default dependency tree (the
/// `postgres`/`openbao` precedent — this feature must not tax a build that
/// never configures a mount), so this hand-rolls the well-known
/// days-since-epoch → civil-date algorithm (Howard Hinnant's `civil_from_days`,
/// public domain, the same one libc++/abseil ship) rather than adding a crate
/// for two output-only fields.
///
/// The rendering is fixed-width: an instant past 9999-12-31T23:59:59Z (a
/// backend may report any year) is clamped to it.
pub(crate) fn rfc3339_utc(unix_secs: u64) -> String {
    const LAST_INSTANT: u64 = 253_402_300_799;
    let secs = unix_secs.min(LAST_INSTANT) as i64;
    let days = secs.div_euclid(86400);
    let time_of_day = secs.rem_euclid(86400);
    let (h, m, s) = (time_of_day / 3600, (time_of_day / 60) % 60, time_of_day % 60);
    let (y, mo, d) = civil_from_days(days);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

/// Howard Hinnant's `civil_from_days`: the proleptic-Gregorian civil date
/// `(year, month, day)` for `z` days since the 1970-01-01 epoch. Pure integer
/// arithmetic, correct for the full `i64` range this host will ever see
/// (unix-seconds timestamps for centuries around the present).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// ADR-0087 D8: a metadata-only audit record for a mediated-mount operation —
/// who, which secret NAME, which operation, outcome, when. **Never a value,
/// never a value length.** ADR-0100 D4 (rule 8): `path`/`object_path` is the concrete object path
/// the caller asked to mount, so this event rides
/// [`crate::telemetry::facade::TARGET_GUEST_AUDIT_SECRETS`]
/// (`restact.guest.audit.secrets`) — `export_filter`'s wholesale
/// `restact.guest.` exclusion (D4/D6) keeps it off any exporter, but it still
/// reaches stderr (conditional on `RESTACT_LOG`, like every other converted
/// diagnostic) unless an operator explicitly silences that target; this is
/// safe on the parent's stdout-unconstrained path regardless (the mediation
/// only ever runs in the server process — never the `RESTACT_WORKER` re-exec
/// path, which never serves the HTTP data plane).
pub(crate) fn audit(op: &str, object_path: &str, principal: &str, outcome: &str) {
    // `object_path` is the HTTP caller's own once-decoded route parameter and
    // `principal` is the caller's subject -- both influenced by the caller as
    // far as the identity authority/router permit (the
    // one D8 audit line ADR-0100 D10's `access_log` escaping did not yet
    // reach). Unescaped, a `%0A` splits this line into a truncated real
    // record plus a caller-authored second `secrets-audit` line, and a `%20`
    // lets a naive reader see a forged field ahead of the real one.
    // `crate::egress::escape_field` is the SAME treatment `access_log` already
    // applies to its own caller-influenced `subject` (`server/access_log.rs`).
    let object_path = crate::egress::escape_field(object_path);
    let principal = crate::egress::escape_field(principal);
    tracing::info!(
        target: crate::telemetry::facade::TARGET_GUEST_AUDIT_SECRETS,
        "secrets-audit: op={op} path={object_path} principal={principal} outcome={outcome} ts={}",
        crate::store::now_unix()
    );
}

/// [`audit`] for a value write that re-governed a legacy policy-less slot (still
/// `op=rotate`: not a birth): the marker rides right after `outcome=ok`
/// (`outcome=ok restamped=true`), so operators can list the slots that had been
/// exposed while the one pinned `audit` format string stays byte-identical.
pub(crate) fn audit_restamp(op: &str, object_path: &str, principal: &str, outcome: &str, restamped: bool) {
    if restamped {
        audit(op, object_path, principal, &format!("{outcome} restamped=true"));
    } else {
        audit(op, object_path, principal, outcome);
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

/// Test fixtures for the secrets-file tests (restact#333). The file backend
/// correctly refuses a group- or world-writable containing directory, and
/// `tempdir()` / `create_dir_all` give `0777 & ~umask`, which is 0775 under the
/// common umask 002. These make the directory 0700 so a test no longer depends
/// on the shell's umask.
#[cfg(test)]
pub(crate) mod test_dirs {
    use std::path::Path;

    /// Restrict `dir` to its owner (0700).
    pub(crate) fn make_private(dir: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    }

    /// A fresh 0700 temp directory, whatever the umask.
    pub(crate) fn private_tempdir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        make_private(dir.path());
        dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_path() -> (tempfile::TempDir, PathBuf) {
        let dir = super::test_dirs::private_tempdir();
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
        assert_eq!(decide(Some("file:/tmp/x.json"), None, false), Selection::FatalPartialConfig);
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
    fn decide_is_fatal_for_an_http_scheme_url_when_openbao_is_not_compiled() {
        assert_eq!(
            decide(Some("https://vault.internal"), Some("ws/{ws}/secrets/{name}"), false),
            Selection::FatalOpenBaoNotCompiled
        );
        assert_eq!(
            decide(Some("http://127.0.0.1:8200"), Some("ws/{ws}/secrets/{name}"), false),
            Selection::FatalOpenBaoNotCompiled
        );
    }

    #[test]
    fn decide_selects_openbao_for_an_http_scheme_url_when_the_feature_is_compiled() {
        assert_eq!(
            decide(Some("https://vault.internal/secret"), Some("ws/{ws}/secrets/{name}"), true),
            Selection::OpenBao("https://vault.internal/secret".to_string())
        );
        assert_eq!(
            decide(Some("http://127.0.0.1:8200/secret"), Some("ws/{ws}/secrets/{name}"), true),
            Selection::OpenBao("http://127.0.0.1:8200/secret".to_string())
        );
    }

    #[test]
    fn decide_is_fatal_for_an_unrecognized_scheme() {
        assert_eq!(
            decide(Some("s3://bucket/key"), Some("ws/{ws}/secrets/{name}"), false),
            Selection::FatalUnknownScheme("s3://bucket/key".to_string())
        );
    }

    // ---- ADR-0087 D4-D8 (tranche c): the mediated mount's pure/standalone pieces ----

    #[test]
    fn secrets_mount_pattern_is_both_or_neither() {
        // Pure: no process-environment mutation (restact#1030), so it cannot race a spawned
        // host or another test.
        let m = "ws/{ws}/secrets/{name}";
        assert_eq!(secrets_mount_pattern(None, None), None, "both unset");
        assert_eq!(secrets_mount_pattern(Some("file:/tmp/x.json"), None), None, "url only (partial)");
        assert_eq!(secrets_mount_pattern(None, Some(m)), None, "mount only (partial)");
        assert_eq!(secrets_mount_pattern(Some("file:/tmp/x.json"), Some(m)), Some(m.to_string()), "both set");
    }

    #[test]
    fn below_mount_is_a_proper_prefix_match() {
        let two = "ws/{ws}/secrets/{group}/{name}";
        for (pattern, path, want) in [
            ("ws/{ws}/secrets/{name}", "ws/w1/secrets/one", false),
            ("ws/{ws}/secrets/{name}", "ws/w1/secrets", false),
            ("ws/{ws}/secrets/{name}", "ws/w1", false),
            ("ws/{ws}/secrets/{name}", "ws", false),
            ("ws/{ws}/secrets/{name}", "", false),
            ("ws/{ws}/secrets/{name}", "ws/w1/secrets/one/deep", true),
            ("ws/{ws}/secrets/{name}", "ws/w1/secrets/one/deep/er", true),
            ("ws/{ws}/secrets/{name}", "ws/w1/Secrets/one/deep", false),
            ("ws/{ws}/secrets/{name}", "WS/w1/secrets/one/deep", false),
            ("ws/{ws}/secrets/{name}", "ws/w1/secret/one/deep", false),
            (two, "ws/w1/secrets/one", false),
            (two, "ws/w1/secrets/one/deep", false),
            (two, "ws/w1/secrets/one/deep/er", true),
            ("{name}", "top", false),
            ("{name}", "a/b", true),
            ("/", "a/b", false),
        ] {
            assert_eq!(below_mount(pattern, path), want, "{pattern} {path}");
        }
    }

    #[test]
    fn mount_matches_wildcards_one_segment_each() {
        assert!(mount_matches("ws/{ws}/secrets/{name}", "ws/w1/secrets/stripe-key"));
        // Segment count must match exactly — a mount names one object shape,
        // never a subtree.
        assert!(!mount_matches("ws/{ws}/secrets/{name}", "ws/w1/secrets"));
        assert!(!mount_matches("ws/{ws}/secrets/{name}", "ws/w1/secrets/stripe-key/extra"));
        // A literal segment must match literally.
        assert!(!mount_matches("ws/{ws}/secrets/{name}", "app/w1/secrets/stripe-key"));
        // A single-segment mount (`{name}` alone) matches a single-segment path.
        assert!(mount_matches("{name}", "top-level-secret"));
        assert!(!mount_matches("{name}", "a/b"));
        // Empty/degenerate inputs never match (no segments on either side except
        // both-empty, which — no mount pattern is ever the empty string in
        // practice, but the function must not panic).
        assert!(!mount_matches("ws/{ws}", ""));
    }

    #[test]
    fn is_mount_reserved_member_gates_on_name_and_mount_match() {
        let pat = Some("ws/{ws}/secrets/{name}");
        assert!(is_mount_reserved_member(pat, "ws/w1/secrets/k", "value"));
        assert!(is_mount_reserved_member(pat, "ws/w1/secrets/k", "version"));
        // A non-reserved name is never caught, even under the mount.
        assert!(!is_mount_reserved_member(pat, "ws/w1/secrets/k", "notes"));
        // The mount pattern must actually match the path.
        assert!(!is_mount_reserved_member(pat, "ws/w1/pages/k", "value"));
        // No mount configured (`None`) → always false, byte-identical to before
        // this ADR.
        assert!(!is_mount_reserved_member(None, "ws/w1/secrets/k", "value"));
    }

    #[test]
    fn birth_policy_json_is_owner_only_and_unmarked() {
        let json = birth_policy_json();
        let rec: crate::store::ObjectPolicyRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(rec.read, vec!["owner".to_string()]);
        assert_eq!(rec.write, vec!["owner".to_string()]);
        assert_eq!(rec.delete, vec!["owner".to_string()]);
        assert!(!rec.inherit, "D6.4: the stamp is UNMARKED — a reference governs only itself");
    }

    #[test]
    fn birth_policy_refusal_admits_only_owner_only_records() {
        let ok = |p: &str| assert_eq!(birth_policy_refusal(Some(p)), None, "{p}");
        let no = |p: &str| assert!(birth_policy_refusal(Some(p)).is_some(), "{p}");
        assert_eq!(birth_policy_refusal(None), None, "no own policy is the stamp's case");
        ok(&birth_policy_json());
        ok(r#"{"read":["owner"]}"#);
        ok(r#"{"read":["owner"],"write":["owner"]}"#);
        no(r#"{"write":["owner"]}"#); // an omitted read is the public default
        no(r#"{"read":[],"write":["owner"],"delete":["owner"]}"#);
        no(r#"{"read":["owner","sub:bob"]}"#);
        no(r#"{"read":["owner"],"delete":["public"]}"#);
        ok(r#"{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}"#);
        no("not json");
    }

    #[test]
    fn rfc3339_utc_renders_known_timestamps() {
        // Unix epoch.
        assert_eq!(rfc3339_utc(0), "1970-01-01T00:00:00Z");
        // A well-known round value: 2000-01-01T00:00:00Z.
        assert_eq!(rfc3339_utc(946_684_800), "2000-01-01T00:00:00Z");
        // A leap-year boundary: 2000-02-29T00:00:00Z (2000 IS a leap year — divisible
        // by 400).
        assert_eq!(rfc3339_utc(951_782_400), "2000-02-29T00:00:00Z");
        // 2021-01-01T00:00:00Z.
        assert_eq!(rfc3339_utc(1_609_459_200), "2021-01-01T00:00:00Z");
        // Time-of-day component renders correctly, not just midnight.
        assert_eq!(rfc3339_utc(1_609_459_200 + 3661), "2021-01-01T01:01:01Z");
        // Fixed width to the last instant of year 9999; anything later clamps to it.
        assert_eq!(rfc3339_utc(253_402_300_799), "9999-12-31T23:59:59Z");
        assert_eq!(rfc3339_utc(253_402_300_800), "9999-12-31T23:59:59Z");
        assert_eq!(rfc3339_utc(u64::MAX), "9999-12-31T23:59:59Z");
    }

    #[test]
    fn civil_from_days_round_trips_a_wide_span() {
        // A pure sanity sweep: every day for ~50 years converts to a MONOTONICALLY
        // increasing (y, m, d) with valid ranges — catches an off-by-one in the
        // arithmetic that a handful of spot values could miss.
        let mut prev: Option<(i64, u32, u32)> = None;
        for days in 0..(365 * 50) {
            let (y, m, d) = civil_from_days(days);
            assert!((1..=12).contains(&m), "month out of range: {m}");
            assert!((1..=31).contains(&d), "day out of range: {d}");
            if let Some((py, pm, pd)) = prev {
                let increased = (y, m, d) > (py, pm, pd);
                assert!(increased, "dates must strictly increase: ({py},{pm},{pd}) -> ({y},{m},{d})");
            }
            prev = Some((y, m, d));
        }
    }
}
