//! ADR-0172: the runtime size bound on the disk compile cache's fingerprint directory.
//!
//! Every entry write, by the server, an isolation worker or another host sharing the root, follows
//! one protocol around the `bound` file: a 16-byte running total that is also the target of an
//! exclusive `flock`. The lock covers the reservation and the settle (milliseconds each); the bulk
//! write runs outside it, into `inflight/`. Recency is the entry's modification time.
//!
//! Every unlink, rename and timestamp change here is descriptor-relative and follows no link.
//! Nothing is waited on while the bound lock is held: in-flight files' locks are only tried.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use rustix::fs::{AtFlags, FlockOperation, Mode, OFlags};
use rustix::io::Errno;

use super::{list_names, open_dir, open_dir_at, private_subdir, CompileCache, CWD_NONE};
use crate::sync::LockExt;
use crate::telemetry::facade::{TARGET_BOOT, TARGET_WASM};

#[cfg(test)]
use super::{list_dir, FailPoint};

const MAGIC: &[u8; 8] = b"RACCBND1";
const PAGE: u64 = 4096;
const POLL: Duration = Duration::from_millis(10);
const CALL_WAIT: Duration = Duration::from_millis(250);
const DEPLOY_WAIT: Duration = Duration::from_secs(2);
const BOOT_WAIT: Duration = Duration::from_secs(10);
/// A pass needs at least this long before a worker's deadline.
const PASS_TIME: Duration = Duration::from_secs(1);
/// A use is recorded in the entry's time at most this often.
const REFRESH_EVERY: Duration = Duration::from_secs(10);
/// The per-process map of last refreshes is cleared when it reaches this size.
const USED_CAP: usize = 65_536;
const LOG_EVERY: Duration = Duration::from_secs(60);

/// A full directory holds at most this many counted files at any cap (ADR-0172 D3).
const MAX_ENTRIES: u64 = 16_384;

fn round4k(len: u64) -> u64 {
    len.div_ceil(PAGE).saturating_mul(PAGE)
}

/// The size every file enters the running total at: its length rounded up to a 4 KiB block, and at
/// least a 16,384th of the cap, so a pass's work has a constant bound whatever the entry sizes are.
pub(super) fn counted(len: u64, cap: u64) -> u64 {
    round4k(len).max(round4k(cap.div_ceil(MAX_ENTRIES)))
}

/// What the caller of a store saw when it looked the entry up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seen {
    /// No entry: a write that finds one by the time it holds the lock is skipped.
    Miss,
    /// An entry that failed a check: it is replaced.
    Rejected,
}

#[derive(Clone, Copy, Debug)]
enum Wait {
    Call,
    Deploy,
    Boot,
}

/// How long a store may wait for the bound lock, and what its caller saw.
#[derive(Clone, Copy, Debug)]
pub struct StoreCtx {
    wait: Wait,
    seen: Seen,
}

impl StoreCtx {
    /// A store on a call path (a lazy load, or any write in a worker): 250 ms a lock.
    pub fn call(seen: Seen) -> Self {
        Self { wait: Wait::Call, seen }
    }

    /// A store on a deploy, a runner registration or a reset: 2 s a lock.
    pub fn deploy(seen: Seen) -> Self {
        Self { wait: Wait::Deploy, seen }
    }
}

/// Why a write was not made. The call that wanted it still runs on the component it compiled.
#[derive(Debug)]
pub(super) enum Skip {
    Busy,
    LockFailed(Errno),
    Unusable,
    NoRoom,
    TooLarge,
    Bootstrap,
    ScanFailed(Errno),
    InFlight,
    AlreadyWritten,
    BeingWritten,
    NoTime,
    Io(String),
}

impl Skip {
    pub(super) fn reason(&self) -> String {
        match self {
            Skip::Busy => "the bound lock was busy".into(),
            Skip::LockFailed(e) => format!("the bound lock failed: {e}"),
            Skip::Unusable => "the bound file is unusable".into(),
            Skip::NoRoom => "no room beside the pinned runners and the writes in flight".into(),
            Skip::TooLarge => "larger than the cap".into(),
            Skip::Bootstrap => "not cached during the bootstrap".into(),
            Skip::ScanFailed(e) => format!("the scan failed: {e}"),
            Skip::InFlight => "too many writes in flight".into(),
            Skip::AlreadyWritten => "already written".into(),
            Skip::BeingWritten => "being written by another process".into(),
            Skip::NoTime => "no time for a pass".into(),
            Skip::Io(e) => format!("cannot write it ({e})"),
        }
    }

    /// Reasons an operator should see once; the rest are debug lines.
    fn loud(&self) -> bool {
        !matches!(self, Skip::InFlight | Skip::AlreadyWritten | Skip::BeingWritten | Skip::NoTime | Skip::Io(_))
    }

    /// Reasons that are about the cache directory, not the entry: warned once per process.
    fn per_process(&self) -> bool {
        matches!(self, Skip::LockFailed(_) | Skip::Unusable | Skip::ScanFailed(_) | Skip::Busy)
    }
}

/// Eviction is off while a hold is alive; dropping it re-arms the cache.
pub struct HoldGuard {
    held: Arc<AtomicBool>,
}

impl Drop for HoldGuard {
    fn drop(&mut self) {
        self.held.store(false, Ordering::SeqCst);
    }
}

/// The counters the protocol keeps; the test-only stats read them.
#[derive(Default)]
pub(super) struct Counters {
    pub(super) passes: AtomicU64,
    pub(super) evicted: AtomicU64,
    pub(super) evicted_bytes: AtomicU64,
    pub(super) reclaimed: AtomicU64,
}

/// Counts since the last rate-limited line (ADR-0172 D8).
#[derive(Default)]
pub(super) struct LogWindow {
    last: Option<Instant>,
    evicted: u64,
    bytes: u64,
    skipped: u64,
}

/// The state the bound adds to a [`CompileCache`].
pub(super) struct BoundState {
    pins: Mutex<HashSet<String>>,
    held: Arc<AtomicBool>,
    read_only: AtomicBool,
    /// A worker's deadline on the monotonic clock, converted once from its wire form.
    deadline: Mutex<Option<Instant>>,
    used: Mutex<HashMap<[u8; 32], Instant>>,
    pub(super) counters: Counters,
    window: Mutex<LogWindow>,
    over_cap_warned: AtomicBool,
}

impl BoundState {
    pub(super) fn new() -> Self {
        Self {
            pins: Mutex::new(HashSet::new()),
            held: Arc::new(AtomicBool::new(false)),
            read_only: AtomicBool::new(false),
            deadline: Mutex::new(None),
            used: Mutex::new(HashMap::new()),
            counters: Counters::default(),
            window: Mutex::new(LogWindow::default()),
            over_cap_warned: AtomicBool::new(false),
        }
    }
}

/// The fingerprint directory and its `inflight/`, opened without following a link.
struct Dirs {
    dir: OwnedFd,
    inflight: OwnedFd,
}

enum DirsErr {
    Io(std::io::Error),
    Unusable,
}

#[cfg(test)]
thread_local! {
    /// The timed steps of the bound-lock hold running on this thread, for the F2 figure.
    static PHASES: std::cell::RefCell<Vec<(&'static str, Duration)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Times one step of a hold in test builds; outside them it is the expression.
macro_rules! phase {
    ($name:expr, $e:expr) => {{
        #[cfg(test)]
        let started = Instant::now();
        let r = $e;
        #[cfg(test)]
        PHASES.with(|p| p.borrow_mut().push(($name, started.elapsed())));
        r
    }};
}

/// The `bound` file, held under its exclusive lock for the life of the value.
struct BoundLock<'a> {
    fd: OwnedFd,
    /// When the acquisition returned: a worker's pass budget runs from here.
    started: Instant,
    #[cfg(test)]
    cache: &'a CompileCache,
    #[cfg(test)]
    since: Instant,
    #[cfg(test)]
    pass: bool,
    #[cfg(not(test))]
    _cache: std::marker::PhantomData<&'a CompileCache>,
}

impl BoundLock<'_> {
    /// The stored total, or `None` when the file is short, long or has the wrong magic.
    fn read_total(&self) -> Option<u64> {
        let mut buf = [0u8; 17];
        let n = phase!("read bound", rustix::io::pread(&self.fd, &mut buf[..], 0)).ok()?;
        if n != 16 || &buf[..8] != MAGIC {
            return None;
        }
        Some(u64::from_le_bytes(buf[8..16].try_into().ok()?))
    }

    fn write_total(&self, total: u64) -> Result<(), Errno> {
        let mut buf = [0u8; 16];
        buf[..8].copy_from_slice(MAGIC);
        buf[8..].copy_from_slice(&total.to_le_bytes());
        match phase!("write bound", rustix::io::pwrite(&self.fd, &buf, 0))? {
            16 => Ok(()),
            _ => Err(Errno::IO),
        }
    }

    /// A scan that failed closed leaves the total unknown, so the next writer scans.
    fn set_unknown(&self) {
        let _ = rustix::fs::ftruncate(&self.fd, 0);
    }

    /// Adjust the stored total; an unknown total stays unknown (it is never treated as 0).
    fn update(&self, f: impl FnOnce(u64) -> u64) {
        if let Some(t) = self.read_total() {
            let _ = self.write_total(f(t));
        }
    }
}

#[cfg(test)]
impl Drop for BoundLock<'_> {
    fn drop(&mut self) {
        let phases = PHASES.with(|p| std::mem::take(&mut *p.borrow_mut()));
        if self.pass {
            self.cache.bound_seams().record_pass(self.since.elapsed(), phases);
        } else {
            self.cache.bound_seams().record_hold(self.since.elapsed(), phases);
        }
    }
}

/// A scan of the fingerprint directory and its `inflight/`.
struct Scan {
    total: u64,
    pinned_bytes: u64,
    inflight_bytes: u64,
    entries: usize,
    /// Unpinned entries: (mtime seconds, nanoseconds, name, rounded size).
    candidates: Vec<(i64, i64, String, u64)>,
}

enum Probe {
    Gone,
    Dead,
    Live,
    Unknown,
}

/// `<hex>.<L>.tmp`, the name of a file in `inflight/`.
fn parse_inflight(name: &str) -> Option<(&str, u64)> {
    let rest = name.strip_suffix(".tmp")?;
    let (hex, l) = rest.split_once('.')?;
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return None;
    }
    Some((hex, l.parse().ok()?))
}

pub(crate) fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn unlink(dir: &OwnedFd, name: &str) -> Result<(), Errno> {
    rustix::fs::unlinkat(dir, name, AtFlags::empty())
}

fn size_of(dir: &OwnedFd, name: &str) -> Option<u64> {
    let st = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).ok()?;
    u64::try_from(st.st_size).ok()
}

/// Whether a writer holds the file: a shared lock on a read-only descriptor is free only when no
/// exclusive holder exists, and it works on every filesystem the writer's own lock works on.
fn probe(dir: &OwnedFd, name: &str) -> Probe {
    let fd = match rustix::fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Probe::Gone,
        Err(_) => return Probe::Unknown,
    };
    match rustix::fs::fstat(&fd) {
        Ok(st) if st.st_mode & 0o170000 == 0o100000 && st.st_uid == super::euid() => {}
        _ => return Probe::Unknown,
    }
    loop {
        return match rustix::fs::flock(&fd, FlockOperation::NonBlockingLockShared) {
            Ok(()) => Probe::Dead,
            Err(Errno::INTR) => continue,
            Err(Errno::WOULDBLOCK) => Probe::Live,
            Err(_) => Probe::Unknown,
        };
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl CompileCache {
    /// Mark `hex` (a runner's sha) as pinned: its entry is never evicted and is never refused room.
    pub fn pin(&self, hex: &str) {
        let hex = hex.to_ascii_lowercase();
        if is_hex64(&hex) {
            self.bound.pins.lock_safe().insert(hex);
        }
    }

    /// Every pinned sha, for a worker's wire.
    pub(crate) fn pins(&self) -> Vec<String> {
        let mut v: Vec<String> = self.bound.pins.lock_safe().iter().cloned().collect();
        v.sort();
        v
    }

    pub(super) fn is_pinned(&self, hex: &str) -> bool {
        self.bound.pins.lock_safe().contains(hex)
    }

    /// A worker's deadline (`deadline_unix_ms`): lock waits stop before it, and a pass needs time.
    /// Converted once to the monotonic clock, so a wall-clock step cannot move a later check.
    pub fn set_deadline(&self, unix_ms: u64) {
        let at = (unix_ms != 0).then(|| Instant::now() + Duration::from_millis(unix_ms.saturating_sub(now_ms())));
        *self.bound.deadline.lock_safe() = at;
    }

    fn deadline(&self) -> Option<Instant> {
        *self.bound.deadline.lock_safe()
    }

    /// A worker's pass stops half a `PASS_TIME` after its lock was taken, or that long before the
    /// deadline if that is sooner, so the cache costs a cold component at most about that much
    /// (ADR-0172 D4). A writer with no deadline never stops.
    fn out_of_time(&self, lock: &BoundLock<'_>) -> bool {
        let Some(d) = self.deadline() else { return false };
        match d.checked_sub(PASS_TIME / 2) {
            Some(t) => Instant::now() >= t.min(lock.started + PASS_TIME / 2),
            None => true,
        }
    }

    #[cfg(test)]
    fn slow(&self, step: super::SlowStep) {
        if let Some(d) = self.bound_seams().slow(step) {
            std::thread::sleep(d);
        }
    }

    /// The size `len` enters the running total at.
    fn counted(&self, len: u64) -> u64 {
        counted(len, self.cfg.max_bytes)
    }

    /// True once the lock probe failed (or the parent said so): entries load, nothing else happens.
    pub fn read_only(&self) -> bool {
        self.bound.read_only.load(Ordering::SeqCst)
    }

    pub(crate) fn set_read_only(&self) {
        self.bound.read_only.store(true, Ordering::SeqCst);
    }

    fn held(&self) -> bool {
        self.bound.held.load(Ordering::SeqCst)
    }

    /// Eviction is off until the guard drops; the probe of the lock runs now.
    pub fn hold(&self) -> HoldGuard {
        self.bound.held.store(true, Ordering::SeqCst);
        let guard = HoldGuard { held: self.bound.held.clone() };
        self.probe_lock();
        guard
    }

    /// The boot pass (ADR-0172 D6): consumes the hold, removes stale foreign directories, then scans
    /// the current one, evicts down to three quarters of the cap when it is over, and logs the line.
    pub fn boot_pass(&self, guard: HoldGuard) {
        drop(guard);
        if self.read_only() {
            return;
        }
        self.cfg.sweep_foreign(&self.fp);
        self.boot_pass_current();
    }

    fn fp_name(&self) -> String {
        self.fp.prefix()
    }

    fn dirs(&self, create: bool) -> Result<Dirs, DirsErr> {
        let root = open_dir(CWD_NONE, &self.cfg.root).map_err(DirsErr::Io)?;
        let fp = self.fp_name();
        let (dir, inflight) = if create {
            let v1 = private_subdir(&root, "v1").map_err(DirsErr::Io)?;
            let dir = private_subdir(&v1, &fp).map_err(DirsErr::Io)?;
            let inflight = private_subdir(&dir, "inflight").map_err(|_| DirsErr::Unusable)?;
            (dir, inflight)
        } else {
            let v1 = open_dir_at(&root, "v1").map_err(DirsErr::Io)?;
            let dir = open_dir_at(&v1, &fp).map_err(DirsErr::Io)?;
            let inflight = private_subdir(&dir, "inflight").map_err(|_| DirsErr::Unusable)?;
            (dir, inflight)
        };
        Ok(Dirs { dir, inflight })
    }

    fn lock_budget(&self, wait: Wait) -> Duration {
        #[cfg(test)]
        if let Some(d) = self.bound_seams().budget() {
            return d;
        }
        let base = match wait {
            Wait::Call => CALL_WAIT,
            Wait::Deploy => DEPLOY_WAIT,
            Wait::Boot => BOOT_WAIT,
        };
        match self.deadline() {
            None => base,
            Some(d) => base.min(d.saturating_duration_since(Instant::now())),
        }
    }

    /// Open `bound` and take its exclusive lock: `EINTR` retries, `EWOULDBLOCK` polls until the budget
    /// ends, and any other error gives up at once.
    fn lock<'a>(&'a self, dirs: &Dirs, wait: Wait) -> Result<BoundLock<'a>, Skip> {
        let fd = rustix::fs::openat(
            &dirs.dir,
            "bound",
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|_| Skip::Unusable)?;
        let st = rustix::fs::fstat(&fd).map_err(|_| Skip::Unusable)?;
        if st.st_mode & 0o170000 != 0o100000 || st.st_uid != super::euid() || st.st_mode & 0o022 != 0 {
            return Err(Skip::Unusable);
        }
        let end = Instant::now() + self.lock_budget(wait);
        loop {
            #[cfg(test)]
            let forced = self.bound_seams().forced_errno(&FailPoint::Flock).map(Errno::from_raw_os_error);
            #[cfg(not(test))]
            let forced: Option<Errno> = None;
            let r = match forced {
                Some(e) => Err(e),
                None => rustix::fs::flock(&fd, FlockOperation::NonBlockingLockExclusive),
            };
            match r {
                Ok(()) => break,
                Err(Errno::INTR) => {}
                Err(Errno::WOULDBLOCK) => {
                    if Instant::now() >= end {
                        return Err(Skip::Busy);
                    }
                    std::thread::sleep(POLL);
                }
                Err(e) => return Err(Skip::LockFailed(e)),
            }
        }
        #[cfg(test)]
        PHASES.with(|p| p.borrow_mut().clear());
        Ok(BoundLock {
            fd,
            started: Instant::now(),
            #[cfg(test)]
            cache: self,
            #[cfg(test)]
            since: Instant::now(),
            #[cfg(test)]
            pass: false,
            #[cfg(not(test))]
            _cache: std::marker::PhantomData,
        })
    }

    fn check_time(&self) -> Result<(), Skip> {
        match self.deadline() {
            Some(d) if d.saturating_duration_since(Instant::now()) < PASS_TIME => Err(Skip::NoTime),
            _ => Ok(()),
        }
    }

    /// Write `sealed` as the entry `hex` under the bound (ADR-0172 D2): reserve under the lock, write
    /// into `inflight/` with none held, settle under the lock again.
    pub(super) fn write_bounded(&self, hex: &str, sealed: &[u8], ctx: &StoreCtx) -> Result<(), Skip> {
        let l = self.counted(sealed.len() as u64);
        let dirs = match self.dirs(true) {
            Ok(d) => d,
            Err(DirsErr::Io(e)) => return Err(Skip::Io(e.to_string())),
            Err(DirsErr::Unusable) => return Err(Skip::Unusable),
        };
        let name = format!("{hex}.{l}.tmp");
        let file = {
            let lock = self.lock(&dirs, ctx.wait)?;
            self.reserve(&dirs, lock, hex, l, &name, ctx)?
        };
        #[cfg(test)]
        {
            if let Some(gate) = self.bound_seams().pause() {
                gate.pass();
            }
            if self.bound_seams().take_abandon() {
                drop(file);
                return Ok(());
            }
        }
        let mut f = std::fs::File::from(file);
        #[cfg(test)]
        let forced = self.bound_seams().forced_errno(&FailPoint::InflightWrite);
        #[cfg(not(test))]
        let forced: Option<i32> = None;
        let wrote = match forced {
            Some(e) => Err(std::io::Error::from_raw_os_error(e)),
            None => f.write_all(sealed),
        };
        if let Err(e) = wrote {
            // The writer's own file, and it still holds the file's lock.
            let _ = unlink(&dirs.inflight, &name);
            return Err(Skip::Io(e.to_string()));
        }
        let lock = match self.lock(&dirs, ctx.wait) {
            Ok(l) => l,
            Err(skip) => {
                let _ = unlink(&dirs.inflight, &name);
                return Err(skip);
            }
        };
        #[cfg(test)]
        self.locked_hook(&dirs, &lock);
        let entry = format!("{hex}.cwasm");
        let replaced = match phase!("stat replaced", rustix::fs::statat(&dirs.dir, entry.as_str(), AtFlags::SYMLINK_NOFOLLOW)) {
            Ok(st) if st.st_mode & 0o170000 == 0o100000 => self.counted(u64::try_from(st.st_size).unwrap_or(0)),
            _ => 0,
        };
        #[cfg(test)]
        let forced = self.bound_seams().forced_errno(&FailPoint::Renameat).map(Errno::from_raw_os_error);
        #[cfg(not(test))]
        let forced: Option<Errno> = None;
        let renamed = match forced {
            Some(e) => Err(e),
            None => phase!("rename", rustix::fs::renameat(&dirs.inflight, name.as_str(), &dirs.dir, entry.as_str())),
        };
        match renamed {
            Ok(()) => lock.update(|t| t.saturating_sub(replaced)),
            Err(e) => {
                // Only this file's reservation is returned: the old entry is still on disk.
                if unlink(&dirs.inflight, &name).is_ok() {
                    lock.update(|t| t.saturating_sub(l));
                }
                return Err(Skip::Io(e.to_string()));
            }
        }
        drop(lock);
        drop(f);
        Ok(())
    }

    /// The reserve step, under the lock: read the total, apply the in-flight limit, make room, record the
    /// reservation, create and lock the in-flight file. The lock drops on return.
    fn reserve(&self, dirs: &Dirs, lock: BoundLock<'_>, hex: &str, l: u64, name: &str, ctx: &StoreCtx) -> Result<OwnedFd, Skip> {
        let cap = self.cfg.max_bytes;
        let pinned_write = self.is_pinned(hex);
        let pins = self.bound.pins.lock_safe().clone();
        let io = |e: Errno| Skip::Io(e.to_string());
        #[cfg(test)]
        let mut lock = lock;

        let mut view: Option<Scan> = None;
        let mut total = match lock.read_total() {
            Some(t) => t,
            None => {
                self.check_time()?;
                let s = self.scan(dirs, &lock, &pins)?;
                lock.write_total(s.total).map_err(io)?;
                let t = s.total;
                view = Some(s);
                t
            }
        };

        if ctx.seen == Seen::Miss {
            let entry = format!("{hex}.cwasm");
            if let Ok(st) = phase!("stat entry", rustix::fs::statat(&dirs.dir, entry.as_str(), AtFlags::SYMLINK_NOFOLLOW)) {
                if st.st_mode & 0o170000 == 0o100000 {
                    return Err(Skip::AlreadyWritten);
                }
            }
        }

        let listed = phase!("list inflight", list_names(&dirs.inflight)).map_err(|e| Skip::Io(e.to_string()))?;
        if listed.iter().any(|(n, _)| n == name) {
            match phase!("probe", probe(&dirs.inflight, name)) {
                Probe::Live | Probe::Unknown => return Err(Skip::BeingWritten),
                Probe::Dead => {
                    if unlink(&dirs.inflight, name).is_ok() {
                        self.bound.counters.reclaimed.fetch_add(1, Ordering::Relaxed);
                        total = total.saturating_sub(l);
                        lock.write_total(total).map_err(io)?;
                    }
                }
                Probe::Gone => {}
            }
        }

        if !pinned_write {
            let others: Vec<(String, u64)> = listed
                .iter()
                .filter(|(n, _)| n != name)
                .filter_map(|(n, _)| {
                    let (h, ln) = parse_inflight(n)?;
                    (!pins.contains(h)).then(|| (n.clone(), ln))
                })
                .collect();
            let limit = cap / 4;
            let mut f_sum: u64 = others.iter().fold(0, |a, (_, ln)| a.saturating_add(*ln));
            if f_sum > 0 && f_sum.saturating_add(l) > limit {
                let mut live = 0u64;
                for (n, ln) in &others {
                    if self.out_of_time(&lock) {
                        return Err(Skip::NoTime);
                    }
                    #[cfg(test)]
                    self.slow(super::SlowStep::Probe);
                    match phase!("probe", probe(&dirs.inflight, n)) {
                        Probe::Dead => {
                            if unlink(&dirs.inflight, n).is_ok() {
                                self.bound.counters.reclaimed.fetch_add(1, Ordering::Relaxed);
                                total = total.saturating_sub(*ln);
                                lock.write_total(total).map_err(io)?;
                            } else {
                                live = live.saturating_add(*ln);
                            }
                        }
                        Probe::Gone => {}
                        Probe::Live | Probe::Unknown => live = live.saturating_add(*ln),
                    }
                }
                f_sum = live;
                if f_sum > 0 && f_sum.saturating_add(l) > limit {
                    return Err(Skip::InFlight);
                }
            }
        }

        if total.saturating_add(l) > cap {
            self.check_time()?;
            self.bound.counters.passes.fetch_add(1, Ordering::Relaxed);
            #[cfg(test)]
            {
                lock.pass = true;
            }
            let mut s = match view.take() {
                Some(s) => s,
                None => self.scan(dirs, &lock, &pins)?,
            };
            if s.total.saturating_add(l) > cap {
                if self.held() {
                    if !pinned_write {
                        lock.write_total(s.total).map_err(io)?;
                        return Err(Skip::Bootstrap);
                    }
                } else {
                    if !pinned_write && s.pinned_bytes.saturating_add(s.inflight_bytes).saturating_add(l) > cap {
                        lock.write_total(s.total).map_err(io)?;
                        return Err(if l > cap { Skip::TooLarge } else { Skip::NoRoom });
                    }
                    let (n, bytes, stopped) = self.evict(dirs, &lock, &mut s, l);
                    if n > 0 {
                        self.note_evicted(n, bytes);
                    }
                    if stopped {
                        lock.write_total(s.total).map_err(io)?;
                        return Err(Skip::NoTime);
                    }
                }
            }
            lock.write_total(s.total).map_err(io)?;
            total = s.total;
        }

        total = total.saturating_add(l);
        #[cfg(test)]
        let forced = self.bound_seams().forced_errno(&FailPoint::ReservationWrite).map(Errno::from_raw_os_error);
        #[cfg(not(test))]
        let forced: Option<Errno> = None;
        match forced {
            Some(e) => return Err(io(e)),
            None => lock.write_total(total).map_err(io)?,
        }
        let back = |lock: &BoundLock<'_>| {
            let _ = lock.write_total(total.saturating_sub(l));
        };
        let fd = match phase!("create inflight", rustix::fs::openat(
            &dirs.inflight,
            name,
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )) {
            Ok(fd) => fd,
            Err(e) => {
                back(&lock);
                return Err(io(e));
            }
        };
        if let Err(e) = rustix::fs::flock(&fd, FlockOperation::NonBlockingLockExclusive) {
            let _ = unlink(&dirs.inflight, name);
            back(&lock);
            return Err(io(e));
        }
        #[cfg(test)]
        self.locked_hook(dirs, &lock);
        Ok(fd)
    }

    /// Scan the directory and `inflight/` under the lock (ADR-0172 D4): dead in-flight files are deleted,
    /// live ones counted at their reservation, and an entry that cannot be examined fails the scan closed.
    fn scan(&self, dirs: &Dirs, lock: &BoundLock<'_>, pins: &HashSet<String>) -> Result<Scan, Skip> {
        let fail = |e: Errno| {
            lock.set_unknown();
            Skip::ScanFailed(e)
        };
        // Raw types: an entry the directory does not type is statted below, and a failure there fails the scan.
        let names = phase!("list", list_names(&dirs.dir)).map_err(|e| fail(Errno::from_io_error(&e).unwrap_or(Errno::IO)))?;
        let mut s = Scan { total: 0, pinned_bytes: 0, inflight_bytes: 0, entries: 0, candidates: Vec::new() };
        #[cfg(test)]
        let mut stat_time = Duration::ZERO;
        for (name, kind) in names {
            if kind != rustix::fs::FileType::RegularFile && kind != rustix::fs::FileType::Unknown {
                continue;
            }
            if let Some(stem) = name.strip_suffix(".cwasm") {
                #[cfg(test)]
                if let Some(e) = self.bound_seams().forced_errno(&FailPoint::StatEntry(stem.to_string())) {
                    match Errno::from_raw_os_error(e) {
                        Errno::NOENT => continue,
                        e => return Err(fail(e)),
                    }
                }
                if self.out_of_time(lock) {
                    return Err(Skip::NoTime);
                }
                #[cfg(test)]
                self.slow(super::SlowStep::Stat);
                #[cfg(test)]
                let t0 = Instant::now();
                let st = match rustix::fs::statat(&dirs.dir, name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(st) => st,
                    Err(Errno::NOENT) => continue,
                    Err(e) => return Err(fail(e)),
                };
                #[cfg(test)]
                {
                    stat_time += t0.elapsed();
                }
                if st.st_mode & 0o170000 != 0o100000 {
                    continue;
                }
                let size = self.counted(u64::try_from(st.st_size).unwrap_or(0));
                s.total = s.total.saturating_add(size);
                s.entries += 1;
                if pins.contains(stem) {
                    s.pinned_bytes = s.pinned_bytes.saturating_add(size);
                } else {
                    // `st_mtime_nsec` is already i64 on macOS but not on Linux (#1463).
                    #[allow(clippy::useless_conversion)]
                    s.candidates.push((st.st_mtime, i64::try_from(st.st_mtime_nsec).unwrap_or(0), name, size));
                }
            } else if name.ends_with(".tmp") {
                // A temporary file an older binary left in the directory itself.
                if self.out_of_time(lock) {
                    return Err(Skip::NoTime);
                }
                let size = self.counted(size_of(&dirs.dir, &name).unwrap_or(0));
                self.count_in_flight(&dirs.dir, &name, size, &mut s);
            }
        }
        #[cfg(test)]
        PHASES.with(|p| p.borrow_mut().push(("stat entries", stat_time)));
        // Only names are used: an untyped file is still probed and counted at its L.
        let inflight = list_names(&dirs.inflight).map_err(|e| fail(Errno::from_io_error(&e).unwrap_or(Errno::IO)))?;
        for (name, _) in inflight {
            if self.out_of_time(lock) {
                return Err(Skip::NoTime);
            }
            let size = size_of(&dirs.inflight, &name).unwrap_or(0);
            let counted = match parse_inflight(&name) {
                Some((_, l)) => l.max(size),
                None => self.counted(size),
            };
            self.count_in_flight(&dirs.inflight, &name, counted, &mut s);
        }
        Ok(s)
    }

    /// Probe one in-flight file: a dead one is deleted, any other is counted at `counted`.
    fn count_in_flight(&self, dir: &OwnedFd, name: &str, counted: u64, s: &mut Scan) {
        #[cfg(test)]
        self.slow(super::SlowStep::Probe);
        let live = match probe(dir, name) {
            Probe::Gone => return,
            Probe::Dead => {
                if unlink(dir, name).is_ok() {
                    self.bound.counters.reclaimed.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                true
            }
            Probe::Live | Probe::Unknown => true,
        };
        if live {
            s.total = s.total.saturating_add(counted);
            s.inflight_bytes = s.inflight_bytes.saturating_add(counted);
        }
    }

    /// Delete the least recently used unpinned entries until the total plus `l` is at most three quarters
    /// of the cap, or none remain. Returns how many, their counted bytes, and whether the pass's budget
    /// stopped it.
    fn evict(&self, dirs: &Dirs, lock: &BoundLock<'_>, s: &mut Scan, l: u64) -> (u64, u64, bool) {
        let low = self.cfg.max_bytes / 4 * 3;
        let mut cands = std::mem::take(&mut s.candidates);
        phase!("sort", cands.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2))));
        #[cfg(test)]
        let mut unlink_time = Duration::ZERO;
        let (mut n, mut bytes) = (0u64, 0u64);
        let mut kept = Vec::new();
        let mut stopped = false;
        for c in cands {
            if stopped || s.total.saturating_add(l) <= low {
                kept.push(c);
                continue;
            }
            if self.out_of_time(lock) {
                stopped = true;
                kept.push(c);
                continue;
            }
            #[cfg(test)]
            self.slow(super::SlowStep::Unlink);
            #[cfg(test)]
            let t0 = Instant::now();
            let unlinked = unlink(&dirs.dir, &c.2);
            #[cfg(test)]
            {
                unlink_time += t0.elapsed();
            }
            match unlinked {
                Ok(()) => {
                    s.total = s.total.saturating_sub(c.3);
                    n += 1;
                    bytes = bytes.saturating_add(c.3);
                    s.entries = s.entries.saturating_sub(1);
                }
                Err(Errno::NOENT) => {
                    s.total = s.total.saturating_sub(c.3);
                    s.entries = s.entries.saturating_sub(1);
                }
                Err(_) => kept.push(c),
            }
        }
        s.candidates = kept;
        #[cfg(test)]
        PHASES.with(|p| p.borrow_mut().push(("unlinks", unlink_time)));
        (n, bytes, stopped)
    }

    fn note_evicted(&self, n: u64, bytes: u64) {
        let c = &self.bound.counters;
        c.evicted.fetch_add(n, Ordering::Relaxed);
        c.evicted_bytes.fetch_add(bytes, Ordering::Relaxed);
        self.emit_line(n, bytes, 0);
    }

    /// The rate-limited line (ADR-0172 D8): one info line a minute carrying the counts since the last,
    /// and a debug line for every other occurrence.
    fn emit_line(&self, n: u64, bytes: u64, skipped: u64) {
        let cap = self.cfg.max_bytes;
        let line = |n: u64, bytes: u64, skipped: u64| {
            let mut msg = String::from("compile cache:");
            if n > 0 {
                msg.push_str(&format!(
                    " removed {n} least recently used entries ({bytes} bytes) to stay under the {cap}-byte cap (RESTACT_COMPILE_CACHE_MAX_BYTES)"
                ));
            }
            if skipped > 0 {
                msg.push_str(if n > 0 { "; " } else { " " });
                msg.push_str(&format!("{skipped} writes not cached while a quarter of the cap was in flight"));
            }
            msg
        };
        let mut w = self.bound.window.lock_safe();
        w.evicted = w.evicted.saturating_add(n);
        w.bytes = w.bytes.saturating_add(bytes);
        w.skipped = w.skipped.saturating_add(skipped);
        let due = w.last.is_none_or(|t| t.elapsed() >= LOG_EVERY);
        if due {
            let msg = line(w.evicted, w.bytes, w.skipped);
            *w = LogWindow { last: Some(Instant::now()), ..LogWindow::default() };
            drop(w);
            tracing::info!(target: TARGET_WASM, "{msg}");
        } else {
            drop(w);
            tracing::debug!(target: TARGET_WASM, "{}", line(n, bytes, skipped));
        }
    }

    /// A write that was not made: counted, and logged by reason (ADR-0172 D8).
    pub(super) fn note_skip(&self, path: &Path, skip: &Skip) {
        let reason = skip.reason();
        #[cfg(test)]
        {
            *self.bound_seams().skipped.lock_safe().entry(reason.clone()).or_insert(0) += 1;
        }
        if matches!(skip, Skip::InFlight) {
            self.emit_line(0, 0, 1);
        }
        let quiet = self.cfg.worker || (matches!(skip, Skip::NoRoom) && self.bound.over_cap_warned.load(Ordering::Relaxed));
        if skip.loud() && !quiet {
            let key = if skip.per_process() { self.cfg.root.join(self.fp_name()).join("bound") } else { path.to_path_buf() };
            self.refuse_write_at(&key, path, &format!("not cached: {reason}"));
        } else {
            tracing::debug!(
                target: TARGET_WASM,
                "compile cache entry {} not cached: {reason}",
                path.display()
            );
        }
    }

    /// The test hook run under the lock: the directory's sum (entries rounded, in-flight files at their
    /// current size) beside the stored total.
    #[cfg(test)]
    fn locked_hook(&self, dirs: &Dirs, lock: &BoundLock<'_>) {
        let Some(hook) = self.bound_seams().locked_hook() else { return };
        let mut sum = 0u64;
        for (n, kind) in list_dir(&dirs.dir).unwrap_or_default() {
            if n.ends_with(".cwasm") && kind == rustix::fs::FileType::RegularFile {
                sum = sum.saturating_add(self.counted(size_of(&dirs.dir, &n).unwrap_or(0)));
            }
        }
        for (n, _) in list_dir(&dirs.inflight).unwrap_or_default() {
            sum = sum.saturating_add(size_of(&dirs.inflight, &n).unwrap_or(0));
        }
        hook(sum, lock.read_total());
    }

    // ----------------------------------------------------------------------------------- recency

    /// A verified load from `file` at `mtime`: record the use in the entry's time when it is ten
    /// seconds or more away (in either direction, so a clock step cannot invert the order).
    pub(super) fn refresh_loaded(&self, file: &std::fs::File, mtime: SystemTime, digest: &[u8; 32]) {
        if self.read_only() {
            return;
        }
        let apart = SystemTime::now().duration_since(mtime).unwrap_or_else(|e| e.duration());
        if apart < REFRESH_EVERY {
            return;
        }
        let _ = rustix::fs::futimens(file, &touch_now());
        self.record_use(digest);
    }

    fn record_use(&self, digest: &[u8; 32]) {
        let mut used = self.bound.used.lock_safe();
        if used.len() >= USED_CAP {
            used.clear();
        }
        used.insert(*digest, Instant::now());
    }

    /// A call served from the loaded-component cache is a use too. The digest is parsed by the caller, so
    /// no caller string reaches a path. Runs outside any lock the caller holds.
    pub fn note_use(&self, digest: &[u8; 32]) {
        if self.read_only() {
            return;
        }
        if self.bound.used.lock_safe().get(digest).is_some_and(|t| t.elapsed() < REFRESH_EVERY) {
            return;
        }
        self.record_use(digest);
        let Ok(root) = open_dir(CWD_NONE, &self.cfg.root) else { return };
        let Ok(v1) = open_dir_at(&root, "v1") else { return };
        let Ok(dir) = open_dir_at(&v1, &self.fp_name()) else { return };
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        let _ = rustix::fs::utimensat(&dir, format!("{hex}.cwasm").as_str(), &touch_now(), AtFlags::SYMLINK_NOFOLLOW);
    }

    // ------------------------------------------------------------------------- hold and boot pass

    /// Probe the lock once. An unusable `bound` or `inflight`, or a lock error other than busy, makes the
    /// cache read-only for the process's life; busy past the budget warns and stays writable.
    fn probe_lock(&self) {
        let dir = self.cfg.root.join("v1").join(self.fp_name());
        let dirs = match self.dirs(true) {
            Ok(d) => d,
            Err(DirsErr::Io(_)) => return,
            Err(DirsErr::Unusable) => return self.go_read_only(&dir, "the bound file is unusable"),
        };
        match self.lock(&dirs, Wait::Boot) {
            Ok(_) => {}
            Err(Skip::Busy) => tracing::warn!(
                target: TARGET_BOOT,
                "warning: compile cache: {} stayed locked for {}s at boot; continuing",
                dir.join("bound").display(),
                BOOT_WAIT.as_secs()
            ),
            Err(skip) => self.go_read_only(&dir, &skip.reason()),
        }
    }

    fn go_read_only(&self, dir: &Path, why: &str) {
        self.set_read_only();
        tracing::warn!(
            target: TARGET_BOOT,
            "warning: compile cache: cannot lock {}/bound ({why}); the cache is read-only for this process: compiled components still load from it, and none are written",
            dir.display()
        );
    }

    /// The current fingerprint directory's half of the boot pass: always scans, rewrites the total, evicts
    /// when the scan is over the cap (the pass keeps the pinned runners), and logs the boot line.
    pub(super) fn boot_pass_current(&self) {
        let cap = self.cfg.max_bytes;
        let dirs = match self.dirs(false) {
            Ok(d) => d,
            Err(DirsErr::Io(_)) => return,
            Err(DirsErr::Unusable) => return,
        };
        let lock = match self.lock(&dirs, Wait::Boot) {
            Ok(l) => l,
            Err(skip) => {
                tracing::debug!(target: TARGET_BOOT, "compile cache: the boot pass was skipped: {}", skip.reason());
                return;
            }
        };
        let pins = self.bound.pins.lock_safe().clone();
        let mut s = match self.scan(&dirs, &lock, &pins) {
            Ok(s) => s,
            Err(skip) => {
                tracing::debug!(target: TARGET_BOOT, "compile cache: the boot pass was skipped: {}", skip.reason());
                return;
            }
        };
        if s.total > cap {
            self.bound.counters.passes.fetch_add(1, Ordering::Relaxed);
            let (n, bytes, _) = self.evict(&dirs, &lock, &mut s, 0);
            if n > 0 {
                self.note_evicted(n, bytes);
            }
        }
        let _ = lock.write_total(s.total);
        drop(lock);
        tracing::info!(
            target: TARGET_BOOT,
            "compile cache: {} entries, {} bytes of a {cap}-byte cap ({} bytes pinned)",
            s.entries,
            s.total,
            s.pinned_bytes
        );
        if s.pinned_bytes > cap {
            self.bound.over_cap_warned.store(true, Ordering::Relaxed);
            tracing::warn!(
                target: TARGET_BOOT,
                "warning: compile cache: the pinned runners' entries ({} bytes) exceed RESTACT_COMPILE_CACHE_MAX_BYTES ({cap} bytes); only they are cached",
                s.pinned_bytes
            );
        }
    }
}

fn touch_now() -> rustix::fs::Timestamps {
    rustix::fs::Timestamps {
        last_access: rustix::fs::Timespec { tv_sec: 0, tv_nsec: rustix::fs::UTIME_OMIT },
        last_modification: rustix::fs::Timespec { tv_sec: 0, tv_nsec: rustix::fs::UTIME_NOW },
    }
}
