//! Under process isolation a cache miss on a stored component, asked for by a worker, is compiled by the parent in
//! the memory-capped compile child, inside the host's one slot pool (ADR-0164 D4, ADR-0180).
//!
//! A real `restactd` worker is spawned over a stub compile child. The stub records each spawn (`COUNT`) and its own
//! open descriptors (`fds.<n>`), parks while `gate.<n>` exists and `go.<n>` does not (`park`), and then runs the real child.
//! Only the parent is given the stub, so a spawn of it shows the compile ran in the parent's child and not in the
//! worker's process. The worker is started through a wrapper script that sets `RESTACT_COMPILE_*` limits, which must
//! change nothing: a worker reads no compile setting.
//!
//! A cell that never sees a child spawned means the bytes were compiled in a worker, which is the gap.
//!
//! Seams these cells name:
//! - `ProcessExecutor::new` is the isolation parent's boot: with a compile cache and a compile scheduler on its inner
//!   executor it makes the host's instance directories and takes the `alive` lock, sweeping dead hosts' first. The
//!   instance belongs to the executor, not to the process.
//! - The slot pool size is the inner executor's scheduler's slot count.
//!
//! Run with `cargo test -p restactd --lib compile_iso`.
#![allow(clippy::disallowed_methods)] // test code compiles fixtures directly (ADR-0119 D1 pins production code)
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::compile_cache::sched::Scheduler;
use crate::compile_cache::CompileCacheConfig;
use crate::compile_child::{ChildConfig, CompileMode};
use crate::executors::Executor;
use crate::process_exec::ProcessExecutor;
use crate::store::FsStore;
use crate::tests::compile_deploy_tests::{call, park, read_lines, script, wat_unique, Reply, PARK_LOOKS};
use crate::tests::tree_deadline_tests::chain_component;
use crate::wasm_exec::{DeployOptions, Limits, VerbKind, WasmtimeExecutor};

const PARENT_MEMORY_MB: u64 = 512;
const PARENT_CPU_SECONDS: u32 = 9;

// ------------------------------------------------------------------------------------------ rig

fn deploy_opts() -> DeployOptions {
    DeployOptions {
        limits: Limits { wall_clock_ms: 60_000, ..Limits::default() },
        ..crate::tests::wasi_wall_tests::wait_opts()
    }
}

fn cache_cfg(root: &Path) -> CompileCacheConfig {
    let r = root.to_string_lossy().into_owned();
    CompileCacheConfig::resolve(move |k| (k == "RESTACT_COMPILE_CACHE_DIR").then(|| r.clone()))
        .expect("not fatal")
        .expect("a fresh root enables the cache")
}

/// A create's exit status is not a lock with every coreutils (a uutils mkdir can exit 0 when it loses the race); the
/// noclobber create is O_EXCL in every POSIX shell, and the subshell keeps a failed redirect on ':' from exiting the stub.
/// A create that can never succeed (the directory is gone) ends the stub with exit status 90.
const CLAIM: &str = r#"while ! (set -C; : > "$d/n.$n") 2>/dev/null; do
  if [ ! -d "$d" ] || [ "$n" -ge 1000 ]; then exit 90; fi
  n=$((n+1))
done"#;

/// The stub compile child. Its spawn number is claimed with `CLAIM`, so concurrent spawns never share one.
fn stub_exe(dir: &Path, real: &Path) -> PathBuf {
    stub_exe_feeding(dir, real, "")
}

/// The stub, with `feed` run before the real child starts: it may reassign `src`, the recorded request the child reads.
fn stub_exe_feeding(dir: &Path, real: &Path, feed: &str) -> PathBuf {
    let exe = dir.join("stub.sh");
    let (d, r, park) = (dir.display(), real.display(), park(PARK_LOOKS));
    script(
        &exe,
        &format!(
            r#"#!/bin/sh
ulimit -c 0
d={d}
n=1
{CLAIM}
echo s >> "$d/COUNT"
cat > "$d/in.$n"
ls -l /proc/$$/fd > "$d/fds.$n" 2>&1
echo $$ >> "$d/PIDS"
{park}
src="$d/in.$n"
{feed}
echo "$n $src" >> "$d/READS"
exec {r} < "$src"
"#
        ),
    );
    exe
}

/// The worker executable: the real binary, started with compile limits in its environment that it must ignore.
/// It is never told the stub, so every cell that counts a spawn also proves a worker does not compile itself.
fn wrapper_exe(dir: &Path, real: &Path) -> PathBuf {
    let exe = dir.join("worker.sh");
    script(
        &exe,
        &format!(
            "#!/bin/sh\nexport RESTACT_COMPILE_MAX_MEMORY_MB=256 RESTACT_COMPILE_CPU_SECONDS=7 RESTACT_COMPILE_CONCURRENCY=3 RESTACT_COMPILE_ALLOW_UNENFORCED=1\nexec {r} \"$@\"\n",
            r = real.display()
        ),
    );
    exe
}

fn evict(cache: &Path, bytes: &[u8]) {
    let name = format!("{}.cwasm", crate::store::sha256_hex(bytes));
    fn walk(p: &Path, name: &str, hit: &mut usize) {
        for e in std::fs::read_dir(p).into_iter().flatten().flatten() {
            let path = e.path();
            if path.is_dir() {
                walk(&path, name, hit);
            } else if path.file_name().is_some_and(|f| *f == *name) {
                std::fs::remove_file(&path).unwrap();
                *hit += 1;
            }
        }
    }
    let mut hit = 0;
    walk(&cache.join("v1"), &name, &mut hit);
    assert_eq!(hit, 1, "the seed's deploy cached exactly one entry for these bytes");
}

fn host_bin() -> PathBuf {
    crate::tests::delegation_stamp_tests::host_binary().expect("the restactd binary builds (cargo build -p restactd)")
}

/// A durable store holding deployed verbs whose cache entries are gone, and the cache root they were deployed under.
struct Seed {
    tmp: tempfile::TempDir,
    #[allow(dead_code)]
    routes: Vec<String>,
    /// The first 12 hex of each seeded module's SHA-256: the digests the parent expects its children to compile.
    shas: Vec<String>,
}

impl Seed {
    fn new(verbs: &[(&str, Vec<u8>)]) -> Seed {
        let verbs: Vec<_> = verbs.iter().map(|(r, b)| (*r, b.clone(), deploy_opts())).collect();
        Seed::of(&verbs, &[])
    }

    /// Deploys each verb in order; the entries of the routes in `cached` stay in the compile cache.
    fn of(verbs: &[(&str, Vec<u8>, DeployOptions)], cached: &[&str]) -> Seed {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let cache = tmp.path().join("cc");
        {
            let store = Arc::new(FsStore::open(crate::store::fs_store_root(&data)).unwrap());
            let exec = WasmtimeExecutor::new_with_compile_cache(store, Some(cache_cfg(&cache))).expect("seed executor");
            for (route, bytes, opts) in verbs {
                exec.deploy(route, bytes, opts.clone()).unwrap_or_else(|e| panic!("seed deploy {route}: {e:?}"));
            }
        }
        for (_, bytes, _) in verbs.iter().filter(|(r, ..)| !cached.contains(r)) {
            evict(&cache, bytes);
        }
        Seed {
            tmp,
            routes: verbs.iter().map(|(r, ..)| (*r).to_string()).collect(),
            shas: verbs.iter().map(|(_, b, _)| short_sha(b, 12)).collect(),
        }
    }

    fn data(&self) -> PathBuf {
        self.tmp.path().join("data")
    }

    fn cache(&self) -> PathBuf {
        self.tmp.path().join("cc")
    }
}

/// An isolation parent over a seed, whose compile child is `stub`.
struct Host {
    pe: Arc<ProcessExecutor>,
    /// Where the stub records; kept, with a report of its requests, when the test fails.
    dir: Option<tempfile::TempDir>,
    cache: PathBuf,
    /// The module digests the parent expects its children to compile, for the report.
    expected: Vec<String>,
}

impl Drop for Host {
    // Runs during unwinding, where a panic aborts the test binary, so nothing here unwraps.
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        if let Some(dir) = self.dir.take() {
            let path = dir.keep();
            eprintln!("the stub directory is kept at {}\n{}", path.display(), request_report(&path, &self.expected));
        }
    }
}

/// The first `n` hex of the SHA-256 of `bytes`.
fn short_sha(bytes: &[u8], n: usize) -> String {
    crate::store::sha256_hex(bytes).chars().take(n).collect()
}

/// The bytes of a compile request that a failing hand-off needs named: the key and the module, found by encoding a
/// request with a known key and no module, so the offsets come from the encoder and not from a copy of its layout.
fn request_layout() -> Option<(usize, usize)> {
    let marker: [u8; 32] = std::array::from_fn(|i| i as u8 + 1);
    let probe = crate::compile_child::compile_request(&ChildConfig::new(PathBuf::from("probe")), &marker, &[]);
    let key = probe.windows(marker.len()).position(|w| w == marker)?;
    // The module follows its four-byte length, which ends the encoding of an empty one.
    Some((key, probe.len()))
}

/// For each request the stub recorded (`in.N`), its key id (the first 8 hex of the key's SHA-256) and the first 12 hex
/// of the module's SHA-256, in spawn order. A test fixture may print a key hash; the host never does.
fn requests(dir: &Path) -> Option<Vec<(usize, String, String)>> {
    let (key_at, module_at) = request_layout()?;
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(n) = name.strip_prefix("in.").and_then(|n| n.parse::<usize>().ok()) else { continue };
        let Ok(req) = std::fs::read(e.path()) else { continue };
        let (Some(key), Some(module)) = (req.get(key_at..key_at + 32), req.get(module_at..)) else {
            out.push((n, "short-request".to_string(), String::new()));
            continue;
        };
        out.push((n, short_sha(key, 8), short_sha(module, 12)));
    }
    out.sort();
    Some(out)
}

/// What each child was sent (`in.N`), what it read (the stub's `READS` log, written just before it execs the real
/// child), and the module digests the parent expected.
fn request_report(dir: &Path, expected: &[String]) -> String {
    let Some(rows) = requests(dir) else { return "the request layout is unknown".to_string() };
    let mut lines: Vec<String> =
        rows.iter().map(|(n, key, digest)| format!("in.{n}: key id {key}, module sha256 {digest}")).collect();
    let reads = std::fs::read_to_string(dir.join("READS")).unwrap_or_default();
    let mut reads: Vec<(usize, String)> = reads
        .lines()
        .filter_map(|l| {
            let (n, src) = l.split_once(' ')?;
            Some((n.parse().ok()?, Path::new(src).file_name()?.to_string_lossy().into_owned()))
        })
        .collect();
    reads.sort();
    let mut seen: BTreeMap<usize, usize> = BTreeMap::new();
    for (n, _) in &reads {
        *seen.entry(*n).or_default() += 1;
    }
    for (n, k) in seen.iter().filter(|(_, k)| **k > 1) {
        lines.push(format!("spawn number {n} was claimed by {k} children"));
    }
    lines.extend(reads.iter().map(|(n, src)| format!("child {n} read {src}")));
    lines.push(format!("the parent expected module sha256 {expected:?}"));
    lines.join("\n")
}

/// `pool` slots; `wrap` starts the workers through the wrapper script that sets compile limits they must ignore.
fn boot(seed: &Seed, pool: usize, wrap: bool) -> Host {
    let dir = tempfile::tempdir().unwrap();
    let worker = if wrap { wrapper_exe(dir.path(), &host_bin()) } else { host_bin() };
    boot_in(seed, pool, PARENT_CPU_SECONDS, dir, worker)
}

/// An isolation parent whose compile CPU limit is `cpu` and whose workers are started as `worker`.
fn boot_in(seed: &Seed, pool: usize, cpu: u32, dir: tempfile::TempDir, worker: PathBuf) -> Host {
    let real = host_bin();
    let stub = stub_exe(dir.path(), &real);
    let store = Arc::new(FsStore::open(crate::store::fs_store_root(&seed.data())).unwrap());
    let mut inner = WasmtimeExecutor::new_with_compile_cache(store, Some(cache_cfg(&seed.cache()))).expect("executor");
    inner.set_compile_mode(CompileMode::Child(
        ChildConfig::new(stub.clone()).memory_mb(PARENT_MEMORY_MB).cpu_seconds(cpu).deadline(Duration::from_secs(120)),
    ));
    inner.set_compile_scheduler(Scheduler::new(pool, cpu));
    let mut pe =
        ProcessExecutor::new(inner, Some(seed.data().to_string_lossy().into_owned())).expect("isolation parent");
    pe.set_confinement(None);
    pe.set_exe(worker);
    Host { pe: Arc::new(pe), dir: Some(dir), cache: seed.cache(), expected: seed.shas.clone() }
}

impl Host {
    fn dir(&self) -> &Path {
        self.dir.as_ref().expect("the stub directory lives until the host drops").path()
    }

    fn spawned(&self) -> usize {
        read_lines(&self.dir().join("COUNT"))
    }

    fn flag(&self, name: &str) {
        std::fs::write(self.dir().join(name), b"").unwrap();
    }

    fn invoke(&self, route: &str) -> Result<Vec<u8>, crate::wasm_exec::InvokeError> {
        self.pe.invoke(route, Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
    }

    fn start(&self, route: &str) -> std::thread::JoinHandle<Result<Vec<u8>, crate::wasm_exec::InvokeError>> {
        let (pe, route) = (self.pe.clone(), route.to_string());
        std::thread::spawn(move || pe.invoke(&route, Some(VerbKind::Action), &Principal::anonymous(), Vec::new()))
    }

    /// The compile child number `n` was spawned: the cell's proof that the parent, not the worker, compiled.
    fn child_spawned(&self, n: usize, what: &str) {
        let end = Instant::now() + Duration::from_secs(20);
        while self.spawned() < n {
            assert!(
                Instant::now() < end,
                "{what}: compile child number {n} was never spawned (the parent did not compile the stored bytes)"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// `n` first-load asks wait in the parent's pool: the worker's ask arrived and is queued behind the running compiles.
    fn waiting(&self, n: usize, what: &str) {
        let end = Instant::now() + Duration::from_secs(20);
        let sched = self.pe.compile_scheduler().expect("the parent has a compile pool");
        while sched.priority_waiters() < n {
            assert!(Instant::now() < end, "{what}: {n} ask(s) never queued in the parent's pool");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The count stays at `n` for `for_ms`.
    fn stays_at(&self, n: usize, for_ms: u64, why: &str) {
        let end = Instant::now() + Duration::from_millis(for_ms);
        while Instant::now() < end {
            assert_eq!(self.spawned(), n, "{why}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// The names under `<root>/<kind>/`.
fn instances(root: &Path, kind: &str) -> BTreeSet<String> {
    std::fs::read_dir(root.join(kind))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

/// The one instance directory a single parent made under `<root>/slots/`.
fn only_instance(root: &Path) -> String {
    let names = instances(root, "slots");
    assert_eq!(
        names.len(),
        1,
        "an isolation parent makes one instance directory under {}/slots: {names:?}",
        root.display()
    );
    names.into_iter().next().unwrap()
}

/// Whether another open file description holds a lock on `path` (a non-blocking exclusive lock is refused).
pub(crate) fn locked(path: &Path) -> bool {
    let f = File::open(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    probe_locked(&f, path)
}

/// Takes the lock on `f` to see whether it is free, and gives it back with an explicit unlock. Closing is not
/// enough: a child another test forks meanwhile holds a copy of the descriptor until it execs, the lock lives on the
/// shared open file description, and it would outlive the close.
fn probe_locked(f: &File, path: &Path) -> bool {
    match rustix::fs::flock(f, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => {
            unlock(f);
            false
        }
        Err(e) => {
            assert_eq!(e, rustix::io::Errno::WOULDBLOCK, "flock {}", path.display());
            true
        }
    }
}

fn unlock(f: &File) {
    rustix::fs::flock(f, rustix::fs::FlockOperation::Unlock).expect("unlock");
}

fn is_instance_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn verb(tag: &str, i: usize) -> (String, Vec<u8>) {
    (format!("iso{}{tag}:run", crate::tests::grants_tests::uniq("v").replace('-', "")), wat_unique(i))
}

// ------------------------------------------------------------------------------- the instance

fn an_isolation_parents_boot_makes_its_instance_and_holds_it_alive() {
    let (r, b) = verb("a", 101);
    let seed = Seed::new(&[(&r, b)]);
    let _h = boot(&seed, 2, false);
    let id = only_instance(&seed.cache());
    assert!(
        is_instance_id(&id),
        "the instance id is 128 random bits in lowercase hex, so no caller text reaches a path: {id}"
    );
    let alive = seed.cache().join("slots").join(&id).join("alive");
    assert!(alive.is_file(), "the instance's liveness file: {}", alive.display());
    assert!(locked(&alive), "the parent holds an exclusive lock on its alive file for its whole life");
}

fn an_in_process_executor_makes_no_instance_and_an_isolation_parent_does() {
    // The slot files are an isolation mechanism; the in-process scheduler needs none (ADR-0164 D4).
    let (r, b) = verb("a", 102);
    let seed = Seed::new(&[(&r, b)]);
    let store = Arc::new(FsStore::open(crate::store::fs_store_root(&seed.data())).unwrap());
    let mut inner = WasmtimeExecutor::new_with_compile_cache(store, Some(cache_cfg(&seed.cache()))).unwrap();
    inner.set_compile_mode(CompileMode::Child(ChildConfig::new(host_bin())));
    inner.set_compile_scheduler(Scheduler::new(1, PARENT_CPU_SECONDS));
    assert!(instances(&seed.cache(), "slots").is_empty(), "an in-process executor makes none");
    drop(inner);
    let _iso = boot(&seed, 1, false);
    assert_eq!(instances(&seed.cache(), "slots").len(), 1, "the isolation parent made its instance");
}

fn two_parents_on_one_cache_root_get_separate_instances_and_never_contend_for_a_slot() {
    // Two hosts that share a user cache root each run their own pool (ADR-0164 D4): one host's compile never waits on
    // another's, however small the pool.
    let (ra, ba) = verb("a", 111);
    let (rb, bb) = verb("b", 112);
    let tmp = tempfile::tempdir().unwrap();
    let (data_a, data_b, cache) = (tmp.path().join("da"), tmp.path().join("db"), tmp.path().join("cc"));
    for (data, r, b) in [(&data_a, &ra, &ba), (&data_b, &rb, &bb)] {
        let store = Arc::new(FsStore::open(crate::store::fs_store_root(data)).unwrap());
        let exec = WasmtimeExecutor::new_with_compile_cache(store, Some(cache_cfg(&cache))).unwrap();
        exec.deploy(r, b, deploy_opts()).unwrap();
    }
    evict(&cache, &ba);
    evict(&cache, &bb);
    let real = host_bin();
    let mk = |data: &Path| {
        let dir = tempfile::tempdir().unwrap();
        let stub = stub_exe(dir.path(), &real);
        let store = Arc::new(FsStore::open(crate::store::fs_store_root(data)).unwrap());
        let mut inner = WasmtimeExecutor::new_with_compile_cache(store, Some(cache_cfg(&cache))).unwrap();
        inner.set_compile_mode(CompileMode::Child(
            ChildConfig::new(stub.clone()).memory_mb(PARENT_MEMORY_MB).cpu_seconds(PARENT_CPU_SECONDS),
        ));
        inner.set_compile_scheduler(Scheduler::new(1, PARENT_CPU_SECONDS));
        let mut pe = ProcessExecutor::new(inner, Some(data.to_string_lossy().into_owned())).unwrap();
        pe.set_confinement(None);
        pe.set_exe(wrapper_exe(dir.path(), &real));
        Host {
            pe: Arc::new(pe),
            dir: Some(dir),
            cache: cache.clone(),
            expected: vec![short_sha(&ba, 12), short_sha(&bb, 12)],
        }
    };
    let (a, b) = (mk(&data_a), mk(&data_b));
    let ids = instances(&cache, "slots");
    assert_eq!(ids.len(), 2, "each parent has its own instance directory: {ids:?}");
    assert!(
        ids.iter().all(|i| is_instance_id(i) && locked(&cache.join("slots").join(i).join("alive"))),
        "both are alive: {ids:?}"
    );

    a.flag("gate.1");
    let held = a.start(&ra);
    a.child_spawned(1, "host A's first compile");
    let r = b.invoke(&rb);
    assert!(r.is_ok(), "host B's compile ran while host A's one slot was held: B's pool is its own: {r:?}");
    assert_eq!(b.spawned(), 1, "host B compiled in a child of its own");
    a.flag("go.1");
    let r = held.join().unwrap();
    assert!(r.is_ok(), "{r:?}");
}

// --------------------------------------------------------------------------------------- the sweep

/// A host's leftovers: `slots/<id>/{alive,compile-0.lock}`, with `alive` last touched `age` ago.
fn leftovers(root: &Path, id: &str, age: Duration) -> File {
    let slots = root.join("slots").join(id);
    std::fs::create_dir_all(&slots).unwrap();
    std::fs::write(slots.join("compile-0.lock"), b"").unwrap();
    let alive = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(slots.join("alive")).unwrap();
    alive.set_modified(SystemTime::now() - age).unwrap();
    alive
}

fn whole(root: &Path, id: &str) -> bool {
    root.join("slots").join(id).join("alive").is_file() && root.join("slots").join(id).join("compile-0.lock").is_file()
}

fn a_boot_removes_a_dead_hosts_directories_and_leaves_a_live_or_a_fresh_ones() {
    // Only a host whose owner has exited (its alive lock takes) AND whose alive file is over 60 s old is swept; the
    // age rule covers a host that has opened its alive file but not yet locked it.
    let (r, b) = verb("a", 121);
    let seed = Seed::new(&[(&r, b)]);
    let root = seed.cache();
    let (dead, live, fresh) = ("d".repeat(32), "e".repeat(32), "f".repeat(32));
    let _unlocked_old = leftovers(&root, &dead, Duration::from_secs(120));
    let live_alive = leftovers(&root, &live, Duration::from_secs(120));
    rustix::fs::flock(&live_alive, rustix::fs::FlockOperation::NonBlockingLockExclusive)
        .expect("the test is the live host");
    let _fresh_alive = leftovers(&root, &fresh, Duration::from_secs(5));

    let _h = boot(&seed, 1, false);

    let all = instances(&root, "slots");
    assert!(
        all.iter().any(|i| is_instance_id(i) && ![&dead, &live, &fresh].contains(&i)),
        "the booting parent made its own instance: {all:?}"
    );
    assert!(!root.join("slots").join(&dead).exists(), "a dead host's slots directory is removed");
    assert!(whole(&root, &live), "a live host's directories are never touched (its alive lock is held)");
    assert!(whole(&root, &fresh), "a host whose alive file is under 60 s old is left alone, locked or not");
}

// ------------------------------------------------------------------ the parent's compile for its workers

fn two_workers_on_one_cold_sha_run_one_compile_child_and_both_succeed() {
    // The second worker's ask joins the first's compile, or finds its entry once the slot is free: no second child.
    let (r, b) = verb("a", 131);
    let seed = Seed::new(&[(&r, b.clone())]);
    let h = boot(&seed, 1, true);
    h.flag("gate.1");
    let first = h.start(&r);
    h.child_spawned(1, "the parent's compile for the first worker");
    let second = h.start(&r);
    h.stays_at(1, 700, "the second worker's ask waits on the first's compile instead of starting another");
    h.flag("go.1");
    {
        let r = first.join().unwrap();
        assert!(r.is_ok(), "the first worker's invocation succeeds: {r:?}");
    }
    {
        let r = second.join().unwrap();
        assert!(r.is_ok(), "the second worker's invocation succeeds: {r:?}");
    }
    assert_eq!(h.spawned(), 1, "one child compiled the sha for both workers");
    assert!(
        std::fs::read_dir(h.cache.join("v1"))
            .unwrap()
            .flatten()
            .any(|d| d.path().join(format!("{}.cwasm", crate::store::sha256_hex(&b))).is_file()),
        "the child's entry is in the cache"
    );
}

fn a_compile_child_inherits_no_slot_or_liveness_descriptor() {
    // std opens files close-on-exec; a child that kept the pool's descriptors would hold a slot after the parent's compile ended.
    let (r, b) = verb("a", 141);
    let seed = Seed::new(&[(&r, b)]);
    let h = boot(&seed, 1, true);
    let out = h.invoke(&r);
    assert!(out.is_ok(), "{out:?}");
    assert_eq!(h.spawned(), 1, "the parent compiled in a child");
    let fds = std::fs::read_to_string(h.dir().join("fds.1")).unwrap();
    assert!(fds.lines().count() >= 3, "the stub listed its descriptors: {fds}");
    assert!(
        !fds.contains("/slots/") && !fds.contains("alive") && !fds.contains("compile-"),
        "the child holds no pool descriptor:\n{fds}"
    );
}

fn a_slot_file_held_from_outside_blocks_the_parents_compile_and_a_compile_holds_it() {
    // The parent's scheduler polls the lock files under its instance (ADR-0164 D4). The test stands in for another
    // holder with a lock of its own on the file the parent needs.
    let (ra, ba) = verb("a", 151);
    let (rb, bb) = verb("b", 152);
    let seed = Seed::new(&[(&ra, ba), (&rb, bb)]);
    let h = boot(&seed, 1, true);
    let id = only_instance(&h.cache);
    let slot = h.cache.join("slots").join(&id).join("compile-0.lock");

    // The parent's compile for a worker holds the slot file for as long as its child runs.
    h.flag("gate.1");
    let first = h.start(&ra);
    h.child_spawned(1, "the parent's compile");
    assert!(slot.is_file(), "the pool's one slot is {}", slot.display());
    assert!(locked(&slot), "the parent holds the slot file while its child compiles");
    h.flag("go.1");
    let r = first.join().unwrap();
    assert!(r.is_ok(), "{r:?}");
    let end = Instant::now() + Duration::from_secs(5);
    while locked(&slot) {
        assert!(Instant::now() < end, "the slot file is released when the compile ends");
        std::thread::sleep(Duration::from_millis(10));
    }

    // A slot held from outside blocks the next compile until it is freed.
    let holder = File::open(&slot).unwrap();
    rustix::fs::flock(&holder, rustix::fs::FlockOperation::NonBlockingLockExclusive).expect("the slot is free");
    let second = h.start(&rb);
    h.stays_at(1, 800, "a compile started while an outside holder had the only slot");
    unlock(&holder);
    drop(holder);
    {
        let r = second.join().unwrap();
        assert!(r.is_ok(), "the invocation proceeds once the slot is freed: {r:?}");
    }
    assert_eq!(h.spawned(), 2);
}

/// Kills and reaps its child on drop, so a failed assertion never leaves it running.
struct Reaped(std::process::Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

fn a_slot_probe_leaves_the_slot_free_while_a_forked_child_holds_its_descriptor() {
    // A child that inherited the probe's descriptor (another test forking at that moment) must not keep the probe's lock.
    let dir = tempfile::tempdir().unwrap();
    let slot = dir.path().join("probe.lock");
    File::create(&slot).unwrap();
    let probe = File::open(&slot).unwrap();
    // The child's stdin is a duplicate of the probe's open file description, so it holds the descriptor like a fork would.
    let _child = Reaped(
        std::process::Command::new("sleep").arg("30").stdin(probe.try_clone().unwrap()).spawn().expect("spawn sleep"),
    );

    assert!(!probe_locked(&probe, &slot), "the slot is free when probed");
    drop(probe);
    let taker = File::open(&slot).unwrap();
    rustix::fs::flock(&taker, rustix::fs::FlockOperation::NonBlockingLockExclusive)
        .expect("the slot is free at once although a child still holds the probe's descriptor");
}

fn a_parents_compile_for_a_worker_ends_at_the_request_deadline() {
    // The compile child parks; the parent ends its wait at the request's 3 s, not at the child's own backstop
    // (2 x 9 s + 1 s here), and the invocation answers as a deadline does (ADR-0164 D4, D6, ADR-0180).
    // 3 s, not less: a cold worker can take most of 1.5 s to start, and a deadline that ends before the worker
    // asks for its component spawns no child to observe.
    let (r, b) = verb("a", 171);
    let seed = Seed::new(&[(&r, b)]);
    let h = boot(&seed, 1, true);
    h.flag("gate.1");
    let t = Instant::now();
    let out =
        crate::wasm_exec::with_request_deadline(Some(Instant::now() + Duration::from_millis(3000)), || h.invoke(&r));
    let took = t.elapsed();
    h.flag("go.1");
    h.child_spawned(1, "the parent's compile");
    assert!(took < Duration::from_secs(6), "the compile ran past the request deadline: {took:?}");
    let timed_out = match &out {
        Err(crate::wasm_exec::InvokeError::Timeout) => true,
        Err(crate::wasm_exec::InvokeError::Remote { status, .. }) => *status == 504,
        _ => false,
    };
    assert!(timed_out, "a lazy compile cut at the deadline answers as a deadline does (504): {out:?}");
}

fn the_parents_pool_of_two_runs_two_compiles_for_three_workers_and_the_third_waits() {
    // The worker's own RESTACT_COMPILE_CONCURRENCY=3 is ignored: only the parent's pool of two bounds the compiles.
    let vs: Vec<(String, Vec<u8>)> = (0..3).map(|i| verb("p", 160 + i)).collect();
    let seed = Seed::new(&vs.iter().map(|(r, b)| (r.as_str(), b.clone())).collect::<Vec<_>>());
    let h = boot(&seed, 2, true);

    h.flag("gate.1");
    h.flag("gate.2");
    h.flag("gate.3");
    let running: Vec<_> = vs.iter().map(|(r, _)| h.start(r)).collect();
    h.child_spawned(2, "two concurrent compiles");
    h.waiting(1, "the third worker's ask reaches the parent");
    h.stays_at(2, 900, "a third compile started: the pool is larger than the parent's two slots");
    let id = only_instance(&h.cache);
    let files: BTreeSet<String> = std::fs::read_dir(h.cache.join("slots").join(&id))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("compile-"))
        .collect();
    assert_eq!(
        files,
        BTreeSet::from(["compile-0.lock".to_string(), "compile-1.lock".to_string()]),
        "a pool of two has two slot files"
    );
    h.flag("go.1");
    h.flag("go.2");
    h.flag("go.3");
    for t in running {
        let r = t.join().unwrap();
        assert!(r.is_ok(), "{r:?}");
    }
    assert_eq!(h.spawned(), 3, "each cold sha was compiled once");
}

fn a_hand_off_tag_failure_names_both_lengths_and_the_rig_names_both_keys() {
    // The second child is fed the first one's request, so it seals the first module under the first key and the parent,
    // which holds the second key, refuses the tag. The cell pins that a refusal with an intact frame names both lengths.
    use crate::telemetry::test_capture::CaptureLayer;
    use tracing_subscriber::layer::SubscriberExt;

    let stub_dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let stub = stub_exe_feeding(stub_dir.path(), &host_bin(), "if [ \"$n\" = 2 ]; then src=\"$d/in.1\"; fi");
    let mut exec = WasmtimeExecutor::new_with_compile_cache(
        Arc::new(crate::store::MemStore::new()),
        Some(cache_cfg(cache.path())),
    )
    .expect("executor");
    exec.set_compile_mode(CompileMode::Child(
        ChildConfig::new(stub)
            .memory_mb(PARENT_MEMORY_MB)
            .cpu_seconds(PARENT_CPU_SECONDS)
            .deadline(Duration::from_secs(120)),
    ));
    exec.set_compile_scheduler(Scheduler::new(1, PARENT_CPU_SECONDS));

    crate::telemetry::test_capture::keep_callsite_registry_in_many_mode();
    let layer = CaptureLayer::new();
    let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    let (r1, b1) = verb("x", 180);
    let (r2, b2) = verb("x", 181);
    let first = exec.deploy(&r1, &b1, deploy_opts());
    let second = exec.deploy(&r2, &b2, deploy_opts());
    drop(guard);
    assert!(first.is_ok(), "the first child got its own request: {:?}", first.as_ref().err());
    assert!(second.is_err(), "the second child sealed under another compile's key");

    let lines: Vec<String> = layer
        .events()
        .into_iter()
        .filter_map(|e| e.fields.get("message").cloned())
        .filter(|m| m.starts_with("compile child hand-off failed:"))
        .collect();
    assert_eq!(lines.len(), 1, "one hand-off warning: {lines:?}");
    let line = &lines[0];
    let number_before = |unit_after: &str| -> usize {
        let at = line.find(unit_after).unwrap_or_else(|| panic!("`{unit_after}` in {line}"));
        line[..at]
            .rsplit(' ')
            .next()
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("a number before `{unit_after}` in {line}"))
    };
    eprintln!("{line}");
    assert!(line.starts_with("compile child hand-off failed: entry tag does not verify (entry "), "{line}");
    let (entry, census) = (number_before(" bytes, census "), number_before(" bytes)"));
    assert!(census > 0 && entry > census, "the entry is longer than the census it carries: {line}");

    let rows = requests(stub_dir.path()).expect("the request layout is known");
    assert_eq!(rows.len(), 2, "both requests were recorded: {rows:?}");
    assert_ne!(rows[0].1, rows[1].1, "the two compiles were sent different keys");
    assert_ne!(rows[0].2, rows[1].2, "the two compiles were sent different modules");
    let expected = [short_sha(&b1, 12), short_sha(&b2, 12)];
    assert_eq!(
        rows.iter().map(|r| r.2.clone()).collect::<Vec<_>>(),
        expected,
        "each request carried the module the parent deployed"
    );
    let report = request_report(stub_dir.path(), &expected);
    eprintln!("{report}");
    // The stub's own log, not the recorded requests, says the second child read the first one's request.
    assert!(
        report.contains("child 1 read in.1") && report.contains("child 2 read in.1"),
        "the report says what each child read: {report}"
    );
    assert!(report.contains(&format!("the parent expected module sha256 {expected:?}")), "{report}");
}

/// Two spawns, one after the other, under a `mkdir` that answers success on a lost race, must still get 1 then 2.
fn the_spawn_number_claim_is_exclusive_even_when_mkdir_reports_success_on_a_lost_race() {
    let tmp = tempfile::tempdir().unwrap();
    let shim = tmp.path().join("shim");
    std::fs::create_dir(&shim).unwrap();
    let real = ["/usr/bin/mkdir", "/bin/mkdir"].into_iter().find(|p| Path::new(p).exists()).expect("a real mkdir");
    script(&shim.join("mkdir"), &format!("#!/bin/sh\n{real} \"$@\" 2>/dev/null || [ -d \"$1\" ]\n"));
    let d = tmp.path().join("claims");
    std::fs::create_dir(&d).unwrap();
    let run = || {
        let out = std::process::Command::new("env")
            .args(["-i".to_string(), format!("PATH={}:/usr/bin:/bin", shim.display()), format!("d={}", d.display())])
            .args(["/bin/sh", "-c", &format!("n=1; {CLAIM}; echo $n")])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    assert_eq!((run(), run()), ("1".to_string(), "2".to_string()), "a second claim must not reuse the first's number");
}

/// 64 shells claiming at once in one directory must each get a distinct number, 1 through 64.
fn sixty_four_simultaneous_claims_get_sixty_four_distinct_numbers() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path().join("claims");
    std::fs::create_dir(&d).unwrap();
    // `timeout` bounds each claim, so a child left behind by a panic, or a claim spinning on a vanished directory, ends.
    let children: Vec<_> = (0..64)
        .map(|_| {
            std::process::Command::new("env")
                .args(["-i".to_string(), format!("d={}", d.display()), "PATH=/usr/bin:/bin".to_string()])
                .args(["timeout", "60", "/bin/sh", "-c", &format!("n=1; {CLAIM}; echo $n")])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let mut got: Vec<usize> = children
        .into_iter()
        .map(|c| {
            let out = c.wait_with_output().unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap().trim().parse().unwrap()
        })
        .collect();
    got.sort();
    assert_eq!(got, (1..=64).collect::<Vec<usize>>(), "every claim gets its own number");
}

fn the_report_names_a_spawn_number_that_more_than_one_child_claimed() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("READS"), "1 /x/in.1\n1 /x/in.1\n2 /x/in.2\n").unwrap();
    let report = request_report(tmp.path(), &[]);
    assert!(report.contains("spawn number 1 was claimed by 2 children"), "{report}");
    assert!(!report.contains("spawn number 2 was claimed"), "{report}");
}

/// Runs `script` as a stub's shell, then `started`, and returns its exit code, or `None` after killing it when it
/// outlives `within`.
pub(crate) fn exit_of(script: &Path, within: Duration, started: impl FnOnce()) -> Option<i32> {
    let mut child = std::process::Command::new("/bin/sh")
        .arg(script)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("spawn the stub");
    started();
    let end = Instant::now() + within;
    loop {
        if let Some(st) = child.try_wait().expect("poll the stub") {
            return st.code();
        }
        if Instant::now() > end {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn a_waiting_stub_ends_by_itself_when_its_test_is_gone() {
    let within = Duration::from_secs(10);
    let mut bad = Vec::new();
    for (what, write) in [
        ("isolation stub", (|d| stub_exe(d, Path::new("/bin/true"))) as fn(&Path) -> PathBuf),
        ("first-use stub", crate::tests::compile_lazy_tests::stub_exe),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let exe = write(dir.path());
        std::fs::write(dir.path().join("gate.1"), "").unwrap();
        // A stub that parks any other way would miss the time limit tested below.
        assert!(std::fs::read_to_string(&exe).unwrap().contains(&park(PARK_LOOKS)), "{what}: parks with `park`");
        let code = exit_of(&exe, within, || {
            let end = Instant::now() + within;
            while read_lines(&dir.path().join("PIDS")) == 0 && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(10));
            }
            // The stub writes its pid just before it looks at the gate, so give it time to park.
            std::thread::sleep(Duration::from_millis(300));
            std::fs::remove_dir_all(dir.path()).unwrap();
        });
        if code != Some(90) {
            bad.push(format!("{what}: parked, its directory is gone, exit {code:?}"));
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().display();
    std::fs::write(dir.path().join("gate.1"), "").unwrap();
    for (what, body) in [
        ("parked, its directory stays", format!("d={d}\nn=1\n{}\n", park(50))),
        ("claiming a number, its directory is gone", format!("d={d}/gone\nn=1\n{CLAIM}\n")),
    ] {
        let exe = dir.path().join("wait.sh");
        script(&exe, &body);
        let code = exit_of(&exe, within, || {});
        if code != Some(90) {
            bad.push(format!("{what}: exit {code:?}"));
        }
    }
    assert!(bad.is_empty(), "a waiting stub outlived its test:\n{}", bad.join("\n"));
}

fn the_stub_directory_is_kept_with_a_report_when_a_test_panics_and_removed_when_it_does_not() {
    let seed = Seed::new(&[]);
    let mut kept = PathBuf::new();
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let h = boot(&seed, 1, false);
        kept = h.dir().to_path_buf();
        std::fs::write(h.dir().join("READS"), "1 /x/in.1\n").unwrap();
        panic!("a failing cell");
    }));
    assert!(panicked.is_err());
    assert!(kept.join("stub.sh").exists(), "the directory survives the panic: {kept:?}");
    std::fs::remove_dir_all(&kept).unwrap();

    let quiet = {
        let h = boot(&seed, 1, false);
        h.dir().to_path_buf()
    };
    assert!(!quiet.exists(), "a host that drops without a panic removes its directory");
}

#[test]
fn compile_iso_parent_instance_liveness_and_cleanup_cases() {
    crate::tests::test_support::run_cases!(
        an_isolation_parents_boot_makes_its_instance_and_holds_it_alive,
        an_in_process_executor_makes_no_instance_and_an_isolation_parent_does,
        two_parents_on_one_cache_root_get_separate_instances_and_never_contend_for_a_slot,
        a_boot_removes_a_dead_hosts_directories_and_leaves_a_live_or_a_fresh_ones,
        two_workers_on_one_cold_sha_run_one_compile_child_and_both_succeed,
    );
}

#[test]
fn compile_iso_slot_locking_deadline_and_pool_cases() {
    crate::tests::test_support::run_cases!(
        a_compile_child_inherits_no_slot_or_liveness_descriptor,
        a_slot_file_held_from_outside_blocks_the_parents_compile_and_a_compile_holds_it,
        a_slot_probe_leaves_the_slot_free_while_a_forked_child_holds_its_descriptor,
        a_parents_compile_for_a_worker_ends_at_the_request_deadline,
        the_parents_pool_of_two_runs_two_compiles_for_three_workers_and_the_third_waits,
    );
}

#[test]
fn compile_iso_handoff_spawn_claims_and_stub_report_cases() {
    crate::tests::test_support::run_cases!(
        a_hand_off_tag_failure_names_both_lengths_and_the_rig_names_both_keys,
        the_spawn_number_claim_is_exclusive_even_when_mkdir_reports_success_on_a_lost_race,
        sixty_four_simultaneous_claims_get_sixty_four_distinct_numbers,
        the_report_names_a_spawn_number_that_more_than_one_child_claimed,
        a_waiting_stub_ends_by_itself_when_its_test_is_gone,
        the_stub_directory_is_kept_with_a_report_when_a_test_panics_and_removed_when_it_does_not,
    );
}

// ------------------------------------------------------------------- how long a first use waits

/// The default compile CPU limit, which the default worker timeout does not exceed.
const DEFAULT_CPU_SECONDS: u32 = 30;
const TREE_WALL_MS: u64 = 6_000;

fn eight_cold_components_called_at_once_all_answer_at_the_defaults() {
    let verbs: Vec<(String, Vec<u8>)> = (0..8).map(|i| verb("herd", 900 + i)).collect();
    let seeds: Vec<(&str, Vec<u8>)> = verbs.iter().map(|(r, b)| (r.as_str(), b.clone())).collect();
    let seed = Seed::new(&seeds);
    let h = boot_in(&seed, 2, DEFAULT_CPU_SECONDS, tempfile::tempdir().unwrap(), host_bin());
    h.flag("gate.1");
    h.flag("gate.2");
    let mut calls: Vec<_> = verbs.iter().map(|(r, _)| h.start(r)).collect();
    let sched = h.pe.compile_scheduler().expect("the parent has a compile pool");
    let end = Instant::now() + Duration::from_secs(20);
    // Six of the eight find both slots held: each must wait, so none may have ended.
    while sched.priority_waiters() < 6 {
        if let Some(i) = calls.iter().position(|c| c.is_finished()) {
            let r = calls.swap_remove(i).join().unwrap();
            panic!("a call ended while both slots were held, {} waiting: {r:?}", sched.priority_waiters());
        }
        assert!(Instant::now() < end, "six asks never waited: {}", sched.priority_waiters());
        std::thread::sleep(Duration::from_millis(10));
    }
    h.flag("go.1");
    h.flag("go.2");
    for (i, c) in calls.into_iter().enumerate() {
        let r = c.join().unwrap();
        assert!(r.is_ok(), "call {i}: {r:?}");
    }
    assert_eq!(h.spawned(), 8, "each cold component was compiled once");
}

fn state_over(exec: Arc<dyn Executor>) -> Arc<AppState> {
    let secret = Some(crate::tests::grants_tests::SECRET.to_vec());
    crate::tests::http_tests::mk_state(exec, secret, Default::default())
}

/// The same seed served in-process, with the same stub child and pool.
fn in_process(seed: &Seed, dir: &Path, cpu: u32) -> (Arc<AppState>, Arc<Scheduler>) {
    let store = Arc::new(FsStore::open(crate::store::fs_store_root(&seed.data())).unwrap());
    let mut exec = WasmtimeExecutor::new_with_compile_cache(store, Some(cache_cfg(&seed.cache()))).expect("executor");
    let child = ChildConfig::new(stub_exe(dir, &host_bin())).memory_mb(PARENT_MEMORY_MB).cpu_seconds(cpu);
    exec.set_compile_mode(CompileMode::Child(child.deadline(Duration::from_secs(120))));
    let sched = Scheduler::new(1, cpu);
    exec.set_compile_scheduler(sched.clone());
    (state_over(Arc::new(exec)), sched)
}

/// One HTTP call of `route` made with the pool's only slot held: the answer, how long an ask was queued for the slot
/// (`None`: never) and how long the call took. `free_once_queued` lets the slot go as soon as an ask waits for it.
async fn held_call(
    st: &Arc<AppState>,
    sched: &Arc<Scheduler>,
    route: &str,
    deadline: Option<Duration>,
    free_once_queued: bool,
) -> (Reply, Option<Duration>, Duration) {
    let mut lease = Some(sched.acquire_lazy(None).await.expect("the free slot"));
    let started = Instant::now();
    let task = {
        let (st, uri) = (st.clone(), format!("/act/{route}"));
        tokio::spawn(
            async move { call(&st, "alice", "POST", &uri, "application/octet-stream", Vec::new(), deadline).await },
        )
    };
    let mut seen: Option<(Instant, Instant)> = None;
    while !task.is_finished() {
        if sched.priority_waiters() > 0 {
            let now = Instant::now();
            seen = Some((seen.map_or(now, |s| s.0), now));
            if free_once_queued {
                lease.take();
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    (task.await.unwrap(), seen.map(|(first, last)| last - first), started.elapsed())
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap()
}

fn a_call_that_gets_no_slot_answers_503_with_retry_after() {
    let (route, bytes) = verb("busy", 920);
    let seed = Seed::new(&[(&route, bytes)]);
    let h = boot_in(&seed, 1, DEFAULT_CPU_SECONDS, tempfile::tempdir().unwrap(), host_bin());
    let sched = h.pe.compile_scheduler().expect("the parent has a compile pool");
    let st = state_over(h.pe.clone());
    let (r, queued, took) = rt().block_on(held_call(&st, &sched, &route, Some(Duration::from_secs(8)), false));
    assert_eq!(r.status, 503, "{}", r.text);
    assert!(r.headers.contains_key("retry-after"), "a busy answer says when to retry: {:?}", r.headers);
    assert!(queued.is_some_and(|q| q >= Duration::from_secs(2)), "it waited for a slot first: {queued:?}");
    assert!(took < Duration::from_secs(8), "answered before the request's deadline: {took:?}");
}

/// A cold leaf composed by a cached root whose tree has six seconds.
fn composed_seed() -> (String, Seed) {
    let tag = crate::tests::grants_tests::uniq("v").replace('-', "");
    let (root, leaf) = (format!("iso{tag}root:run"), format!("iso{tag}leaf:run"));
    let opts = DeployOptions {
        limits: Limits { wall_clock_ms: TREE_WALL_MS, ..Limits::default() },
        grant_compose: true,
        allowed_calls: std::iter::once(leaf.clone()).collect(),
        ..crate::tests::wasi_wall_tests::wait_opts()
    };
    let verbs = [
        (leaf.as_str(), chain_component(0, 1, None, false), deploy_opts()),
        (root.as_str(), chain_component(0, 1, Some(&leaf), false), opts),
    ];
    let seed = Seed::of(&verbs, &[&root]);
    (root, seed)
}

fn a_composed_cold_callee_is_not_held_past_its_trees_deadline() {
    let (root, seed) = composed_seed();
    let rt = rt();
    let waited = |queued: Option<Duration>| {
        queued.is_some_and(|q| q >= Duration::from_millis(1500) && q < Duration::from_millis(TREE_WALL_MS))
    };

    let h = boot_in(&seed, 1, DEFAULT_CPU_SECONDS, tempfile::tempdir().unwrap(), host_bin());
    let sched = h.pe.compile_scheduler().expect("the parent has a compile pool");
    let st = state_over(h.pe.clone());
    let (iso, queued, took) = rt.block_on(held_call(&st, &sched, &root, None, false));
    assert!(waited(queued), "about half of the tree's 6 s, not the worker's 30 s: {queued:?}, {}", iso.text);
    assert!(took < Duration::from_secs(12), "{took:?}");
    assert_eq!(iso.status, 503, "{}", iso.text);

    let dir = tempfile::tempdir().unwrap();
    let (st, sched) = in_process(&seed, dir.path(), DEFAULT_CPU_SECONDS);
    let (inproc, queued, _) = rt.block_on(held_call(&st, &sched, &root, None, false));
    assert!(waited(queued), "in-process: {queued:?}, {}", inproc.text);
    assert_eq!((inproc.status, &inproc.text), (iso.status, &iso.text), "both backends give one answer");
}

fn a_composed_cold_callee_takes_a_slot_that_frees_while_its_tree_has_time() {
    let (root, seed) = composed_seed();
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let (st, sched) = in_process(&seed, dir.path(), DEFAULT_CPU_SECONDS);
    let (r, queued, _) = rt.block_on(held_call(&st, &sched, &root, None, true));
    assert!(queued.is_some(), "in-process: the callee never waited for the slot: {} {}", r.status, r.text);
    assert_eq!(r.status, 200, "in-process: {}", r.text);
    // The leaf is cached now; a second seed gives the isolating host a cold one.
    let (root, seed) = composed_seed();
    let h = boot_in(&seed, 1, DEFAULT_CPU_SECONDS, tempfile::tempdir().unwrap(), host_bin());
    let sched = h.pe.compile_scheduler().expect("the parent has a compile pool");
    let st = state_over(h.pe.clone());
    let (r, queued, _) = rt.block_on(held_call(&st, &sched, &root, None, true));
    assert!(queued.is_some(), "isolated: the callee never waited for the slot: {} {}", r.status, r.text);
    assert_eq!(r.status, 200, "isolated: {}", r.text);
}

/// The queries in a copy of a worker's stdout.
fn queries(stdout: &[u8]) -> Vec<serde_json::Value> {
    let (mut at, mut out) = (0, Vec::new());
    while let Some(head) = stdout.get(at..at + 5) {
        let len = u32::from_be_bytes(head[..4].try_into().unwrap()) as usize;
        let Some(payload) = stdout.get(at + 5..at + 4 + len) else { break };
        if head[4] == crate::frames::FrameType::Query.byte() {
            out.push(serde_json::from_slice(payload).expect("a query is JSON"));
        }
        at += 4 + len;
    }
    out
}

fn a_workers_artifact_question_states_the_time_its_tree_has_left() {
    let (root, seed) = composed_seed();
    let dir = tempfile::tempdir().unwrap();
    let (worker, copy) = (dir.path().join("tee.sh"), dir.path().join("stdout"));
    // `exec` keeps the worker a direct child of the parent, which it checks.
    script(&worker, &format!("#!/bin/bash\nexec {} \"$@\" > >(tee -a {})\n", host_bin().display(), copy.display()));
    let h = boot_in(&seed, 1, DEFAULT_CPU_SECONDS, dir, worker);
    let r = h.invoke(&root);
    assert!(r.is_ok(), "{r:?}");
    let asks = queries(&std::fs::read(&copy).expect("the worker's stdout was copied"));
    let left: Vec<Option<u64>> =
        asks.iter().filter(|q| q["kind"] == "artifact").map(|q| q["left_ms"].as_u64()).collect();
    assert_eq!(left.len(), 2, "the root's ask and the leaf's: {asks:?}");
    assert!(left[0].is_some_and(|ms| ms > 0 && ms <= 30_000), "the root's ask: {asks:?}");
    assert!(left[1].is_some_and(|ms| ms > 0 && ms <= TREE_WALL_MS), "the leaf's, inside its tree: {asks:?}");
}

#[test]
fn compile_iso_first_use_wait_cases() {
    crate::tests::test_support::run_cases!(
        eight_cold_components_called_at_once_all_answer_at_the_defaults,
        a_call_that_gets_no_slot_answers_503_with_retry_after,
        a_composed_cold_callee_is_not_held_past_its_trees_deadline,
        a_composed_cold_callee_takes_a_slot_that_frees_while_its_tree_has_time,
        a_workers_artifact_question_states_the_time_its_tree_has_left,
    );
}
