//! Grant contexts: a delegated grant held by a client actor, exchanged for short-lived tokens.
//!
//! Interface stub. Every function is `todo!()` until the implementation lands; the contract is
//! in the tests (`cli/tests/grant_*.rs`).

#![allow(unused_variables, clippy::todo, clippy::missing_const_for_fn)]

use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// `format` value written to a grant file.
pub const GRANT_FORMAT: u32 = 1;
/// The longest a token is kept, whatever `expires_in` says.
pub const TOKEN_CAP_SECS: u64 = 900;
/// A token with less than this left is exchanged again.
pub const REFRESH_MARGIN_SECS: u64 = 60;
/// How long a refresh waits for the grant's lock.
pub const LOCK_WAIT_SECS: u64 = 10;

/// A value that must never be printed: the grant secret, an access token, the PKCE verifier.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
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

/// A PKCE (RFC 7636) pair: a 43-character verifier and its S256 challenge.
#[derive(Clone, Debug)]
pub struct Pkce {
    pub verifier: Secret,
    pub challenge: String,
}

impl Pkce {
    pub fn generate() -> anyhow::Result<Pkce> {
        todo!()
    }
    pub fn from_verifier(verifier: &str) -> Pkce {
        todo!()
    }
}

/// `BASE64URL(SHA256(verifier))`, no padding.
pub fn s256_challenge(verifier: &str) -> String {
    todo!()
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

impl GrantRecord {
    pub fn to_toml(&self) -> String {
        todo!()
    }
    pub fn parse(text: &str) -> anyhow::Result<GrantRecord> {
        todo!()
    }
}

#[derive(Debug)]
pub enum GrantError {
    Ended { context: String },
    RateLimited { retry_after_secs: Option<u64> },
    Server { status: u16 },
    Refused { status: u16, detail: String },
    Unsupported { feature: String },
    SubjectMismatch,
    Transport(String),
    Plaintext(String),
    Store(String),
    LockTimeout,
    Usage(String),
}

impl GrantError {
    pub fn exit_code(&self) -> u8 {
        todo!()
    }
}

impl fmt::Display for GrantError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        todo!()
    }
}

impl std::error::Error for GrantError {}

/// An exclusive lock on `grants/AGENT.lock`, released on drop.
pub struct Lock(std::fs::File);

/// Where a context's grant record lives.
pub trait SecretStore: Send + Sync {
    fn load(&self, context: &str) -> Result<Option<GrantRecord>, GrantError>;
    /// Durable: temp file, fsync, rename, fsync the directory.
    fn save(&self, context: &str, record: &GrantRecord) -> Result<(), GrantError>;
    fn delete(&self, context: &str) -> Result<(), GrantError>;
    fn lock(&self, context: &str, wait: Duration) -> Result<Lock, GrantError>;
}

/// The file store: `<config dir>/grants/`.
#[derive(Clone, Debug)]
pub struct FileStore {
    dir: PathBuf,
}

impl FileStore {
    /// `config` is the path of `config.toml`; the store sits beside it.
    pub fn new(config: &Path) -> FileStore {
        todo!()
    }
    pub fn dir(&self) -> &Path {
        todo!()
    }
    /// `<dir>/<context>.toml`; an invalid context name is `GrantError::Usage`.
    pub fn path(&self, context: &str) -> Result<PathBuf, GrantError> {
        todo!()
    }
    pub fn lock_path(&self, context: &str) -> Result<PathBuf, GrantError> {
        todo!()
    }
}

impl SecretStore for FileStore {
    fn load(&self, context: &str) -> Result<Option<GrantRecord>, GrantError> {
        todo!()
    }
    fn save(&self, context: &str, record: &GrantRecord) -> Result<(), GrantError> {
        todo!()
    }
    fn delete(&self, context: &str) -> Result<(), GrantError> {
        todo!()
    }
    fn lock(&self, context: &str, wait: Duration) -> Result<Lock, GrantError> {
        todo!()
    }
}

/// A token for one request run.
#[derive(Clone, Debug)]
pub struct Token {
    pub value: Secret,
    /// Seconds left, at most [`TOKEN_CAP_SECS`].
    pub expires_in: u64,
}

/// The exchange for one context: holds the token in memory and refreshes it under the lock.
pub struct GrantSession<S: SecretStore> {
    store: S,
    context: String,
    url: String,
    allow_plaintext: bool,
}

impl<S: SecretStore> fmt::Debug for GrantSession<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        todo!()
    }
}

impl<S: SecretStore> GrantSession<S> {
    pub fn new(store: S, context: &str, url: &str, allow_plaintext: bool) -> GrantSession<S> {
        GrantSession {
            store,
            context: context.to_string(),
            url: url.to_string(),
            allow_plaintext,
        }
    }
    /// The cached token, or a new one when none is held or under [`REFRESH_MARGIN_SECS`] remain.
    pub async fn token(&self) -> Result<Token, GrantError> {
        todo!()
    }
    /// A new token whatever is cached: the answer to a 401 on an ordinary call.
    pub async fn refresh(&self) -> Result<Token, GrantError> {
        todo!()
    }
}

/// `RESTACT_TOKEN` on a grant context is refused: it would replace the grant with full authority.
pub fn refuse_env_token(context: &str, env_token: Option<&str>) -> Result<(), GrantError> {
    todo!()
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
    todo!()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Revoked {
    Deleted,
    AlreadyGone,
}

/// `DELETE /v1/tokens/grants/{id}` with the user's bearer: 204 is `Deleted`, 404 `AlreadyGone`.
pub async fn revoke(
    url: &str,
    bearer: &str,
    grant_id: &str,
    allow_plaintext: bool,
) -> Result<Revoked, GrantError> {
    todo!()
}

/// Revoke the grant a context holds, then drop its local state; on any other outcome the local
/// state stays so the user can retry.
pub async fn remove(
    store: &dyn SecretStore,
    context: &str,
    bearer: &str,
    allow_plaintext: bool,
) -> Result<Revoked, GrantError> {
    todo!()
}
