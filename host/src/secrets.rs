//! The secrets backend (ADR-0087): the trait the server stores a secret's value through, the file backend, the choice
//! made at boot and the audit line. The OpenBao backend is in `secrets_openbao.rs`.
//!
//! A value is kept by the secret's name and a version, and only the record behind `/secrets`
//! (`wasm_exec/data/secret_records.rs`) says which version is in service. **No verb and no HTTP response ever resolves a
//! value**: `resolve` is for the secret lookup (`secret_lookup.rs`) and the webhook key cache (ADR-0161 D17).

use crate::BootError;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

/// One secret value, alive only while it is used. An embedder's [`crate::SecretLookup`] makes one from the
/// bytes or the string it holds, with `into()`; the buffer is taken over, not copied.
///
/// It is wiped when dropped, and its `Debug` prints a fixed marker, so a `{:?}` on anything that holds one cannot
/// leak it. There is no `Display`, no `Serialize` and no public way to read it back.
pub struct SecretValue(zeroize::Zeroizing<Vec<u8>>);

impl From<Vec<u8>> for SecretValue {
    fn from(bytes: Vec<u8>) -> Self {
        Self(Zeroizing::new(bytes))
    }
}

impl From<String> for SecretValue {
    fn from(text: String) -> Self {
        text.into_bytes().into()
    }
}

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

/// A store for the values of secrets (ADR-0087 D1). A value is kept by the secret's name and the version that its record
/// gave it, so a value that no record names any more can never serve the name again.
///
/// No method here returns a value to anything reachable from a verb or an HTTP response: `resolve()` is host-internal
/// only, called by the secret lookup (`secret_lookup.rs`) and the webhook key cache (ADR-0161 D17).
pub trait SecretsBackend: Send + Sync {
    /// Keep `value` as `version` of `key`. The caller never gives one version two values.
    fn put(&self, key: &str, version: &str, value: &[u8]) -> io::Result<()>;
    /// Remove `version` of `key`. One that is not there counts as removed, so a delete that failed half way completes on
    /// retry.
    fn delete(&self, key: &str, version: &str) -> io::Result<()>;
    /// Remove each `(key, version)` in turn, up to the first that fails.
    fn purge(&self, values: &[(String, String)]) -> io::Result<()> {
        values.iter().try_for_each(|(key, version)| self.delete(key, version))
    }
    /// The value kept as exactly `version` of `key`. **Host-internal only.** The returned buffer zeroizes on drop.
    fn resolve(&self, key: &str, version: &str) -> io::Result<Option<Zeroizing<Vec<u8>>>>;
    /// Fail-fast readiness/connectivity check, run at boot (D3): open/parse (file backend) or an authenticated
    /// round-trip (OpenBao).
    fn ping(&self) -> io::Result<()>;
}

/// A backend whose writes drop the webhook key cache's entries for the key (ADR-0161 D17), so a rotated or deleted
/// verify key leaves this node's memory at once. Reads pass straight through: the cache resolves through the inner
/// backend.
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
    // Each write invalidates whatever its outcome: a failed one may still have landed.
    fn put(&self, key: &str, version: &str, value: &[u8]) -> io::Result<()> {
        let r = self.inner.put(key, version, value);
        self.cache.invalidate(key);
        r
    }
    fn delete(&self, key: &str, version: &str) -> io::Result<()> {
        let r = self.inner.delete(key, version);
        self.cache.invalidate(key);
        r
    }
    fn purge(&self, values: &[(String, String)]) -> io::Result<()> {
        let r = self.inner.purge(values);
        for (key, _) in values {
            self.cache.invalidate(key);
        }
        r
    }
    fn resolve(&self, key: &str, version: &str) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        self.inner.resolve(key, version)
    }
    fn ping(&self) -> io::Result<()> {
        self.inner.ping()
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
    value_b64: String,
}

/// The longest `value` a secret takes, in bytes. An answer of OpenBao is read up to 64 KiB and holds the value in base64, and
/// the file backend reads every value for each use.
pub(crate) const MAX_VALUE_BYTES: usize = 32 * 1024;

/// The map's key for one version of a secret. A name never holds a `:`, so no two pairs share a key.
fn map_key(key: &str, version: &str) -> String {
    format!("{key}:{version}")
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
/// cycles against in-process callers, and a lock on a file beside it against other
/// servers that share the file: without it each would write back what the other changed.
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
        let backend = Self { path, lock: Mutex::new(()) };
        if !backend.path.exists() {
            let _lock = backend.lock_file()?;
            // Another server may have made it, and stored in it, by the time the lock is held.
            if !backend.path.exists() {
                backend.write_map(&SecretsMap::new())?;
            }
        }
        check_secure_permissions(&backend.path)?;
        Ok(backend)
    }

    /// Holds out every other server that shares the file until it is dropped. A file of its own, since the secrets file is
    /// replaced by each write. A read takes no lock: the replacement is one rename.
    fn lock_file(&self) -> io::Result<fs::File> {
        let mut path = self.path.clone().into_os_string();
        path.push(".lock");
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(path)?;
        file.lock()?;
        Ok(file)
    }

    /// One change of the file: `change` says whether there is something to write back.
    fn rewrite(&self, change: impl FnOnce(&mut SecretsMap) -> bool) -> io::Result<()> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let _lock = self.lock_file()?;
        let mut map = self.read_map()?;
        let result = if change(&mut map) { self.write_map(&map) } else { Ok(()) };
        zeroize_map(&mut map);
        result
    }

    /// Refuses a file that holds entries of an earlier version, whose keys name no version. No secret can use them, a write
    /// would keep them for good, and the host that wrote them could not read the file after it.
    fn refuse_earlier_entries(&self) -> io::Result<()> {
        let mut map = self.read_map()?;
        let earlier = map.keys().filter(|key| !key.contains(':')).count();
        zeroize_map(&mut map);
        if earlier == 0 {
            return Ok(());
        }
        Err(io::Error::other(format!(
            "it holds {earlier} entries of an earlier version of restactd, which no secret can use now. Keep the file for a \
             rollback, set RESTACT_SECRETS_URL to a new file, and create each secret again with PUT /secrets/<name>"
        )))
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
    fn put(&self, key: &str, version: &str, value: &[u8]) -> io::Result<()> {
        self.rewrite(|map| {
            map.insert(map_key(key, version), StoredSecret { value_b64: base64_encode(value) });
            true
        })
    }

    fn delete(&self, key: &str, version: &str) -> io::Result<()> {
        self.purge(&[(key.to_string(), version.to_string())])
    }

    /// One rewrite of the file for all of them.
    fn purge(&self, values: &[(String, String)]) -> io::Result<()> {
        self.rewrite(|map| {
            let before = map.len();
            for (key, version) in values {
                if let Some(mut gone) = map.remove(&map_key(key, version)) {
                    gone.value_b64.zeroize();
                }
            }
            map.len() != before
        })
    }

    fn resolve(&self, key: &str, version: &str) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut map = self.read_map()?;
        let out = match map.get(&map_key(key, version)) {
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

fn decide(url: Option<&str>, openbao_compiled: bool) -> Selection {
    match url {
        None => Selection::Off,
        Some(u) => {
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
    }
}

/// Does the server keep secrets of its own?
pub(crate) fn built_in_configured() -> bool {
    env_opt("RESTACT_SECRETS_URL").is_some()
}

/// The variable of an earlier version, which made object paths into secrets. Ignored, it would leave those paths ordinary
/// objects, where a value written the old way would be stored and shown.
const RETIRED_MOUNT: &str =
    "RESTACT_SECRETS_MOUNT is no longer used, so unset it. The server's own secrets, kept where RESTACT_SECRETS_URL is \
     set, are at /secrets/<name>: create each one again with PUT /secrets/<name>";

const FILE_ON_POSTGRES: &str =
    "warning: RESTACT_SECRETS_URL names a file and RESTACT_DATABASE_URL is set: a secret stored through one server is \
     found by another only if both use the same file. Use OpenBao for more than one server";

/// Select + boot-verify the secrets backend from `RESTACT_SECRETS_URL` (ADR-0087 D3). `None` means the feature does not
/// exist. Every other outcome either returns a backend that has already passed its fail-fast `ping()`, or is FATAL: emits
/// a [`crate::telemetry::facade::TARGET_SECRETS`] `error` event (which reaches stderr, conditional on `RESTACT_LOG`) and
/// refuses to start with a `BootError`, matching the `open_backends` / governed-creation precedents' posture.
pub(crate) fn open_secrets_backend_from_env() -> Result<Option<Arc<dyn SecretsBackend>>, BootError> {
    let url = env_opt("RESTACT_SECRETS_URL");
    if env_opt("RESTACT_SECRETS_MOUNT").is_some() {
        tracing::error!(target: crate::telemetry::facade::TARGET_SECRETS, "fatal: {RETIRED_MOUNT}");
        return Err(BootError::refused(RETIRED_MOUNT));
    }
    match decide(url.as_deref(), cfg!(feature = "openbao")) {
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
            if let Err(e) = backend.ping().and_then(|()| backend.refuse_earlier_entries()) {
                tracing::error!(
                    target: crate::telemetry::facade::TARGET_SECRETS,
                    "fatal: RESTACT_SECRETS_URL secrets file failed its boot check: {e}"
                );
                return Err(BootError::refused(format!("RESTACT_SECRETS_URL secrets file failed its boot check: {e}")));
            }
            if env_opt("RESTACT_DATABASE_URL").is_some() {
                tracing::warn!(target: crate::telemetry::facade::TARGET_SECRETS, "{FILE_ON_POSTGRES}");
            }
            println!("secrets: file backend at {path}");
            Ok(Some(Arc::new(backend)))
        }
        Selection::OpenBao(url) => open_openbao_backend(url),
        Selection::FatalOpenBaoNotCompiled => {
            tracing::error!(
                target: crate::telemetry::facade::TARGET_SECRETS,
                "fatal: RESTACT_SECRETS_URL selects the OpenBao backend (an http(s):// scheme), but this binary was built without the `openbao` Cargo feature. Deliberately fatal rather than a warning-and-fallback (the RESTACT_DATABASE_URL precedent): there is nothing to fall back to. Rebuild with `--features openbao`, or point RESTACT_SECRETS_URL at a `file:` path."
            );
            Err(BootError::refused("RESTACT_SECRETS_URL selects the OpenBao backend (an http(s):// scheme), but this binary was built without the `openbao` Cargo feature. Deliberately fatal rather than a warning-and-fallback (the RESTACT_DATABASE_URL precedent): there is nothing to fall back to. Rebuild with `--features openbao`, or point RESTACT_SECRETS_URL at a `file:` path."))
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

/// The `$policy` a secret is created with: its owner alone, and nothing for what lies below it (ADR-0087).
pub(crate) fn birth_policy_json() -> String {
    let rec = crate::store::ObjectPolicyRecord {
        read: vec!["owner".to_string()],
        write: vec!["owner".to_string()],
        delete: vec!["owner".to_string()],
        inherit: crate::store::Inherit::Off,
        publish: None,
        list: None,
        create: None,
    };
    serde_json::to_string(&rec).unwrap_or_default()
}

/// Why a creating write's own `$policy` is refused, or `None` when it is owner-only. An omitted or empty `read` list is
/// refused too, and an unparseable value fails closed.
pub(crate) fn birth_policy_refusal(raw: Option<&str>) -> Option<String> {
    use crate::policy::Subject;
    let raw = raw?;
    let only_owner = |l: &[Subject]| !l.is_empty() && l.iter().all(|s| *s == Subject::Owner);
    let owner_only = serde_json::from_str::<crate::store::ObjectPolicyRecord>(raw).is_ok_and(|rec| {
        let p = rec.to_policy();
        !rec.read.is_empty()
            && only_owner(&p.read)
            && only_owner(&p.write)
            && only_owner(&p.delete)
            && rec.list_subjects().is_none_or(|l| only_owner(&l))
    });
    (!owner_only).then(|| "a secret is created owner-only; widen its policy after creating it".to_string())
}

/// ADR-0087 R1/D5: an RFC 3339 (UTC, second precision, `Z` suffix) rendering of
/// a unix-seconds timestamp — the founding draft's `$create_time`/
/// `$update_time` system-field format (draft §Representations). Dependency-
/// free: the host has no date/time crate in its default dependency tree (the
/// `postgres`/`openbao` precedent — this feature must not tax a build that
/// never configures a backend), so the calendar is `crate::civil`, not a crate for
/// two output-only fields.
///
/// The rendering is fixed-width: an instant past 9999-12-31T23:59:59Z (a
/// backend may report any year) is clamped to it.
pub(crate) fn rfc3339_utc(unix_secs: u64) -> String {
    const LAST_INSTANT: u64 = 253_402_300_799;
    let secs = unix_secs.min(LAST_INSTANT) as i64;
    let days = secs.div_euclid(86400);
    let time_of_day = secs.rem_euclid(86400);
    let (h, m, s) = (time_of_day / 3600, (time_of_day / 60) % 60, time_of_day % 60);
    let (y, mo, d) = crate::civil::date_from_days(days);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

/// The audit line of one operation on a secret: who, which name, what and how it ended. Never a value, never its
/// length. The target keeps it off any exporter (ADR-0100 D4).
pub(crate) fn audit(op: &str, object_path: &str, principal: &str, outcome: &str) {
    // Both are the caller's text: escaped, so neither can forge a second line or a field.
    let object_path = crate::egress::escape_field(object_path);
    let principal = crate::egress::escape_field(principal);
    tracing::info!(
        target: crate::telemetry::facade::TARGET_GUEST_AUDIT_SECRETS,
        "secrets-audit: op={op} path={object_path} principal={principal} outcome={outcome} ts={}",
        crate::store::now_unix()
    );
}

// ---------------------------------------------------------------------------
// D2b: the shared backend-conformance suite. Written once against the trait;
// the OpenBao adapter's tests run it again (over a mock server, and under the
// out-of-CI compose harness) — unchanged.
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod conformance {
    use super::SecretsBackend;

    /// Run the D2b conformance rows against `backend`. Each row uses its own
    /// unique key so they can all run against ONE shared, stateful backend
    /// instance without interfering with each other.
    pub(crate) fn run(backend: &dyn SecretsBackend) {
        any_bytes_up_to_the_largest_value_come_back(backend);
        a_repeated_put_of_a_version_keeps_the_last_bytes(backend);
        delete_of_absent_key_is_idempotent(backend);
        a_value_is_kept_by_name_and_version(backend);
        a_purge_removes_what_it_names_and_no_more(backend);
        ping_succeeds_on_a_healthy_backend(backend);
    }

    fn any_bytes_up_to_the_largest_value_come_back(backend: &dyn SecretsBackend) {
        let key = "conformance/bytes";
        let largest = vec![0xff; crate::secrets::MAX_VALUE_BYTES];
        for (version, value) in [("aa", &b""[..]), ("bb", "a\0é\n\"".as_bytes()), ("cc", &largest)] {
            backend.put(key, version, value).unwrap();
            let kept = backend.resolve(key, version).unwrap().expect("the value was just stored");
            assert!(kept[..] == *value, "{} bytes went in and {} came back", value.len(), kept.len());
            backend.delete(key, version).unwrap();
            assert!(backend.resolve(key, version).unwrap().is_none(), "version {version} is deleted");
        }
    }

    fn a_repeated_put_of_a_version_keeps_the_last_bytes(backend: &dyn SecretsBackend) {
        let key = "conformance/repeated";
        for value in [&b"first"[..], b"second"] {
            backend.put(key, "aa", value).unwrap();
        }
        assert_eq!(&backend.resolve(key, "aa").unwrap().unwrap()[..], b"second");
        backend.delete(key, "aa").unwrap();
    }

    fn a_value_is_kept_by_name_and_version(backend: &dyn SecretsBackend) {
        let key = "conformance/versions";
        let at = |version: &str| backend.resolve(key, version).unwrap().map(|v| v.to_vec());
        assert_eq!(at("aa"), None, "nothing is stored yet");
        backend.put(key, "aa", b"alpha").unwrap();
        backend.put(key, "bb", b"beta").unwrap();
        assert_eq!((at("aa"), at("bb")), (Some(b"alpha".to_vec()), Some(b"beta".to_vec())));
        // Never the value of another version, name or deeper name.
        for other in ["", "0", "1", "a", "aab", "AA", " aa", "latest"] {
            assert_eq!(at(other), None, "no value has version {other:?}");
        }
        for name in ["conformance", "conformance/versions/aa", "conformance/version", "conformance/versionsx"] {
            assert!(backend.resolve(name, "aa").unwrap().is_none(), "{name:?} holds nothing");
        }
        backend.delete(key, "aa").unwrap();
        assert_eq!((at("aa"), at("bb")), (None, Some(b"beta".to_vec())), "a delete takes one version");
        backend.delete(key, "bb").unwrap();
        assert_eq!(at("bb"), None);
    }

    fn a_purge_removes_what_it_names_and_no_more(backend: &dyn SecretsBackend) {
        for name in ["conformance/purge/a", "conformance/purge/b"] {
            backend.put(name, "11", b"one").unwrap();
            backend.put(name, "22", b"two").unwrap();
        }
        let named = |n: &str, v: &str| (format!("conformance/purge/{n}"), v.to_string());
        backend.purge(&[named("a", "11"), named("b", "22"), named("a", "never")]).unwrap();
        let held = |n: &str, v: &str| backend.resolve(&named(n, v).0, v).unwrap().is_some();
        assert_eq!([held("a", "11"), held("a", "22"), held("b", "11"), held("b", "22")], [false, true, true, false]);
        backend.purge(&[named("a", "22"), named("b", "11")]).unwrap();
        assert!(!held("a", "22") && !held("b", "11"));
    }

    fn delete_of_absent_key_is_idempotent(backend: &dyn SecretsBackend) {
        let key = "conformance/never-existed";
        // Deleting a key that was never put must succeed silently (R5: a crashed
        // half-delete can complete on retry).
        backend.delete(key, "aa").unwrap();
        backend.delete(key, "aa").unwrap();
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
            backend.put("k", "aa", b"v1").unwrap();
        }
        let backend2 = FileSecretsBackend::open(&path).unwrap();
        let resolved = backend2.resolve("k", "aa").unwrap().unwrap();
        assert_eq!(&resolved[..], b"v1");
    }

    #[test]
    fn file_backend_conformance_suite() {
        let (_dir, path) = scratch_path();
        let backend = FileSecretsBackend::open(&path).unwrap();
        conformance::run(&backend);
    }

    /// The boot refuses a file of an earlier version with the count of its entries and nothing they hold, and leaves it as it
    /// was. A missing file, and one without entries, start.
    #[test]
    fn a_file_of_an_earlier_version_is_refused_and_left_as_it_was() {
        let (_dir, path) = scratch_path();
        FileSecretsBackend::open(&path).unwrap().refuse_earlier_entries().expect("a missing file is created");
        FileSecretsBackend::open(&path).unwrap().refuse_earlier_entries().expect("a file without entries");
        let entry = |version: u32| serde_json::json!({"version": version, "created_at_unix": 1, "updated_at_unix": 2, "value_b64": "b2xk"});
        let old = serde_json::json!({"ws/1/secrets/key": entry(3), "ws/1/secrets/other": entry(1)}).to_string();
        write_atomic_secure(&path, old.as_bytes()).unwrap();
        let said = FileSecretsBackend::open(&path).unwrap().refuse_earlier_entries().unwrap_err().to_string();
        assert!(said.contains("holds 2 entries") && said.contains("to a new file"), "{said}");
        assert!(!said.contains("ws/1") && !said.contains("b2xk"), "{said}");
        assert_eq!(fs::read_to_string(&path).unwrap(), old, "the refused start changed the file");
    }

    /// Two servers that share one file lose no write and bring no deleted value back. Each backend has a `Mutex` of its own, as
    /// two processes do.
    #[test]
    fn servers_that_share_the_file_do_not_undo_each_other() {
        let (_dir, path) = scratch_path();
        let writer = |name: &'static str| {
            let backend = FileSecretsBackend::open(&path).unwrap();
            std::thread::spawn(move || {
                for n in 0..40 {
                    backend.put(name, &format!("{n}"), b"v").unwrap();
                    if n > 0 {
                        backend.delete(name, &format!("{}", n - 1)).unwrap();
                    }
                }
            })
        };
        for running in [writer("a"), writer("b")] {
            running.join().unwrap();
        }
        let held: Vec<String> = FileSecretsBackend::open(&path).unwrap().read_map().unwrap().into_keys().collect();
        assert_eq!(held, ["a:39", "b:39"]);
    }

    // --- D3 selection matrix (pure decision, no process::exit) ---

    #[test]
    fn decide_is_off_without_a_url() {
        assert_eq!((decide(None, false), decide(None, true)), (Selection::Off, Selection::Off));
    }

    #[test]
    fn decide_selects_the_file_backend_for_a_file_scheme_url() {
        assert_eq!(
            decide(Some("file:/var/lib/secrets.json"), false),
            Selection::File("/var/lib/secrets.json".to_string())
        );
        // The two-slash form also strips cleanly.
        assert_eq!(
            decide(Some("file:///var/lib/secrets.json"), false),
            Selection::File("/var/lib/secrets.json".to_string())
        );
    }

    #[test]
    fn decide_is_fatal_for_an_http_scheme_url_when_openbao_is_not_compiled() {
        assert_eq!(decide(Some("https://vault.internal"), false), Selection::FatalOpenBaoNotCompiled);
        assert_eq!(decide(Some("http://127.0.0.1:8200"), false), Selection::FatalOpenBaoNotCompiled);
    }

    #[test]
    fn decide_selects_openbao_for_an_http_scheme_url_when_the_feature_is_compiled() {
        assert_eq!(
            decide(Some("https://vault.internal/secret"), true),
            Selection::OpenBao("https://vault.internal/secret".to_string())
        );
        assert_eq!(
            decide(Some("http://127.0.0.1:8200/secret"), true),
            Selection::OpenBao("http://127.0.0.1:8200/secret".to_string())
        );
    }

    #[test]
    fn decide_is_fatal_for_an_unrecognized_scheme() {
        assert_eq!(
            decide(Some("s3://bucket/key"), false),
            Selection::FatalUnknownScheme("s3://bucket/key".to_string())
        );
    }

    #[test]
    fn birth_policy_json_is_owner_only_and_unmarked() {
        let json = birth_policy_json();
        let rec: crate::store::ObjectPolicyRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(rec.read, vec!["owner".to_string()]);
        assert_eq!(rec.write, vec!["owner".to_string()]);
        assert_eq!(rec.delete, vec!["owner".to_string()]);
        assert_eq!(rec.inherit, crate::store::Inherit::Off, "the policy is unmarked: a secret governs only itself");
    }

    #[test]
    fn birth_policy_refusal_admits_only_owner_only_records() {
        let ok = |p: &str| assert_eq!(birth_policy_refusal(Some(p)), None, "{p}");
        let no = |p: &str| assert!(birth_policy_refusal(Some(p)).is_some(), "{p}");
        assert_eq!(birth_policy_refusal(None), None, "no policy of its own: the record gets the birth policy");
        ok(&birth_policy_json());
        ok(r#"{"read":["owner"]}"#);
        ok(r#"{"read":["owner"],"write":["owner"]}"#);
        no(r#"{"write":["owner"]}"#); // no write may omit read
        no(r#"{"read":[],"write":["owner"],"delete":["owner"]}"#);
        no(r#"{"read":["owner","sub:bob"]}"#);
        no(r#"{"read":["owner","inherited"]}"#);
        no(r#"{"read":["owner"],"delete":["public"]}"#);
        ok(r#"{"read":["owner"],"publish":["public"]}"#);
        ok(r#"{"read":["owner"],"list":["owner"]}"#);
        no(r#"{"read":["owner"],"list":["public"]}"#);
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
}
