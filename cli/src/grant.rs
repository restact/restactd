//! Grant contexts: a delegated grant held by a client actor, exchanged for short-lived tokens.
//!
//! A grant context keeps one rotating secret, on disk or in the login Keychain on macOS. Every exchange
//! retires the secret it presents, so the exchange runs under a per-context file lock, re-reads the
//! secret inside it and saves the new one before the token is used (ADR-0192, ADR-0109 D8).

use crate::config;
use crate::discovery::DiscoveryDoc;
use crate::exit;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// `format` value written to a grant file.
pub const GRANT_FORMAT: u32 = 1;
/// The longest a token is kept, whatever `expires_in` says.
pub const TOKEN_CAP_SECS: u64 = 900;
/// A token with less than this left is exchanged again.
pub const REFRESH_MARGIN_SECS: u64 = 60;
/// How long a refresh waits for the grant's lock.
pub const LOCK_WAIT_SECS: u64 = 10;

/// The most of a reply body that is read.
const MAX_REPLY_BYTES: usize = 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CLIENT_ACTORS_FEATURE: &str = "delegated-client-actors";
const DELEGATED_TOKENS_FEATURE: &str = "delegated-tokens";
const MAX_NAME_LEN: usize = 64;

/// A value that must never be printed: the grant secret, an access token, the PKCE verifier.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Secret {
        Secret(s.into())
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// URL-safe base64 without padding (RFC 4648 section 5).
fn b64url(data: &[u8]) -> String {
    crate::cmdargs::base64_encode(data).trim_end_matches('=').replace('+', "-").replace('/', "_")
}

/// A PKCE (RFC 7636) pair: a 43-character verifier and its S256 challenge.
#[derive(Clone, Debug)]
pub struct Pkce {
    pub verifier: Secret,
    pub challenge: String,
}

impl Pkce {
    pub fn generate() -> anyhow::Result<Pkce> {
        let mut raw = [0u8; 32];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut raw)
            .map_err(|_| anyhow::anyhow!("the system random source failed"))?;
        Ok(Pkce::from_verifier(&b64url(&raw)))
    }
    pub fn from_verifier(verifier: &str) -> Pkce {
        Pkce { verifier: Secret::new(verifier), challenge: s256_challenge(verifier) }
    }
}

/// `BASE64URL(SHA256(verifier))`, no padding.
pub fn s256_challenge(verifier: &str) -> String {
    b64url(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()).as_ref())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoreKind {
    File,
    Keychain,
}

/// `grants/AGENT.toml`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantRecord {
    pub format: u32,
    pub url: String,
    pub grant_id: String,
    pub actor: String,
    pub subject: String,
    pub read_only: bool,
    pub expires_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub store: StoreKind,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ended: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<Secret>,
}

/// A grant id a route can carry; the host's ids are of this shape, and a record or argument outside it is refused.
pub fn valid_grant_id(id: &str) -> bool {
    // "." and ".." are URL dot segments: a route built from one names a different resource.
    !matches!(id, "" | "." | "..")
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'~'))
}

impl GrantRecord {
    pub fn to_toml(&self) -> String {
        // Plain scalars and strings: serialization cannot fail.
        toml::to_string(self).unwrap_or_default()
    }
    pub fn parse(text: &str) -> anyhow::Result<GrantRecord> {
        // Only the parser's message: its Display quotes the offending source line, which may be the secret.
        let r: GrantRecord =
            toml::from_str(text).map_err(|e| anyhow::anyhow!("invalid grant record: {}", e.message()))?;
        if r.format != GRANT_FORMAT {
            anyhow::bail!("unsupported grant record format {}", r.format);
        }
        // The id reaches a request path and a shell line; the message never carries it.
        if !valid_grant_id(&r.grant_id) {
            anyhow::bail!("invalid grant record: the grant id has characters a route cannot carry");
        }
        Ok(r)
    }
}

#[derive(Debug)]
pub enum GrantError {
    Ended {
        context: String,
    },
    RateLimited {
        retry_after_secs: Option<u64>,
    },
    Server {
        status: u16,
    },
    /// The host's own error code, when it sent a short one, then any [`bound_by_lines`]; never its free
    /// text, which could echo a secret.
    Refused {
        status: u16,
        detail: String,
    },
    Unsupported {
        feature: String,
    },
    SubjectMismatch,
    Transport(String),
    Plaintext(String),
    Store(String),
    LockTimeout {
        context: String,
        path: String,
    },
    /// The host revoked the grant but its local copy could not be removed.
    RevokedKept(String),
    Usage(String),
}

impl GrantError {
    pub fn exit_code(&self) -> u8 {
        match self {
            GrantError::Ended { .. } => exit::AUTH,
            GrantError::RateLimited { .. } | GrantError::Server { .. } | GrantError::SubjectMismatch => exit::FAILED,
            GrantError::Refused { status, .. } => exit::for_http_status(*status),
            GrantError::Unsupported { .. } => exit::UNSUPPORTED,
            GrantError::Transport(_) => exit::TRANSPORT,
            GrantError::Plaintext(_)
            | GrantError::Store(_)
            | GrantError::RevokedKept(_)
            | GrantError::LockTimeout { .. }
            | GrantError::Usage(_) => exit::USAGE,
        }
    }
}

impl fmt::Display for GrantError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GrantError::Ended { context } => write!(
                f,
                "the grant for context {context} has ended; run `restact grant create {context}` again"
            ),
            GrantError::RateLimited { retry_after_secs: Some(s) } => {
                write!(f, "the host is rate-limiting grant requests (HTTP 429); retry in {s} s")
            }
            GrantError::RateLimited { retry_after_secs: None } => {
                write!(f, "the host is rate-limiting grant requests (HTTP 429)")
            }
            GrantError::Server { status } => write!(f, "the host failed the request (HTTP {status})"),
            GrantError::Refused { status, detail } if detail.is_empty() => {
                write!(f, "the host refused the request (HTTP {status})")
            }
            GrantError::Refused { status, detail } => {
                write!(f, "the host refused the request (HTTP {status}): {detail}")
            }
            GrantError::Unsupported { feature } => {
                write!(f, "the host does not advertise `{feature}`, so it cannot issue a grant to restact")
            }
            GrantError::SubjectMismatch => f.write_str(
                "the exchange reply names a different subject than the grant; it was refused",
            ),
            GrantError::LockTimeout { context, path } => write!(
                f,
                "timed out waiting for the lock on the grant for context {context} ({path}); another restact process is refreshing it"
            ),
            GrantError::Transport(m)
            | GrantError::RevokedKept(m)
            | GrantError::Plaintext(m)
            | GrantError::Store(m)
            | GrantError::Usage(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for GrantError {}

/// An exclusive lock on `grants/AGENT.lock`, released on drop.
pub struct Lock(std::fs::File);

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// A saved record whose syncs are still to run.
#[must_use = "the record is not durable until `finish` runs"]
pub struct Pending(Option<Box<dyn FnOnce() -> Result<(), GrantError> + Send>>);

impl Pending {
    /// A save that is already durable.
    pub fn done() -> Pending {
        Pending(None)
    }
    /// A save that `sync` makes durable.
    pub fn new(sync: impl FnOnce() -> Result<(), GrantError> + Send + 'static) -> Pending {
        Pending(Some(Box::new(sync)))
    }
    /// Make the save durable.
    pub fn finish(self) -> Result<(), GrantError> {
        self.0.map_or(Ok(()), |sync| sync())
    }
}

/// Where a context's grant record lives.
pub trait SecretStore: Send + Sync {
    fn load(&self, context: &str) -> Result<Option<GrantRecord>, GrantError>;
    /// The record without its secret, for callers that never use it, so a Keychain store asks for nothing.
    fn load_meta(&self, context: &str) -> Result<Option<GrantRecord>, GrantError> {
        self.load(context)
    }
    /// Durable: temp file, fsync, rename, fsync the directory.
    fn save(&self, context: &str, record: &GrantRecord) -> Result<(), GrantError>;
    /// [`SecretStore::save`] that other processes see at once but that is durable only after
    /// [`Pending::finish`], so a refresh can release the lock before the syncs (ADR-0192).
    fn save_visible(&self, context: &str, record: &GrantRecord) -> Result<Pending, GrantError> {
        self.save(context, record).map(|()| Pending::done())
    }
    /// Takes the context's lock, so it waits for a refresh in flight; the lock file stays.
    fn delete(&self, context: &str) -> Result<(), GrantError>;
    /// Wait up to `wait` (zero tries once) for the context's exclusive lock.
    fn lock(&self, context: &str, wait: Duration) -> Result<Lock, GrantError>;
}

/// The file store: `<config dir>/grants/`.
#[derive(Clone, Debug)]
pub struct FileStore {
    dir: PathBuf,
}

fn valid_name(name: &str) -> bool {
    (1..=MAX_NAME_LEN).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn store_err(path: &Path, e: impl fmt::Display) -> GrantError {
    GrantError::Store(format!("{}: {e}", path.display()))
}

impl FileStore {
    /// `config` is the path of `config.toml`; the store sits beside it.
    pub fn new(config: &Path) -> FileStore {
        FileStore { dir: config.parent().unwrap_or_else(|| Path::new("")).join("grants") }
    }
    pub fn dir(&self) -> &Path {
        &self.dir
    }
    /// `<dir>/<context>.toml`; an invalid context name is `GrantError::Usage`.
    pub fn path(&self, context: &str) -> Result<PathBuf, GrantError> {
        self.named(context, "toml")
    }
    pub fn lock_path(&self, context: &str) -> Result<PathBuf, GrantError> {
        self.named(context, "lock")
    }
    fn named(&self, context: &str, ext: &str) -> Result<PathBuf, GrantError> {
        if !valid_name(context) {
            return Err(GrantError::Usage(format!(
                "invalid context name for a grant: use 1 to {MAX_NAME_LEN} of letters, digits, `.`, `_` and `-`"
            )));
        }
        // A name of only dots stays a plain file name: the extension is always appended.
        Ok(self.dir.join(format!("{context}.{ext}")))
    }
}

impl FileStore {
    /// Remove the record while the caller holds the context's lock. The lock file stays: unlinking
    /// it would let a later process lock a new inode while a refresh still holds the old one.
    pub fn delete_held(&self, context: &str, _held: &Lock) -> Result<(), GrantError> {
        let path = self.path(context)?;
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(store_err(&path, e)),
        }
    }
}

impl SecretStore for FileStore {
    fn load(&self, context: &str) -> Result<Option<GrantRecord>, GrantError> {
        let path = self.path(context)?;
        let Some(o) =
            config::open_checked(&path, "grant file", true).map_err(|e| GrantError::Store(format!("{e:#}")))?
        else {
            return Ok(None);
        };
        if o.mode & 0o077 != 0 {
            return Err(store_err(
                &path,
                format!(
                    "the grant file has mode {:o}, which lets other users read the grant secret; fix it with `chmod 600` on that file",
                    o.mode & 0o777
                ),
            ));
        }
        GrantRecord::parse(&o.text).map(Some).map_err(|e| store_err(&path, e))
    }

    fn save(&self, context: &str, record: &GrantRecord) -> Result<(), GrantError> {
        let path = self.path(context)?;
        config::write_atomic(&path, record.to_toml().as_bytes()).map_err(|e| GrantError::Store(format!("{e:#}")))
    }

    fn save_visible(&self, context: &str, record: &GrantRecord) -> Result<Pending, GrantError> {
        let path = self.path(context)?;
        let u = config::write_visible(&path, record.to_toml().as_bytes())
            .map_err(|e| GrantError::Store(format!("{e:#}")))?;
        Ok(Pending::new(move || u.sync().map_err(|e| GrantError::Store(format!("{e:#}")))))
    }

    fn delete(&self, context: &str) -> Result<(), GrantError> {
        let lock = self.lock(context, Duration::from_secs(LOCK_WAIT_SECS))?;
        self.delete_held(context, &lock)
    }

    fn lock(&self, context: &str, wait: Duration) -> Result<Lock, GrantError> {
        let path = self.lock_path(context)?;
        config::ensure_dir(&self.dir).map_err(|e| GrantError::Store(format!("{e:#}")))?;
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
        }
        let file = opts.open(&path).map_err(|e| store_err(&path, e))?;
        let deadline = Instant::now() + wait;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Lock(file)),
                Err(std::fs::TryLockError::WouldBlock) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(GrantError::LockTimeout {
                            context: context.to_string(),
                            path: path.display().to_string(),
                        });
                    }
                    std::thread::sleep(left.min(Duration::from_millis(20)));
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(store_err(&path, e)),
            }
        }
    }
}

// ---- the Keychain seam ----------------------------------------------------------------------

/// Where the secret of a Keychain-stored grant lives, by account: the grant id, so a context
/// that is made over never shares an item with the grant it replaces. The macOS Keychain
/// implements it; tests drive the same store logic through `MemoryVault`.
pub trait SecretVault: Send + Sync {
    fn get(&self, account: &str) -> Result<Option<Secret>, GrantError>;
    fn set(&self, account: &str, secret: &Secret) -> Result<(), GrantError>;
    /// Deleting a secret that is not there is fine.
    fn delete(&self, account: &str) -> Result<(), GrantError>;
}

/// The record store for `store = "keychain"`: the non-secret record in `grants/AGENT.toml`, the
/// secret in the vault under the record's grant id.
pub struct KeychainStore<V: SecretVault> {
    files: FileStore,
    vault: V,
}

impl<V: SecretVault> KeychainStore<V> {
    /// `config` is the path of `config.toml`, as for [`FileStore::new`].
    pub fn new(config: &Path, vault: V) -> KeychainStore<V> {
        KeychainStore { files: FileStore::new(config), vault }
    }

    /// A vault error as exit 2 naming the Keychain; the vault's own text carries no secret.
    fn vault_err(what: &str, whose: &str, e: GrantError) -> GrantError {
        GrantError::Store(format!("the Keychain could not {what} the grant secret of {whose}: {e}"))
    }

    /// Write the secret to the vault and return the record the file keeps, which holds none.
    fn vault_first(&self, context: &str, record: &GrantRecord, reached: &mut bool) -> Result<GrantRecord, GrantError> {
        if let Some(secret) = &record.secret {
            self.vault
                .set(&record.grant_id, secret)
                .map_err(|e| Self::vault_err("save", &format!("context {context}"), e))?;
            *reached = true;
        }
        let mut meta = record.clone();
        meta.secret = None;
        meta.store = StoreKind::Keychain;
        Ok(meta)
    }

    /// A failed delete leaves an item only the user can remove, so the message carries the command.
    fn delete_err(whose: &str, account: &str, e: GrantError) -> GrantError {
        if !valid_grant_id(account) {
            return GrantError::Store(format!("the Keychain could not delete the grant secret of {whose}: {e}"));
        }
        GrantError::Store(format!(
            "the Keychain could not delete the grant secret of {whose}: {e}; remove the item with `security delete-generic-password -s restact -a {account}`"
        ))
    }
}

impl<V: SecretVault> SecretStore for KeychainStore<V> {
    fn load_meta(&self, context: &str) -> Result<Option<GrantRecord>, GrantError> {
        self.files.load(context)
    }

    fn load(&self, context: &str) -> Result<Option<GrantRecord>, GrantError> {
        let Some(mut rec) = self.files.load(context)? else {
            return Ok(None);
        };
        // A record that keeps its secret in the file (or has none left) never asks the Keychain.
        if rec.store == StoreKind::Keychain && !rec.ended {
            rec.secret =
                self.vault.get(&rec.grant_id).map_err(|e| Self::vault_err("read", &format!("context {context}"), e))?;
        }
        Ok(Some(rec))
    }

    /// The secret goes to the Keychain first, so a failure there writes no record.
    fn save(&self, context: &str, record: &GrantRecord) -> Result<(), GrantError> {
        self.save_noting(context, record, &mut false)
    }

    /// The Keychain write is durable when it returns; only the record file's syncs wait.
    fn save_visible(&self, context: &str, record: &GrantRecord) -> Result<Pending, GrantError> {
        self.files.save_visible(context, &self.vault_first(context, record, &mut false)?)
    }

    fn delete(&self, context: &str) -> Result<(), GrantError> {
        let lock = self.files.lock(context, Duration::from_secs(LOCK_WAIT_SECS))?;
        self.delete_locked(context, &lock)
    }

    fn lock(&self, context: &str, wait: Duration) -> Result<Lock, GrantError> {
        self.files.lock(context, wait)
    }
}

/// What `grant` commands need of a store beyond [`SecretStore`].
pub trait GrantStore: SecretStore {
    fn kind(&self) -> StoreKind;
    /// The grant files, for paths and the directory listing.
    fn files(&self) -> &FileStore;
    /// Remove the record, and the secret it names, while the caller holds the context's lock.
    fn delete_locked(&self, context: &str, held: &Lock) -> Result<(), GrantError>;
    /// Drop the secret of a grant that no context holds any more. Absent is fine.
    fn forget_secret(&self, grant_id: &str) -> Result<(), GrantError>;
    /// [`SecretStore::save`], setting `reached_secret_store` once the secret is written to a separate
    /// store, so a caller that undoes the save removes an item only if one exists.
    fn save_noting(
        &self,
        context: &str,
        record: &GrantRecord,
        reached_secret_store: &mut bool,
    ) -> Result<(), GrantError>;
}

impl GrantStore for FileStore {
    fn kind(&self) -> StoreKind {
        StoreKind::File
    }
    fn files(&self) -> &FileStore {
        self
    }
    fn delete_locked(&self, context: &str, held: &Lock) -> Result<(), GrantError> {
        self.delete_held(context, held)
    }
    fn forget_secret(&self, _grant_id: &str) -> Result<(), GrantError> {
        Ok(())
    }
    /// The secret lives in the record, so there is no separate item to track.
    fn save_noting(&self, context: &str, record: &GrantRecord, _reached: &mut bool) -> Result<(), GrantError> {
        self.save(context, record)
    }
}

impl<V: SecretVault> GrantStore for KeychainStore<V> {
    fn kind(&self) -> StoreKind {
        StoreKind::Keychain
    }
    fn files(&self) -> &FileStore {
        &self.files
    }
    /// The item is found through the record, and a failed delete keeps the record that names it.
    fn delete_locked(&self, context: &str, held: &Lock) -> Result<(), GrantError> {
        if let Some(rec) = self.files.load(context)? {
            self.vault
                .delete(&rec.grant_id)
                .map_err(|e| Self::delete_err(&format!("context {context}"), &rec.grant_id, e))?;
        }
        self.files.delete_held(context, held)
    }
    fn forget_secret(&self, grant_id: &str) -> Result<(), GrantError> {
        self.vault.delete(grant_id).map_err(|e| Self::delete_err(&format!("grant {grant_id}"), grant_id, e))
    }
    fn save_noting(
        &self,
        context: &str,
        record: &GrantRecord,
        reached_secret_store: &mut bool,
    ) -> Result<(), GrantError> {
        self.files.save(context, &self.vault_first(context, record, reached_secret_store)?)
    }
}

/// A Keychain failure, `code` being its OSStatus, as exit 2 with what to do about it; the OS text never holds the secret.
pub fn keychain_error(code: i32, os_text: &str) -> GrantError {
    // errSecInteractionNotAllowed, errSecInteractionRequired, errSecNoDefaultKeychain, errSecNotAvailable.
    const LOCKED: [i32; 4] = [-25308, -25315, -25307, -25291];
    // errSecAuthFailed, errSecUserCanceled: the user answered a prompt, so the Keychain is not locked.
    const DENIED: [i32; 2] = [-25293, -128];
    if LOCKED.contains(&code) {
        GrantError::Store(format!(
            "the login Keychain is locked or unavailable: {os_text}; run `security unlock-keychain`"
        ))
    } else if DENIED.contains(&code) {
        GrantError::Store(format!("the login Keychain refused access, a dialog was denied or cancelled: {os_text}"))
    } else {
        GrantError::Store(format!("the login Keychain refused: {os_text}"))
    }
}

/// The login Keychain: one generic password per grant, service `restact`, account the grant id.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, Default)]
pub struct KeychainSecrets;

#[cfg(target_os = "macos")]
const KEYCHAIN_SERVICE: &str = "restact";

#[cfg(target_os = "macos")]
impl SecretVault for KeychainSecrets {
    fn get(&self, account: &str) -> Result<Option<Secret>, GrantError> {
        use security_framework::passwords::{generic_password, PasswordOptions};
        match generic_password(PasswordOptions::new_generic_password(KEYCHAIN_SERVICE, account)) {
            Ok(bytes) => String::from_utf8(bytes)
                .map(|s| Some(Secret::new(s)))
                .map_err(|_| GrantError::Store("the Keychain item is not text".into())),
            Err(e) if e.code() == security_framework_sys::base::errSecItemNotFound => Ok(None),
            Err(e) => Err(keychain_error(e.code(), &e.to_string())),
        }
    }
    fn set(&self, account: &str, secret: &Secret) -> Result<(), GrantError> {
        security_framework::passwords::set_generic_password(KEYCHAIN_SERVICE, account, secret.expose().as_bytes())
            .map_err(|e| keychain_error(e.code(), &e.to_string()))
    }
    fn delete(&self, account: &str) -> Result<(), GrantError> {
        match security_framework::passwords::delete_generic_password(KEYCHAIN_SERVICE, account) {
            Err(e) if e.code() == security_framework_sys::base::errSecItemNotFound => Ok(()),
            r => r.map_err(|e| keychain_error(e.code(), &e.to_string())),
        }
    }
}

/// The store this platform keeps grant secrets in: the Keychain on macOS, a file elsewhere (ADR-0192).
#[cfg(not(target_os = "macos"))]
pub type PlatformStore = FileStore;

/// The store this platform keeps grant secrets in: the Keychain on macOS, a file elsewhere (ADR-0192).
/// A build with the `testing` feature can also hold the file store, see [`platform_store`].
#[cfg(target_os = "macos")]
pub enum PlatformStore {
    Keychain(KeychainStore<KeychainSecrets>),
    #[cfg(feature = "testing")]
    File(FileStore),
}

#[cfg(target_os = "macos")]
impl PlatformStore {
    fn inner(&self) -> &dyn GrantStore {
        match self {
            PlatformStore::Keychain(s) => s,
            #[cfg(feature = "testing")]
            PlatformStore::File(s) => s,
        }
    }
}

#[cfg(target_os = "macos")]
impl SecretStore for PlatformStore {
    fn load(&self, context: &str) -> Result<Option<GrantRecord>, GrantError> {
        self.inner().load(context)
    }
    fn load_meta(&self, context: &str) -> Result<Option<GrantRecord>, GrantError> {
        self.inner().load_meta(context)
    }
    fn save(&self, context: &str, record: &GrantRecord) -> Result<(), GrantError> {
        self.inner().save(context, record)
    }
    fn save_visible(&self, context: &str, record: &GrantRecord) -> Result<Pending, GrantError> {
        self.inner().save_visible(context, record)
    }
    fn delete(&self, context: &str) -> Result<(), GrantError> {
        self.inner().delete(context)
    }
    fn lock(&self, context: &str, wait: Duration) -> Result<Lock, GrantError> {
        self.inner().lock(context, wait)
    }
}

#[cfg(target_os = "macos")]
impl GrantStore for PlatformStore {
    fn kind(&self) -> StoreKind {
        self.inner().kind()
    }
    fn files(&self) -> &FileStore {
        self.inner().files()
    }
    fn delete_locked(&self, context: &str, held: &Lock) -> Result<(), GrantError> {
        self.inner().delete_locked(context, held)
    }
    fn forget_secret(&self, grant_id: &str) -> Result<(), GrantError> {
        self.inner().forget_secret(grant_id)
    }
    fn save_noting(&self, context: &str, record: &GrantRecord, reached: &mut bool) -> Result<(), GrantError> {
        self.inner().save_noting(context, record, reached)
    }
}

/// The [`PlatformStore`] beside the config file at `config`.
///
/// A build with the `testing` feature (the crate's own tests, never a release build) takes
/// `RESTACT_TEST_GRANT_STORE=file` to use the file store on macOS too, so a test process never
/// reaches the login Keychain, where an unsigned binary raises an access dialog per item.
pub fn platform_store(config: &Path) -> PlatformStore {
    #[cfg(target_os = "macos")]
    {
        #[cfg(feature = "testing")]
        if std::env::var_os("RESTACT_TEST_GRANT_STORE").is_some_and(|v| v == "file") {
            return PlatformStore::File(FileStore::new(config));
        }
        PlatformStore::Keychain(KeychainStore::new(config, KeychainSecrets))
    }
    #[cfg(not(target_os = "macos"))]
    {
        FileStore::new(config)
    }
}

/// The stderr warning for a grant secret kept at `location`; none when the store is bound to the program.
pub fn secret_location_warning(kind: StoreKind, location: &str) -> Option<String> {
    match kind {
        StoreKind::File => Some(format!(
            "restact: the grant secret is stored in {location}. Programs that run as you, an agent's shell included, may be able to read it and act with this grant until it ends; keep the agent from reading it."
        )),
        StoreKind::Keychain => None,
    }
}

/// An in-memory vault for tests; clones share one state.
#[cfg(feature = "testing")]
#[derive(Clone, Default)]
pub struct MemoryVault(std::sync::Arc<Mutex<MemoryVaultState>>);

#[cfg(feature = "testing")]
#[derive(Default)]
struct MemoryVaultState {
    secrets: std::collections::HashMap<String, String>,
    fail_get: bool,
    fail_set: bool,
    fail_delete: bool,
    ops: Vec<String>,
}

#[cfg(feature = "testing")]
#[allow(clippy::unwrap_used)]
impl MemoryVault {
    pub fn new() -> MemoryVault {
        MemoryVault::default()
    }
    fn state(&self) -> std::sync::MutexGuard<'_, MemoryVaultState> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    /// What the vault holds for `account`, without going through the trait.
    pub fn peek(&self, account: &str) -> Option<String> {
        self.state().secrets.get(account).cloned()
    }
    pub fn put(&self, account: &str, secret: &str) {
        self.state().secrets.insert(account.to_string(), secret.to_string());
    }
    pub fn fail_get(&self, on: bool) {
        self.state().fail_get = on;
    }
    pub fn fail_set(&self, on: bool) {
        self.state().fail_set = on;
    }
    pub fn fail_delete(&self, on: bool) {
        self.state().fail_delete = on;
    }
    /// Every trait call so far, as `get ACCOUNT`, `set ACCOUNT` or `delete ACCOUNT`.
    pub fn ops(&self) -> Vec<String> {
        self.state().ops.clone()
    }
}

#[cfg(feature = "testing")]
impl SecretVault for MemoryVault {
    fn get(&self, account: &str) -> Result<Option<Secret>, GrantError> {
        let mut s = self.state();
        s.ops.push(format!("get {account}"));
        if s.fail_get {
            return Err(GrantError::Store("simulated vault failure".into()));
        }
        Ok(s.secrets.get(account).map(Secret::new))
    }
    fn set(&self, account: &str, secret: &Secret) -> Result<(), GrantError> {
        let mut s = self.state();
        s.ops.push(format!("set {account}"));
        if s.fail_set {
            return Err(GrantError::Store("simulated vault failure".into()));
        }
        s.secrets.insert(account.to_string(), secret.expose().to_string());
        Ok(())
    }
    fn delete(&self, account: &str) -> Result<(), GrantError> {
        let mut s = self.state();
        s.ops.push(format!("delete {account}"));
        if s.fail_delete {
            return Err(GrantError::Store("simulated vault failure".into()));
        }
        s.secrets.remove(account);
        Ok(())
    }
}

/// A token for one request run.
#[derive(Clone, Debug)]
pub struct Token {
    pub value: Secret,
    /// Seconds left, at most [`TOKEN_CAP_SECS`].
    pub expires_in: u64,
}

struct Cached {
    value: Secret,
    until: Instant,
}

/// The exchange for one context: holds the token in memory and refreshes it under the lock.
pub struct GrantSession<S: SecretStore> {
    store: S,
    context: String,
    url: String,
    allow_plaintext: bool,
    cache: Mutex<Option<Cached>>,
    /// Held across a cache miss so concurrent callers share one exchange.
    gate: tokio::sync::Mutex<()>,
}

impl<S: SecretStore> fmt::Debug for GrantSession<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrantSession").field("context", &self.context).field("url", &self.url).finish_non_exhaustive()
    }
}

fn trim_url(u: &str) -> &str {
    u.trim_end_matches('/')
}

/// Parse the URL and refuse a plain-http non-loopback origin unless allowed, before anything is sent.
fn check_url(url: &str, allow_plaintext: bool) -> Result<(), GrantError> {
    config::parse_server_url(url).map_err(|e| GrantError::Usage(format!("{e:#}")))?;
    config::check_plaintext(url, true, allow_plaintext, true).map_err(|e| GrantError::Plaintext(format!("{e:#}")))
}

impl<S: SecretStore> GrantSession<S> {
    pub fn new(store: S, context: &str, url: &str, allow_plaintext: bool) -> GrantSession<S> {
        GrantSession {
            store,
            context: context.to_string(),
            url: url.to_string(),
            allow_plaintext,
            cache: Mutex::new(None),
            gate: tokio::sync::Mutex::new(()),
        }
    }

    fn cached(&self) -> Option<Token> {
        let guard = self.cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let c = guard.as_ref()?;
        let left = c.until.saturating_duration_since(Instant::now()).as_secs();
        (left >= REFRESH_MARGIN_SECS).then(|| Token { value: c.value.clone(), expires_in: left })
    }

    fn set_cache(&self, c: Option<Cached>) {
        *self.cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = c;
    }

    fn ended(&self) -> GrantError {
        GrantError::Ended { context: self.context.clone() }
    }

    /// The cached token, or a new one when none is held or under [`REFRESH_MARGIN_SECS`] remain.
    pub async fn token(&self) -> Result<Token, GrantError> {
        if let Some(t) = self.cached() {
            return Ok(t);
        }
        let _gate = self.gate.lock().await;
        match self.cached() {
            Some(t) => Ok(t),
            None => self.refresh().await,
        }
    }

    /// The lock, polled without blocking the executor.
    async fn acquire(&self) -> Result<Lock, GrantError> {
        let deadline = Instant::now() + Duration::from_secs(LOCK_WAIT_SECS);
        loop {
            match self.store.lock(&self.context, Duration::ZERO) {
                Err(GrantError::LockTimeout { .. }) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                r => return r,
            }
        }
    }

    /// The answer to a 401 on a call that carried `failed`: the cached token when another call has
    /// already replaced it, else a new exchange. N concurrent 401s on one token make one exchange.
    pub async fn refresh_after(&self, failed: &str) -> Result<Token, GrantError> {
        let _gate = self.gate.lock().await;
        match self.cached() {
            Some(t) if t.value.expose() != failed => Ok(t),
            _ => self.refresh().await,
        }
    }

    /// A new token whatever is cached.
    pub async fn refresh(&self) -> Result<Token, GrantError> {
        check_url(&self.url, self.allow_plaintext)?;
        let lock = self.acquire().await?;
        // The secret is read inside the lock: another process may have rotated it since.
        let mut rec = self.store.load(&self.context)?.ok_or_else(|| {
            GrantError::Store(format!(
                "no grant is stored for context {c}; run `restact grant create {c}`",
                c = self.context
            ))
        })?;
        if rec.ended {
            self.set_cache(None);
            return Err(self.ended());
        }
        // The secret goes only to the grant's own URL, and the token only to the context's.
        if trim_url(&rec.url) != trim_url(&self.url) {
            return Err(GrantError::Store(format!(
                "the URL of context {c} differs from the one its grant was made for; run `restact grant create {c}` again",
                c = self.context
            )));
        }
        let secret = rec.secret.clone().ok_or_else(|| match rec.store {
            StoreKind::Keychain => GrantError::Store(format!(
                "the Keychain holds no secret for the grant of context {c}; run `restact grant create {c}` again",
                c = self.context
            )),
            StoreKind::File => {
                GrantError::Store(format!("the grant file for context {} holds no secret", self.context))
            }
        })?;

        let client = http_client(&rec.url)?;
        let url = format!("{}/act/tokens/exchange", trim_url(&rec.url));
        let body = form_body(&[
            ("grant_type", "urn:ietf:params:oauth:grant-type:token-exchange"),
            ("subject_token", &rec.grant_id),
            ("subject_token_type", "urn:restact:params:oauth:token-type:grant"),
            ("actor_token", secret.expose()),
            ("actor_token_type", "urn:restact:params:oauth:token-type:grant-secret"),
        ]);
        // A lost reply is retried once with the same secret: if the first request never arrived the
        // retry works, and if it did the host revokes the grant, which is then reported as ended.
        let mut attempt = 0;
        let answer = loop {
            attempt += 1;
            let sent = send(
                &client,
                reqwest::Method::POST,
                &url,
                None,
                Some(("application/x-www-form-urlencoded", body.clone().into_bytes())),
            )
            .await;
            match sent {
                Ok(a) => break a,
                Err(Fail::Lost(_)) if attempt < 2 => {}
                Err(f) => return Err(f.into_error(&rec.url)),
            }
        };

        if answer.status == 401 && error_code(&answer.body).as_deref() == Some("invalid_grant") {
            rec.ended = true;
            rec.secret = None;
            self.set_cache(None);
            // Best effort: the error below is what the caller needs either way.
            let _ = self.store.save(&self.context, &rec);
            return Err(self.ended());
        }
        if !(200..300).contains(&answer.status) {
            return Err(answer_error(&answer));
        }
        let unreadable = || GrantError::Transport("the exchange reply was not understood".into());
        let v: Value = serde_json::from_slice(&answer.body).map_err(|_| unreadable())?;
        let rotated = v.get("grant_secret").and_then(Value::as_str);
        if v.get("subject").and_then(Value::as_str) != Some(rec.subject.as_str()) {
            // The host retired the secret that was presented, so the grant is over either way.
            rec.ended = true;
            rec.secret = None;
            self.set_cache(None);
            // Best effort: the error below is what the caller needs either way.
            let _ = self.store.save(&self.context, &rec);
            return Err(GrantError::SubjectMismatch);
        }
        // The old secret is retired, so a rotated one is saved before anything else is checked. Its
        // syncs run after the release, so parallel commands queue only on exchanges (ADR-0192 D5).
        let pending = match rotated {
            Some(r) => {
                rec.secret = Some(Secret::new(r));
                Some(self.save_rotated(&rec)?)
            }
            None => None,
        };
        drop(lock);
        if let Some(p) = pending {
            p.finish().map_err(|e| self.unsynced(e))?;
        }
        let (Some(access), Some(_)) = (v.get("access_token").and_then(Value::as_str), rotated) else {
            self.set_cache(None);
            return Err(unreadable());
        };
        let expires_in = v.get("expires_in").and_then(Value::as_u64).unwrap_or(TOKEN_CAP_SECS).min(TOKEN_CAP_SECS);
        let value = Secret::new(access);
        self.set_cache(Some(Cached { value: value.clone(), until: Instant::now() + Duration::from_secs(expires_in) }));
        Ok(Token { value, expires_in })
    }

    fn save_rotated(&self, rec: &GrantRecord) -> Result<Pending, GrantError> {
        let r = self.store.save_visible(&self.context, rec);
        self.saved_rotated(r)
    }

    /// The rotated secret is in place and in use, but a crash before the disk catches up loses it.
    fn unsynced(&self, e: GrantError) -> GrantError {
        self.set_cache(None);
        match e {
            GrantError::Store(m) => GrantError::Store(format!(
                "{m}; the host rotated the grant secret and it was saved but not synced to disk, so a crash now would lose the grant"
            )),
            other => other,
        }
    }

    fn saved_rotated<T>(&self, r: Result<T, GrantError>) -> Result<T, GrantError> {
        r.map_err(|e| {
            self.set_cache(None);
            match e {
                GrantError::Store(m) => GrantError::Store(format!(
                    "{m}; the host rotated the grant secret and it was not saved, so the grant is probably lost: run `restact grant create {}` again",
                    self.context
                )),
                other => other,
            }
        })
    }
}

/// `RESTACT_TOKEN` on a grant context is refused: it would replace the grant with full authority.
pub fn refuse_env_token(context: &str, env_token: Option<&str>) -> Result<(), GrantError> {
    if env_token.is_some_and(|t| !t.is_empty()) {
        return Err(GrantError::Usage(format!(
            "RESTACT_TOKEN is set, but context {context} is a grant context and must act with its grant only; unset RESTACT_TOKEN"
        )));
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct CreateOpts {
    pub label: String,
    pub write: bool,
    pub ttl_secs: Option<u64>,
}

/// Discovery check, PKCE, create with the user's bearer, redeem without one. A failed redeem
/// deletes the grant. The returned record carries the secret and `store: File`.
pub async fn create_and_redeem(
    url: &str,
    bearer: &str,
    opts: &CreateOpts,
    allow_plaintext: bool,
) -> Result<GrantRecord, GrantError> {
    check_url(url, allow_plaintext)?;
    let base = trim_url(url);
    let client = http_client(base)?;

    let a = send(&client, reqwest::Method::GET, &format!("{base}/.well-known/restact"), None, None)
        .await
        .map_err(|f| f.into_error(base))?;
    if !(200..300).contains(&a.status) {
        return Err(answer_error(&a));
    }
    let doc: DiscoveryDoc = serde_json::from_slice(&a.body)
        .map_err(|_| GrantError::Transport("the discovery document was not understood".into()))?;
    for feature in [CLIENT_ACTORS_FEATURE, DELEGATED_TOKENS_FEATURE] {
        if !doc.service.has_feature(feature) {
            return Err(GrantError::Unsupported { feature: feature.into() });
        }
    }

    let pkce = Pkce::generate().map_err(|e| GrantError::Store(e.to_string()))?;
    let mut create = json!({
        "client": {
            "label": opts.label,
            "code_challenge": pkce.challenge,
            "code_challenge_method": "S256",
        },
        "read_only": !opts.write,
    });
    if let Some(ttl) = opts.ttl_secs {
        create["ttl_seconds"] = json!(ttl);
    }
    let a = send(
        &client,
        reqwest::Method::POST,
        &format!("{base}/act/tokens/grants"),
        Some(bearer),
        Some(("application/json", create.to_string().into_bytes())),
    )
    .await
    .map_err(|f| f.into_error(base))?;
    if !(200..300).contains(&a.status) {
        return Err(answer_error(&a));
    }
    let unreadable = || GrantError::Transport("the grant reply was not understood".into());
    let g: Value = serde_json::from_slice(&a.body).map_err(|_| unreadable())?;
    let text = |k: &str| g.get(k).and_then(Value::as_str).map(str::to_string);
    let id = text("id");
    // The id reaches the record and copy-paste lines; one a route cannot carry also cannot be revoked by.
    if id.as_deref().is_some_and(|i| !valid_grant_id(i)) {
        return Err(GrantError::Transport(
            "the host returned an unusable grant id, so a grant it made cannot be revoked from here".into(),
        ));
    }
    let (Some(subject), Some(code), Some(expires_at), Some(id)) =
        (text("subject"), text("code"), g.get("expires_at").and_then(Value::as_u64), id.clone())
    else {
        // The host made a grant nobody can redeem, so it is revoked when its id is known.
        if let Some(id) = id {
            revoke_reporting(base, bearer, &id, allow_plaintext).await;
        }
        return Err(unreadable());
    };

    match redeem(&client, base, &code, &pkce).await {
        Ok((grant_id, actor, secret)) => Ok(GrantRecord {
            format: GRANT_FORMAT,
            url: base.to_string(),
            grant_id,
            actor,
            subject,
            read_only: g.get("read_only").and_then(Value::as_bool).unwrap_or(!opts.write),
            expires_at,
            label: Some(opts.label.clone()),
            store: StoreKind::File,
            ended: false,
            secret: Some(secret),
        }),
        Err(e) => {
            // The grant would otherwise live on with nobody holding its secret.
            revoke_reporting(base, bearer, &id, allow_plaintext).await;
            Err(e)
        }
    }
}

/// Revoke a grant that no context holds. A revoke that fails is never dropped: the grant is live, so
/// the id and the command that ends it go to stderr.
pub async fn revoke_reporting(url: &str, bearer: &str, grant_id: &str, allow_plaintext: bool) {
    if let Err(e) = revoke(url, bearer, grant_id, allow_plaintext).await {
        // No id outside the route alphabet is printed, so the line is never a command to paste.
        if !valid_grant_id(grant_id) {
            eprintln!("restact: a grant with an unusable id could not be revoked ({e}) and stays live until it ends");
            return;
        }
        eprintln!(
            "restact: grant {grant_id} could not be revoked ({e}) and stays live until it ends; revoke it with `restact grant rm -- {grant_id}`"
        );
    }
}

async fn redeem(
    client: &reqwest::Client,
    base: &str,
    code: &str,
    pkce: &Pkce,
) -> Result<(String, String, Secret), GrantError> {
    let body = json!({ "code": code, "code_verifier": pkce.verifier.expose() });
    let a = send(
        client,
        reqwest::Method::POST,
        &format!("{base}/act/tokens/grants/redeem"),
        None,
        Some(("application/json", body.to_string().into_bytes())),
    )
    .await
    .map_err(|f| f.into_error(base))?;
    if !(200..300).contains(&a.status) {
        return Err(answer_error(&a));
    }
    let v: Value = serde_json::from_slice(&a.body)
        .map_err(|_| GrantError::Transport("the redeem reply was not understood".into()))?;
    let field = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    match (field(&v, "grant_id"), v.get("actor").and_then(|a| field(a, "id")), field(&v, "grant_secret")) {
        (Some(id), Some(_), Some(_)) if !valid_grant_id(&id) => {
            Err(GrantError::Transport("the redeem reply carried an unusable grant id".into()))
        }
        (Some(id), Some(actor), Some(secret)) => Ok((id, actor, Secret::new(secret))),
        _ => Err(GrantError::Transport("the redeem reply was not understood".into())),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Revoked {
    Deleted,
    AlreadyGone,
}

/// `DELETE /act/tokens/grants/{id}` with the user's bearer: 204 is `Deleted`, 404 `AlreadyGone`.
pub async fn revoke(url: &str, bearer: &str, grant_id: &str, allow_plaintext: bool) -> Result<Revoked, GrantError> {
    check_url(url, allow_plaintext)?;
    if !valid_grant_id(grant_id) {
        return Err(GrantError::Usage("the grant id has characters a route cannot carry".into()));
    }
    let base = trim_url(url);
    let a = send(
        &http_client(base)?,
        reqwest::Method::DELETE,
        &format!("{base}/act/tokens/grants/{grant_id}"),
        Some(bearer),
        None,
    )
    .await
    .map_err(|f| f.into_error(base))?;
    match a.status {
        404 => Ok(Revoked::AlreadyGone),
        200..=299 => Ok(Revoked::Deleted),
        _ => Err(answer_error(&a)),
    }
}

/// Revoke the grant a context holds, then drop its local state; on any other outcome the local
/// state stays so the user can retry.
pub async fn remove(
    store: &dyn SecretStore,
    context: &str,
    bearer: &str,
    allow_plaintext: bool,
) -> Result<Revoked, GrantError> {
    let rec = store
        .load_meta(context)?
        .ok_or_else(|| GrantError::Usage(format!("no grant is stored for context {context}")))?;
    let r = revoke(&rec.url, bearer, &rec.grant_id, allow_plaintext).await?;
    store.delete(context).map_err(|e| {
        GrantError::RevokedKept(format!(
            "grant {} was revoked on the host; only its local copy for context {context} remains: {e}",
            rec.grant_id
        ))
    })?;
    Ok(r)
}

// ---- HTTP -----------------------------------------------------------------------------------

struct Answer {
    status: u16,
    retry_after: Option<u64>,
    body: Vec<u8>,
}

enum Fail {
    /// The request or its reply was lost on the wire.
    Lost(String),
    Other(GrantError),
}

impl Fail {
    fn into_error(self, origin: &str) -> GrantError {
        match self {
            Fail::Lost(kind) => {
                let host =
                    reqwest::Url::parse(origin).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default();
                GrantError::Transport(format!("cannot reach the host at {host}: {kind}"))
            }
            Fail::Other(e) => e,
        }
    }
}

fn lost(e: &reqwest::Error) -> Fail {
    Fail::Lost(
        if e.is_timeout() {
            "the request timed out"
        } else if e.is_connect() {
            "the connection failed"
        } else {
            "the request failed"
        }
        .to_string(),
    )
}

/// A client that follows no redirect, so a bearer or a secret never reaches a second origin.
fn http_client(base: &str) -> Result<reqwest::Client, GrantError> {
    crate::host::http_client_no_redirect(Some(base), REQUEST_TIMEOUT).map_err(|e| GrantError::Usage(e.to_string()))
}

async fn send(
    client: &reqwest::Client,
    method: reqwest::Method,
    url: &str,
    bearer: Option<&str>,
    body: Option<(&'static str, Vec<u8>)>,
) -> Result<Answer, Fail> {
    let mut req = client.request(method, url).header("accept", "application/json");
    if let Some(b) = bearer {
        req = req.bearer_auth(b);
    }
    if let Some((ct, bytes)) = body {
        req = req.header("content-type", ct).body(bytes);
    }
    let mut resp = req.send().await.map_err(|e| lost(&e))?;
    let status = resp.status().as_u16();
    let retry_after =
        resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse().ok());
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| lost(&e))? {
        if body.len() + chunk.len() > MAX_REPLY_BYTES {
            return Err(Fail::Other(GrantError::Transport("the host's answer is larger than 1 MiB".into())));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Answer { status, retry_after, body })
}

/// An application/x-www-form-urlencoded body.
fn form_body(pairs: &[(&str, &str)]) -> String {
    use std::fmt::Write as _;
    let enc = |s: &str| {
        let mut out = String::with_capacity(s.len());
        for b in s.bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                out.push(char::from(b));
            } else {
                let _ = write!(out, "%{b:02X}");
            }
        }
        out
    };
    pairs.iter().map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect::<Vec<_>>().join("&")
}

/// The host's short error code (`error` or `restact_code`), when it looks like one.
fn error_code(body: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(body).ok()?;
    ["error", "restact_code"]
        .iter()
        .filter_map(|k| v.get(k).and_then(Value::as_str))
        .find(|c| {
            !c.is_empty()
                && c.len() <= 64
                && c.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
        })
        .map(str::to_string)
}

/// The most `restact_bound_by` entries shown, the host's own cap.
const BOUND_BY_MAX: usize = 16;
/// Far longer than any host's grant id, so an entry cannot flood the terminal.
const BOUND_ID_MAX: usize = 128;

/// One line for each well-formed `restact_bound_by` entry of a `delegation-bound` refusal, or
/// nothing. Only an id of route shape and a whole number are taken from the server.
pub fn bound_by_lines(problem: &Value) -> String {
    if ["error", "restact_code"].iter().all(|k| problem.get(k).and_then(Value::as_str) != Some("delegation-bound")) {
        return String::new();
    }
    let Some(entries) = problem.get("restact_bound_by").and_then(Value::as_array) else {
        return String::new();
    };
    entries
        .iter()
        .filter_map(|e| {
            let id = e.get("id").and_then(Value::as_str)?;
            let expires = e.get("expires_at").and_then(Value::as_u64)?;
            (id.len() <= BOUND_ID_MAX && valid_grant_id(id))
                .then(|| format!("\n  bound by grant {id}, which expires {}", crate::output::utc(expires)))
        })
        .take(BOUND_BY_MAX)
        .collect()
}

/// The error for a non-2xx answer. Only the host's code and the grants that bind the caller are
/// repeated, never its free text.
fn answer_error(a: &Answer) -> GrantError {
    match a.status {
        429 => GrantError::RateLimited { retry_after_secs: a.retry_after },
        501 => GrantError::Refused { status: 501, detail: String::new() },
        500..=599 => GrantError::Server { status: a.status },
        s => {
            let mut detail = error_code(&a.body).unwrap_or_default();
            if let Ok(problem) = serde_json::from_slice::<Value>(&a.body) {
                detail.push_str(&bound_by_lines(&problem));
            }
            GrantError::Refused { status: s, detail }
        }
    }
}
