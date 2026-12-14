//! Serializes the first runner compile across test hosts that share the default compile cache (restactd#1967, ADR-0119).
//!
//! A suite includes it with `#[path]`, takes `first_compile_lock()` before it spawns a host and calls `.warmed()` once
//! the host is healthy. Like the host's own cache it fails open: a dir or lock it cannot use means no lock, never a panic.

#![allow(dead_code)]

use std::ffi::OsString;
use std::fs::{File, TryLockError};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

const LOCK: &str = "first-compile.lock";
/// One marker per runner tier (`first-compile.warm.<tier>`), so a JS-only boot and a JS+Python boot never overwrite each other's.
const MARKER: &str = "first-compile.warm";
/// Longer than the suites' boot deadlines, so a holder that is merely slow is waited for and a wedged one is not.
const LOCK_BOUND: Duration = Duration::from_secs(180);

/// A variable as the host will see it: the command's own setting, else this process's.
fn effective(cmd: &Command, key: &str) -> Option<OsString> {
    let set = cmd.get_envs().find(|(k, _)| *k == key).map(|(_, v)| v.map(OsString::from));
    set.unwrap_or_else(|| std::env::var_os(key)).filter(|v| !v.is_empty())
}

/// The directory the host resolves for its compile cache (`compile_cache.rs` `resolve`), or none when it is off.
pub fn resolve_dir(get: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let get = |k: &str| get(k).filter(|v| !v.is_empty());
    if let Some(v) = get("RESTACT_COMPILE_CACHE_DIR") {
        return (!v.to_string_lossy().eq_ignore_ascii_case("off")).then(|| PathBuf::from(v));
    }
    if let Some(x) = get("XDG_CACHE_HOME").map(PathBuf::from).filter(|x| x.is_absolute()) {
        return Some(x.join("restactd"));
    }
    get("HOME").map(|h| Path::new(&h).join(".cache").join("restactd"))
}

/// Size and mtime of the files whose bytes decide a cache entry: the host binary and one runner.
fn stamp(tier: &str, runner: &Path) -> String {
    let one = |p: &Path| match std::fs::metadata(p) {
        Ok(m) => {
            let t = m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
            format!("{}-{t}", m.len())
        }
        Err(_) => "none".to_string(),
    };
    format!("{}_{tier}:{}", one(Path::new(env!("CARGO_BIN_EXE_restactd"))), one(runner))
}

/// One tier's warm marker: its file and the stamp it must hold for the current binaries.
struct Mark {
    tier: &'static str,
    path: PathBuf,
    stamp: String,
}

impl Mark {
    /// Whether every tier's marker records a warm cache for these binaries.
    fn is_warm(&self) -> bool {
        std::fs::read_to_string(&self.path).is_ok_and(|s| s == self.stamp)
    }
}

/// Held while the cache is not known warm for the current binaries; dropping it unlocks the next booter.
pub struct FirstCompile {
    lock: Option<File>,
    marks: Vec<Mark>,
}

/// The runner files the host will compile for this command, as boot-line label and path: the one each
/// `RESTACT_*_RUNNER_WASM` names, else the checkout default under the command's working directory (`install_layout.rs`).
/// It assumes the checkout layout, resolves a relative explicit path against the command's working directory
/// (the host does, too, but only once `current_dir` is final), and cannot see an `env_clear()` on the command.
pub fn env_runners(cmd: &Command) -> Vec<(&'static str, PathBuf)> {
    let cwd = cmd.get_current_dir().map(Path::to_path_buf).or_else(|| std::env::current_dir().ok());
    [
        ("javascript", "RESTACT_JS_RUNNER_WASM", "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"),
        ("python", "RESTACT_PY_RUNNER_WASM", "examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm"),
    ]
    .into_iter()
    .filter_map(|(tier, key, default)| match effective(cmd, key) {
        Some(v) if v.to_string_lossy().trim().eq_ignore_ascii_case("off") => None,
        Some(v) => Some((tier, PathBuf::from(v))),
        None => cwd.as_ref().map(|c| (tier, c.join(default))),
    })
    .filter(|(_, p)| p.is_file())
    .collect()
}

/// Wait for the cross-process lock unless a host already warmed the cache for these binaries. `runners` names each
/// runner the suite boots as its boot-line label (`javascript`, `python`) and file; none means nothing to compile, so
/// no lock. Take it after the command's environment is final and keep it until the host is healthy.
pub fn first_compile_lock(cmd: &Command, runners: &[(&'static str, PathBuf)]) -> FirstCompile {
    let dir = if runners.is_empty() { None } else { resolve_dir(|k| effective(cmd, k)) };
    first_compile_lock_in(dir, runners, LOCK_BOUND)
}

/// [`first_compile_lock`] with the cache dir and the wait bound given.
pub fn first_compile_lock_in(dir: Option<PathBuf>, runners: &[(&'static str, PathBuf)], bound: Duration) -> FirstCompile {
    let mut fc = FirstCompile { lock: None, marks: Vec::new() };
    let Some(dir) = dir else { return fc };
    if let Err(e) = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir) {
        eprintln!("first-compile lock: no cache dir {} ({e}); booting unlocked", dir.display());
        return fc;
    }
    fc.marks = runners.iter().map(|(tier, p)| Mark { tier, path: dir.join(format!("{MARKER}.{tier}")), stamp: stamp(tier, p) }).collect();
    if fc.is_warm() {
        return fc;
    }
    let lock = match File::options().create(true).append(true).open(dir.join(LOCK)) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("first-compile lock: cannot open the lock file in {} ({e}); booting unlocked", dir.display());
            return fc;
        }
    };
    let give_up = Instant::now() + bound;
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if Instant::now() < give_up => std::thread::sleep(Duration::from_millis(50)),
            Err(TryLockError::WouldBlock) => {
                eprintln!("first-compile lock: still held after {bound:?}; booting unlocked");
                return fc;
            }
            Err(TryLockError::Error(e)) => {
                eprintln!("first-compile lock: cannot lock ({e}); booting unlocked");
                return fc;
            }
        }
    }
    // The holder before us may have warmed it while we waited.
    if !fc.is_warm() {
        fc.lock = Some(lock);
    }
    fc
}

/// A boot line `<tier>: <path> sha256 <hex>…`: the tier registered from a file, which compiled it.
fn registered_from_file(boot_stdout: &str, tier: &str) -> bool {
    let head = format!("{tier}: ");
    boot_stdout.lines().any(|l| l.starts_with(&head) && !l.starts_with(&format!("{head}off")) && l.contains(" sha256 "))
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

impl FirstCompile {
    /// Whether every tier's marker records a warm cache for these binaries.
    fn is_warm(&self) -> bool {
        self.marks.iter().all(Mark::is_warm)
    }

    /// Whether this holder took the lock and so owes the next booter a marker.
    pub fn holds_lock(&self) -> bool {
        self.lock.is_some()
    }

    /// The host is healthy. Each runner that registered from its file has its entries on disk, so its tier's marker
    /// records it; a tier the host left off or failed is not marked, and the next booter compiles it under the lock.
    pub fn warmed(self, boot_stdout: &str) {
        if self.lock.is_none() {
            return;
        }
        for m in self.marks.iter().filter(|m| registered_from_file(boot_stdout, m.tier)) {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
            let tmp = m.path.with_extension(format!("tmp.{}.{seq}.{nanos}", std::process::id()));
            let published = std::fs::write(&tmp, &m.stamp).and_then(|()| std::fs::rename(&tmp, &m.path));
            if let Err(e) = published {
                let _ = std::fs::remove_file(&tmp);
                eprintln!("first-compile lock: cannot record the {} warm marker ({e}); the next booter compiles under the lock", m.tier);
            }
        }
    }
}
