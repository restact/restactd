//! The `restact` config and credentials files, target and token resolution, and the local
//! checks that run before any request leaves the machine (design: oss-readiness cli.md 3.2, 3.3).
//!
//! Two files live in one directory. `config.toml` holds the contexts (name, URL, whether
//! plaintext HTTP is allowed). `credentials.toml` holds one token per context and must be
//! readable by its owner only. No directory-local config is ever read.

use anyhow::{anyhow, bail, Context as _, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

/// restactd's default bind, used when nothing names a target.
pub const DEFAULT_URL: &str = "http://127.0.0.1:8080";

// ---- the files --------------------------------------------------------------------------------

/// `config.toml`: the current context and the named contexts.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigFile {
    #[serde(
        rename = "current-context",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub current_context: Option<String>,
    #[serde(default)]
    pub contexts: BTreeMap<String, ContextEntry>,
}

/// One `[contexts.NAME]` table. There is no token field: tokens live in `credentials.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextEntry {
    pub url: String,
    #[serde(
        rename = "allow-plaintext",
        default,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub allow_plaintext: bool,
}

impl ConfigFile {
    pub fn parse(text: &str) -> Result<ConfigFile> {
        toml::from_str(text).map_err(|e| anyhow!("invalid config: {}", e.message()))
    }

    pub fn to_toml(&self) -> String {
        toml::to_string(self).unwrap_or_default()
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CredEntry {
    token: String,
}

/// `credentials.toml`: one bearer token per context. `Debug` never shows a token.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Credentials {
    #[serde(default)]
    contexts: BTreeMap<String, CredEntry>,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("contexts", &self.contexts.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl Credentials {
    pub fn parse(text: &str) -> Result<Credentials> {
        toml::from_str(text).map_err(|e| anyhow!("invalid credentials file: {}", e.message()))
    }

    pub fn to_toml(&self) -> String {
        toml::to_string(self).unwrap_or_default()
    }

    pub fn token(&self, context: &str) -> Option<&str> {
        self.contexts.get(context).map(|e| e.token.as_str())
    }

    pub fn set(&mut self, context: &str, token: &str) {
        self.contexts.insert(
            context.to_string(),
            CredEntry {
                token: token.to_string(),
            },
        );
    }

    pub fn remove(&mut self, context: &str) {
        self.contexts.remove(context);
    }
}

fn non_empty(v: Option<&str>) -> Option<&str> {
    v.filter(|s| !s.is_empty())
}

/// Where `config.toml` lives: `RESTACT_CONFIG` (a file path), else
/// `$XDG_CONFIG_HOME/restact/config.toml`, else `~/.config/restact/config.toml`. An empty value
/// counts as unset; `None` means no location can be derived.
pub fn config_path(
    restact_config: Option<&str>,
    xdg_config_home: Option<&str>,
    home: Option<&str>,
) -> Option<PathBuf> {
    if let Some(p) = non_empty(restact_config) {
        return Some(PathBuf::from(p));
    }
    if let Some(x) = non_empty(xdg_config_home) {
        return Some(Path::new(x).join("restact").join("config.toml"));
    }
    non_empty(home).map(|h| {
        Path::new(h)
            .join(".config")
            .join("restact")
            .join("config.toml")
    })
}

/// `credentials.toml` sits beside `config.toml`.
pub fn credentials_path(config: &Path) -> PathBuf {
    config
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("credentials.toml")
}

/// Read `config.toml`; a missing file is an empty config.
pub fn load_config(path: &Path) -> Result<ConfigFile> {
    match std::fs::read_to_string(path) {
        Ok(text) => ConfigFile::parse(&text).with_context(|| path.display().to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ConfigFile::default()),
        Err(e) => Err(anyhow!("{}: {e}", path.display())),
    }
}

/// Refuse a credentials file other users can read (or that another user owns), as ssh does with
/// keys. `mode` is the file's `st_mode`; only the permission bits are looked at.
pub fn check_credentials_mode(mode: u32, owner_is_self: bool) -> Result<()> {
    if !owner_is_self {
        bail!("the credentials file is owned by another user; refusing to read it");
    }
    if mode & 0o077 != 0 {
        bail!(
            "the credentials file has mode {:o}, which lets other users read it; fix it with `chmod 600` on that file",
            mode & 0o777
        );
    }
    Ok(())
}

/// Read `credentials.toml` after checking its owner and mode; a missing file is empty.
pub fn load_credentials(path: &Path) -> Result<Credentials> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Credentials::default()),
        Err(e) => return Err(anyhow!("{}: {e}", path.display())),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path).with_context(|| path.display().to_string())?;
        let me = rustix::process::geteuid().as_raw();
        check_credentials_mode(meta.mode(), meta.uid() == me)
            .map_err(|e| anyhow!("{}: {e}", path.display()))?;
    }
    Credentials::parse(&text).with_context(|| path.display().to_string())
}

/// Create `dir` (and parents) with mode 0700 when missing.
fn ensure_dir(dir: &Path) -> Result<()> {
    if dir.as_os_str().is_empty() || dir.is_dir() {
        return Ok(());
    }
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)
        .with_context(|| format!("cannot create {}", dir.display()))
}

/// Write `bytes` to `path` through a temp file in the same directory, so a reader never sees a
/// half-written file and the final mode is set before any content lands.
fn write_atomic(path: &Path, bytes: &[u8], private: bool) -> Result<()> {
    use std::io::Write as _;
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    ensure_dir(dir)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    let result = (|| -> std::io::Result<()> {
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(anyhow!("cannot write {}: {e}", path.display()));
    }
    Ok(())
}

pub fn save_config(path: &Path, cfg: &ConfigFile) -> Result<()> {
    write_atomic(path, cfg.to_toml().as_bytes(), false)
}

pub fn save_credentials(path: &Path, creds: &Credentials) -> Result<()> {
    write_atomic(path, creds.to_toml().as_bytes(), true)
}

// ---- target and token resolution --------------------------------------------------------------

/// What the user supplied to name a server, before precedence is applied.
#[derive(Debug, Clone, Copy, Default)]
pub struct TargetInputs<'a> {
    pub url_flag: Option<&'a str>,
    pub context_flag: Option<&'a str>,
    pub env_url: Option<&'a str>,
    pub env_context: Option<&'a str>,
}

/// The server a command talks to. `context` is `None` for an ad-hoc target (`--url`,
/// `RESTACT_URL`, the default), which never gets a stored token.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub url: String,
    pub context: Option<String>,
    pub allow_plaintext: bool,
}

fn adhoc(url: &str) -> Target {
    Target {
        url: url.to_string(),
        context: None,
        allow_plaintext: false,
    }
}

fn from_context(name: &str, cfg: &ConfigFile) -> Result<Target> {
    match cfg.contexts.get(name) {
        Some(c) => Ok(Target {
            url: c.url.clone(),
            context: Some(name.to_string()),
            allow_plaintext: c.allow_plaintext,
        }),
        None => Err(anyhow!(
            "no context named {name:?}; see `restact context ls`"
        )),
    }
}

/// Precedence, first wins: `--url`, `--context`, `RESTACT_URL`, `RESTACT_CONTEXT`, the config's
/// current context, then [`DEFAULT_URL`]. An empty value counts as unset.
pub fn resolve_target(inputs: &TargetInputs<'_>, cfg: &ConfigFile) -> Result<Target> {
    if let Some(u) = non_empty(inputs.url_flag) {
        return Ok(adhoc(u));
    }
    if let Some(c) = non_empty(inputs.context_flag) {
        return from_context(c, cfg);
    }
    if let Some(u) = non_empty(inputs.env_url) {
        return Ok(adhoc(u));
    }
    if let Some(c) = non_empty(inputs.env_context) {
        return from_context(c, cfg);
    }
    if let Some(c) = cfg.current_context.as_deref() {
        return from_context(c, cfg);
    }
    Ok(adhoc(DEFAULT_URL))
}

/// Where a bearer token came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenSource {
    Env,
    Stored,
}

/// `RESTACT_TOKEN` first, then the token stored for the target's own context. An ad-hoc target
/// has no stored token: `restact --url https://evil.example get x` must not leak the current
/// context's credential.
pub fn resolve_token(
    target: &Target,
    env_token: Option<&str>,
    creds: &Credentials,
) -> Option<(String, TokenSource)> {
    if let Some(t) = non_empty(env_token) {
        return Some((t.to_string(), TokenSource::Env));
    }
    let ctx = target.context.as_deref()?;
    creds
        .token(ctx)
        .map(|t| (t.to_string(), TokenSource::Stored))
}

/// Whether the URL's host is the local machine: `localhost`, 127.0.0.0/8 or `[::1]`. The URL
/// is parsed, so `http://127.0.0.1@evil.com` and `localhost.evil.com` are not loopback.
fn is_loopback(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Some(v6) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return v6
            .parse::<std::net::Ipv6Addr>()
            .is_ok_and(|a| a.is_loopback());
    }
    host.parse::<std::net::Ipv4Addr>()
        .is_ok_and(|a| a.is_loopback())
}

/// Parse a server URL: `http` or `https`, a host, and no embedded credentials.
pub fn parse_server_url(url: &str) -> Result<reqwest::Url> {
    let u = reqwest::Url::parse(url).map_err(|e| anyhow!("invalid URL {url:?}: {e}"))?;
    if !matches!(u.scheme(), "http" | "https") {
        bail!("invalid URL {url:?}: the scheme must be http or https");
    }
    if u.host_str().is_none() {
        bail!("invalid URL {url:?}: no host");
    }
    if !u.username().is_empty() || u.password().is_some() {
        bail!("invalid URL: credentials in a URL are not supported; use RESTACT_TOKEN or `restact context add --token-stdin`");
    }
    Ok(u)
}

/// Refuse to send a token over plain `http://` to a host that is not the local machine, unless
/// the context sets `allow-plaintext`. Nothing is refused when there is no token to protect.
pub fn check_plaintext(url: &str, has_token: bool, allow_plaintext: bool) -> Result<()> {
    if !has_token || allow_plaintext {
        return Ok(());
    }
    let u = parse_server_url(url)?;
    if u.scheme() == "http" && !is_loopback(&u) {
        bail!(
            "refusing to send a token over plain http:// to {}; use https://, or set `allow-plaintext = true` on the context to accept the risk",
            u.host_str().unwrap_or("")
        );
    }
    Ok(())
}
