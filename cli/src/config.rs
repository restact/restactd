//! The `restact` config and credentials files, target and token resolution, and the local
//! checks that run before any request leaves the machine (ADR-0128 D3, D5).
//!
//! Two files live in one directory. `config.toml` holds the contexts (name, URL, whether
//! plaintext HTTP is allowed). `credentials.toml` holds one token per context and must be
//! readable by its owner only. No directory-local config is ever read.

use anyhow::{anyhow, bail, Context as _, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// restactd's default bind, used when nothing names a target.
pub const DEFAULT_URL: &str = "http://127.0.0.1:8080";

// ---- the files --------------------------------------------------------------------------------

/// `config.toml`: the current context and the named contexts.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigFile {
    #[serde(rename = "current-context", default, skip_serializing_if = "Option::is_none")]
    pub current_context: Option<String>,
    #[serde(default)]
    pub contexts: BTreeMap<String, ContextEntry>,
}

/// One `[contexts.NAME]` table. There is no token field: tokens live in `credentials.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextEntry {
    pub url: String,
    #[serde(rename = "allow-plaintext", default, skip_serializing_if = "std::ops::Not::not")]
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
        f.debug_struct("Credentials").field("contexts", &self.contexts.keys().collect::<Vec<_>>()).finish()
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
        self.contexts.insert(context.to_string(), CredEntry { token: token.to_string() });
    }

    pub fn remove(&mut self, context: &str) {
        self.contexts.remove(context);
    }

    pub fn has_tokens(&self) -> bool {
        !self.contexts.is_empty()
    }
}

fn non_empty(v: Option<&str>) -> Option<&str> {
    v.filter(|s| !s.is_empty())
}

/// Where `config.toml` lives: `RESTACT_CONFIG` (a file path), else
/// `$XDG_CONFIG_HOME/restact/config.toml`, else `~/.config/restact/config.toml`. An empty value
/// counts as unset; `None` means no location can be derived.
pub fn config_path(restact_config: Option<&str>, xdg_config_home: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = non_empty(restact_config) {
        return Some(PathBuf::from(p));
    }
    if let Some(x) = non_empty(xdg_config_home) {
        return Some(Path::new(x).join("restact").join("config.toml"));
    }
    non_empty(home).map(|h| Path::new(h).join(".config").join("restact").join("config.toml"))
}

/// `credentials.toml` sits beside `config.toml`.
pub fn credentials_path(config: &Path) -> PathBuf {
    config.parent().unwrap_or_else(|| Path::new(".")).join("credentials.toml")
}

/// The most a config or credentials file may hold.
const MAX_FILE_BYTES: u64 = 1024 * 1024;

/// Whether a file owned by `file_uid` may be trusted by a process running as `effective_uid`:
/// the same user, or root, as ssh treats its config.
pub fn owner_is_trusted(file_uid: u32, effective_uid: u32) -> bool {
    file_uid == effective_uid || file_uid == 0
}

/// A file opened and read once, with the permission bits of the handle it was read from.
pub(crate) struct Opened {
    pub(crate) text: String,
    pub(crate) mode: u32,
    pub(crate) owner_is_self: bool,
    pub(crate) id: FileId,
    pub(crate) file: std::fs::File,
}

/// What `config.toml`'s handle showed, for [`check_config_file`].
#[derive(Debug, Clone, Copy)]
pub struct FileMeta {
    pub mode: u32,
    pub owner_is_self: bool,
}

/// Open `path` once, check the handle (a regular file), and read it through that handle,
/// capped at 1 MiB. `Ok(None)` means the file does not exist. With `strict`, the last component
/// may not be a symlink and the file must belong to the current user; without it the symlink is
/// followed and the owner is only reported. The caller checks the mode.
pub(crate) fn open_checked(path: &Path, what: &str, strict: bool) -> Result<Option<Opened>> {
    use std::io::Read as _;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // NOFOLLOW refuses a symlink; NONBLOCK keeps a FIFO from blocking the open.
        let mut flags = rustix::fs::OFlags::NONBLOCK;
        if strict {
            flags |= rustix::fs::OFlags::NOFOLLOW;
        }
        opts.custom_flags(flags.bits() as i32);
    }
    let file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        #[cfg(unix)]
        Err(e) if strict && e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => {
            bail!("{}: the {what} is a symlink; replace it with a regular file", path.display())
        }
        Err(e) => return Err(anyhow!("{}: {e}", path.display())),
    };
    let meta = file.metadata().with_context(|| path.display().to_string())?;
    if !meta.is_file() {
        bail!("{}: the {what} is not a regular file; replace it with a regular file", path.display());
    }
    #[cfg(unix)]
    let (mode, owner_is_self) = {
        use std::os::unix::fs::MetadataExt;
        let euid = rustix::process::geteuid().as_raw();
        let own = meta.uid() == euid;
        if strict && !own {
            bail!("{}: the {what} is owned by another user; `chown` it to you or remove it", path.display());
        }
        (meta.mode(), if strict { own } else { owner_is_trusted(meta.uid(), euid) })
    };
    #[cfg(not(unix))]
    let (mode, owner_is_self) = (0o600, true);
    let mut bytes = Vec::new();
    (&file).take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes).map_err(|e| anyhow!("{}: {e}", path.display()))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        bail!("{}: the {what} is larger than 1 MiB", path.display());
    }
    let text = String::from_utf8(bytes).map_err(|_| anyhow!("{}: the {what} is not valid UTF-8", path.display()))?;
    Ok(Some(Opened { text, mode, owner_is_self, id: FileId::of(&meta), file }))
}

/// Read `config.toml` (a symlink is followed, as dotfile managers make them); a missing file is
/// an empty config. Returns what the handle showed, for [`check_config_file`].
pub fn load_config_with_mode(path: &Path) -> Result<(ConfigFile, FileMeta)> {
    match open_checked(path, "config file", false)? {
        Some(o) => Ok((
            ConfigFile::parse(&o.text).with_context(|| path.display().to_string())?,
            FileMeta { mode: o.mode, owner_is_self: o.owner_is_self },
        )),
        None => Ok((ConfigFile::default(), FileMeta { mode: 0o600, owner_is_self: true })),
    }
}

/// Which file an opened handle is. Non-unix has no inode, so any two files compare equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileId(u64, u64);

impl FileId {
    fn of(meta: &std::fs::Metadata) -> FileId {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            FileId(meta.dev(), meta.ino())
        }
        #[cfg(not(unix))]
        {
            let _ = meta;
            FileId(0, 0)
        }
    }
}

/// A config and the file it was read from, which a save through a link must still find there.
#[derive(Debug)]
pub struct LoadedConfig {
    config: ConfigFile,
    read: Option<FileId>,
    /// Kept open so that the file system cannot give its inode to another file before the save.
    _held: Option<std::fs::File>,
}

impl LoadedConfig {
    /// A config that was read from no file: it is never written through a link to an existing one.
    pub fn unread(config: ConfigFile) -> LoadedConfig {
        LoadedConfig { config, read: None, _held: None }
    }
}

impl std::ops::Deref for LoadedConfig {
    type Target = ConfigFile;
    fn deref(&self) -> &ConfigFile {
        &self.config
    }
}

impl std::ops::DerefMut for LoadedConfig {
    fn deref_mut(&mut self) -> &mut ConfigFile {
        &mut self.config
    }
}

/// Read `config.toml` to change and save it; a missing file is an empty config.
pub fn load_config(path: &Path) -> Result<LoadedConfig> {
    match open_checked(path, "config file", false)? {
        Some(o) => Ok(LoadedConfig {
            config: ConfigFile::parse(&o.text).with_context(|| path.display().to_string())?,
            read: Some(o.id),
            _held: Some(o.file),
        }),
        None => Ok(LoadedConfig::unread(ConfigFile::default())),
    }
}

/// Refuse a config file that is not owned by you or root, or that other users can write, when a token
/// would be used: whoever can edit it can point a context at a server of their choosing and
/// collect the token.
pub fn check_config_file(path: &Path, meta: FileMeta) -> Result<()> {
    if !meta.owner_is_self {
        bail!(
            "{}: the config file is owned by another user, who could change where your token is sent; `chown` it to you or remove it",
            path.display()
        );
    }
    if meta.mode & 0o022 != 0 {
        bail!(
            "{}: the config file has mode {:o}, which lets other users change where your token is sent; fix it with `chmod 600` on that file",
            path.display(),
            meta.mode & 0o777
        );
    }
    Ok(())
}

/// Refuse a credentials file other users can read or write (or that another user owns), as
/// ssh does with keys. `mode` is the file's `st_mode`; only the permission bits are looked at.
pub fn check_credentials_mode(mode: u32, owner_is_self: bool) -> Result<()> {
    if !owner_is_self {
        bail!("the credentials file is owned by another user; `chown` it to you or remove it");
    }
    if mode & 0o077 != 0 {
        bail!(
            "the credentials file has mode {:o}, which lets other users read or change it; fix it with `chmod 600` on that file",
            mode & 0o777
        );
    }
    Ok(())
}

/// Read `credentials.toml` after checking its owner and mode on the opened handle; a missing
/// file is empty.
pub fn load_credentials(path: &Path) -> Result<Credentials> {
    let Some(o) = open_checked(path, "credentials file", true)? else {
        return Ok(Credentials::default());
    };
    check_credentials_mode(o.mode, true).map_err(|e| anyhow!("{}: {e}", path.display()))?;
    Credentials::parse(&o.text).with_context(|| path.display().to_string())
}

/// Longer than the grant-lock wait that a holder of the config lock may be in.
const CONFIG_LOCK_WAIT: Duration = Duration::from_secs(15);

/// The exclusive lock on `config.lock`, released on drop.
#[must_use = "the lock is released when this is dropped"]
pub struct ConfigLock {
    _file: std::fs::File,
}

/// Every change of `config.toml` or `credentials.toml` reads and writes them under this lock.
/// Take it before a grant lock, never after.
pub fn lock_config(config: &Path) -> Result<ConfigLock> {
    let path = config.parent().unwrap_or_else(|| Path::new(".")).join("config.lock");
    match lock_file(&path, CONFIG_LOCK_WAIT)? {
        Some(file) => Ok(ConfigLock { _file: file }),
        None => bail!("timed out waiting for the lock {}; another restact process holds it", path.display()),
    }
}

/// Polls for the exclusive lock on `path`, creating the file and its directory; `Ok(None)` means it
/// stayed held for `wait`. The file is never unlinked, so every process locks the same inode.
pub(crate) fn lock_file(path: &Path, wait: Duration) -> Result<Option<std::fs::File>> {
    ensure_dir(path.parent().unwrap_or_else(|| Path::new(".")))?;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    let failed = |e: std::io::Error| anyhow!("{}: {e}", path.display());
    let file = opts.open(path).map_err(failed)?;
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(std::fs::TryLockError::WouldBlock) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok(None);
                }
                std::thread::sleep(left.min(Duration::from_millis(20)));
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(failed(e)),
        }
    }
}

/// Create `dir` (and parents) with mode 0700 when missing.
pub(crate) fn ensure_dir(dir: &Path) -> Result<()> {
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
    b.create(dir).with_context(|| format!("cannot create {}", dir.display()))
}

/// Write `bytes` to `path` through a temp file in the same directory, so a reader never sees a
/// half-written file and the final mode is set before any content lands.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let (tmp, f) = write_temp(path, bytes)?;
    commit_temp(path, &tmp, &f)
}

/// Gives a written temp file its name, durably.
fn commit_temp(path: &Path, tmp: &Path, f: &std::fs::File) -> Result<()> {
    let result = (|| -> std::io::Result<()> {
        f.sync_all()?;
        std::fs::rename(tmp, path)?;
        sync_dir(path)
    })();
    finish_temp(path, tmp, result)
}

/// A file renamed into place whose data and directory entry may not be on disk yet.
pub(crate) struct Unsynced {
    file: std::fs::File,
    path: PathBuf,
}

impl Unsynced {
    /// Make the file and its directory entry durable.
    pub(crate) fn sync(self) -> Result<()> {
        self.file
            .sync_all()
            .and_then(|()| sync_dir(&self.path))
            .map_err(|e| anyhow!("cannot write {}: {e}", self.path.display()))
    }
}

/// [`write_atomic`] with the syncs left to the caller: other processes see the new file at once,
/// and it is durable only after [`Unsynced::sync`]. For a writer that must not hold a lock across
/// the syncs (the grant refresh, ADR-0192).
pub(crate) fn write_visible(path: &Path, bytes: &[u8]) -> Result<Unsynced> {
    let (tmp, file) = write_temp(path, bytes)?;
    let result = std::fs::rename(&tmp, path);
    finish_temp(path, &tmp, result)?;
    Ok(Unsynced { file, path: path.to_path_buf() })
}

/// `.NAME.PID.tmp` beside `path`, mode 0600, holding `bytes`.
fn write_temp(path: &Path, bytes: &[u8]) -> Result<(PathBuf, std::fs::File)> {
    use std::io::Write as _;
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    ensure_dir(dir)?;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let result = opts.open(&tmp).and_then(|mut f| f.write_all(bytes).map(|()| f));
    let f = finish_temp(path, &tmp, result)?;
    Ok((tmp, f))
}

/// On an error, remove the temp file and name `path` in the message.
fn finish_temp<T>(path: &Path, tmp: &Path, result: std::io::Result<T>) -> Result<T> {
    result.map_err(|e| {
        let _ = std::fs::remove_file(tmp);
        anyhow!("cannot write {}: {e}", path.display())
    })
}

/// The rename is durable only once the directory entry is.
fn sync_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    std::fs::File::open(path.parent().unwrap_or_else(|| Path::new(".")))?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Save `config.toml`. A symlink, as dotfile managers make them, stays one and its target is
/// written; only this file is written through a link.
pub fn save_config(path: &Path, cfg: &LoadedConfig) -> Result<()> {
    stage_config(path, cfg)?.commit()
}

/// Whether a symlinked `config.toml` may be written through to a target owned by `target_uid`.
pub fn may_write_through(target_uid: u32, effective_uid: u32) -> bool {
    target_uid == effective_uid
}

/// A config ready to be saved, already written to a temp file, so a command that changes other
/// state first changes nothing when the config cannot be written.
pub struct StagedConfig {
    path: PathBuf,
    temp: Staged,
}

enum Staged {
    Linked(Linked),
    Beside(Temp),
}

/// The temp file beside a regular `config.toml`; dropping it removes the file.
struct Temp {
    tmp: PathBuf,
    file: std::fs::File,
}

impl Drop for Temp {
    fn drop(&mut self) {
        // Already renamed away after a commit.
        let _ = std::fs::remove_file(&self.tmp);
    }
}

/// The temp file beside a link's target; dropping it removes the file.
struct Linked {
    target: LinkTarget,
    tmp: OsString,
    file: std::fs::File,
    read: Option<FileId>,
}

pub fn stage_config(path: &Path, cfg: &LoadedConfig) -> Result<StagedConfig> {
    let bytes = cfg.to_toml().into_bytes();
    let is_link = std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
    let temp = if is_link {
        Staged::Linked(Linked::stage(path, &bytes, cfg.read)?)
    } else {
        let (tmp, file) = write_temp(path, &bytes)?;
        Staged::Beside(Temp { tmp, file })
    };
    Ok(StagedConfig { path: path.to_path_buf(), temp })
}

impl StagedConfig {
    pub fn commit(self) -> Result<()> {
        let l = match &self.temp {
            Staged::Linked(l) => l,
            Staged::Beside(t) => return commit_temp(&self.path, &t.tmp, &t.file),
        };
        let refused = |e: std::io::Error| refused_link(&self.path, &l.target.path, &e.to_string());
        l.file.sync_all().map_err(refused)?;
        // Again, right before the rename: the file may have been replaced since staging.
        l.target.check(&self.path, l.read)?;
        l.target.rename_over(&l.tmp).map_err(refused)?;
        renamed(&self.path, &l.target.path, l.target.sync())
    }
}

impl Linked {
    fn stage(link: &Path, bytes: &[u8], read: Option<FileId>) -> Result<Linked> {
        use std::io::Write as _;
        let named = || std::fs::read_link(link).unwrap_or_default();
        let path = std::fs::canonicalize(link).map_err(|e| refused_link(link, &named(), &e.to_string()))?;
        let refused = |e: std::io::Error| refused_link(link, &path, &e.to_string());
        let target = LinkTarget::of(&path).map_err(refused)?;
        target.check(link, read)?;
        let mut tmp = OsString::from(".");
        tmp.push(&target.name);
        tmp.push(format!(".{}.tmp", std::process::id()));
        let mut file = target.create(&tmp).map_err(refused)?;
        if let Err(e) = file.write_all(bytes) {
            target.remove(&tmp);
            return Err(refused(e));
        }
        Ok(Linked { target, tmp, file, read })
    }
}

impl Drop for Linked {
    fn drop(&mut self) {
        // Already renamed away after a commit.
        self.target.remove(&self.tmp);
    }
}

/// A link's target. On unix every step is taken by name in one opened handle of its directory, so
/// no path is resolved again between the check and the rename.
struct LinkTarget {
    path: PathBuf,
    name: OsString,
    #[cfg(unix)]
    dir: std::fs::File,
}

impl LinkTarget {
    fn of(path: &Path) -> std::io::Result<LinkTarget> {
        let name = path.file_name().ok_or(std::io::ErrorKind::InvalidInput)?.to_os_string();
        #[cfg(unix)]
        let dir = {
            use std::os::unix::fs::OpenOptionsExt;
            let parent = path.parent().unwrap_or_else(|| Path::new("."));
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(rustix::fs::OFlags::DIRECTORY.bits() as i32)
                .open(parent)?
        };
        Ok(LinkTarget {
            path: path.to_path_buf(),
            name,
            #[cfg(unix)]
            dir,
        })
    }

    /// Refuse unless the target is a regular file of this user's, and the one that was read.
    fn check(&self, link: &Path, read: Option<FileId>) -> Result<()> {
        let refused = |why: &str| refused_link(link, &self.path, why);
        let meta = self.open().and_then(|f| f.metadata()).map_err(|e| refused(&e.to_string()))?;
        if !meta.is_file() {
            return Err(refused("it is not a regular file"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if !may_write_through(meta.uid(), rustix::process::geteuid().as_raw()) {
                return Err(refused("it is owned by another user"));
            }
        }
        if read != Some(FileId::of(&meta)) {
            return Err(anyhow!(
                "{} is a symlink to {}, which was not written: it is not the file this command read; run the command again",
                link.display(),
                self.path.display()
            ));
        }
        Ok(())
    }

    #[cfg(unix)]
    fn open(&self) -> std::io::Result<std::fs::File> {
        use rustix::fs::{openat, Mode, OFlags};
        // NONBLOCK keeps a FIFO from blocking the open.
        let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        Ok(openat(&self.dir, &self.name, flags, Mode::empty())?.into())
    }

    #[cfg(unix)]
    fn create(&self, tmp: &OsStr) -> std::io::Result<std::fs::File> {
        use rustix::fs::{openat, Mode, OFlags};
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        Ok(openat(&self.dir, tmp, flags, Mode::RUSR | Mode::WUSR)?.into())
    }

    #[cfg(unix)]
    fn rename_over(&self, tmp: &OsStr) -> std::io::Result<()> {
        Ok(rustix::fs::renameat(&self.dir, tmp, &self.dir, &self.name)?)
    }

    #[cfg(unix)]
    fn remove(&self, tmp: &OsStr) {
        let _ = rustix::fs::unlinkat(&self.dir, tmp, rustix::fs::AtFlags::empty());
    }

    #[cfg(unix)]
    fn sync(&self) -> std::io::Result<()> {
        self.dir.sync_all()
    }

    #[cfg(not(unix))]
    fn open(&self) -> std::io::Result<std::fs::File> {
        std::fs::File::open(&self.path)
    }

    #[cfg(not(unix))]
    fn create(&self, tmp: &OsStr) -> std::io::Result<std::fs::File> {
        std::fs::OpenOptions::new().write(true).create_new(true).open(self.path.with_file_name(tmp))
    }

    #[cfg(not(unix))]
    fn rename_over(&self, tmp: &OsStr) -> std::io::Result<()> {
        std::fs::rename(self.path.with_file_name(tmp), &self.path)
    }

    #[cfg(not(unix))]
    fn remove(&self, tmp: &OsStr) {
        let _ = std::fs::remove_file(self.path.with_file_name(tmp));
    }

    #[cfg(not(unix))]
    fn sync(&self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The outcome of a linked save once the new file has its name.
fn renamed(link: &Path, target: &Path, synced: std::io::Result<()>) -> Result<()> {
    synced.map_err(|e| {
        anyhow!(
            "{} is a symlink to {}, which was written, but the change may not survive a crash: {e}",
            link.display(),
            target.display()
        )
    })
}

fn refused_link(link: &Path, target: &Path, why: &str) -> anyhow::Error {
    anyhow!(
        "{} is a symlink to {}, which was not written: {why}; edit the file in your dotfiles instead",
        link.display(),
        target.display()
    )
}

pub fn save_credentials(path: &Path, creds: &Credentials) -> Result<()> {
    write_atomic(path, creds.to_toml().as_bytes())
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
/// `RESTACT_URL`, the default), which never gets a stored token. `is_default` is set only when
/// nothing named a server and [`DEFAULT_URL`] was used; a spelled-out URL that equals it is a
/// chosen host and leaves it false.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub url: String,
    pub context: Option<String>,
    pub allow_plaintext: bool,
    pub is_default: bool,
}

fn adhoc(url: &str) -> Target {
    Target { url: url.to_string(), context: None, allow_plaintext: false, is_default: false }
}

fn from_context(name: &str, cfg: &ConfigFile) -> Result<Target> {
    match cfg.contexts.get(name) {
        Some(c) => Ok(Target {
            url: c.url.clone(),
            context: Some(name.to_string()),
            allow_plaintext: c.allow_plaintext,
            is_default: false,
        }),
        None => Err(anyhow!("no context named {name:?}; see `restact context ls`")),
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
    Ok(Target { is_default: true, ..adhoc(DEFAULT_URL) })
}

/// Refuses a stored token when `context` no longer names `url`, the one the command resolved.
/// Readers take no lock, so that a read-only config directory keeps working.
pub fn check_context_unchanged(config: &Path, context: &str, url: &str) -> Result<()> {
    let (now, _) = load_config_with_mode(config)?;
    let parsed = |u: &str| parse_server_url(u).ok();
    match now.contexts.get(context).and_then(|c| parsed(&c.url)) {
        Some(u) if Some(&u) == parsed(url).as_ref() => Ok(()),
        _ => bail!("context {context:?} changed while this command started; run it again"),
    }
}

/// [`resolve_token`] with the credentials file read for it, only when a stored token could be used,
/// and that token refused once its context has changed.
pub fn load_token(
    config: Option<&Path>,
    target: &Target,
    env_token: Option<&str>,
) -> Result<Option<(String, TokenSource)>> {
    let stored = match (config, &target.context, env_token) {
        (Some(p), Some(c), None) => Some((p, c)),
        _ => None,
    };
    let creds = match stored {
        Some((p, _)) => load_credentials(&credentials_path(p))?,
        None => Credentials::default(),
    };
    let found = resolve_token(target, env_token, &creds);
    if let (Some((_, TokenSource::Stored)), Some((p, c))) = (&found, stored) {
        check_context_unchanged(p, c, &target.url)?;
    }
    Ok(found)
}

/// Where a bearer token came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenSource {
    Env,
    Stored,
}

/// `RESTACT_TOKEN` first, then the token stored for the target's own context. An ad-hoc target
/// has no stored token: `restact --url https://evil.example get x` must not leak the current
/// context's credential. The built-in default target gets no token at all: an environment token
/// goes only to a host someone chose, and another local process may hold the default address.
pub fn resolve_token(target: &Target, env_token: Option<&str>, creds: &Credentials) -> Option<(String, TokenSource)> {
    if target.is_default {
        return None;
    }
    if let Some(t) = non_empty(env_token) {
        return Some((t.to_string(), TokenSource::Env));
    }
    let ctx = target.context.as_deref()?;
    creds.token(ctx).map(|t| (t.to_string(), TokenSource::Stored))
}

/// The stderr text (without the caller's `restact: ` or `restact mcp: ` prefix) printed when `var`
/// held a token that was not sent because no server was chosen. Never goes to stdout.
pub fn held_back_hint(var: &str) -> String {
    format!(
        "{var} is set but was not sent: no server was chosen, so the built-in {DEFAULT_URL} was used. Set RESTACT_URL to send it to a server."
    )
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
        return v6.parse::<std::net::Ipv6Addr>().is_ok_and(|a| a.is_loopback());
    }
    host.parse::<std::net::Ipv4Addr>().is_ok_and(|a| a.is_loopback())
}

/// Parse a server URL: `http` or `https`, a host, and no embedded credentials.
pub fn parse_server_url(url: &str) -> Result<reqwest::Url> {
    // Errors never repeat the URL, which may carry a password.
    let u = reqwest::Url::parse(url).map_err(|_| anyhow!("invalid server URL: it does not parse"))?;
    if !u.username().is_empty() || u.password().is_some() {
        bail!("invalid server URL: credentials in a URL are not supported; use RESTACT_TOKEN or `restact context add --token-stdin`");
    }
    if !matches!(u.scheme(), "http" | "https") {
        bail!("invalid server URL: the scheme must be http or https");
    }
    if u.host_str().is_none() {
        bail!("invalid server URL: no host");
    }
    if u.query().is_some() || u.fragment().is_some() {
        bail!(
            "invalid server URL: a query or fragment is not allowed; give only scheme, host, port and an optional path"
        );
    }
    Ok(u)
}

/// The scheme, host and port of a server URL, for comparing two contexts' origins. `None` when
/// the URL does not parse.
pub fn origin_of(url: &str) -> Option<(String, String, Option<u16>)> {
    let u = reqwest::Url::parse(url).ok()?;
    Some((u.scheme().to_string(), u.host_str()?.to_ascii_lowercase(), u.port_or_known_default()))
}

/// Refuse to send a token over plain `http://` to a host that is not the local machine, unless
/// the context sets `allow-plaintext`. Nothing is refused when there is no token to protect.
/// `has_context` says whether the target is a stored context; an ad hoc `--url` has none to
/// set the flag on, so its hint names the way to add one.
pub fn check_plaintext(url: &str, has_token: bool, allow_plaintext: bool, has_context: bool) -> Result<()> {
    if !has_token || allow_plaintext {
        return Ok(());
    }
    let u = parse_server_url(url)?;
    if u.scheme() == "http" && !is_loopback(&u) {
        let host = u.host_str().unwrap_or("");
        if has_context {
            bail!(
                "refusing to send a token over plain http:// to {host}; use https://, or set `allow-plaintext = true` on the context to accept the risk"
            );
        }
        bail!(
            "refusing to send a token over plain http:// to {host}; use https://, or add a context with `--allow-plaintext` to accept the risk"
        );
    }
    Ok(())
}

#[cfg(test)]
mod linked_save_tests {
    use super::*;

    #[test]
    fn a_failed_directory_sync_says_the_file_was_written() {
        let e = renamed(Path::new("cfg/config.toml"), Path::new("dot/real.toml"), Err(std::io::Error::other("disk")))
            .unwrap_err()
            .to_string();
        assert!(e.contains("was written") && e.contains("crash") && !e.contains("not written"), "{e}");
    }
}
