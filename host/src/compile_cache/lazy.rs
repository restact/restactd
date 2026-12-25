//! A stored component's first use compiles in the compile child, once per sha (ADR-0164 D3, D4).
//!
//! The executor calls [`Flights::join`] with no lock held: one caller per sha leads and compiles through
//! [`LazyCompiler`], the rest wait for it: up to their give-up time while it waits for a compile slot, else up to
//! their deadline. Only outcomes that are true of the bytes pass
//! to followers; a leader that ended busy, on its deadline or in a crash hands over nothing and one follower
//! takes the lead.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use wasmtime::component::Component;
use wasmtime::Engine;

use super::sched::{Joined, LazyNegativeCache, Lease, Remembered, Run, Scheduler};
use super::{CompileCache, PendingEntry};
use crate::compile_child::{ChildConfig, Class, CompileFailure, Refusal};
use crate::sync::LockExt;
use crate::wasm_exec::component_charge::{Census, CensusPolicy};

/// The detail a refused or memory-capped stored component answers with.
pub(crate) const STORED_DETAIL: &str = "the stored component could not be compiled within this host's compile limits";
const BUSY_DETAIL: &str = "the host is busy compiling; retry later";

/// A lazy compile that produced no component.
#[derive(Debug, Clone)]
pub(crate) struct LazyFailure {
    pub class: Class,
    pub detail: String,
    /// Seconds a retry should wait (503 only).
    pub retry_after: u64,
    /// Refused for its compiled form's charge, not for a compile limit (ADR-0168): the invoker is answered as an
    /// in-process load answers, and the refusal is remembered by the executor, not by the lazy negative cache.
    pub charge: bool,
}

impl LazyFailure {
    pub(crate) fn charged(detail: String) -> Self {
        LazyFailure { class: Class::Refused, detail, retry_after: 0, charge: true }
    }

    pub(crate) fn busy() -> Self {
        LazyFailure { class: Class::Busy, detail: BUSY_DETAIL.to_string(), retry_after: 1, charge: false }
    }

    /// The outcomes that describe the bytes and the limits, not this caller's moment.
    fn shareable(&self) -> bool {
        matches!(self.class, Class::Refused | Class::Memory | Class::Cpu)
    }
}

pub(crate) fn class_name(c: Class) -> &'static str {
    match c {
        Class::Ok => "ok",
        Class::Refused => "refused",
        Class::Memory => "memory",
        Class::Cpu => "cpu",
        Class::Deadline => "deadline",
        Class::Busy => "busy",
        Class::OomKilled => "oom-killed",
        Class::Crash => "crash",
    }
}

/// The inverse of [`class_name`], for a parent's `failed` answer.
pub(crate) fn class_of(name: &str) -> Option<Class> {
    Some(match name {
        "ok" => Class::Ok,
        "refused" => Class::Refused,
        "memory" => Class::Memory,
        "cpu" => Class::Cpu,
        "deadline" => Class::Deadline,
        "busy" => Class::Busy,
        "oom-killed" => Class::OomKilled,
        "crash" => Class::Crash,
        _ => return None,
    })
}

fn cpu_detail(cpu_s: u32) -> String {
    format!("compiling the component needs more CPU time than this host allows (RESTACT_COMPILE_CPU_SECONDS = {cpu_s})")
}

/// Why a stored component's bytes could not be had for a compile: the store's error, or `None` for a blob that is
/// absent or is other bytes. Shared whole, so every waiter can still tell a damaged blob from a failing store.
pub(crate) type ReadFault = Option<Arc<io::Error>>;

/// What the store returned for the component named `digest`, checked against it.
pub(crate) fn verified(read: io::Result<Option<Vec<u8>>>, digest: &[u8; 32]) -> Result<Vec<u8>, ReadFault> {
    let bytes = read.map_err(|e| Some(Arc::new(e)))?;
    bytes.filter(|b| Sha256::digest(b).as_slice() == digest).ok_or(None)
}

/// Why a first use has no component.
pub(crate) enum Unbuilt<E> {
    Failed(LazyFailure),
    /// After a wait for the slot the component could not be read again, or other bytes came back (`None`).
    Gone(Option<E>),
}

/// A compiled component, its census, the disk entry a child produced (unwritten), whether a disk entry was
/// opened and nothing compiled, and the compile slot. The caller holds the slot until the entry is stored: freed
/// earlier, a caller waiting on it misses the entry and compiles the sha again.
pub(crate) type Built = (Component, Census, Option<PendingEntry>, bool, Option<Lease>);

/// What [`LazyCompiler::compile_reload`] came to.
pub(crate) enum Reloaded {
    Built(Box<Built>),
    Failed(LazyFailure),
    /// What the shared run came to, another waiter's or this caller's own (its entry was already there, or the
    /// component could not be read).
    Shared(Shared),
}

/// What a compile needs besides the bytes, once the disk entry is known to be missing.
pub(crate) struct Probe {
    digest: [u8; 32],
    hex: String,
    entry_path: Option<std::path::PathBuf>,
    seen: super::Seen,
}

pub(crate) enum Prepared {
    Opened(Built),
    Compile(Probe),
}

/// Where a host remembers refusals of stored components: in its own memory.
#[derive(Clone)]
pub(crate) struct Negative(pub(crate) Arc<Mutex<LazyNegativeCache>>);

impl Negative {
    fn get(&self, tuple: [u8; 32]) -> Option<Remembered> {
        self.0.lock_safe().get(tuple, Instant::now())
    }

    fn record_ok(&self, tuple: [u8; 32]) {
        self.0.lock_safe().record_ok(tuple);
    }

    /// Note a refusal and return what is now remembered for the tuple.
    fn record(&self, tuple: [u8; 32], class: Class) -> Option<Remembered> {
        let mut neg = self.0.lock_safe();
        let now = Instant::now();
        neg.record(tuple, class, now);
        neg.get(tuple, now)
    }
}

/// Everything a lazy compile needs, shared by every caller of one executor.
#[derive(Clone)]
pub(crate) struct LazyCompiler {
    pub(crate) cfg: ChildConfig,
    /// The charge ceiling a first use is held to, as every other compile and cache open is (ADR-0168).
    pub(crate) policy: CensusPolicy,
    pub(crate) engine: Engine,
    pub(crate) cache: Option<Arc<CompileCache>>,
    pub(crate) sched: Arc<Scheduler>,
    pub(crate) negative: Negative,
    #[cfg(test)]
    pub(crate) seams: Option<Arc<super::TestSeams>>,
}

/// Runs `fut` from a blocking thread. A thread with no runtime gets a private one; a multi-thread runtime's thread
/// (a worker, or the one inside `Runtime::block_on`) waits under `block_in_place` (tokio 1.54 allows it in both).
/// Any other runtime has no thread to spare for `fut`, so it gets `None`, as does a runtime that cannot be built.
/// That refuses a `spawn_blocking` thread of a current-thread runtime too; nothing calls it from one.
fn block_on<F: std::future::Future>(fut: F) -> Option<F::Output> {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current() {
        Ok(h) if h.runtime_flavor() == RuntimeFlavor::MultiThread => {
            Some(tokio::task::block_in_place(|| h.block_on(fut)))
        }
        Ok(_) => None,
        Err(_) => tokio::runtime::Builder::new_current_thread().enable_time().build().ok().map(|rt| rt.block_on(fut)),
    }
}

impl LazyCompiler {
    /// The negative-cache tuple: the bytes, the limits and engine they were judged under, and the origin.
    fn tuple(&self, digest: &[u8; 32]) -> [u8; 32] {
        let (mem, cpu, cap) = self.cfg.limits();
        let mut h = Sha256::new();
        h.update(digest);
        h.update(mem.to_le_bytes());
        h.update(cpu.to_le_bytes());
        h.update(cap.to_le_bytes());
        h.update(0u64.to_le_bytes());
        match &self.cache {
            Some(c) => h.update(c.fp.as_bytes()),
            None => h.update(restact_cwasm::Fingerprint::of(&self.engine).as_bytes()),
        }
        h.update(b"lazy");
        h.finalize().into()
    }

    /// The refusal this host remembers for the bytes with this digest, if any. Asked before the blob is read, so
    /// a remembered refusal costs no store read and no hashing.
    pub(crate) fn remembered(&self, digest: &[u8; 32]) -> Option<LazyFailure> {
        let (_, cpu_s, _) = self.cfg.limits();
        let r = self.negative.get(self.tuple(digest))?;
        let detail = if r.class == Class::Cpu { cpu_detail(cpu_s) } else { STORED_DETAIL.to_string() };
        Some(LazyFailure { class: r.class, detail, retry_after: r.retry_after, charge: false })
    }

    /// The cheap steps of a compile: a verified cache entry opens, a remembered refusal answers, a spent deadline
    /// ends it. Otherwise what the slot-holding step needs.
    fn prepare(&self, digest: [u8; 32], deadline: Option<Instant>) -> Result<Prepared, LazyFailure> {
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        let mut seen = super::Seen::Miss;
        let mut entry_path = None;
        if let Some(cache) = &self.cache {
            let path = cache.cfg.root.join("v1").join(cache.fp.prefix()).join(format!("{hex}.cwasm"));
            match super::lookup_entry(&self.policy, cache, &self.engine, &digest, &path) {
                Ok((c, census)) => return Ok(Prepared::Opened((c, census, None, true, None))),
                Err(s) => seen = s,
            }
            entry_path = Some(path);
        }
        if let Some(f) = self.remembered(&digest) {
            return Err(f);
        }
        if deadline.is_some_and(|d| d.saturating_duration_since(Instant::now()).is_zero()) {
            return Err(LazyFailure { class: Class::Deadline, detail: String::new(), retry_after: 0, charge: false });
        }
        Ok(Prepared::Compile(Probe { digest, hex, entry_path, seen }))
    }

    /// A first use of `bytes`: a verified cache entry, else a slot in the priority class and a child. A caller that
    /// has to wait for the slot, until `give_up`, drops the bytes and takes them from `reread` after the grant
    /// (ADR-0164 D4). `lead` tells the flight's followers which of the two it is doing. The entry a child produced
    /// comes back unwritten so the caller stores it after dropping its own locks, then drops the returned lease.
    /// The flag is true when a disk entry was opened and nothing compiled.
    pub(crate) fn compile_first<E>(
        &self,
        bytes: Vec<u8>,
        deadline: Option<Instant>,
        give_up: Instant,
        lead: Option<&Lead>,
        reread: impl FnOnce() -> Result<Vec<u8>, E>,
    ) -> Result<Built, Unbuilt<E>> {
        let mut probe = match self.prepare(Sha256::digest(&bytes).into(), deadline).map_err(Unbuilt::Failed)? {
            Prepared::Opened(b) => return Ok(b),
            Prepared::Compile(p) => p,
        };
        let started = Instant::now();
        let (lease, held) = match self.sched.try_lazy() {
            Some(lease) => (lease, Some(bytes)),
            None => {
                let len = bytes.len();
                drop(bytes);
                let wait = give_up.saturating_duration_since(Instant::now());
                let lease = if wait.is_zero() {
                    None
                } else {
                    if let Some(l) = lead {
                        l.queued();
                    }
                    block_on(self.sched.acquire_first_use(wait)).flatten()
                };
                let Some(lease) = lease else {
                    return Err(Unbuilt::Failed(self.no_slot(&probe, Some(len), started, deadline)));
                };
                (lease, None)
            }
        };
        if let Some(l) = lead {
            l.compiling();
        }
        let bytes = match held {
            Some(bytes) => bytes,
            None => {
                let bytes = reread().map_err(|e| Unbuilt::Gone(Some(e)))?;
                // The compile is for the digest probed above: other bytes must not be stored under it.
                if Sha256::digest(&bytes).as_slice() != probe.digest {
                    return Err(Unbuilt::Gone(None));
                }
                bytes
            }
        };
        if let Some(b) = self.look_again(&mut probe) {
            return Ok(b);
        }
        self.compile_under(probe, &bytes, deadline, lease, started).map_err(Unbuilt::Failed)
    }

    /// [`Self::compile_first`] for a caller that holds the bytes throughout.
    #[cfg(test)]
    pub(crate) fn compile(&self, bytes: &[u8], deadline: Option<Instant>) -> Result<Built, LazyFailure> {
        let (give_up, reread) = (self.sched.give_up(deadline), || Ok::<_, LazyFailure>(bytes.to_vec()));
        self.compile_first(bytes.to_vec(), deadline, give_up, None, reread).map_err(|e| match e {
            Unbuilt::Failed(f) | Unbuilt::Gone(Some(f)) => f,
            Unbuilt::Gone(None) => LazyFailure::busy(),
        })
    }

    /// A reload's disk open alone (ADR-0168 D6). It needs only the digest: a verified entry answers without the
    /// stored component.
    pub(crate) fn open_reload(&self, digest: &[u8; 32], deadline: Option<Instant>) -> Result<Prepared, LazyFailure> {
        self.prepare(*digest, deadline)
    }

    /// A reload that [`Self::open_reload`] found no entry for: the compile is the shared ring item for the sha, run
    /// in `key`'s turn. Only the waiter that runs it calls `load`, once it has the slot, so the others hold no bytes;
    /// a read that fails is every waiter's answer. The run, when this caller had it, comes back to be finished once
    /// the entry is cached.
    pub(crate) fn compile_reload(
        &self,
        mut probe: Probe,
        deadline: Option<Instant>,
        key: &str,
        cached: &dyn Fn() -> bool,
        load: &dyn Fn() -> io::Result<Option<Vec<u8>>>,
    ) -> (Reloaded, Option<Run>) {
        let started = Instant::now();
        match block_on(self.sched.join_reload(&probe.hex, key, deadline)) {
            Some(Joined::Run(lease, run)) => {
                // The lease drops first when a read panics: it wakes nobody itself, and the end of the run does.
                let (run, lease) = (run, lease);
                // A run that ended while this caller classified or queued has built it.
                if cached() {
                    drop(lease);
                    return (Reloaded::Shared(Shared::Built), Some(run));
                }
                if let Some(b) = self.look_again(&mut probe) {
                    drop(lease);
                    return (Reloaded::Built(Box::new(b)), Some(run));
                }
                let out = match verified(load(), &probe.digest) {
                    Ok(bytes) => match self.compile_under(probe, &bytes, deadline, lease, started) {
                        Ok(b) => Reloaded::Built(Box::new(b)),
                        Err(f) => Reloaded::Failed(f),
                    },
                    Err(fault) => {
                        drop(lease);
                        Reloaded::Shared(Shared::Unread(fault))
                    }
                };
                (out, Some(run))
            }
            Some(Joined::Shared(s)) => (Reloaded::Shared(s), None),
            Some(Joined::Busy) | None => (Reloaded::Failed(self.no_slot(&probe, None, started, deadline)), None),
        }
    }

    /// No slot in time: the request's deadline if it has passed, else busy.
    fn no_slot(&self, probe: &Probe, bytes: Option<usize>, started: Instant, deadline: Option<Instant>) -> LazyFailure {
        self.log(Class::Busy, &probe.hex, bytes, started, None);
        if deadline.is_some_and(|d| d.saturating_duration_since(Instant::now()).is_zero()) {
            LazyFailure { class: Class::Deadline, detail: String::new(), retry_after: 0, charge: false }
        } else {
            LazyFailure::busy()
        }
    }

    /// The disk entry once more, under the slot: a deploy or another request may have stored it during the wait.
    fn look_again(&self, probe: &mut Probe) -> Option<Built> {
        let (path, cache) = (probe.entry_path.as_ref()?, self.cache.as_ref()?);
        match super::lookup_entry(&self.policy, cache, &self.engine, &probe.digest, path) {
            Ok((c, census)) => Some((c, census, None, true, None)),
            Err(s) => {
                probe.seen = s;
                None
            }
        }
    }

    /// The compile itself, under the slot `lease`, after [`Self::look_again`] found nothing.
    fn compile_under(
        &self,
        probe: Probe,
        bytes: &[u8],
        deadline: Option<Instant>,
        lease: Lease,
        started: Instant,
    ) -> Result<Built, LazyFailure> {
        let Probe { digest, hex, entry_path, seen } = probe;
        let tuple = self.tuple(&digest);
        let left = |d: Instant| d.saturating_duration_since(Instant::now());
        let mut opts = self.cfg.drive_options();
        if let Some(d) = deadline {
            opts.deadline = opts.deadline.min(left(d));
        }
        // A test parks the compile with its child spawned and its request unsent (debug builds only).
        opts.on_spawn = Some(Box::new(super::deploy_handoff_pause));
        #[cfg(test)]
        {
            opts.seams = self.seams.clone();
        }
        let fp_owned;
        let fp = match &self.cache {
            Some(c) => &c.fp,
            None => {
                fp_owned = restact_cwasm::Fingerprint::of(&self.engine);
                &fp_owned
            }
        };
        let mut pending = None;
        let cache_entry =
            self.cache.as_ref().zip(entry_path.as_ref()).map(|(c, p)| (&**c, p.as_path(), hex.as_str(), seen));
        let out = super::child_compile(
            &self.policy,
            &self.cfg,
            cache_entry,
            fp,
            &self.engine,
            &digest,
            bytes,
            opts,
            None,
            Some(&mut pending),
        );
        match out {
            Ok((c, census)) => {
                self.negative.record_ok(tuple);
                // The caller holds the lease past the entry write, so a follower's lookup finds the entry.
                Ok((c, census, pending, false, Some(lease)))
            }
            // A charge refusal is the ceiling's verdict on the compiled form, not a compile limit: the executor
            // remembers it under the ceiling-keyed tuple, so it stays out of the limit-keyed cache.
            Err(f) if f.reason == Some(Refusal::Charge) => {
                // The charge line is this refusal's one line, as a deploy's is; the child's measured charge is
                // still on `f` here and the `LazyFailure` below drops it.
                super::log_charge_refusal("load", self.policy.ceiling, || hex.clone(), &f);
                Err(LazyFailure { class: f.class, detail: f.detail, retry_after: 0, charge: true })
            }
            Err(f) => {
                let remembered = self.negative.record(tuple, f.class);
                self.log(f.class, &hex, Some(bytes.len()), started, f.status.as_deref());
                let mut failure = self.failure_of(f);
                // The refusal that creates a stored entry tells the caller how long it will last.
                if let (Class::Cpu, Some(r)) = (failure.class, remembered) {
                    failure.retry_after = r.retry_after;
                }
                Err(failure)
            }
        }
    }

    fn failure_of(&self, f: CompileFailure) -> LazyFailure {
        let (_, cpu_s, _) = self.cfg.limits();
        match f.class {
            Class::Refused | Class::Memory => {
                LazyFailure { class: f.class, detail: STORED_DETAIL.to_string(), retry_after: 0, charge: false }
            }
            Class::Cpu => LazyFailure { class: Class::Cpu, detail: cpu_detail(cpu_s), retry_after: 1, charge: false },
            Class::Busy | Class::OomKilled => {
                LazyFailure { class: f.class, detail: BUSY_DETAIL.to_string(), retry_after: 1, charge: false }
            }
            Class::Deadline => {
                LazyFailure { class: Class::Deadline, detail: String::new(), retry_after: 0, charge: false }
            }
            _ => LazyFailure { class: f.class, detail: f.detail, retry_after: 0, charge: false },
        }
    }

    /// One warn line per outcome other than ok: no subject, route, stderr or engine text. `status` is the
    /// child's own `sig:N` or `exit:N`. `bytes` is unknown to a reload that never got its turn.
    fn log(&self, class: Class, hex: &str, bytes: Option<usize>, started: Instant, status: Option<&str>) {
        let (mem, cpu, _) = self.cfg.limits();
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_WASM,
            "compile refused: class={} origin=lazy sha256={} bytes={} limit_mb={mem} cpu_s={cpu} elapsed_ms={} status={}",
            class_name(class),
            &hex[..12],
            bytes.map_or("unknown".to_string(), |n| n.to_string()),
            started.elapsed().as_millis(),
            status.unwrap_or("none")
        );
    }
}

// ---------------------------------------------------------------------------------- single-flight

/// What a leader hands its followers.
#[derive(Clone)]
pub(crate) enum Shared {
    /// The pre-instantiation is in the executor's cache.
    Built,
    /// The component does not link; the message names the import.
    Link(String),
    Failed(LazyFailure),
    /// The waiter that ran the reload could not read the stored component. True of the store at that moment, so it
    /// answers the callers waiting on that run and is never remembered.
    Unread(ReadFault),
}

/// Where a flight's leader is.
enum State {
    /// Reading and probing.
    Opening,
    /// Waiting for a compile slot.
    Queued,
    Compiling,
    Done(Option<Shared>),
}

struct Flight {
    state: Mutex<State>,
    cv: Condvar,
}

/// The in-flight lazy compiles, by sha.
#[derive(Default)]
pub(crate) struct Flights {
    map: Mutex<HashMap<String, Arc<Flight>>>,
}

pub(crate) enum Role {
    Leader(Lead),
    /// The leader's shared outcome; `None` means it shared nothing and the caller should join again.
    Follower(Option<Shared>),
    /// The caller's own deadline ran out while it waited.
    TimedOut,
    /// The caller's give-up time passed with the leader still waiting for a slot.
    Busy,
}

/// The leader's duty to finish the flight; dropping it unfinished shares nothing, so a panic cannot strand followers.
pub(crate) struct Lead {
    flights: Arc<Flights>,
    sha: String,
    flight: Arc<Flight>,
    done: bool,
}

impl Lead {
    /// The leader waits for a compile slot.
    pub(crate) fn queued(&self) {
        self.enter(State::Queued);
    }

    /// The leader has its slot.
    pub(crate) fn compiling(&self) {
        self.enter(State::Compiling);
    }

    fn enter(&self, state: State) {
        *self.flight.state.lock_safe() = state;
        self.flight.cv.notify_all();
    }

    pub(crate) fn finish(mut self, outcome: Option<Shared>) {
        self.end(outcome);
    }

    fn end(&mut self, outcome: Option<Shared>) {
        if self.done {
            return;
        }
        self.done = true;
        // Removed before waking, so a caller that arrives after the outcome starts a flight of its own.
        self.flights.map.lock_safe().remove(&self.sha);
        *self.flight.state.lock_safe() = State::Done(outcome);
        self.flight.cv.notify_all();
    }
}

impl Drop for Lead {
    fn drop(&mut self) {
        self.end(None);
    }
}

impl Shared {
    pub(crate) fn of_failure(f: &LazyFailure) -> Option<Shared> {
        f.shareable().then(|| Shared::Failed(f.clone()))
    }
}

impl Flights {
    /// Lead the compile of `sha`, or wait for its leader until `deadline`; while the leader is queued for a slot,
    /// only until `give_up` (ADR-0164 D4). A follower holds no waiting place.
    pub(crate) fn join(self: &Arc<Self>, sha: &str, deadline: Option<Instant>, give_up: Option<Instant>) -> Role {
        let flight = {
            let mut map = self.map.lock_safe();
            match map.get(sha) {
                Some(f) => f.clone(),
                None => {
                    let flight = Arc::new(Flight { state: Mutex::new(State::Opening), cv: Condvar::new() });
                    map.insert(sha.to_string(), flight.clone());
                    return Role::Leader(Lead { flights: self.clone(), sha: sha.to_string(), flight, done: false });
                }
            }
        };
        let mut st = flight.state.lock_safe();
        loop {
            let until = match &*st {
                State::Done(out) => return Role::Follower(out.clone()),
                State::Queued => give_up.or(deadline),
                State::Opening | State::Compiling => deadline,
            };
            st = match until {
                None => flight.cv.wait(st).unwrap_or_else(|e| e.into_inner()),
                Some(until) => {
                    let now = Instant::now();
                    let left = until.saturating_duration_since(now);
                    if left == Duration::ZERO {
                        return if deadline.is_some_and(|d| d <= now) { Role::TimedOut } else { Role::Busy };
                    }
                    flight.cv.wait_timeout(st, left).unwrap_or_else(|e| e.into_inner()).0
                }
            };
        }
    }
}
