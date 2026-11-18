//! Under process isolation a worker's compile of a stored component's cache miss runs in the memory-capped compile
//! child, inside the host's one slot pool, which the parent and its workers share through the compile-cache root
//! (ADR-0164 D4).
//!
//! A real `restactd` worker is spawned over a stub compile child. The stub records each spawn (`COUNT`), the request
//! it was sent (`in.<n>`) and its own open descriptors (`fds.<n>`), parks while `gate.<n>` exists and `go.<n>` does
//! not, and then runs the real child. The worker is started through a wrapper script that plays the part of an
//! environment the parent did not scrub: it sets `RESTACT_COMPILE_*` limits the worker would obey if it read them. The
//! parent's resolved limits (512 MiB, 9 s, pool of two) differ from every one of those, so the stub's recorded request
//! shows which source the worker used. Only the parent is given the stub, so a spawn of it also shows the worker ran
//! the binary the parent named.
//!
//! A cell that never sees a child spawned means the worker compiled the bytes itself, which is the gap.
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

use std::collections::BTreeSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use crate::auth::Principal;
use crate::executors::Executor;
use crate::process_exec::ProcessExecutor;
use crate::store::FsStore;
use crate::compile_child::{ChildConfig, CompileMode};
use crate::compile_cache::sched::Scheduler;
use crate::compile_cache::CompileCacheConfig;
use crate::tests::compile_deploy_tests::{read_lines, script, wat_unique};
use crate::wasm_exec::{DeployOptions, Limits, VerbKind, WasmtimeExecutor};

const PARENT_MEMORY_MB: u64 = 512;
const PARENT_CPU_SECONDS: u32 = 9;

// ------------------------------------------------------------------------------------------ rig

fn deploy_opts() -> DeployOptions {
    DeployOptions { limits: Limits { wall_clock_ms: 60_000, ..Limits::default() }, ..crate::tests::wasi_wall_tests::wait_opts() }
}

fn cache_cfg(root: &Path) -> CompileCacheConfig {
    let r = root.to_string_lossy().into_owned();
    CompileCacheConfig::resolve(move |k| (k == "RESTACT_COMPILE_CACHE_DIR").then(|| r.clone())).expect("not fatal").expect("a fresh root enables the cache")
}

/// The stub compile child. Its spawn number is claimed with `mkdir`, so concurrent spawns never share one.
fn stub_exe(dir: &Path, real: &Path) -> PathBuf {
    let exe = dir.join("stub.sh");
    let (d, r) = (dir.display(), real.display());
    script(
        &exe,
        &format!(
            r#"#!/bin/sh
ulimit -c 0
d={d}
n=1
while ! mkdir "$d/n.$n" 2>/dev/null; do n=$((n+1)); done
echo s >> "$d/COUNT"
cat > "$d/in.$n"
ls -l /proc/$$/fd > "$d/fds.$n" 2>&1
echo $$ >> "$d/PIDS"
if [ -e "$d/gate.$n" ]; then while [ ! -e "$d/go.$n" ]; do sleep 0.02; done; fi
exec {r} < "$d/in.$n"
"#
        ),
    );
    exe
}

/// The worker executable: the real binary, started with a compile environment of its own. It is never told the
/// stub: a worker spawns the binary the parent named in its hand-over, so every cell that counts a spawn also
/// proves a worker does not compile through its own binary.
fn wrapper_exe(dir: &Path, real: &Path, extra_env: &str) -> PathBuf {
    let exe = dir.join("worker.sh");
    script(
        &exe,
        &format!(
            "#!/bin/sh\nexport RESTACT_COMPILE_MAX_MEMORY_MB=256 RESTACT_COMPILE_CPU_SECONDS=7 RESTACT_COMPILE_CONCURRENCY=3 RESTACT_COMPILE_ALLOW_UNENFORCED=1 {extra_env}\nexec {r} \"$@\"\n",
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
}

impl Seed {
    fn new(verbs: &[(&str, Vec<u8>)]) -> Seed {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let cache = tmp.path().join("cc");
        {
            let store = Arc::new(FsStore::open(crate::store::fs_store_root(&data)).unwrap());
            let exec = WasmtimeExecutor::new_with_compile_cache(store, Some(cache_cfg(&cache))).expect("seed executor");
            for (route, bytes) in verbs {
                exec.deploy(route, bytes, deploy_opts()).unwrap_or_else(|e| panic!("seed deploy {route}: {e:?}"));
            }
        }
        for (_, bytes) in verbs {
            evict(&cache, bytes);
        }
        Seed { tmp, routes: verbs.iter().map(|(r, _)| (*r).to_string()).collect() }
    }

    fn data(&self) -> PathBuf {
        self.tmp.path().join("data")
    }

    fn cache(&self) -> PathBuf {
        self.tmp.path().join("cc")
    }
}

/// An isolation parent over a seed, whose workers compile through `stub`.
struct Host {
    pe: Arc<ProcessExecutor>,
    /// Where the stub records.
    dir: tempfile::TempDir,
    cache: PathBuf,
}

/// `pool` slots; `wrap` starts the workers through the wrapper script that sets their own compile environment.
fn boot(seed: &Seed, pool: usize, wrap: bool) -> Host {
    boot_with_env(seed, pool, wrap, "")
}

/// `boot`, with `extra_env` (`NAME=value ...`) added to the wrapper's exports, so it reaches every worker.
fn boot_with_env(seed: &Seed, pool: usize, wrap: bool, extra_env: &str) -> Host {
    let dir = tempfile::tempdir().unwrap();
    let real = host_bin();
    let stub = stub_exe(dir.path(), &real);
    let store = Arc::new(FsStore::open(crate::store::fs_store_root(&seed.data())).unwrap());
    let mut inner = WasmtimeExecutor::new_with_compile_cache(store, Some(cache_cfg(&seed.cache()))).expect("executor");
    inner.set_compile_mode(CompileMode::Child(
        ChildConfig::new(stub.clone()).memory_mb(PARENT_MEMORY_MB).cpu_seconds(PARENT_CPU_SECONDS).deadline(Duration::from_secs(120)),
    ));
    inner.set_compile_scheduler(Scheduler::new(pool, PARENT_CPU_SECONDS));
    let mut pe = ProcessExecutor::new(inner, Some(seed.data().to_string_lossy().into_owned())).expect("isolation parent");
    pe.set_confinement(None);
    pe.set_exe(if wrap { wrapper_exe(dir.path(), &real, extra_env) } else { real });
    Host { pe: Arc::new(pe), dir, cache: seed.cache() }
}

impl Host {
    fn spawned(&self) -> usize {
        read_lines(&self.dir.path().join("COUNT"))
    }

    fn flag(&self, name: &str) {
        std::fs::write(self.dir.path().join(name), b"").unwrap();
    }

    fn request(&self, n: usize) -> Vec<u8> {
        std::fs::read(self.dir.path().join(format!("in.{n}"))).unwrap_or_default()
    }

    fn invoke(&self, route: &str) -> Result<Vec<u8>, crate::wasm_exec::InvokeError> {
        self.pe.invoke(route, Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
    }

    fn start(&self, route: &str) -> std::thread::JoinHandle<Result<Vec<u8>, crate::wasm_exec::InvokeError>> {
        let (pe, route) = (self.pe.clone(), route.to_string());
        std::thread::spawn(move || pe.invoke(&route, Some(VerbKind::Action), &Principal::anonymous(), Vec::new()))
    }

    /// The compile child number `n` was spawned: the cell's proof that the compile left the worker.
    fn child_spawned(&self, n: usize, what: &str) {
        let end = Instant::now() + Duration::from_secs(20);
        while self.spawned() < n {
            assert!(
                Instant::now() < end,
                "{what}: compile child number {n} was never spawned (a worker compiled the stored bytes in its own process)"
            );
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
    assert_eq!(names.len(), 1, "an isolation parent makes one instance directory under {}/slots: {names:?}", root.display());
    names.into_iter().next().unwrap()
}

/// Whether another open file description holds a lock on `path` (a non-blocking exclusive lock is refused).
fn locked(path: &Path) -> bool {
    let f = File::open(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    match rustix::fs::flock(&f, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => false,
        Err(e) => {
            assert_eq!(e, rustix::io::Errno::WOULDBLOCK, "flock {}", path.display());
            true
        }
    }
}

fn is_instance_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn verb(tag: &str, i: usize) -> (String, Vec<u8>) {
    (format!("iso{}{tag}:run", crate::tests::grants_tests::uniq("v").replace('-', "")), wat_unique(i))
}

// ------------------------------------------------------------------------------- the instance

#[test]
fn an_isolation_parents_boot_makes_its_instance_and_holds_it_alive() {
    let (r, b) = verb("a", 101);
    let seed = Seed::new(&[(&r, b)]);
    let _h = boot(&seed, 2, false);
    let id = only_instance(&seed.cache());
    assert!(is_instance_id(&id), "the instance id is 128 random bits in lowercase hex, so no caller text reaches a path: {id}");
    assert_eq!(instances(&seed.cache(), "refused"), BTreeSet::from([id.clone()]), "the marker directory carries the same id");
    let alive = seed.cache().join("slots").join(&id).join("alive");
    assert!(alive.is_file(), "the instance's liveness file: {}", alive.display());
    assert!(locked(&alive), "the parent holds an exclusive lock on its alive file for its whole life");
}

#[test]
fn an_in_process_executor_makes_no_instance_and_an_isolation_parent_does() {
    // The slot files and markers are an isolation mechanism; the in-process scheduler needs none (ADR-0164 D4).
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

#[test]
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
        inner.set_compile_mode(CompileMode::Child(ChildConfig::new(stub.clone()).memory_mb(PARENT_MEMORY_MB).cpu_seconds(PARENT_CPU_SECONDS)));
        inner.set_compile_scheduler(Scheduler::new(1, PARENT_CPU_SECONDS));
        let mut pe = ProcessExecutor::new(inner, Some(data.to_string_lossy().into_owned())).unwrap();
        pe.set_confinement(None);
        pe.set_exe(wrapper_exe(dir.path(), &real, ""));
        Host { pe: Arc::new(pe), dir, cache: cache.clone() }
    };
    let (a, b) = (mk(&data_a), mk(&data_b));
    let ids = instances(&cache, "slots");
    assert_eq!(ids.len(), 2, "each parent has its own instance directory: {ids:?}");
    assert_eq!(ids, instances(&cache, "refused"), "and its own marker directory");
    assert!(ids.iter().all(|i| is_instance_id(i) && locked(&cache.join("slots").join(i).join("alive"))), "both are alive: {ids:?}");

    a.flag("gate.1");
    let held = a.start(&ra);
    a.child_spawned(1, "host A's first compile");
    assert!(b.invoke(&rb).is_ok(), "host B's compile ran while host A's one slot was held: B's pool is its own");
    assert_eq!(b.spawned(), 1, "host B compiled in a child of its own");
    a.flag("go.1");
    assert!(held.join().unwrap().is_ok());
}

// --------------------------------------------------------------------------------------- the sweep

/// A hosts's leftovers: `slots/<id>/{alive,compile-0.lock}` and `refused/<id>/<marker>`, with `alive` last touched `age` ago.
fn leftovers(root: &Path, id: &str, age: Duration) -> File {
    let slots = root.join("slots").join(id);
    let refused = root.join("refused").join(id);
    std::fs::create_dir_all(&slots).unwrap();
    std::fs::create_dir_all(&refused).unwrap();
    std::fs::write(slots.join("compile-0.lock"), b"").unwrap();
    std::fs::write(refused.join("00".repeat(32)), b"x").unwrap();
    let alive = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(slots.join("alive")).unwrap();
    alive.set_modified(SystemTime::now() - age).unwrap();
    alive
}

fn whole(root: &Path, id: &str) -> bool {
    root.join("slots").join(id).join("alive").is_file()
        && root.join("slots").join(id).join("compile-0.lock").is_file()
        && root.join("refused").join(id).join("00".repeat(32)).is_file()
}

#[test]
fn a_boot_removes_a_dead_hosts_directories_and_leaves_a_live_or_a_fresh_ones() {
    // Only a host whose owner has exited (its alive lock takes) AND whose alive file is over 60 s old is swept; the
    // age rule covers a host that has opened its alive file but not yet locked it.
    let (r, b) = verb("a", 121);
    let seed = Seed::new(&[(&r, b)]);
    let root = seed.cache();
    let (dead, live, fresh) = ("d".repeat(32), "e".repeat(32), "f".repeat(32));
    let _unlocked_old = leftovers(&root, &dead, Duration::from_secs(120));
    let live_alive = leftovers(&root, &live, Duration::from_secs(120));
    rustix::fs::flock(&live_alive, rustix::fs::FlockOperation::NonBlockingLockExclusive).expect("the test is the live host");
    let _fresh_alive = leftovers(&root, &fresh, Duration::from_secs(5));

    let _h = boot(&seed, 1, false);

    let all = instances(&root, "slots");
    assert!(all.iter().any(|i| is_instance_id(i) && ![&dead, &live, &fresh].contains(&i)), "the booting parent made its own instance: {all:?}");
    assert!(!root.join("slots").join(&dead).exists(), "a dead host's slots directory is removed");
    assert!(!root.join("refused").join(&dead).exists(), "a dead host's marker directory is removed");
    assert!(whole(&root, &live), "a live host's directories are never touched (its alive lock is held)");
    assert!(whole(&root, &fresh), "a host whose alive file is under 60 s old is left alone, locked or not");
}

// --------------------------------------------------------------------------- the workers' compile

#[test]
fn two_workers_on_one_cold_sha_run_one_compile_child_and_both_succeed() {
    // The second worker takes the slot after the first finished and re-checks the cache: a hit, no second child.
    let (r, b) = verb("a", 131);
    let seed = Seed::new(&[(&r, b.clone())]);
    let h = boot(&seed, 1, true);
    h.flag("gate.1");
    let first = h.start(&r);
    h.child_spawned(1, "the first worker's compile");
    let second = h.start(&r);
    h.stays_at(1, 700, "the second worker waits for the slot instead of compiling beside the first");
    h.flag("go.1");
    assert!(first.join().unwrap().is_ok(), "the first worker's invocation succeeds");
    assert!(second.join().unwrap().is_ok(), "the second worker's invocation succeeds");
    assert_eq!(h.spawned(), 1, "one child compiled the sha for both workers");
    assert!(
        std::fs::read_dir(h.cache.join("v1")).unwrap().flatten().any(|d| d.path().join(format!("{}.cwasm", crate::store::sha256_hex(&b))).is_file()),
        "the child's entry is in the cache"
    );
}

#[test]
fn a_slow_cache_write_by_the_leading_worker_still_leaves_one_compile_child() {
    // The slot may free only once the entry is readable, or the second worker's re-check misses and it compiles again.
    // The elapsed-time assertion proves the delay seam reached the leading worker.
    let (r, b) = verb("a", 132);
    let seed = Seed::new(&[(&r, b)]);
    let h = boot_with_env(&seed, 1, true, "RESTACT_TEST_COMPILE_STORE_DELAY_MS=400");
    h.flag("gate.1");
    let first = h.start(&r);
    h.child_spawned(1, "the first worker's compile");
    let second = h.start(&r);
    h.stays_at(1, 700, "the second worker waits for the slot instead of compiling beside the first");
    let released = Instant::now();
    h.flag("go.1");
    assert!(first.join().unwrap().is_ok(), "the first worker's invocation succeeds");
    assert!(second.join().unwrap().is_ok(), "the second worker's invocation succeeds");
    assert!(released.elapsed() >= Duration::from_millis(400), "the delayed write ran: the store seam did not reach the worker");
    assert_eq!(h.spawned(), 1, "a second child compiled the sha while the first worker's entry was not yet written");
}

#[test]
fn a_compile_child_inherits_no_slot_or_liveness_descriptor() {
    // std opens files close-on-exec; a child that kept the pool's descriptors would hold a slot after its worker died.
    let (r, b) = verb("a", 141);
    let seed = Seed::new(&[(&r, b)]);
    let h = boot(&seed, 1, true);
    assert!(h.invoke(&r).is_ok());
    assert_eq!(h.spawned(), 1, "the worker compiled in a child");
    let fds = std::fs::read_to_string(h.dir.path().join("fds.1")).unwrap();
    assert!(fds.lines().count() >= 3, "the stub listed its descriptors: {fds}");
    assert!(!fds.contains("/slots/") && !fds.contains("alive") && !fds.contains("compile-"), "the child holds no pool descriptor:\n{fds}");
}

#[test]
fn a_slot_file_held_by_the_parent_blocks_a_workers_compile_and_a_workers_compile_holds_it() {
    // The workers poll the same lock files the parent's scheduler takes (ADR-0164 D4). The test stands in for the
    // parent's holder with a lock of its own on the file a worker needs.
    let (ra, ba) = verb("a", 151);
    let (rb, bb) = verb("b", 152);
    let seed = Seed::new(&[(&ra, ba), (&rb, bb)]);
    let h = boot(&seed, 1, true);
    let id = only_instance(&h.cache);
    let slot = h.cache.join("slots").join(&id).join("compile-0.lock");

    // A worker's compile holds the slot file for as long as its child runs.
    h.flag("gate.1");
    let first = h.start(&ra);
    h.child_spawned(1, "the worker's compile");
    assert!(slot.is_file(), "the pool's one slot is {}", slot.display());
    assert!(locked(&slot), "the worker holds the slot file while its child compiles");
    h.flag("go.1");
    assert!(first.join().unwrap().is_ok());
    let end = Instant::now() + Duration::from_secs(5);
    while locked(&slot) {
        assert!(Instant::now() < end, "the slot file is released when the compile ends");
        std::thread::sleep(Duration::from_millis(10));
    }

    // A slot held from outside blocks the next worker until it is freed.
    let holder = File::open(&slot).unwrap();
    rustix::fs::flock(&holder, rustix::fs::FlockOperation::NonBlockingLockExclusive).expect("the slot is free");
    let second = h.start(&rb);
    h.stays_at(1, 800, "a worker compiled while the parent's holder had the only slot");
    drop(holder);
    assert!(second.join().unwrap().is_ok(), "the worker proceeds once the slot is freed");
    assert_eq!(h.spawned(), 2);
}

#[test]
fn a_worker_compiles_under_the_limits_and_pool_it_was_handed_not_its_own_environment() {
    // The worker's own RESTACT_COMPILE_* (256 MiB, 7 s, a pool of 3, the unenforced override) is what an attacker who
    // controls the worker's environment would set; only the parent's resolved values count (ADR-0164 D5).
    let vs: Vec<(String, Vec<u8>)> = (0..4).map(|i| verb("p", 160 + i)).collect();
    let seed = Seed::new(&vs.iter().map(|(r, b)| (r.as_str(), b.clone())).collect::<Vec<_>>());
    let h = boot(&seed, 2, true);

    assert!(h.invoke(&vs[0].0).is_ok());
    h.child_spawned(1, "the first worker's compile");
    let req = h.request(1);
    assert_eq!(&req[..6], b"RACC2\n", "the stub got a compile request");
    // The harness's workers are told to skip confinement, so their child must carry Off, not the in-process default.
    assert_eq!(req[72], crate::compile_child::ChildDomain::Off.byte(), "the worker's child takes the worker's confinement");
    let mem = u64::from_le_bytes(req[7..15].try_into().unwrap());
    let cpu = u32::from_le_bytes(req[15..19].try_into().unwrap());
    assert_eq!(mem, PARENT_MEMORY_MB << 20, "the child's memory ceiling is the parent's 512 MiB, not the worker's environment's 256");
    assert_eq!(cpu, PARENT_CPU_SECONDS, "the child's CPU limit is the parent's 9 s, not the worker's environment's 7");

    // A pool of two: the third concurrent compile waits, though the worker's environment names three.
    h.flag("gate.2");
    h.flag("gate.3");
    let running: Vec<_> = vs[1..].iter().map(|(r, _)| h.start(r)).collect();
    h.child_spawned(3, "two concurrent compiles");
    h.stays_at(3, 900, "a third compile started: the worker used its own pool size, not the one it was handed");
    let id = only_instance(&h.cache);
    let files: BTreeSet<String> = std::fs::read_dir(h.cache.join("slots").join(&id))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("compile-"))
        .collect();
    assert_eq!(files, BTreeSet::from(["compile-0.lock".to_string(), "compile-1.lock".to_string()]), "a pool of two has two slot files");
    h.flag("go.2");
    h.flag("go.3");
    for t in running {
        assert!(t.join().unwrap().is_ok());
    }
    assert_eq!(h.spawned(), 4);
}

#[test]
fn a_workers_lazy_compile_ends_at_the_request_deadline_the_parent_handed_it() {
    // The worker's compile child parks; without the carried deadline the worker waits for the child's own backstop
    // (2 x 9 s + 1 s here) instead of the request's 3 s, and answers as a deadline does (ADR-0164 D4, D6).
    // 3 s, not less: a cold worker can take most of 1.5 s to start, and a deadline that ends before the worker
    // reaches its compile spawns no child to observe.
    let (r, b) = verb("a", 171);
    let seed = Seed::new(&[(&r, b)]);
    let h = boot(&seed, 1, true);
    h.flag("gate.1");
    let t = Instant::now();
    let out = crate::wasm_exec::with_request_deadline(Some(Instant::now() + Duration::from_millis(3000)), || h.invoke(&r));
    let took = t.elapsed();
    h.flag("go.1");
    h.child_spawned(1, "the worker's compile");
    assert!(took < Duration::from_secs(6), "the compile ran past the request deadline: {took:?}");
    let timed_out = match &out {
        Err(crate::wasm_exec::InvokeError::Timeout) => true,
        Err(crate::wasm_exec::InvokeError::Remote { status, .. }) => *status == 504,
        _ => false,
    };
    assert!(timed_out, "a lazy compile cut at the deadline answers as a deadline does (504): {out:?}");
}

/// A hand-over the worker cannot install (no valid instance) is refused: no response succeeds, and no compile child runs,
/// because compiling in the worker's own process would skip the memory cap (ADR-0164 D4).
#[test]
fn a_worker_handed_a_compile_it_cannot_install_refuses_the_request() {
    use std::io::Read;
    let (r, b) = verb("a", 173);
    let seed = Seed::new(&[(&r, b)]);
    let h = boot(&seed, 1, false);
    for instance in [serde_json::Value::Null, serde_json::json!("not-an-id")] {
        let req = serde_json::json!({
            "root": r, "input_b64": "", "principal": null, "required": null,
            "compile_cache_root": seed.cache().to_string_lossy(),
            "compile_cache_key_b64": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            "compile": {"exe": "/nonexistent", "memory_mb": 512, "cpu_seconds": 9, "artifact_cap": 1048576, "slots": 1, "instance": instance},
        });
        let mut cmd = h.pe.worker_command();
        cmd.env("RESTACT_DATA_DIR", seed.data()).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
        let mut child = cmd.spawn().expect("spawn worker");
        let mut stdin = child.stdin.take().unwrap();
        crate::frames::write_frame(&mut stdin, crate::frames::FrameType::Request, req.to_string().as_bytes()).unwrap();
        drop(stdin);
        let mut out = Vec::new();
        child.stdout.take().unwrap().read_to_end(&mut out).unwrap();
        let _ = child.wait();
        let ok = crate::frames::read_frame(&mut &out[..], |_| usize::MAX)
            .ok()
            .and_then(|f| serde_json::from_slice::<crate::process_exec::WireResponse>(&f.payload).ok())
            .map(|w| w.ok)
            .unwrap_or(false);
        assert!(!ok, "a worker whose compile hand-over names instance {instance} must not run the request");
        assert_eq!(h.spawned(), 0, "and it never compiles in a child it was not given");
    }
}

#[test]
fn a_workers_lazy_compile_ends_at_the_workers_own_deadline_with_no_request_deadline() {
    // No request deadline reaches the worker, so only its own deadline (the parent's kill time less a margin) can cut
    // the parked compile: a worker that outwaits it is killed by the parent and the outcome is unknown (ADR-0164 D4, D6).
    let (r, b) = verb("a", 172);
    let seed = Seed::new(&[(&r, b)]);
    let mut h = boot(&seed, 1, true);
    Arc::get_mut(&mut h.pe).unwrap().set_worker_timeout_ms(4000);
    h.flag("gate.1");
    let (out, unknown) = crate::worker::run_in_request_context(|| h.invoke(&r));
    h.flag("go.1");
    h.child_spawned(1, "the worker's compile");
    assert!(!unknown, "the worker cut the compile as a deadline itself; a parent kill marks the outcome unknown: {out:?}");
    let timed_out = match &out {
        Err(crate::wasm_exec::InvokeError::Timeout) => true,
        Err(crate::wasm_exec::InvokeError::Remote { status, .. }) => *status == 504,
        _ => false,
    };
    assert!(timed_out, "a lazy compile cut at the worker's deadline answers as a deadline does (504): {out:?}");
}
