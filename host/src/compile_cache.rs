//! ADR-0119: the host-owned, HMAC-verified compile cache.
//!
//! wasmtime's own cache is never configured (D1). Every component compile goes through [`compile`], the only place
//! in the host crate that calls `Component::from_binary`, reached by [`load_component_under`] and
//! [`load_component_deferred_under`].
//! With a disk cache configured it first looks for a sealed entry at
//! `<root>/v1/<fingerprint prefix>/<component sha256>.cwasm`, checks it in memory through
//! `restact-cwasm` and loads those same bytes; an entry that fails any check is recompiled,
//! overwritten and logged once per path (D4, D5). The key, the root checks and the boot sweep
//! live here too (D2, D3, D6). All file handling is in this module; the crate does none.

use std::collections::HashSet;
use std::io::Read;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use crate::wasm_exec::component_charge::{ceiling_detail, charged_bytes, Census, CensusPolicy};
use restact_cwasm::{CacheKey, Fingerprint};
use rustix::fs::{Mode, OFlags};
use sha2::{Digest, Sha256};
use wasmtime::component::Component;
use wasmtime::Engine;

pub mod sched;
pub mod slots;
pub(crate) mod instance;
pub mod markers;
mod bound;
mod charge;
pub(crate) mod lazy;

pub use bound::{Seen, StoreCtx};

pub(crate) use charge::ChargeHandle;

use crate::compile_child::{ChildConfig, Class, CompileFailure, CompileMode, DriveOptions};
use crate::sync::LockExt;
use crate::telemetry::facade::TARGET_BOOT;

const DEFAULT_MAX_BYTES: u64 = 2 << 30;
/// An entry larger than this is refused unread, and a compile whose artifact is larger is refused:
/// about four times the largest real entry, which bounds the compile child's read-only overshoot,
/// the hand-off and what is kept per component (ADR-0164).
pub(crate) const MAX_ENTRY_BYTES: u64 = 64 << 20;
/// What a sealed entry adds to its artifact (header, tag, census length, census).
use crate::compile_child::ENTRY_OVERHEAD;
/// A foreign fingerprint directory whose newest entry is older than this is swept (D6).
const STALE_AFTER: Duration = Duration::from_secs(30 * 86_400);
/// The warn-once set stops growing here, so a flood of bad entries cannot grow memory.
const WARNED_CAP: usize = 4096;

fn euid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// The resolved disk-cache configuration: where, under which key, and the size cap.
#[derive(Clone)]
pub struct CompileCacheConfig {
    root: PathBuf,
    key: Arc<CacheKey>,
    max_bytes: u64,
    /// The artifact cap behind the per-entry cap, read and write side (D4); [`MAX_ENTRY_BYTES`] outside tests. A sealed
    /// entry may be [`ENTRY_OVERHEAD`] longer.
    max_entry_bytes: u64,
    /// A worker process: bound skips are debug lines there, one process per request (ADR-0172 D8).
    worker: bool,
    /// The parent's pinned runners and read-only flag, which a worker enforces as its own (ADR-0172 D5).
    pins: Vec<String>,
    read_only: bool,
}

impl std::fmt::Debug for CompileCacheConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompileCacheConfig").field("root", &self.root).field("max_bytes", &self.max_bytes).finish()
    }
}

/// Under `RESTACT_ISOLATION=process` every worker would compile every component on every request, outside
/// the compile ceiling's reach, so an off cache refuses boot there (ADR-0164).
fn off(reason: String, isolation: bool) -> Result<Option<CompileCacheConfig>, String> {
    if isolation {
        return Err(format!(
            "{reason}; RESTACT_ISOLATION=process needs a usable compile cache, set RESTACT_COMPILE_CACHE_DIR to a writable directory"
        ));
    }
    tracing::warn!(target: TARGET_BOOT, "warning: compile cache disabled: {reason}");
    Ok(None)
}

impl CompileCacheConfig {
    /// Resolve from the environment (`lookup` reads a variable). `Err` is a fatal boot error (a
    /// bad operator key file); `Ok(None)` is the disk cache off, already logged. Creates the root
    /// 0700 and the default key 0600 (D2, D3).
    pub fn resolve(lookup: impl Fn(&str) -> Option<String>) -> Result<Option<Self>, String> {
        let get = |k: &str| lookup(k).filter(|v| !v.is_empty());
        let isolation = get("RESTACT_ISOLATION").is_some_and(|v| v == "process");
        let root = match get("RESTACT_COMPILE_CACHE_DIR") {
            Some(v) if v.eq_ignore_ascii_case("off") => {
                if isolation {
                    return off("RESTACT_COMPILE_CACHE_DIR=off".to_string(), true);
                }
                tracing::info!(target: TARGET_BOOT, "compile cache: off (RESTACT_COMPILE_CACHE_DIR=off)");
                return Ok(None);
            }
            Some(v) => PathBuf::from(v),
            None => match get("XDG_CACHE_HOME").filter(|x| Path::new(x).is_absolute()) {
                Some(x) => Path::new(&x).join("restactd"),
                None => match get("HOME") {
                    Some(h) => Path::new(&h).join(".cache").join("restactd"),
                    None => {
                        return off(
                            "neither HOME nor an absolute XDG_CACHE_HOME is set; set RESTACT_COMPILE_CACHE_DIR to a directory"
                                .to_string(),
                            isolation,
                        )
                    }
                },
            },
        };
        let max_bytes = match get("RESTACT_COMPILE_CACHE_MAX_BYTES") {
            None => DEFAULT_MAX_BYTES,
            Some(v) => v.trim().parse::<u64>().unwrap_or_else(|_| {
                tracing::warn!(
                    target: TARGET_BOOT,
                    "warning: compile cache: RESTACT_COMPILE_CACHE_MAX_BYTES is not a number; using the default"
                );
                DEFAULT_MAX_BYTES
            }),
        };
        // An operator key is checked first and is fatal: they asked for this posture.
        let operator_key = match get("RESTACT_COMPILE_CACHE_KEY_FILE") {
            Some(p) => Some(read_operator_key(Path::new(&p))?),
            None => None,
        };
        if let Err(e) = prepare_root(&root) {
            return off(format!("{}: {e}", root.display()), isolation);
        }
        let key = match operator_key {
            Some(k) => k,
            None => match default_key(&root) {
                Ok(k) => k,
                Err(e) => return off(format!("{}: {e}", root.join("key").display()), isolation),
            },
        };
        tracing::info!(target: TARGET_BOOT, "compile cache: {}", root.display());
        Ok(Some(Self { root, key: Arc::new(key), max_bytes, max_entry_bytes: MAX_ENTRY_BYTES, worker: false, pins: Vec::new(), read_only: false }))
    }

    /// The worker's side of the hand-off (D3): the root and key the parent already checked, and the
    /// parent's cap, pinned runners and read-only flag (ADR-0172 D5). No disk work and no checks; `None`
    /// when the parent had no cache or the key is unusable. An absent cap is the default.
    pub fn from_parent_with(root: &str, key_b64: &str, max_bytes: Option<u64>, pins: &[String], read_only: bool) -> Option<Self> {
        use base64::Engine as _;
        let bytes = zeroize::Zeroizing::new(base64::engine::general_purpose::STANDARD.decode(key_b64).ok()?);
        let key = CacheKey::from_bytes(&bytes).ok()?;
        Some(Self {
            root: PathBuf::from(root),
            key: Arc::new(key),
            max_bytes: max_bytes.unwrap_or(DEFAULT_MAX_BYTES),
            max_entry_bytes: MAX_ENTRY_BYTES,
            worker: true,
            pins: pins.to_vec(),
            read_only,
        })
    }

    /// [`Self::from_parent_with`] for a parent that handed over no bound.
    #[cfg(test)]
    pub fn from_parent(root: &str, key_b64: &str) -> Option<Self> {
        Self::from_parent_with(root, key_b64, None, &[], false)
    }

    /// The cache root and key for a worker's stdin request.
    pub fn for_worker(&self) -> (String, zeroize::Zeroizing<String>) {
        use base64::Engine as _;
        (
            self.root.to_string_lossy().into_owned(),
            zeroize::Zeroizing::new(base64::engine::general_purpose::STANDARD.encode(self.key.as_bytes())),
        )
    }

    /// Test seam: a small entry cap, so the write-side cap needs no gigabyte fixture.
    #[cfg(test)]
    pub fn with_max_entry_bytes(mut self, n: u64) -> Self {
        self.max_entry_bytes = n;
        self
    }

    /// Test seam: a cap for a config built through `from_parent`, which takes none from a parent.
    #[cfg(test)]
    pub fn with_max_bytes(mut self, n: u64) -> Self {
        self.max_bytes = n;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    #[cfg(test)]
    pub fn key(&self) -> &CacheKey {
        &self.key
    }

    /// The size cap, which a worker's request carries.
    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    /// The boot sweep (D6) with no pins: stale foreign directories, then a pass over the current one.
    /// Server process only, never a worker. Best effort.
    #[cfg(test)]
    pub fn sweep(&self, current: &Fingerprint) {
        self.sweep_foreign(current);
        CompileCache::with_fp(self.clone(), *current).boot_pass_current();
    }

    /// The stale-fingerprint half of the boot sweep (D6).
    ///
    /// It never resolves a link: the root, `v1` and every fingerprint directory are opened
    /// relative to their parent with `O_NOFOLLOW|O_DIRECTORY`, must be owned by the effective
    /// uid, and are deleted with `unlinkat` on that same descriptor, so a path swapped for a
    /// link between the check and the delete cannot redirect it out of the root.
    fn sweep_foreign(&self, current: &Fingerprint) {
        let Ok(rootfd) = open_dir(CWD_NONE, &self.root) else { return };
        let Ok(v1) = open_dir_at(&rootfd, "v1") else { return };
        let Ok(dirs) = list_dir(&v1) else { return };
        let now = SystemTime::now();
        let cur_name = current.prefix();
        for (name, kind) in dirs {
            if kind != rustix::fs::FileType::Directory || name == cur_name {
                continue;
            }
            let Ok(sub) = open_dir_at(&v1, &name) else { continue };
            let newest = newest_mtime(&sub).or_else(|| mtime_of(&sub));
            let stale = newest.is_none_or(|t| now.duration_since(t).is_ok_and(|age| age > STALE_AFTER));
            if stale {
                drop(sub);
                if let Err(e) = clean_fingerprint_dir(&v1, &name) {
                    tracing::debug!(target: TARGET_BOOT, "compile cache: sweep of {name} failed: {e}");
                }
            }
        }
    }
}

/// Marker for "open this path itself, relative to nothing" in [`open_dir`].
const CWD_NONE: Option<&OwnedFd> = None;

fn dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

/// Open a directory without following a final link; it must be owned by the effective uid.
fn open_dir(parent: Option<&OwnedFd>, path: &Path) -> std::io::Result<OwnedFd> {
    let fd = match parent {
        Some(p) => rustix::fs::openat(p, path, dir_flags(), Mode::empty())?,
        None => rustix::fs::open(path, dir_flags(), Mode::empty())?,
    };
    let st = rustix::fs::fstat(&fd)?;
    if st.st_uid != euid() {
        return Err(std::io::Error::other("not owned by the server's user"));
    }
    Ok(fd)
}

fn open_dir_at(parent: &OwnedFd, name: &str) -> std::io::Result<OwnedFd> {
    open_dir(Some(parent), Path::new(name))
}

#[cfg(test)]
thread_local! {
    /// Names this thread's listings report as `DT_UNKNOWN` whose `statat` then fails, as a filesystem
    /// without `d_type` and an unreadable entry would.
    static DT_UNKNOWN: std::cell::RefCell<std::collections::HashSet<String>> = std::cell::RefCell::new(std::collections::HashSet::new());
}

/// Names and types of a directory's entries as the directory reports them: a type of `Unknown` is
/// left for the caller to resolve. Non-UTF-8 names are skipped: the cache never writes one.
fn list_names(dir: &OwnedFd) -> std::io::Result<Vec<(String, rustix::fs::FileType)>> {
    let mut out = Vec::new();
    for e in rustix::fs::Dir::read_from(dir)? {
        let e = e?;
        let Ok(name) = e.file_name().to_str() else { continue };
        if name == "." || name == ".." {
            continue;
        }
        #[cfg(test)]
        if DT_UNKNOWN.with(|s| s.borrow().contains(name)) {
            out.push((name.to_string(), rustix::fs::FileType::Unknown));
            continue;
        }
        out.push((name.to_string(), e.file_type()));
    }
    Ok(out)
}

/// Names and types of a directory's entries (types from the directory itself, never a followed
/// link). An entry whose type the directory does not give and whose `statat` fails is skipped; the
/// bound's scan lists with [`list_names`] and fails closed on it instead.
fn list_dir(dir: &OwnedFd) -> std::io::Result<Vec<(String, rustix::fs::FileType)>> {
    let mut out = Vec::new();
    for (name, kind) in list_names(dir)? {
        let kind = match kind {
            rustix::fs::FileType::Unknown => {
                #[cfg(test)]
                if DT_UNKNOWN.with(|s| s.borrow().contains(&name)) {
                    continue;
                }
                match rustix::fs::statat(dir, name.as_str(), rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(st) => rustix::fs::FileType::from_raw_mode(st.st_mode),
                    Err(_) => continue,
                }
            }
            k => k,
        };
        out.push((name, kind));
    }
    Ok(out)
}

fn st_mtime(st: &rustix::fs::Stat) -> SystemTime {
    let secs = u64::try_from(st.st_mtime).unwrap_or(0);
    SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
}

fn mtime_of(fd: &OwnedFd) -> Option<SystemTime> {
    rustix::fs::fstat(fd).ok().map(|st| st_mtime(&st))
}

fn newest_mtime(dir: &OwnedFd) -> Option<SystemTime> {
    list_dir(dir)
        .ok()?
        .into_iter()
        .filter_map(|(n, _)| rustix::fs::statat(dir, n.as_str(), rustix::fs::AtFlags::SYMLINK_NOFOLLOW).ok())
        .map(|st| st_mtime(&st))
        .max()
}

/// Empty the fingerprint directory `name` under `parent` of its non-directory entries and of its
/// `inflight/` directory (ADR-0172 D6), and remove it if that leaves it empty. Any other subdirectory
/// is foreign: it is left alone (logged at debug), never entered, which also bounds the work and the
/// stack. An `inflight` that is a link is unlinked as a non-directory, never followed.
fn clean_fingerprint_dir(parent: &OwnedFd, name: &str) -> std::io::Result<()> {
    {
        let dir = open_dir_at(parent, name)?;
        for (child, kind) in list_dir(&dir)? {
            if kind == rustix::fs::FileType::Directory && child == "inflight" {
                {
                    let inflight = open_dir_at(&dir, "inflight")?;
                    for (f, k) in list_dir(&inflight)? {
                        if k != rustix::fs::FileType::Directory {
                            rustix::fs::unlinkat(&inflight, f.as_str(), rustix::fs::AtFlags::empty())?;
                        }
                    }
                }
                match rustix::fs::unlinkat(&dir, "inflight", rustix::fs::AtFlags::REMOVEDIR) {
                    Ok(()) | Err(rustix::io::Errno::NOTEMPTY) => {}
                    Err(e) => return Err(e.into()),
                }
            } else if kind == rustix::fs::FileType::Directory {
                tracing::debug!(target: TARGET_BOOT, "compile cache: sweep leaves the subdirectory {name}/{child}");
            } else {
                rustix::fs::unlinkat(&dir, child.as_str(), rustix::fs::AtFlags::empty())?;
            }
        }
    }
    match rustix::fs::unlinkat(parent, name, rustix::fs::AtFlags::REMOVEDIR) {
        Ok(()) | Err(rustix::io::Errno::NOTEMPTY) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Create the root 0700 if absent, then require a real directory (a final link is refused, never
/// followed) owned by us with no group or other write bit (D2).
fn prepare_root(root: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(root) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(root)
                .map_err(|e| format!("cannot create the cache directory: {e}"))?;
        }
        Err(e) => return Err(format!("cannot stat the cache directory: {e}")),
    }
    let md = std::fs::symlink_metadata(root).map_err(|e| format!("cannot stat the cache directory: {e}"))?;
    if md.file_type().is_symlink() {
        return Err("is a symbolic link, not a directory".to_string());
    }
    if !md.file_type().is_dir() {
        return Err("not a directory".to_string());
    }
    if md.uid() != euid() {
        return Err("not owned by the server's user".to_string());
    }
    if md.mode() & 0o022 != 0 {
        return Err(format!("mode {:o} is group- or world-writable", md.mode() & 0o777));
    }
    Ok(())
}

fn read_operator_key(path: &Path) -> Result<CacheKey, String> {
    let name = "RESTACT_COMPILE_CACHE_KEY_FILE";
    // A link is fine here (Kubernetes secret mounts are links); a FIFO or device is not, and
    // O_NONBLOCK keeps a FIFO from blocking the open so the fstat below can refuse it.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(OFlags::NONBLOCK.bits() as i32)
        .open(path)
        .map_err(|e| format!("{name} {}: {e}", path.display()))?;
    let md = file.metadata().map_err(|e| format!("{name} {}: {e}", path.display()))?;
    if !md.is_file() {
        return Err(format!("{name} {}: not a regular file", path.display()));
    }
    let mut buf = zeroize::Zeroizing::new(Vec::new());
    file.take(CacheKey::MAX_LEN as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("{name} {}: {e}", path.display()))?;
    let key = CacheKey::from_bytes(&buf)
        .map_err(|e| format!("{name} {}: {e}", path.display()))?;
    if md.mode() & 0o077 != 0 {
        tracing::warn!(
            target: TARGET_BOOT,
            "warning: compile cache: the key file {} is readable by group or other (mode {:o}); using it anyway",
            path.display(),
            md.mode() & 0o777
        );
    }
    Ok(key)
}

/// The default key `<root>/key` (D3): read and checked if present, else created through a
/// temporary file hard-linked into place so concurrent hosts agree on one. The file handling is
/// `crate::keyfile`, which the page-token key reuses (ADR-0071 A4).
fn default_key(root: &Path) -> Result<CacheKey, String> {
    let mut raw = zeroize::Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut raw[..]).map_err(|e| format!("random source: {e}"))?;
    let got = crate::keyfile::get_or_create(root, "key", &raw)?;
    CacheKey::from_bytes(&got[..]).map_err(|e| e.to_string())
}

/// A point-in-time copy of an executor's cache counters (read by tests).
#[cfg(test)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompileCacheStats {
    /// A verified entry was loaded.
    pub hits: u64,
    /// No entry existed; the component was compiled.
    pub misses: u64,
    /// An entry failed a check; the component was recompiled and the entry overwritten.
    pub rejected: u64,
    /// A sealed entry was not written (symlinked, foreign-owned or group/other-writable `v1` or
    /// fingerprint directory, an I/O error, or the entry cap). Counted once per entry path, like
    /// the warning.
    pub refused_writes: u64,
    /// Passes the bound ran (ADR-0172 D4).
    pub passes: u64,
    /// Entries a pass deleted, and their rounded bytes.
    pub evicted: u64,
    pub evicted_bytes: u64,
    /// Dead in-flight files a reservation or a pass deleted.
    pub reclaimed: u64,
}

/// An executor's live cache: the config, the engine's fingerprint, counters and the warn-once set.
pub struct CompileCache {
    cfg: CompileCacheConfig,
    fp: Fingerprint,
    hits: AtomicU64,
    misses: AtomicU64,
    rejected: AtomicU64,
    refused_writes: AtomicU64,
    warned: Mutex<HashSet<PathBuf>>,
    bound: bound::BoundState,
    #[cfg(test)]
    bound_seams: BoundSeams,
}

impl CompileCache {
    pub fn for_engine(cfg: CompileCacheConfig, engine: &Engine) -> Self {
        Self::with_fp(cfg, Fingerprint::of(engine))
    }

    fn with_fp(cfg: CompileCacheConfig, fp: Fingerprint) -> Self {
        let this = Self {
            fp,
            cfg,
            bound: bound::BoundState::new(),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            refused_writes: AtomicU64::new(0),
            warned: Mutex::new(HashSet::new()),
            #[cfg(test)]
            bound_seams: BoundSeams::default(),
        };
        for hex in &this.cfg.pins {
            this.pin(hex);
        }
        if this.cfg.read_only {
            this.set_read_only();
        }
        this
    }

    pub fn config(&self) -> &CompileCacheConfig {
        &self.cfg
    }

    #[cfg(test)]
    pub fn fingerprint(&self) -> &Fingerprint {
        &self.fp
    }

    #[cfg(test)]
    pub fn stats(&self) -> CompileCacheStats {
        CompileCacheStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            rejected: self.rejected.load(Ordering::Relaxed),
            refused_writes: self.refused_writes.load(Ordering::Relaxed),
            passes: self.bound.counters.passes.load(Ordering::Relaxed),
            evicted: self.bound.counters.evicted.load(Ordering::Relaxed),
            evicted_bytes: self.bound.counters.evicted_bytes.load(Ordering::Relaxed),
            reclaimed: self.bound.counters.reclaimed.load(Ordering::Relaxed),
        }
    }

    /// The test hooks and counters of the runtime bound (ADR-0172 D9).
    #[cfg(test)]
    pub(crate) fn bound_seams(&self) -> &BoundSeams {
        &self.bound_seams
    }

    /// Skipped writes by reason: the key is the reason's wording (ADR-0172 D8), the value a count.
    #[cfg(test)]
    pub(crate) fn skipped_by_reason(&self) -> std::collections::BTreeMap<String, u64> {
        self.bound_seams.skipped.lock_safe().clone()
    }

    /// Write `sealed` as the entry `hex` unless it is over the entry cap, under the bound (ADR-0172 D2);
    /// a write that cannot be made is logged, counted and skipped, and the caller keeps its component.
    pub(crate) fn store(&self, path: &Path, hex: &str, sealed: &[u8], ctx: &StoreCtx) {
        let cap = self.cfg.max_entry_bytes.saturating_add(ENTRY_OVERHEAD);
        if sealed.len() as u64 > cap {
            self.refuse_write(path, &format!("not cached: {} bytes exceeds the {cap}-byte entry cap", sealed.len()));
            return;
        }
        if self.read_only() {
            return;
        }
        match self.write_bounded(hex, sealed, ctx) {
            Ok(()) => {}
            Err(bound::Skip::Io(e)) => self.refuse_write(path, &format!("not cached: cannot write it ({e})")),
            Err(skip) => self.note_skip(path, &skip),
        }
    }

    /// A sealed entry for `path` was not written: warn once per path and count it.
    fn refuse_write(&self, path: &Path, what: &str) {
        self.refuse_write_at(path, path, what);
    }

    /// [`Self::refuse_write`] with the once-only key apart from the path named in the line.
    fn refuse_write_at(&self, key: &Path, path: &Path, what: &str) {
        if self.warn_keyed(key, path, what) {
            self.refused_writes.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Log `what` about `path` the first time only; true when this call was the first.
    fn warn_once(&self, path: &Path, what: &str) -> bool {
        self.warn_keyed(path, path, what)
    }

    fn warn_keyed(&self, key: &Path, path: &Path, what: &str) -> bool {
        let mut set = self.warned.lock_safe();
        if set.len() < WARNED_CAP && set.insert(key.to_path_buf()) {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_WASM,
                "warning: compile cache entry {} {what}",
                path.display()
            );
            return true;
        }
        false
    }
}

/// The hold on a cache's eviction, taken by the server before its bootstrap (ADR-0172 D5): the boot
/// pass consumes it, and dropping it re-arms the cache.
pub(crate) struct CacheHold {
    cache: Arc<CompileCache>,
    guard: bound::HoldGuard,
}

impl CacheHold {
    pub(crate) fn new(cache: Arc<CompileCache>) -> Self {
        let guard = cache.hold();
        Self { cache, guard }
    }

    pub(crate) fn boot_pass(self) {
        self.cache.boot_pass(self.guard);
    }
}

/// The one place a component is compiled (D1): `bytes` become a [`Component`], through the
/// verified disk cache when `cache` is set.
#[allow(clippy::disallowed_methods)] // the one place a component is compiled (ADR-0119 D1)
// `RLIMIT_DATA` does not count `PROT_NONE` reservations, read-only or shared mappings, or memfd images: the
// compile child's tripwire (ADR-0164) exits on the last two, and a wasmtime upgrade that starts making them
// at compile time must fail there.
pub(crate) fn compile(engine: &Engine, bytes: &[u8]) -> anyhow::Result<Component> {
    Ok(Component::from_binary(engine, bytes)?)
}

/// The component and the census of its compiled form, which every load returns (ADR-0168).
pub(crate) type Loaded = (Component, Census);

/// The loads below that take no policy hold a component to the default ceiling; the executor passes its own.
#[cfg(test)]
pub fn load_component(cache: Option<&CompileCache>, engine: &Engine, bytes: &[u8]) -> anyhow::Result<Loaded> {
    load_component_with(&CompileMode::InProcess, cache, engine, bytes).map_err(|f| anyhow::anyhow!("{}", f.detail))
}

/// [`load_component`] with the compile run in this process or in a compile child (ADR-0164). A child
/// compile's artifact is re-tagged under the cache key, opened, and written only if it opens.
#[cfg(test)]
pub fn load_component_with(
    mode: &CompileMode,
    cache: Option<&CompileCache>,
    engine: &Engine,
    bytes: &[u8],
) -> Result<Loaded, CompileFailure> {
    load_component_under(&CensusPolicy::default(), mode, cache, engine, bytes)
}

/// The refusal for a component whose census cannot be read or whose charge is over the ceiling.
///
/// `why` is the policy's own refusal text; the measured charge is read back from it for the deploy log line.
fn charge_failure(policy: &CensusPolicy, why: &str) -> CompileFailure {
    CompileFailure {
        class: Class::Refused,
        reason: Some(crate::compile_child::Refusal::Charge),
        detail: ceiling_detail(policy.ceiling),
        status: None,
        charge: charged_bytes(why),
    }
}

/// One warn line for a deploy refused for its compiled form's charge, beside the lazy path's `compile refused:`
/// line. The digest and the ceiling are the host's own. In process the charge is the host's measurement; on the
/// child path it is the child's report (digits only), since the parent never holds the artifact it refused to
/// receive. A child that was killed after reporting is a different outcome and logs nothing here.
pub(crate) fn log_charge_refusal(ceiling: u64, sha256_hex: impl FnOnce() -> String, f: &CompileFailure) {
    if f.class != Class::Refused || f.reason != Some(crate::compile_child::Refusal::Charge) {
        return;
    }
    let charge = f.charge.map_or_else(|| "unmeasured".to_string(), |c| c.to_string());
    let sha = sha256_hex();
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_WASM,
        "compile refused: class=refused reason=charge origin=deploy sha256={} charge={charge} ceiling={ceiling}",
        sha.get(..12).unwrap_or(&sha)
    );
}

/// A failure the host owns: no detail of it reaches the caller.
fn host_failure(what: &str) -> CompileFailure {
    tracing::warn!(target: crate::telemetry::facade::TARGET_WASM, "compile failed in the host: {what}");
    crash_failure()
}

/// Compile in this process, then take the census of the compiled form and refuse a charge over the ceiling. With the
/// cache on, the entry is sealed from the same serialization, so the compile serializes once. The sealed entry is
/// returned for the caller to store.
fn compile_censused(
    policy: &CensusPolicy,
    cache: Option<(&CompileCache, &[u8; 32])>,
    engine: &Engine,
    bytes: &[u8],
    top_level_only: bool,
) -> Result<(Component, Census, Option<Vec<u8>>), CompileFailure> {
    policy.note_compile();
    // A deploy shows its uploader the whole cause chain; a lazy load's invoker gets the top-level message only.
    let component = compile(engine, bytes).map_err(|e| if top_level_only { CompileFailure::in_process(&e.to_string()) } else { CompileFailure::in_process(&e) })?;
    match cache {
        None => {
            let artifact = component.serialize().map_err(|e| host_failure(&format!("could not serialize a component: {e}")))?;
            let census = policy.check_artifact(&artifact).map_err(|e| charge_failure(policy, &e))?;
            Ok((component, census, None))
        }
        Some((cache, digest)) => {
            let mut census = None;
            let sealed = restact_cwasm::seal(&cache.cfg.key, &cache.fp, digest, &component, |artifact| {
                let c = policy.check_artifact(artifact)?;
                let enc = c.encode();
                census = Some(c);
                Ok::<_, String>(enc)
            });
            match (sealed, census) {
                (Ok(sealed), Some(census)) => Ok((component, census, Some(sealed))),
                (Err(restact_cwasm::Error::Refused(why)), _) => Err(charge_failure(policy, &why)),
                (Err(e), _) => Err(host_failure(&format!("could not seal a component: {e}"))),
                (Ok(_), None) => Err(host_failure("a sealed component carried no census")),
            }
        }
    }
}

/// A load held to `policy`'s ceiling, in this process or a compile child (ADR-0164, ADR-0168).
pub(crate) fn load_component_under(
    policy: &CensusPolicy,
    mode: &CompileMode,
    cache: Option<&CompileCache>,
    engine: &Engine,
    bytes: &[u8],
) -> Result<Loaded, CompileFailure> {
    // The digest is taken here from the exact bytes being compiled, never from a caller.
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    let Some(cache) = cache else {
        return match mode {
            CompileMode::InProcess => compile_censused(policy, None, engine, bytes, false).map(|(c, n, _)| (c, n)),
            CompileMode::Child(cfg) => child_compile(policy, cfg, None, &Fingerprint::of(engine), engine, &digest, bytes, cfg.drive_options(), None, None),
        };
    };
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let dir = cache.cfg.root.join("v1").join(cache.fp.prefix());
    let path = dir.join(format!("{hex}.cwasm"));
    let seen = match lookup_entry(policy, cache, engine, &digest, &path) {
        Ok(found) => return Ok(found),
        Err(seen) => seen,
    };
    let cfg = match mode {
        CompileMode::Child(cfg) => cfg,
        CompileMode::InProcess => {
            let (component, census, sealed) = compile_censused(policy, Some((cache, &digest)), engine, bytes, false)?;
            if let Some(sealed) = sealed {
                cache.store(&path, &hex, &sealed, &StoreCtx::deploy(seen));
            }
            return Ok((component, census));
        }
    };
    child_compile(policy, cfg, Some((cache, &path, &hex, seen)), &cache.fp, engine, &digest, bytes, cfg.drive_options(), None, None)
}

/// A verified entry for `digest`, counted and its use recorded (ADR-0172 D1); otherwise what the
/// caller saw. An unusable entry is counted, logged once and treated as absent, and is never refreshed. An entry
/// whose census is over the ceiling, or cannot be read, is unusable too: the open refuses it before deserializing.
pub(crate) fn lookup_entry(policy: &CensusPolicy, cache: &CompileCache, engine: &Engine, digest: &[u8; 32], path: &Path) -> Result<Loaded, Seen> {
    match read_entry(path, cache.cfg.max_entry_bytes.saturating_add(ENTRY_OVERHEAD)) {
        Ok(Some(found)) => {
            let opened = restact_cwasm::open(engine, &cache.cfg.key, &cache.fp, digest, &found.bytes, |c, n| {
                policy.admit(c, n).map(|_| ())
            })
            .map_err(|e| e.to_string())
            .and_then(|(c, sealed)| Census::decode(&sealed).map(|census| (c, census)));
            match opened {
                Ok(loaded) => {
                    cache.hits.fetch_add(1, Ordering::Relaxed);
                    cache.refresh_loaded(&found.file, found.mtime, digest);
                    Ok(loaded)
                }
                Err(e) => {
                    cache.rejected.fetch_add(1, Ordering::Relaxed);
                    cache.warn_once(path, &format!("rejected ({e}); recompiling"));
                    Err(Seen::Rejected)
                }
            }
        }
        Ok(None) => {
            cache.misses.fetch_add(1, Ordering::Relaxed);
            Err(Seen::Miss)
        }
        Err(why) => {
            cache.rejected.fetch_add(1, Ordering::Relaxed);
            cache.warn_once(path, &format!("rejected ({why}); recompiling"));
            Err(Seen::Rejected)
        }
    }
}

/// A component compiled for a call whose entry is written later, outside any lock the caller holds.
pub struct PendingEntry {
    path: PathBuf,
    hex: String,
    sealed: Vec<u8>,
    seen: Seen,
}

impl PendingEntry {
    /// Write the entry on a call path's wait budget (ADR-0172 D9).
    pub fn store(self, cache: &CompileCache) {
        cache.store(&self.path, &self.hex, &self.sealed, &StoreCtx::call(self.seen));
    }
}

/// [`load_component_under`] for a call: a miss compiles in this process and returns the entry unwritten, so the
/// executor writes it after dropping its own locks (ADR-0172 B5).
#[cfg(test)]
pub fn load_component_deferred(
    cache: Option<&CompileCache>,
    engine: &Engine,
    bytes: &[u8],
) -> anyhow::Result<(Component, Census, Option<PendingEntry>)> {
    load_component_deferred_under(&CensusPolicy::default(), cache, engine, bytes)
        .map(|(c, census, pending, _opened)| (c, census, pending))
        .map_err(|f| anyhow::anyhow!("{}", f.detail))
}

/// [`load_component_deferred`] under `policy`, with the failure's class and reason kept. The flag is true
/// when a verified disk entry was opened, so nothing compiled.
pub(crate) fn load_component_deferred_under(
    policy: &CensusPolicy,
    cache: Option<&CompileCache>,
    engine: &Engine,
    bytes: &[u8],
) -> Result<(Component, Census, Option<PendingEntry>, bool), CompileFailure> {
    let Some(cache) = cache else {
        let (component, census, _) = compile_censused(policy, None, engine, bytes, true)?;
        return Ok((component, census, None, false));
    };
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let path = cache.cfg.root.join("v1").join(cache.fp.prefix()).join(format!("{hex}.cwasm"));
    let seen = match lookup_entry(policy, cache, engine, &digest, &path) {
        Ok((c, census)) => return Ok((c, census, None, true)),
        Err(seen) => seen,
    };
    let (component, census, sealed) = compile_censused(policy, Some((cache, &digest)), engine, bytes, true)?;
    let pending = sealed.map(|sealed| PendingEntry { path, hex, sealed, seen });
    Ok((component, census, pending, false))
}

/// Compile in a child sealed under a key made for this one compile, then hand off: re-tag in place under
/// the cache key (verify first), open it, and write the entry only if it opens. With the cache off the parent opens the
/// artifact under the per-compile key and writes nothing.
#[allow(clippy::too_many_arguments)]
pub(crate) fn child_compile(
    policy: &CensusPolicy,
    cfg: &ChildConfig,
    cache: Option<(&CompileCache, &Path, &str, Seen)>,
    fp: &Fingerprint,
    engine: &Engine,
    digest: &[u8; 32],
    bytes: &[u8],
    opts: DriveOptions,
    cancel: Option<Arc<AtomicBool>>,
    // A call path writes its entry after it has dropped its own locks (ADR-0172 B5): the entry lands here, unwritten.
    deferred: Option<&mut Option<PendingEntry>>,
) -> Result<Loaded, CompileFailure> {
    let crash = |what: &str| {
        tracing::warn!(target: crate::telemetry::facade::TARGET_WASM, "compile child hand-off failed: {what}");
        CompileFailure { class: Class::Crash, reason: None, detail: "the host could not compile the component".to_string(), status: None, charge: None }
    };
    // The tag verified, so an artifact this engine refuses is the upload's shape (the child's engine does not
    // run the pooling allocator's checks), not a host fault (ADR-0164 D6).
    let opened = |e: restact_cwasm::Error| match e {
        restact_cwasm::Error::Artifact(detail) => {
            CompileFailure { class: Class::Refused, reason: Some(crate::compile_child::Refusal::Engine), detail, status: None, charge: None }
        }
        // The open's admit refused the sealed census: the parent's own ceiling decides, never the child's.
        restact_cwasm::Error::Refused(why) => charge_failure(policy, &why),
        other => crash(&other.to_string()),
    };
    let admit = |c: &[u8], n: usize| policy.admit(c, n).map(|_| ());
    let census_of = |sealed: Vec<u8>| Census::decode(&sealed).map_err(|e| crash(&format!("sealed census: {e}")));
    policy.note_compile();
    let mut raw = zeroize::Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut raw[..]).map_err(|e| crash(&format!("random source: {e}")))?;
    let per_compile = CacheKey::from_bytes(&raw[..]).map_err(|e| crash(&e.to_string()))?;
    #[cfg(test)]
    let seams = opts.seams.clone();
    let mut census = None;
    let component = crate::compile_child::compile_in_child(cfg, &raw, bytes, opts, |outcome| {
        let mut entry = outcome?;
        // A request that is gone writes no cache entry; one that goes during the write lets it finish.
        if cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
            return Err(crash("the request ended before the hand-off"));
        }
        #[cfg(test)]
        if let Some(s) = &seams {
            s.pass(GateStage::DuringHandoff);
        }
        match cache {
            Some((cache, path, hex, seen)) => {
                restact_cwasm::reseal(&per_compile, &cache.cfg.key, fp, digest, &mut entry).map_err(|e| crash(&e.to_string()))?;
                // Opened first, so an artifact this engine refuses never reaches the disk.
                let (component, sealed) = restact_cwasm::open(engine, &cache.cfg.key, fp, digest, &entry, admit).map_err(opened)?;
                census = Some(census_of(sealed)?);
                match deferred {
                    Some(slot) => *slot = Some(PendingEntry { path: path.to_path_buf(), hex: hex.to_string(), sealed: entry, seen }),
                    None => cache.store(path, hex, &entry, &StoreCtx::deploy(seen)),
                }
                Ok(component)
            }
            None => {
                let (component, sealed) = restact_cwasm::open(engine, &per_compile, fp, digest, &entry, admit).map_err(opened)?;
                census = Some(census_of(sealed)?);
                Ok(component)
            }
        }
    })?;
    // The hand-off sets the census whenever it returns a component.
    let census = census.ok_or_else(|| crash("the hand-off returned no census"))?;
    Ok((component, census))
}

/// An entry's bytes with the descriptor they were read through and its modification time.
struct Found {
    bytes: Vec<u8>,
    file: std::fs::File,
    mtime: SystemTime,
}

/// `Ok(None)`: no entry. `Err`: an entry exists but cannot be used.
fn read_entry(path: &Path, cap: u64) -> Result<Option<Found>, String> {
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("unreadable: {e}")),
    };
    let md = file.metadata().map_err(|e| format!("unreadable: {e}"))?;
    if !md.is_file() {
        return Err("not a regular file".to_string());
    }
    if md.len() > cap {
        return Err(format!("{} bytes exceeds the size cap", md.len()));
    }
    let mut buf = Vec::with_capacity(md.len() as usize);
    (&file).take(cap + 1).read_to_end(&mut buf).map_err(|e| format!("unreadable: {e}"))?;
    let mtime = md.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    Ok(Some(Found { bytes: buf, file, mtime }))
}

/// Create (if absent) and open the private subdirectory `name` of `parent` without following a
/// link; it must be owned by us with no group or other write bit.
fn private_subdir(parent: &OwnedFd, name: &str) -> std::io::Result<OwnedFd> {
    match rustix::fs::mkdirat(parent, name, Mode::RWXU) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => {}
        Err(e) => return Err(e.into()),
    }
    let fd = open_dir_at(parent, name)?;
    let st = rustix::fs::fstat(&fd)?;
    if st.st_mode & 0o022 != 0 {
        return Err(std::io::Error::other(format!("{name} is group- or world-writable (mode {:o})", st.st_mode & 0o777)));
    }
    Ok(fd)
}

// ----------------------------------------------------------------------------- the deploy compile

/// What the deploy's cheap pre-checks decided, before any work is spent.
pub(crate) enum Free {
    /// Nothing refuses the upload yet: resolve the component from the bytes the request carries.
    Go,
    /// Resolve the component from stored code the plan named by its digest (a rollback or a policy write).
    Stored(StoredDigest, StoredReader),
    /// The write's code is source: nothing to compile here, its validation run stays in the commit.
    Source,
    /// The gate will answer without a prepared component (a malformed precondition, an anonymous caller).
    Skip,
    /// A refusal that cost nothing, answered after the authorization checks.
    Refuse(crate::wasm_exec::DeployError),
}

/// How the deploy's compile came out. Only the cache hit and a refusal that ran work arm the charge.
pub(crate) enum Resolved {
    Component(Box<Loaded>),
    Failed(CompileFailure),
    Free(crate::wasm_exec::DeployError),
    Skip,
    /// The write's code is source: nothing was compiled.
    Source,
    /// The stored bytes the plan named were gone once the slot was held. Nothing ran.
    Gone,
    /// The scheduler turned the request away; nothing ran.
    Turned(sched::Admission),
}

/// The sha256 of a stored blob, read from a deployment record or a history entry and never from a request:
/// the by-digest paths open a cache entry or read a blob only for a value of this type, so no request value
/// reaches them (ADR-0164 D4). It restates [`load_component_under`]'s invariant that the digest is taken from
/// the bytes it names.
#[derive(Clone, Copy)]
pub(crate) struct StoredDigest([u8; 32]);

impl StoredDigest {
    /// The digest of a deployment record's code.
    pub(crate) fn of_record(dv: &crate::registry::DeployedVerb) -> Option<Self> {
        Self::parse(&dv.sha256)
    }

    /// The digest of a history entry's code.
    pub(crate) fn of_entry(e: &crate::store::DeploymentHistoryEntry) -> Option<Self> {
        Self::parse(&e.sha256)
    }

    fn parse(hex: &str) -> Option<Self> {
        if hex.len() != 64 {
            return None;
        }
        let mut out = [0u8; 32];
        for (i, b) in out.iter_mut().enumerate() {
            *b = u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()?;
        }
        Some(StoredDigest(out))
    }

    pub(crate) fn hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }
}

/// Reads the stored blob a plan named; it runs on the driver's thread once the slot is held.
pub(crate) type StoredReader = Box<dyn FnOnce() -> Option<Vec<u8>> + Send>;

/// Everything a deploy needs to get its component without holding a wasm permit or a lock (ADR-0164 D4):
/// the cache, the scheduler, the negative cache and the compile child's configuration.
#[derive(Clone)]
pub(crate) struct DeployCompiler {
    cfg: ChildConfig,
    engine: Engine,
    cache: Option<Arc<CompileCache>>,
    sched: Arc<sched::Scheduler>,
    negative: Arc<Mutex<sched::NegativeCache>>,
    census: CensusPolicy,
    #[cfg(test)]
    seams: Option<Arc<TestSeams>>,
}

impl DeployCompiler {
    pub(crate) fn new(
        cfg: ChildConfig,
        engine: Engine,
        cache: Option<Arc<CompileCache>>,
        sched: Arc<sched::Scheduler>,
        negative: Arc<Mutex<sched::NegativeCache>>,
        census: CensusPolicy,
    ) -> Self {
        DeployCompiler {
            cfg,
            engine,
            cache,
            sched,
            negative,
            census,
            #[cfg(test)]
            seams: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_seams(mut self, seams: Option<Arc<TestSeams>>) -> Self {
        self.seams = seams;
        self
    }

    /// The negative-cache tuple: the bytes, the limits they were refused under and the engine.
    fn tuple(&self, digest: &[u8; 32]) -> [u8; 32] {
        let (mem, cpu, cap) = self.cfg.limits();
        let mut h = Sha256::new();
        h.update(digest);
        h.update(mem.to_le_bytes());
        h.update(cpu.to_le_bytes());
        h.update(cap.to_le_bytes());
        h.update(self.cfg.count_limit_or_zero().to_le_bytes());
        h.update(self.census.ceiling.to_le_bytes());
        match &self.cache {
            Some(c) => h.update(c.fp.as_bytes()),
            None => h.update(Fingerprint::of(&self.engine).as_bytes()),
        }
        h.finalize().into()
    }

    /// Resolve `bytes` to a component as `key`: the cheap pre-checks, the cache, the negative cache, then a
    /// slot and a compile child. No wasm permit and no lock is held. The request's end kills the child.
    pub(crate) async fn resolve(
        &self,
        key: &str,
        bytes: axum::body::Bytes,
        deadline: Option<std::time::Instant>,
        charge: &ChargeHandle,
        free: impl FnOnce() -> Free + Send + 'static,
    ) -> Resolved {
        self.resolve_digest(key, bytes, deadline, charge, free).await.0
    }

    /// [`Self::resolve`], also giving the sha256 of the bytes that were resolved (when it got that far).
    pub(crate) async fn resolve_digest(
        &self,
        key: &str,
        bytes: axum::body::Bytes,
        deadline: Option<std::time::Instant>,
        charge: &ChargeHandle,
        free: impl FnOnce() -> Free + Send + 'static,
    ) -> (Resolved, Option<[u8; 32]>) {
        let hop = {
            let this = self.clone();
            let bytes = bytes.clone();
            let mut charge = charge.share();
            tokio::task::spawn_blocking(move || {
                charge.mark_inline();
                let mut reader = None;
                let digest: [u8; 32] = match free() {
                    Free::Go => Sha256::digest(&bytes[..]).into(),
                    Free::Stored(d, r) => {
                        reader = Some(r);
                        d.0
                    }
                    Free::Source => return Err((Resolved::Source, None)),
                    Free::Skip => return Err((Resolved::Skip, None)),
                    Free::Refuse(e) => return Err((Resolved::Free(e), None)),
                };
                let mut seen = Seen::Miss;
                if let Some(cache) = &this.cache {
                    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
                    let path = cache.cfg.root.join("v1").join(cache.fp.prefix()).join(format!("{hex}.cwasm"));
                    match lookup_entry(&this.census, cache, &this.engine, &digest, &path) {
                        Ok(c) => {
                            #[cfg(test)]
                            if let Some(s) = &this.seams {
                                s.pass(GateStage::HitOpen);
                            }
                            deploy_hit_pause();
                            charge.arm();
                            return Err((Resolved::Component(Box::new(c)), Some(digest)));
                        }
                        Err(s) => seen = s,
                    }
                }
                Ok((digest, reader, seen))
            })
            .await
        };
        let (digest, mut reader, seen) = match hop {
            Ok(Ok(found)) => found,
            Ok(Err(done)) => return done,
            Err(_) => return (Resolved::Failed(crash_failure()), None),
        };
        let tuple = self.tuple(&digest);
        let remembered = self.negative.lock_safe().get(tuple, std::time::Instant::now());
        if let Some(detail) = remembered {
            charge.arm();
            return (Resolved::Failed(CompileFailure { class: Class::Refused, reason: None, detail, status: None, charge: None }), Some(digest));
        }
        // Measured here and again after the wait, so the hash and lookup hop and the queue both count against it.
        let left = |d: std::time::Instant| d.saturating_duration_since(std::time::Instant::now());
        let lease = match self.sched.acquire(key, deadline.map(left)).await {
            Ok(l) => l,
            Err(a) => return (Resolved::Turned(a), Some(digest)),
        };
        let deadline = deadline.map(left);
        let cancel = sched::CancelHandle::new();
        let flag = cancel.flag();
        let job = {
            let this = self.clone();
            let mut charge = charge.share();
            tokio::task::spawn_blocking(move || {
                charge.mark_inline();
                // Stored code is read only now that the slot is held, and a pooled connection the read took is
                // back before the child spawns. Blobs are content-addressed, so these are the bytes the plan named.
                let stored = match reader.take() {
                    Some(read) => match read() {
                        Some(b) if <[u8; 32]>::from(Sha256::digest(&b)) == digest => Some(b),
                        _ => return Err(None),
                    },
                    None => None,
                };
                let bytes: &[u8] = stored.as_deref().unwrap_or(&bytes[..]);
                let mut opts = this.cfg.drive_options();
                if let Some(d) = deadline {
                    opts.deadline = opts.deadline.min(d);
                }
                opts.cancel = flag.clone();
                opts.lease = Some(Box::new(lease));
                opts.on_spawn = Some(Box::new(charge.armer()));
                #[cfg(test)]
                {
                    opts.seams = this.seams.clone();
                    opts.panic_after_spawn = this.seams.as_ref().is_some_and(|s| s.panic_after_spawn());
                }
                let cache_entry = this.cache.as_ref().map(|c| {
                    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
                    let path = c.cfg.root.join("v1").join(c.fp.prefix()).join(format!("{hex}.cwasm"));
                    (c.clone(), path, hex, seen)
                });
                let fp_owned;
                let fp = match &this.cache {
                    Some(c) => &c.fp,
                    None => {
                        fp_owned = Fingerprint::of(&this.engine);
                        &fp_owned
                    }
                };
                deploy_handoff_pause();
                child_compile(
                    &this.census,
                    &this.cfg,
                    cache_entry.as_ref().map(|(c, p, h, sn)| (&**c, p.as_path(), h.as_str(), *sn)),
                    fp,
                    &this.engine,
                    &digest,
                    bytes,
                    opts,
                    Some(flag),
                    None,
                )
                .map_err(Some)
            })
        };
        let outcome = match job.await {
            Ok(r) => r,
            Err(_) => Err(Some(crash_failure())),
        };
        drop(cancel);
        match outcome {
            Ok(c) => (Resolved::Component(Box::new(c)), Some(digest)),
            Err(None) => (Resolved::Gone, Some(digest)),
            Err(Some(f)) => {
                if matches!(f.class, Class::Refused | Class::Memory) {
                    self.negative.lock_safe().record_with(tuple, f.class, f.detail.clone(), std::time::Instant::now());
                }
                log_charge_refusal(self.census.ceiling, || StoredDigest(digest).hex(), &f);
                (Resolved::Failed(f), Some(digest))
            }
        }
    }
}

fn crash_failure() -> CompileFailure {
    CompileFailure { class: Class::Crash, reason: None, detail: "the host could not compile the component".to_string(), status: None, charge: None }
}

/// Debug builds only: a script-driven pause in the deploy's cache-hit hop, so a black-box suite can hold
/// a hit open. Absent from a release build.
#[cfg(debug_assertions)]
fn deploy_hit_pause() {
    let Some(dir) = std::env::var_os("RESTACT_TEST_COMPILE_HIT_PAUSE_DIR") else { return };
    let dir = PathBuf::from(dir);
    let _ = std::fs::write(dir.join("reached"), b"");
    let end = std::time::Instant::now() + Duration::from_secs(60);
    while !dir.join("release").exists() && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(not(debug_assertions))]
fn deploy_hit_pause() {}

/// Debug builds only: a script-driven pause in the driver's hand-off while it holds its lease, so a black-box
/// suite can hold the one slot. It parks only once `<dir>/arm` exists, so a setup deploy runs through; then it
/// writes `<dir>/reached` and waits (20 ms polls, at most 60 s) for `<dir>/release`. Absent from a release build.
#[cfg(debug_assertions)]
pub(crate) fn deploy_handoff_pause() {
    let Some(dir) = std::env::var_os("RESTACT_TEST_COMPILE_HANDOFF_PAUSE_DIR") else { return };
    let dir = PathBuf::from(dir);
    if !dir.join("arm").exists() {
        return;
    }
    let _ = std::fs::write(dir.join("reached"), b"");
    let end = std::time::Instant::now() + Duration::from_secs(60);
    while !dir.join("release").exists() && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(not(debug_assertions))]
pub(crate) fn deploy_handoff_pause() {}

/// Debug builds only: a delay before a leader's cache entry is written, so a test can widen the store and prove a
/// waiting worker still finds the entry. The worker reads it from its environment, capped at 60 s like the other
/// pause seams; it is absent from a release build, so no deployment's environment can slow a cache write.
#[cfg(debug_assertions)]
pub(crate) fn store_delay_pause() {
    let ms = std::env::var("RESTACT_TEST_COMPILE_STORE_DELAY_MS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0).min(60_000);
    if ms > 0 {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

#[cfg(not(debug_assertions))]
pub(crate) fn store_delay_pause() {}

// ------------------------------------------------------------------------------- test seams

/// Where the bound's write path can be made to fail (ADR-0172 D9).
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum FailPoint {
    /// The write of the reserved total.
    ReservationWrite,
    /// The write of the entry's bytes into the in-flight file.
    InflightWrite,
    /// The rename of the in-flight file into place.
    Renameat,
    /// The `statat` of the entry whose 64-hex name is given.
    StatEntry(String),
    /// Any `flock` on `bound`.
    Flock,
}

/// A per-file step of a pass that a test slows, as a slow filesystem would.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum SlowStep {
    /// Each scan `statat` of an entry.
    Stat,
    /// Each eviction `unlinkat`.
    Unlink,
    /// Each probe of an in-flight or old-format file, in the scan and in the in-flight limit's loop.
    Probe,
}

/// What `on_locked` receives: the directory's sum and the stored total.
#[cfg(test)]
type LockedHook = Arc<dyn Fn(u64, Option<u64>) + Send + Sync>;

/// Test-only hooks and counters for the runtime bound (ADR-0172 D9). The protocol reads these at the
/// point each names; outside tests none of this exists.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct BoundSeams {
    on_locked: Mutex<Option<LockedHook>>,
    budget: Mutex<Option<Duration>>,
    pause: Mutex<Option<Arc<StageGate>>>,
    abandon: AtomicU64,
    abandoned: AtomicU64,
    forced: Mutex<std::collections::HashMap<FailPoint, i32>>,
    fired: Mutex<std::collections::HashMap<FailPoint, u64>>,
    holds: Mutex<Vec<Duration>>,
    slow: Mutex<std::collections::HashMap<SlowStep, Duration>>,
    slowest: Mutex<(Duration, Vec<(&'static str, Duration)>)>,
    last_pass: Mutex<(Duration, Vec<(&'static str, Duration)>)>,
    pub(crate) skipped: Mutex<std::collections::BTreeMap<String, u64>>,
}

#[cfg(test)]
impl BoundSeams {
    /// How long each bound-lock hold that ran no pass lasted.
    pub(crate) fn record_hold(&self, d: Duration, phases: Vec<(&'static str, Duration)>) {
        self.holds.lock_safe().push(d);
        let mut slow = self.slowest.lock_safe();
        if d > slow.0 {
            *slow = (d, phases);
        }
    }

    /// A hold that ran a pass: its length and timed steps (the F1 figure).
    pub(crate) fn record_pass(&self, d: Duration, phases: Vec<(&'static str, Duration)>) {
        *self.last_pass.lock_safe() = (d, phases);
    }

    pub(crate) fn last_pass(&self) -> (Duration, Vec<(&'static str, Duration)>) {
        self.last_pass.lock_safe().clone()
    }

    /// The longest no-pass hold and its timed steps, in order.
    pub(crate) fn slowest(&self) -> (Duration, Vec<(&'static str, Duration)>) {
        self.slowest.lock_safe().clone()
    }

    pub(crate) fn holds(&self) -> Vec<Duration> {
        self.holds.lock_safe().clone()
    }

    /// Called under the bound lock at the end of the reserve step and again before the rename, with
    /// the directory's sum (entries rounded to 4 KiB, in-flight files at their current size) and the
    /// stored total (`None` when it reads as unknown).
    pub(crate) fn on_locked(&self, f: impl Fn(u64, Option<u64>) + Send + Sync + 'static) {
        *self.on_locked.lock_safe() = Some(Arc::new(f));
    }

    pub(crate) fn locked_hook(&self) -> Option<LockedHook> {
        self.on_locked.lock_safe().clone()
    }

    /// Replaces every lock-wait budget (a call path's 250 ms, a deploy's 2 s) with `d`.
    pub(crate) fn set_budget(&self, d: Duration) {
        *self.budget.lock_safe() = Some(d);
    }

    pub(crate) fn budget(&self) -> Option<Duration> {
        *self.budget.lock_safe()
    }

    /// A parking point between the reserve and the bulk write: the writer calls `pass()` on `gate`
    /// there with no bound lock held.
    pub(crate) fn set_pause(&self, gate: Arc<StageGate>) {
        *self.pause.lock_safe() = Some(gate);
    }

    pub(crate) fn pause(&self) -> Option<Arc<StageGate>> {
        self.pause.lock_safe().clone()
    }

    /// The next `n` writes that reach the pause point close their in-flight file's descriptor without
    /// unlinking it and stop, as a writer that died there would.
    pub(crate) fn abandon_writes(&self, n: u64) {
        self.abandon.store(n, Ordering::SeqCst);
    }

    /// True once per armed abandon; counted.
    pub(crate) fn take_abandon(&self) -> bool {
        let took = self.abandon.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok();
        if took {
            self.abandoned.fetch_add(1, Ordering::SeqCst);
        }
        took
    }

    pub(crate) fn abandoned(&self) -> u64 {
        self.abandoned.load(Ordering::SeqCst)
    }

    /// Fail `point` with `errno` every time it is reached.
    pub(crate) fn force(&self, point: FailPoint, errno: i32) {
        self.forced.lock_safe().insert(point, errno);
    }

    /// The forced errno at `point`, counting the hit.
    pub(crate) fn forced_errno(&self, point: &FailPoint) -> Option<i32> {
        let e = self.forced.lock_safe().get(point).copied();
        if e.is_some() {
            *self.fired.lock_safe().entry(point.clone()).or_insert(0) += 1;
        }
        e
    }

    /// Sleep `d` before every `step` of a pass, under the bound lock and after the time check.
    pub(crate) fn slow_step(&self, step: SlowStep, d: Duration) {
        self.slow.lock_safe().insert(step, d);
    }

    pub(crate) fn slow(&self, step: SlowStep) -> Option<Duration> {
        self.slow.lock_safe().get(&step).copied()
    }

    /// How many times a forced failure at `point` was hit; a cell asserts this so a renamed call site
    /// breaks it loudly instead of leaving it vacuous.
    pub(crate) fn fired(&self, point: &FailPoint) -> u64 {
        self.fired.lock_safe().get(point).copied().unwrap_or(0)
    }
}

/// Where a deploy test parks the deploy path.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GateStage {
    AfterGrant,
    BeforeHandoff,
    DuringHandoff,
    InClosure,
    /// The deploy's cache-hit hop, once its lookup is about to open an entry.
    HitOpen,
}

/// A parking point: counts every entry, and holds the entering thread between `hold` and `release`.
#[cfg(test)]
pub struct StageGate {
    held: AtomicBool,
    entered: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
pub type HitPause = StageGate;

#[cfg(test)]
impl StageGate {
    pub fn new() -> Arc<Self> {
        Arc::new(StageGate { held: AtomicBool::new(false), entered: std::sync::atomic::AtomicUsize::new(0) })
    }

    pub fn hold(&self) {
        self.held.store(true, Ordering::SeqCst);
    }

    pub fn release(&self) {
        self.held.store(false, Ordering::SeqCst);
    }

    pub fn entered(&self) -> usize {
        self.entered.load(Ordering::SeqCst)
    }

    pub(crate) fn pass(&self) {
        self.entered.fetch_add(1, Ordering::SeqCst);
        let end = std::time::Instant::now() + Duration::from_secs(30);
        while self.held.load(Ordering::SeqCst) && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// The deploy tests' injection points, shared by the executor and the compile child's driver.
#[cfg(test)]
#[derive(Default)]
pub struct TestSeams {
    gates: Mutex<std::collections::HashMap<GateStage, Arc<StageGate>>>,
    panic_after_spawn: Mutex<Option<Arc<AtomicBool>>>,
    spawn_errno: Mutex<Option<i32>>,
}

#[cfg(test)]
impl TestSeams {
    pub(crate) fn set_gate(&self, stage: GateStage, gate: Arc<StageGate>) {
        self.gates.lock_safe().insert(stage, gate);
    }

    pub(crate) fn set_panic_after_spawn(&self, flag: Arc<AtomicBool>) {
        *self.panic_after_spawn.lock_safe() = Some(flag);
    }

    pub(crate) fn set_spawn_errno(&self, errno: i32) {
        *self.spawn_errno.lock_safe() = Some(errno);
    }

    pub(crate) fn pass(&self, stage: GateStage) {
        let gate = self.gates.lock_safe().get(&stage).cloned();
        if let Some(g) = gate {
            g.pass();
        }
    }

    pub(crate) fn panic_after_spawn(&self) -> bool {
        self.panic_after_spawn.lock_safe().as_ref().is_some_and(|f| f.load(Ordering::SeqCst))
    }

    pub(crate) fn spawn_errno(&self) -> Option<i32> {
        *self.spawn_errno.lock_safe()
    }
}

/// Make this thread's directory listings report `name` as `DT_UNKNOWN` with a failing `statat`.
#[cfg(test)]
pub(crate) fn force_dt_unknown(name: &str) {
    DT_UNKNOWN.with(|s| s.borrow_mut().insert(name.to_string()));
}

#[cfg(test)]
pub(crate) fn clear_dt_unknown() {
    DT_UNKNOWN.with(|s| s.borrow_mut().clear());
}
