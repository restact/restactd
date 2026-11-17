//! ADR-0164 D4: the compile scheduler. Slots are leases that outlive the request, each principal key
//! queues on its own, keys take turns, and a request that ran no compile is refused for free. Also the
//! deploy negative cache and the request-deadline extension the timeout layer sets.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use super::slots::{SlotFiles, SlotGuard};
use crate::compile_child::Class;
use crate::sync::LockExt;

/// Most deploy compiles one key may have waiting.
pub(crate) const QUEUE_DEPTH: usize = 8;
/// Most deploy compiles waiting host-wide.
pub(crate) const HOST_WAITING: usize = 64;
/// How long a memory refusal is remembered.
const MEMORY_TTL: Duration = Duration::from_secs(600);
/// The negative cache stops growing here; a full one drops its expired entries, then one arbitrary entry.
const NEGATIVE_CAP: usize = 8192;

pub(crate) const BUSY_DETAIL: &str = "the host is busy compiling; retry later";

/// The request's deadline, set by the timeout layer; the deploy reads it to size its wait and its child.
#[derive(Debug, Clone, Copy)]
pub struct RequestDeadline(pub Instant);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionKind {
    /// The key's own queue is full.
    QueueFull,
    /// The host-wide waiting bound is reached.
    HostFull,
    /// No slot before the wait rule's limit.
    NoSlot,
}

/// A request the scheduler turned away. Nothing compiled, so it is free.
#[derive(Debug, Clone)]
pub struct Admission {
    pub kind: AdmissionKind,
    pub detail: String,
}

impl Admission {
    #[cfg(test)]
    pub fn status(&self) -> u16 {
        match self.kind {
            AdmissionKind::QueueFull => 429,
            AdmissionKind::HostFull | AdmissionKind::NoSlot => 503,
        }
    }

    #[cfg(test)]
    pub fn restact_code(&self) -> &'static str {
        match self.kind {
            AdmissionKind::QueueFull => "quota",
            AdmissionKind::HostFull | AdmissionKind::NoSlot => "unavailable",
        }
    }
}

struct Waiter {
    id: u64,
    grant: oneshot::Sender<()>,
}

#[derive(Default)]
struct State {
    running: usize,
    waiting: usize,
    next_id: u64,
    queues: HashMap<String, VecDeque<Waiter>>,
    /// The keys whose queues are not empty, in turn order.
    ring: VecDeque<String>,
    /// The priority class: served before every deploy queue, in arrival order. Not counted in `waiting`.
    priority: VecDeque<Waiter>,
}

pub struct Scheduler {
    slots: usize,
    cpu_seconds: u32,
    state: Mutex<State>,
    /// Under isolation the instance's slot files: a lease also holds one, so the parent and its workers share a pool.
    files: Option<SlotFiles>,
}

/// A slot. Its drop frees the slot and grants the next waiter; whoever owns the compile holds it until the
/// child is reaped and the hand-off is done.
pub struct Lease {
    sched: Arc<Scheduler>,
    /// Dropped after the in-process count is released.
    _file: Option<SlotGuard>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.sched.release();
    }
}

impl Scheduler {
    pub fn new(slots: usize, cpu_seconds: u32) -> Arc<Self> {
        Arc::new(Scheduler { slots: slots.max(1), cpu_seconds, state: Mutex::new(State::default()), files: None })
    }

    /// A scheduler whose every lease also holds one of `files`' slots (isolation).
    pub fn with_slot_files(slots: usize, cpu_seconds: u32, files: SlotFiles) -> Arc<Self> {
        Arc::new(Scheduler { slots: slots.max(1), cpu_seconds, state: Mutex::new(State::default()), files: Some(files) })
    }

    /// Finish a grant: take a slot file within what is left of `wait`, or give the grant back.
    async fn with_file(self: &Arc<Self>, started: Instant, wait: Duration) -> Option<Lease> {
        let lease = Lease { sched: self.clone(), _file: None };
        let Some(files) = &self.files else { return Some(lease) };
        let guard = files.acquire_async(wait.saturating_sub(started.elapsed())).await?;
        let mut lease = lease;
        lease._file = Some(guard);
        Some(lease)
    }

    pub fn slots(&self) -> usize {
        self.slots
    }

    #[cfg(test)]
    pub fn running(&self) -> usize {
        self.state.lock_safe().running
    }

    #[cfg(test)]
    pub fn waiting(&self) -> usize {
        self.state.lock_safe().waiting
    }

    /// Give the next waiters the free slots, one turn per key in ring order. A waiter whose receiver is
    /// gone is skipped; its guard owns the receiver, so this is defensive.
    fn dispatch(st: &mut State, slots: usize) {
        while st.running < slots {
            if let Some(w) = st.priority.pop_front() {
                if w.grant.send(()).is_ok() {
                    st.running += 1;
                }
                continue;
            }
            let Some(key) = st.ring.pop_front() else { return };
            let Some(q) = st.queues.get_mut(&key) else { continue };
            let Some(w) = q.pop_front() else {
                st.queues.remove(&key);
                continue;
            };
            if q.is_empty() {
                st.queues.remove(&key);
            } else {
                st.ring.push_back(key);
            }
            st.waiting -= 1;
            if w.grant.send(()).is_ok() {
                st.running += 1;
            }
        }
    }

    fn release(&self) {
        let mut st = self.state.lock_safe();
        st.running = st.running.saturating_sub(1);
        Self::dispatch(&mut st, self.slots);
    }

    /// Wait for a slot as `key`. `deadline` is the time left to the request's deadline (`None`: no deadline,
    /// so the wait is at most the CPU limit). A free slot with nobody ahead starts at once, whatever the
    /// deadline. Dropping the returned future leaves the queue.
    pub async fn acquire(self: &Arc<Self>, key: &str, deadline: Option<Duration>) -> Result<Lease, Admission> {
        #[cfg(debug_assertions)]
        assert!(!reseed_lease_held(), "a compile site asked the scheduler for its own turn while the reseed held the lease");
        let started = Instant::now();
        let cpu = Duration::from_secs(u64::from(self.cpu_seconds));
        let wait = match deadline {
            Some(d) => d.saturating_sub(cpu),
            None => cpu,
        };
        let queued = {
            let mut st = self.state.lock_safe();
            if st.running < self.slots && st.waiting == 0 && st.priority.is_empty() {
                st.running += 1;
                None
            } else {
                let depth = st.queues.get(key).map_or(0, VecDeque::len);
                if depth >= QUEUE_DEPTH {
                    let detail = if key == "anonymous" {
                        "too many compiles are waiting from anonymous callers, who share one queue on this host"
                    } else {
                        "too many compiles are waiting for this caller"
                    };
                    return Err(Admission { kind: AdmissionKind::QueueFull, detail: detail.to_string() });
                }
                if st.waiting >= HOST_WAITING {
                    return Err(Admission { kind: AdmissionKind::HostFull, detail: BUSY_DETAIL.to_string() });
                }
                let (tx, rx) = oneshot::channel();
                let id = st.next_id;
                st.next_id += 1;
                if depth == 0 {
                    st.ring.push_back(key.to_string());
                }
                st.queues.entry(key.to_string()).or_default().push_back(Waiter { id, grant: tx });
                st.waiting += 1;
                Some((rx, id))
            }
        };
        let busy = || Admission { kind: AdmissionKind::NoSlot, detail: BUSY_DETAIL.to_string() };
        let Some((rx, id)) = queued else {
            return self.with_file(started, wait).await.ok_or_else(busy);
        };
        let mut guard = WaitGuard { sched: self.clone(), key: key.to_string(), id, rx, armed: true, priority: false };
        let granted = match tokio::time::timeout(wait, &mut guard.rx).await {
            Ok(Ok(())) => true,
            // The grant can land as the timer fires.
            _ => matches!(guard.rx.try_recv(), Ok(())),
        };
        if granted {
            guard.armed = false;
            return self.with_file(started, wait).await.ok_or_else(busy);
        }
        drop(guard);
        Err(busy())
    }
}

impl Scheduler {
    /// The longest the priority class waits for a slot: one compile's wall backstop (`2 x CPU limit + 1 s`).
    pub fn backstop(&self) -> Duration {
        Duration::from_secs(2 * u64::from(self.cpu_seconds) + 1)
    }

    /// A slot in the priority class: ahead of every deploy queue, behind nobody but earlier priority waiters,
    /// waiting at most one backstop and past the queue bounds. `None`: no slot in time, nothing was taken.
    pub async fn acquire_priority(self: &Arc<Self>) -> Option<Lease> {
        self.acquire_priority_within(self.backstop()).await
    }

    /// A lazy compile's slot: the priority class, waiting at most what is left of the invocation's deadline
    /// after the compile's own CPU limit, never past one backstop, and with no deadline for the CPU limit, as
    /// a deploy does. A free slot starts at once.
    pub async fn acquire_lazy(self: &Arc<Self>, deadline: Option<Duration>) -> Option<Lease> {
        let cpu = Duration::from_secs(u64::from(self.cpu_seconds));
        let wait = deadline.map_or(cpu, |d| d.saturating_sub(cpu).min(self.backstop()));
        self.acquire_priority_within(wait).await
    }

    async fn acquire_priority_within(self: &Arc<Self>, wait: Duration) -> Option<Lease> {
        #[cfg(debug_assertions)]
        assert!(!reseed_lease_held(), "a compile site asked the scheduler for its own turn while the reseed held the lease");
        let started = Instant::now();
        let queued = {
            let mut st = self.state.lock_safe();
            if st.running < self.slots && st.priority.is_empty() {
                st.running += 1;
                None
            } else {
                let (tx, rx) = oneshot::channel();
                let id = st.next_id;
                st.next_id += 1;
                st.priority.push_back(Waiter { id, grant: tx });
                Some((rx, id))
            }
        };
        let Some((rx, id)) = queued else {
            return self.with_file(started, wait).await;
        };
        let mut guard = WaitGuard { sched: self.clone(), key: String::new(), id, rx, armed: true, priority: true };
        let granted = match tokio::time::timeout(wait, &mut guard.rx).await {
            Ok(Ok(())) => true,
            _ => matches!(guard.rx.try_recv(), Ok(())),
        };
        if granted {
            guard.armed = false;
            return self.with_file(started, wait).await;
        }
        None
    }
}

#[cfg(debug_assertions)]
thread_local! {
    static RESEED_LEASE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(debug_assertions)]
fn reseed_lease_held() -> bool {
    RESEED_LEASE.with(std::cell::Cell::get)
}

/// Marks the current thread as running the reseed under the held lease, so a debug build fails a compile site
/// that asks the scheduler for a turn of its own (it would wait behind the reset's own lease).
pub(crate) struct ReseedLeaseMark;

impl ReseedLeaseMark {
    pub(crate) fn set() -> Self {
        #[cfg(debug_assertions)]
        RESEED_LEASE.with(|c| c.set(true));
        ReseedLeaseMark
    }
}

impl Drop for ReseedLeaseMark {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        RESEED_LEASE.with(|c| c.set(false));
    }
}

/// Removes a waiter whose future ended before it took its lease; a grant already made goes back.
struct WaitGuard {
    sched: Arc<Scheduler>,
    key: String,
    id: u64,
    /// Owned here so it outlives the check in `drop`: a grant sent in the gap before the lock is seen.
    rx: oneshot::Receiver<()>,
    armed: bool,
    /// The waiter is in the priority class, not a key's queue.
    priority: bool,
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        #[cfg(test)]
        run_drop_hook();
        let mut st = self.sched.state.lock_safe();
        let mut found = false;
        if self.priority {
            if let Some(pos) = st.priority.iter().position(|w| w.id == self.id) {
                st.priority.remove(pos);
                return;
            }
        } else if let Some(q) = st.queues.get_mut(&self.key) {
            if let Some(pos) = q.iter().position(|w| w.id == self.id) {
                q.remove(pos);
                found = true;
            }
            if q.is_empty() {
                st.queues.remove(&self.key);
                st.ring.retain(|k| k != &self.key);
            }
        }
        if found {
            st.waiting -= 1;
        } else if self.rx.try_recv().is_ok() {
            // A grant was delivered and never taken: hand the slot on. Otherwise `dispatch` took this
            // waiter off the queue and counted nothing for it; the `try_recv` check is defensive.
            st.running = st.running.saturating_sub(1);
            Scheduler::dispatch(&mut st, self.sched.slots);
        }
    }
}

#[cfg(test)]
thread_local! {
    static DROP_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

/// Test seam: runs once at the start of a waiter's drop, where another thread's release can land.
#[cfg(test)]
fn run_drop_hook() {
    if let Some(h) = DROP_HOOK.with(|c| c.borrow_mut().take()) {
        h();
    }
}

/// Set when the request that owns a compile is gone; the driver kills and reaps its child at its next poll.
pub(crate) struct CancelHandle(pub(crate) Arc<AtomicBool>);

impl CancelHandle {
    pub(crate) fn new() -> Self {
        CancelHandle(Arc::new(AtomicBool::new(false)))
    }

    pub(crate) fn flag(&self) -> Arc<AtomicBool> {
        self.0.clone()
    }
}

impl Drop for CancelHandle {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Bytes the host refused to compile, kept so a repeat answers from memory: a refusal for ever (the same bytes
/// under the same limits refuse again), a memory refusal for ten minutes, a CPU refusal never (it depends on load).
pub struct NegativeCache {
    entries: HashMap<[u8; 32], (Option<Instant>, String)>,
}

impl Default for NegativeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl NegativeCache {
    pub fn new() -> Self {
        NegativeCache { entries: HashMap::new() }
    }

    #[cfg(test)]
    pub fn record(&mut self, tuple: [u8; 32], class: Class, now: Instant) {
        self.record_with(tuple, class, String::new(), now);
    }

    #[cfg(test)]
    pub fn lookup(&mut self, tuple: [u8; 32], now: Instant) -> bool {
        self.get(tuple, now).is_some()
    }

    /// [`Self::record`] with the answer to give a repeat.
    pub(crate) fn record_with(&mut self, tuple: [u8; 32], class: Class, detail: String, now: Instant) {
        let expiry = match class {
            Class::Refused => None,
            Class::Memory => Some(now + MEMORY_TTL),
            _ => return,
        };
        if self.entries.len() >= NEGATIVE_CAP {
            self.entries.retain(|_, (e, _)| e.is_none_or(|t| t > now));
            if self.entries.len() >= NEGATIVE_CAP {
                if let Some(k) = self.entries.keys().next().copied() {
                    self.entries.remove(&k);
                }
            }
        }
        self.entries.insert(tuple, (expiry, detail));
    }

    /// The stored answer for `tuple`, if it is still remembered.
    pub(crate) fn get(&mut self, tuple: [u8; 32], now: Instant) -> Option<String> {
        match self.entries.get(&tuple) {
            Some((Some(t), _)) if *t <= now => {
                self.entries.remove(&tuple);
                None
            }
            Some((_, d)) => Some(d.clone()),
            None => None,
        }
    }
}

/// How long a lazy refused or memory refusal is remembered.
const LAZY_TTL: Duration = Duration::from_secs(600);
/// How long a repeated CPU refusal is remembered; CPU depends on load, so it is short.
const LAZY_CPU_TTL: Duration = Duration::from_secs(60);
/// Entries kept per cache (ADR-0164 D4); a deploy flood cannot churn these out, they are separate.
const LAZY_CAP: usize = 512;

/// What a remembered lazy refusal answers with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Remembered {
    pub class: Class,
    /// Whole seconds left on the entry, at least 1.
    pub retry_after: u64,
}

/// Stored components the host refused to compile at first use (ADR-0164 D4). Apart from the deploy cache so cheap
/// deploy refusals cannot evict these. Refused and memory live ten minutes; a CPU refusal is stored only after
/// two in a row for the same tuple, for a minute, because it depends on load and must not be pinned by one bad moment.
pub(crate) struct LazyNegativeCache {
    entries: HashMap<[u8; 32], (Class, Instant)>,
    streaks: HashMap<[u8; 32], u32>,
}

impl Default for LazyNegativeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl LazyNegativeCache {
    pub(crate) fn new() -> Self {
        LazyNegativeCache { entries: HashMap::new(), streaks: HashMap::new() }
    }

    /// Note a refusal. A refused or memory entry or a success ends a CPU streak, and a stored CPU entry starts the
    /// next one from zero, so each stored minute follows two fresh refusals in a row. Busy, deadline, oom-kill and
    /// crash say nothing about the bytes: they are neither stored nor counted, and leave the streak as it is.
    pub(crate) fn record(&mut self, tuple: [u8; 32], class: Class, now: Instant) {
        let ttl = match class {
            Class::Refused | Class::Memory => {
                self.streaks.remove(&tuple);
                LAZY_TTL
            }
            Class::Cpu => {
                let n = self.streaks.entry(tuple).or_insert(0);
                *n += 1;
                if *n < 2 {
                    self.trim(now);
                    return;
                }
                self.streaks.remove(&tuple);
                LAZY_CPU_TTL
            }
            _ => return,
        };
        self.trim(now);
        self.entries.insert(tuple, (class, now + ttl));
    }

    /// A compile of `tuple` succeeded: a CPU streak is over.
    pub(crate) fn record_ok(&mut self, tuple: [u8; 32]) {
        self.streaks.remove(&tuple);
    }

    /// Keep both maps under the cap: expired entries go first, then the one expiring soonest.
    fn trim(&mut self, now: Instant) {
        if self.entries.len() >= LAZY_CAP {
            self.entries.retain(|_, (_, t)| *t > now);
            if self.entries.len() >= LAZY_CAP {
                if let Some(k) = self.entries.iter().min_by_key(|(_, (_, t))| *t).map(|(k, _)| *k) {
                    self.entries.remove(&k);
                }
            }
        }
        if self.streaks.len() >= LAZY_CAP {
            if let Some(k) = self.streaks.keys().next().copied() {
                self.streaks.remove(&k);
            }
        }
    }

    /// The remembered answer for `tuple`, if it is still live.
    pub(crate) fn get(&mut self, tuple: [u8; 32], now: Instant) -> Option<Remembered> {
        match self.entries.get(&tuple) {
            Some((_, t)) if *t <= now => {
                self.entries.remove(&tuple);
                None
            }
            Some((class, t)) => Some(Remembered { class: *class, retry_after: t.saturating_duration_since(now).as_secs().max(1) }),
            None => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn lookup(&mut self, tuple: [u8; 32], now: Instant) -> bool {
        self.get(tuple, now).is_some()
    }
}

/// Test seam for the shared reload item's pick (ADR-0168 D6 rule 1): a hook set for one scheduler that the
/// pick runs, once, immediately before it takes the scheduler's critical section, so a test can hold the pick
/// while a waiter's wait-rule time passes. Keyed by the scheduler's address so parallel tests do not see each
/// other's.
#[cfg(test)]
static PICK_HOOKS: Mutex<Vec<(usize, Box<dyn FnOnce() + Send>)>> = Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn set_pick_hook(sched: &Arc<Scheduler>, f: impl FnOnce() + Send + 'static) {
    PICK_HOOKS.lock_safe().push((Arc::as_ptr(sched) as usize, Box::new(f)));
}

/// Runs the hook set for `sched`, if any. The shared reload item's pick calls this; nothing does yet.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn run_pick_hook(sched: &Scheduler) {
    let key = sched as *const Scheduler as usize;
    let hook = {
        let mut hooks = PICK_HOOKS.lock_safe();
        hooks.iter().position(|(k, _)| *k == key).map(|i| hooks.remove(i).1)
    };
    if let Some(h) = hook {
        h();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    /// A lazy waiter with no deadline waits the compile's CPU limit for a slot, as a deploy does, not the backstop.
    #[test]
    fn a_lazy_waiter_with_no_deadline_gives_up_after_the_cpu_limit() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        rt.block_on(async {
            let sched = Scheduler::new(1, 1);
            let _held = sched.acquire("k", None).await.expect("a free slot");
            let t = std::time::Instant::now();
            assert!(sched.acquire_lazy(None).await.is_none(), "the one slot stays held");
            let took = t.elapsed();
            assert!(took >= Duration::from_millis(900) && took < Duration::from_millis(2000), "gave up at the CPU limit (1 s), not the 3 s backstop: {took:?}");
        });
    }

    /// A dropped waiter whose turn comes in the gap before its guard takes the lock must not free a slot
    /// it never held (ADR-0164 D4: running never undercounts, or more children run than the slots allow).
    #[test]
    fn a_waiter_dropped_as_its_turn_comes_does_not_free_a_slot_it_never_held() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        rt.block_on(async {
            let sched = Scheduler::new(1, 30);
            let a = sched.acquire("k", None).await.expect("a free slot");
            let mut cx = Context::from_waker(Waker::noop());
            let mut b = Box::pin(sched.acquire("k", None));
            assert!(matches!(b.as_mut().poll(&mut cx), Poll::Pending));
            let mut c = Box::pin(sched.acquire("k", None));
            assert!(matches!(c.as_mut().poll(&mut cx), Poll::Pending));
            assert_eq!((sched.running(), sched.waiting()), (1, 2));
            // The slot frees while B's future is being dropped.
            let hold = std::cell::RefCell::new(Some(a));
            let release = Box::new(move || drop(hold.borrow_mut().take()));
            DROP_HOOK.with(|h| *h.borrow_mut() = Some(release));
            drop(b);
            let lease_c = match c.as_mut().poll(&mut cx) {
                Poll::Ready(r) => r.expect("C takes the slot"),
                Poll::Pending => panic!("C was not granted"),
            };
            assert_eq!((sched.running(), sched.waiting()), (1, 0), "C holds the one slot, nobody waits");
            let mut d = pin!(sched.acquire("k", None));
            assert!(matches!(d.as_mut().poll(&mut cx), Poll::Pending), "D waits behind C");
            drop(lease_c);
        });
    }
}
