//! ADR-0164 D4: the compile scheduler. Slots are leases that outlive the request, each principal key
//! queues on its own, keys take turns, and a request that ran no compile is refused for free. Also the
//! deploy negative cache and the request-deadline extension the timeout layer sets.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use super::lazy::Shared;
use super::slots::{SlotFiles, SlotGuard};
use crate::compile_child::Class;
use crate::sync::LockExt;

/// Most deploy compiles one key may have waiting.
pub(crate) const QUEUE_DEPTH: usize = 8;
/// Most deploy compiles waiting host-wide.
pub(crate) const HOST_WAITING: usize = 64;
/// First uses that may wait for a slot at once; the next is answered busy (ADR-0164 D4).
pub(crate) const MAX_WAITING_FIRST_USES: usize = 64;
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

/// What a key's FIFO holds: a deploy waiter, or a shared reload by sha (ADR-0168 D6).
enum Entry {
    Deploy(Waiter),
    Item(String),
}

enum Msg {
    /// Run the compile: the slot is held.
    Run,
    /// Another waiter's run ended with an outcome every waiter shares.
    Done(Shared),
}

struct ItemWaiter {
    id: u64,
    key: String,
    /// The request's deadline; `None` outlasts every deadline.
    until: Option<Instant>,
    /// Past the wait rule: it waits on a running compile and is never picked to run one with too little time left.
    late: bool,
    tx: Option<oneshot::Sender<Msg>>,
}

/// One compile of one sha, shared by every key that waits on it and queued in each of their FIFOs.
#[derive(Default)]
struct Item {
    waiters: Vec<ItemWaiter>,
    /// The waiter running the compile, and the key whose turn it is.
    runner: Option<(u64, String)>,
}

#[derive(Default)]
struct State {
    running: usize,
    waiting: usize,
    next_id: u64,
    queues: HashMap<String, VecDeque<Entry>>,
    items: HashMap<String, Item>,
    /// The keys whose queues are not empty, in turn order.
    ring: VecDeque<String>,
    /// The priority class: served before every deploy queue, in arrival order. Not counted in `waiting`.
    priority: VecDeque<Waiter>,
    /// Places held by first uses waiting in `priority`.
    first_uses: usize,
}

impl State {
    /// Queue `e` at the back of `key`'s FIFO; a key with no FIFO joins the ring.
    fn push(&mut self, key: &str, e: Entry) {
        let q = self.queues.entry(key.to_string()).or_default();
        if q.is_empty() {
            self.ring.push_back(key.to_string());
        }
        q.push_back(e);
    }

    /// Take `sha`'s item out of `key`'s FIFO.
    fn unqueue(&mut self, key: &str, sha: &str) {
        let Some(q) = self.queues.get_mut(key) else { return };
        q.retain(|e| !matches!(e, Entry::Item(s) if s == sha));
        if q.is_empty() {
            self.queues.remove(key);
            self.ring.retain(|k| k != key);
        }
    }

    /// Drop `sha`'s item when nothing can run it: no run in flight and every waiter past its wait rule. The late
    /// waiters' senders drop with it, so they answer busy at once.
    fn settle(&mut self, sha: &str) {
        let Some(item) = self.items.get(sha) else { return };
        if item.runner.is_some() || item.waiters.iter().any(|w| !w.late) {
            return;
        }
        self.items.remove(sha);
        let keys: Vec<String> = self
            .queues
            .iter()
            .filter(|(_, q)| q.iter().any(|e| matches!(e, Entry::Item(s) if s == sha)))
            .map(|(k, _)| k.clone())
            .collect();
        for k in keys {
            self.unqueue(&k, sha);
        }
    }

    /// A shared reload nobody is running, which some turn can serve.
    fn servable_items(&self) -> bool {
        self.items.values().any(|i| i.runner.is_none())
    }
}

pub struct Scheduler {
    slots: usize,
    cpu_seconds: u32,
    state: Mutex<State>,
    /// Under isolation the instance's slot files: a lease also holds one.
    files: Option<SlotFiles>,
}

/// A slot. Its drop frees the slot and grants the next waiter; whoever owns the compile holds it until the
/// child is reaped and the cache entry is written.
pub struct Lease {
    sched: Arc<Scheduler>,
    /// Dropped after the in-process count is released.
    _file: Option<SlotGuard>,
    /// The slot of a shared reload's run: its release grants nobody, because the run's end decides what is next
    /// (a failure puts the item back in the queues first).
    deferred: bool,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.sched.release(self.deferred);
    }
}

impl Scheduler {
    pub fn new(slots: usize, cpu_seconds: u32) -> Arc<Self> {
        Arc::new(Scheduler { slots: slots.max(1), cpu_seconds, state: Mutex::new(State::default()), files: None })
    }

    /// The ring keys whose FIFOs hold a waiter.
    #[cfg(test)]
    pub(crate) fn queued_keys(&self) -> Vec<String> {
        let st = self.state.lock_safe();
        st.ring.iter().filter(|k| st.queues.get(*k).is_some_and(|q| !q.is_empty())).cloned().collect()
    }

    /// Askers waiting in the priority class (a first load's turn), which `queued_keys` does not list.
    #[cfg(test)]
    pub(crate) fn priority_waiters(&self) -> usize {
        self.state.lock_safe().priority.len()
    }

    /// A scheduler whose every lease also holds one of `files`' slots (isolation).
    pub fn with_slot_files(slots: usize, cpu_seconds: u32, files: SlotFiles) -> Arc<Self> {
        Arc::new(Scheduler {
            slots: slots.max(1),
            cpu_seconds,
            state: Mutex::new(State::default()),
            files: Some(files),
        })
    }

    /// Finish a grant: take a slot file within what is left of `wait`, or give the grant back.
    async fn with_file(self: &Arc<Self>, started: Instant, wait: Duration) -> Option<Lease> {
        let lease = Lease { sched: self.clone(), _file: None, deferred: false };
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

    /// Callers parked in the priority class (lazy compiles and reloads), so a test knows one is waiting for a slot.
    #[cfg(test)]
    pub fn priority_waiting(&self) -> usize {
        self.state.lock_safe().priority.len()
    }

    /// Callers waiting on `sha`'s shared reload, those of one key counted apart.
    #[cfg(test)]
    pub(crate) fn reload_waiters(&self, sha: &str) -> usize {
        self.state.lock_safe().items.get(sha).map_or(0, |i| i.waiters.len())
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
            if !Self::serve_turn(st) {
                return;
            }
        }
    }

    /// The next key in ring order with something to serve takes its turn; false when no key has. A shared reload
    /// another turn is running is passed over and keeps its place.
    fn serve_turn(st: &mut State) -> bool {
        for _ in 0..st.ring.len() {
            let Some(key) = st.ring.pop_front() else { return false };
            let Some(q) = st.queues.get_mut(&key) else { continue };
            let items = &st.items;
            let Some(pos) = q.iter().position(|e| match e {
                Entry::Deploy(_) => true,
                Entry::Item(sha) => items.get(sha).is_some_and(|i| i.runner.is_none()),
            }) else {
                st.ring.push_back(key);
                continue;
            };
            let Some(e) = q.remove(pos) else { continue };
            if q.is_empty() {
                st.queues.remove(&key);
            } else {
                st.ring.push_back(key.clone());
            }
            match e {
                Entry::Deploy(w) => {
                    st.waiting -= 1;
                    if w.grant.send(()).is_ok() {
                        st.running += 1;
                    }
                    return true;
                }
                Entry::Item(sha) => {
                    if Self::pick(st, &sha, &key) {
                        return true;
                    }
                    st.settle(&sha);
                }
            }
        }
        false
    }

    /// Give `key`'s turn to `sha`'s item: its waiter with the most time left runs the compile (a deadline bounds
    /// the compile, so the longest gives it the most room). False when no waiter of `key` is left to run it.
    fn pick(st: &mut State, sha: &str, key: &str) -> bool {
        let Some(item) = st.items.get_mut(sha) else { return false };
        loop {
            let best = item
                .waiters
                .iter()
                .enumerate()
                .filter(|(_, w)| w.key == key && !w.late)
                .max_by_key(|(_, w)| (w.until.is_none(), w.until))
                .map(|(i, _)| i);
            let Some(i) = best else { return false };
            let Some(tx) = item.waiters[i].tx.take() else {
                item.waiters.remove(i);
                continue;
            };
            if tx.send(Msg::Run).is_ok() {
                item.runner = Some((item.waiters[i].id, key.to_string()));
                st.running += 1;
                return true;
            }
            item.waiters.remove(i);
        }
    }

    fn release(&self, deferred: bool) {
        #[cfg(test)]
        {
            let queued = self.state.lock_safe().servable_items();
            if queued {
                run_pick_hook(self);
            }
        }
        let mut st = self.state.lock_safe();
        st.running = st.running.saturating_sub(1);
        if !deferred {
            Self::dispatch(&mut st, self.slots);
        }
    }

    /// Wait for a slot as `key`. `deadline` is the time left to the request's deadline (`None`: no deadline,
    /// so the wait is at most the CPU limit). A free slot with nobody ahead starts at once, whatever the
    /// deadline. Dropping the returned future leaves the queue.
    pub async fn acquire(self: &Arc<Self>, key: &str, deadline: Option<Duration>) -> Result<Lease, Admission> {
        #[cfg(debug_assertions)]
        assert!(
            !reseed_lease_held(),
            "a compile site asked the scheduler for its own turn while the reseed held the lease"
        );
        let started = Instant::now();
        let cpu = Duration::from_secs(u64::from(self.cpu_seconds));
        let wait = match deadline {
            Some(d) => d.saturating_sub(cpu),
            None => cpu,
        };
        let queued = {
            let mut st = self.state.lock_safe();
            if st.running < self.slots && st.waiting == 0 && st.priority.is_empty() && !st.servable_items() {
                st.running += 1;
                None
            } else {
                let depth =
                    st.queues.get(key).map_or(0, |q| q.iter().filter(|e| matches!(e, Entry::Deploy(_))).count());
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
                st.push(key, Entry::Deploy(Waiter { id, grant: tx }));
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
        crate::compile_child::wall_backstop(self.cpu_seconds)
    }

    /// A slot in the priority class: ahead of every deploy queue, behind nobody but earlier priority waiters,
    /// waiting at most one backstop and past the queue bounds. `None`: no slot in time, nothing was taken.
    pub async fn acquire_priority(self: &Arc<Self>) -> Option<Lease> {
        self.acquire_priority_within(self.backstop(), false).await
    }

    /// A first use's slot: the priority class, waiting at most `wait`. A free slot starts at once; past
    /// [`MAX_WAITING_FIRST_USES`] waiting, the answer is `None` at once.
    pub(crate) async fn acquire_first_use(self: &Arc<Self>, wait: Duration) -> Option<Lease> {
        self.acquire_priority_within(wait, true).await
    }

    /// [`Self::acquire_first_use`] for a caller arriving with `left` to its deadline.
    #[cfg(test)]
    pub async fn acquire_lazy(self: &Arc<Self>, left: Option<Duration>) -> Option<Lease> {
        self.acquire_first_use(self.lazy_wait(left)).await
    }

    /// When a caller that arrives now with `deadline` stops waiting for a slot (ADR-0164 D4). Taken once per
    /// caller, so a sharer that takes the lead does not start over.
    pub(crate) fn give_up(&self, deadline: Option<Instant>) -> Instant {
        let now = Instant::now();
        now + self.lazy_wait(deadline.map(|d| d.saturating_duration_since(now)))
    }

    /// A first use's slot if it needs no wait; `None` takes nothing.
    pub(crate) fn try_lazy(self: &Arc<Self>) -> Option<Lease> {
        #[cfg(debug_assertions)]
        assert!(
            !reseed_lease_held(),
            "a compile site asked the scheduler for its own turn while the reseed held the lease"
        );
        {
            let mut st = self.state.lock_safe();
            if st.running >= self.slots || !st.priority.is_empty() {
                return None;
            }
            st.running += 1;
        }
        let mut lease = Lease { sched: self.clone(), _file: None, deferred: false };
        if let Some(files) = &self.files {
            lease._file = Some(files.try_acquire()?);
        }
        Some(lease)
    }

    /// How long a first use or a reload waits for a slot with `left` to its deadline (ADR-0164 D4): what the
    /// compile's CPU limit leaves over, but at least half, so a short deadline still waits and still ends early
    /// enough to answer busy. At most one backstop; the CPU limit with no deadline.
    fn lazy_wait(&self, left: Option<Duration>) -> Duration {
        let cpu = Duration::from_secs(u64::from(self.cpu_seconds));
        left.map_or(cpu, |d| d.saturating_sub(cpu).max(d / 2).min(self.backstop()))
    }

    async fn acquire_priority_within(self: &Arc<Self>, wait: Duration, first_use: bool) -> Option<Lease> {
        #[cfg(debug_assertions)]
        assert!(
            !reseed_lease_held(),
            "a compile site asked the scheduler for its own turn while the reseed held the lease"
        );
        let started = Instant::now();
        let queued = {
            let mut st = self.state.lock_safe();
            if st.running < self.slots && st.priority.is_empty() {
                st.running += 1;
                None
            } else {
                if first_use && st.first_uses >= MAX_WAITING_FIRST_USES {
                    return None;
                }
                st.first_uses += usize::from(first_use);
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
        let _place = first_use.then(|| FirstUsePlace(self.clone()));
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

/// One of the [`MAX_WAITING_FIRST_USES`] places, freed on every way out of the wait.
struct FirstUsePlace(Arc<Scheduler>);

impl Drop for FirstUsePlace {
    fn drop(&mut self) {
        let mut st = self.0.state.lock_safe();
        st.first_uses = st.first_uses.saturating_sub(1);
    }
}

/// How a wait on a shared reload ended.
pub(crate) enum Joined {
    /// This waiter's key's turn came and it runs the compile; the slot is held.
    Run(Lease, Run),
    /// Another waiter's run ended with an outcome every waiter shares.
    Shared(Shared),
    /// No turn within the wait rule's limit; nothing was taken.
    Busy,
}

/// The duty of the waiter running a shared reload: finish it, or the item goes back to the queues unshared.
pub(crate) struct Run {
    sched: Arc<Scheduler>,
    sha: String,
    key: String,
    id: u64,
    done: bool,
}

impl Run {
    /// End the run. `Some`: every other waiter gets the outcome and the item leaves every FIFO. `None` (a crash, a
    /// deadline end, no slot file): nothing is shared, the waiters keep waiting, and the item goes to the back of
    /// this key's FIFO only, keeping its place in the others.
    pub(crate) fn finish(mut self, shared: Option<Shared>) {
        self.end(shared);
    }

    fn end(&mut self, shared: Option<Shared>) {
        if std::mem::replace(&mut self.done, true) {
            return;
        }
        let mut st = self.sched.state.lock_safe();
        if let Some(mut item) = st.items.remove(&self.sha) {
            if let Some(out) = shared {
                let mut keys = HashSet::new();
                for w in item.waiters {
                    if w.id != self.id {
                        if let Some(tx) = w.tx {
                            let _ = tx.send(Msg::Done(out.clone()));
                        }
                    }
                    keys.insert(w.key);
                }
                for k in keys {
                    st.unqueue(&k, &self.sha);
                }
            } else {
                item.waiters.retain(|w| w.id != self.id);
                item.runner = None;
                let own = item.waiters.iter().any(|w| w.key == self.key && !w.late);
                st.items.insert(self.sha.clone(), item);
                // A same-key waiter that joined during the run already queued the item.
                let queued = st
                    .queues
                    .get(&self.key)
                    .is_some_and(|q| q.iter().any(|e| matches!(e, Entry::Item(s) if *s == self.sha)));
                if own && !queued {
                    st.push(&self.key, Entry::Item(self.sha.clone()));
                }
                st.settle(&self.sha);
            }
        }
        // The run's slot was released without a grant.
        Scheduler::dispatch(&mut st, self.sched.slots);
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.end(None);
    }
}

/// Removes a waiter of a shared reload whose future ended before it was answered.
struct ItemGuard {
    sched: Arc<Scheduler>,
    sha: String,
    key: String,
    id: u64,
    /// Owned here so it outlives the check in `leave`: a message sent in the gap before the lock is seen.
    rx: oneshot::Receiver<Msg>,
    armed: bool,
}

impl ItemGuard {
    /// Leave the item, unless this waiter was already answered: pick, leave and removal are one critical section,
    /// so a waiter picked to run cannot leave. Returns the answer when there is one.
    fn leave(&mut self) -> Option<Msg> {
        let mut st = self.sched.state.lock_safe();
        if let Ok(m) = self.rx.try_recv() {
            return Some(m);
        }
        let item = st.items.get_mut(&self.sha)?;
        item.waiters.retain(|w| w.id != self.id);
        let own = item.waiters.iter().any(|w| w.key == self.key);
        if item.waiters.is_empty() {
            st.items.remove(&self.sha);
        }
        if !own {
            st.unqueue(&self.key, &self.sha);
        }
        st.settle(&self.sha);
        None
    }

    /// The item is running: this waiter stops being a candidate to run it. An answer already sent comes back.
    fn defer_to_running(&mut self) -> Option<Option<Msg>> {
        let mut st = self.sched.state.lock_safe();
        if let Ok(m) = self.rx.try_recv() {
            return Some(Some(m));
        }
        let item = st.items.get_mut(&self.sha)?;
        item.runner.as_ref()?;
        item.waiters.iter_mut().filter(|w| w.id == self.id).for_each(|w| w.late = true);
        Some(None)
    }

    fn run(&self) -> Run {
        Run { sched: self.sched.clone(), sha: self.sha.clone(), key: self.key.clone(), id: self.id, done: false }
    }
}

impl Drop for ItemGuard {
    fn drop(&mut self) {
        if self.armed && matches!(self.leave(), Some(Msg::Run)) {
            // Picked and then dropped: give the slot back and the item to the others.
            drop(Lease { sched: self.sched.clone(), _file: None, deferred: true });
            drop(self.run());
        }
    }
}

impl Scheduler {
    /// Wait as `key` for `sha`'s shared reload (ADR-0168 D6), at most the lazy wait rule's limit. The first waiter
    /// creates the item and queues it in its own FIFO; a waiter of another key queues the same item in its own.
    /// When `key`'s turn comes, its waiter with the most time left runs the compile and the entry is charged to
    /// `key`; every other waiter gets the outcome they share. Past the queue bounds, like the priority class.
    pub(crate) async fn join_reload(self: &Arc<Self>, sha: &str, key: &str, deadline: Option<Instant>) -> Joined {
        #[cfg(debug_assertions)]
        assert!(
            !reseed_lease_held(),
            "a compile site asked the scheduler for its own turn while the reseed held the lease"
        );
        let started = Instant::now();
        let cpu = Duration::from_secs(u64::from(self.cpu_seconds));
        let wait = self.lazy_wait(deadline.map(|d| d.saturating_duration_since(started)));
        let (tx, rx) = oneshot::channel();
        let id = {
            let mut st = self.state.lock_safe();
            let id = st.next_id;
            st.next_id += 1;
            let own = st.queues.get(key).is_some_and(|q| q.iter().any(|e| matches!(e, Entry::Item(s) if s == sha)));
            let item = st.items.entry(sha.to_string()).or_default();
            item.waiters.push(ItemWaiter { id, key: key.to_string(), until: deadline, late: false, tx: Some(tx) });
            if !own {
                st.push(key, Entry::Item(sha.to_string()));
            }
            Self::dispatch(&mut st, self.slots);
            id
        };
        let mut guard =
            ItemGuard { sched: self.clone(), sha: sha.to_string(), key: key.to_string(), id, rx, armed: true };
        let mut msg = match tokio::time::timeout(wait, &mut guard.rx).await {
            Ok(Ok(m)) => Some(m),
            _ => None,
        };
        // The wait rule bounds the wait for a turn. A compile already running ends within its own limits, so a
        // waiter on it keeps waiting up to its deadline.
        if msg.is_none() {
            match guard.defer_to_running() {
                Some(Some(m)) => msg = Some(m),
                Some(None) => {
                    let more = deadline.map_or(cpu, |d| d.saturating_duration_since(Instant::now()));
                    if let Ok(Ok(m)) = tokio::time::timeout(more, &mut guard.rx).await {
                        msg = Some(m);
                    }
                }
                None => {}
            }
        }
        let msg = msg.or_else(|| guard.leave());
        guard.armed = false;
        match msg {
            None => Joined::Busy,
            Some(Msg::Done(out)) => Joined::Shared(out),
            Some(Msg::Run) => {
                let run = guard.run();
                // A picked waiter runs the compile to its end: its slot file waits to its deadline, not the wait rule.
                let more = deadline.map_or(cpu, |d| d.saturating_duration_since(Instant::now()).min(self.backstop()));
                match self.with_file(Instant::now(), more).await {
                    Some(mut lease) => {
                        lease.deferred = true;
                        Joined::Run(lease, run)
                    }
                    None => Joined::Busy,
                }
            }
        }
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
            if let Some(pos) = q.iter().position(|e| matches!(e, Entry::Deploy(w) if w.id == self.id)) {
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
            Some((class, t)) => {
                Some(Remembered { class: *class, retry_after: t.saturating_duration_since(now).as_secs().max(1) })
            }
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
static PICK_HOOKS: Mutex<Vec<(usize, PickHook)>> = Mutex::new(Vec::new());

#[cfg(test)]
type PickHook = Box<dyn FnOnce() + Send>;

#[cfg(test)]
pub(crate) fn set_pick_hook(sched: &Arc<Scheduler>, f: impl FnOnce() + Send + 'static) {
    PICK_HOOKS.lock_safe().push((Arc::as_ptr(sched) as usize, Box::new(f)));
}

/// Runs the hook set for `sched`, if any. A slot's release calls this before it picks a shared reload.
#[cfg(test)]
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
            assert!(
                took >= Duration::from_millis(900) && took < Duration::from_millis(2000),
                "gave up at the CPU limit (1 s), not the 3 s backstop: {took:?}"
            );
        });
    }

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    /// The wait is the larger of the time left less the CPU limit and half the time left, up to one backstop.
    #[test]
    fn a_lazy_wait_is_the_larger_of_the_spare_time_and_half_the_time_left() {
        let sched = Scheduler::new(1, 30);
        let half = Duration::from_millis(2500);
        for (left, want) in [
            (Some(secs(60)), secs(30)),
            (Some(secs(30)), secs(15)),
            (Some(secs(5)), half),
            (Some(secs(2)), secs(1)),
            (Some(Duration::ZERO), Duration::ZERO),
            (None, secs(30)),
            (Some(secs(600)), sched.backstop()),
        ] {
            assert_eq!(sched.lazy_wait(left), want, "time left {left:?}, CPU limit 30 s");
        }
        assert_eq!(Scheduler::new(1, 60).lazy_wait(Some(secs(60))), secs(30), "time left 60 s, CPU limit 60 s");
    }

    /// Whether a first use with `left` gets the one slot when its holder lets go after `free_after`, and how long
    /// the answer took.
    async fn first_use_against_a_held_slot(left: Duration, free_after: Option<Duration>) -> (bool, Duration) {
        let sched = Scheduler::new(1, 30);
        let held = sched.acquire_lazy(None).await.expect("a free slot");
        let t = tokio::time::Instant::now();
        let release = async {
            match free_after {
                Some(after) => {
                    tokio::time::sleep(after).await;
                    drop(held);
                    None
                }
                None => Some(held),
            }
        };
        let answer = async {
            let got = sched.acquire_lazy(Some(left)).await.is_some();
            (got, t.elapsed())
        };
        let (answer, _held) = tokio::join!(answer, release);
        answer
    }

    #[tokio::test(start_paused = true)]
    async fn a_first_use_gets_a_slot_freed_inside_half_of_its_time() {
        let (got, took) = first_use_against_a_held_slot(secs(30), Some(secs(14))).await;
        assert!(got, "a slot freed at 14 s of 30 s left must be taken; gave up after {took:?}");
        let (got, took) = first_use_against_a_held_slot(secs(2), Some(Duration::from_millis(500))).await;
        assert!(got, "a slot freed at 0.5 s of 2 s left must be taken; gave up after {took:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_first_use_that_gets_no_slot_ends_busy_with_time_still_left() {
        let (got, took) = first_use_against_a_held_slot(secs(30), None).await;
        assert!(!got);
        assert!(took >= secs(15) && took < secs(30), "half of 30 s, not the deadline: {took:?}");
    }

    /// The same for a reload, whose deadline is an instant.
    async fn reload_against_a_held_slot(free_after: Option<Duration>) -> (bool, Duration) {
        let sched = Scheduler::new(1, 30);
        let held = sched.acquire_lazy(None).await.expect("a free slot");
        let t = tokio::time::Instant::now();
        let release = async {
            match free_after {
                Some(after) => {
                    tokio::time::sleep(after).await;
                    drop(held);
                    None
                }
                None => Some(held),
            }
        };
        let answer = async {
            let joined = sched.join_reload("s", "k", Some(Instant::now() + secs(30))).await;
            (matches!(joined, Joined::Run(..)), t.elapsed())
        };
        let (answer, _held) = tokio::join!(answer, release);
        answer
    }

    #[tokio::test(start_paused = true)]
    async fn a_reload_gets_a_slot_freed_inside_half_of_its_time() {
        let (got, took) = reload_against_a_held_slot(Some(secs(14))).await;
        assert!(got, "a slot freed at 14 s of 30 s left must be taken; gave up after {took:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_reload_that_gets_no_slot_ends_busy_with_time_still_left() {
        let (got, took) = reload_against_a_held_slot(None).await;
        assert!(!got);
        assert!(took >= secs(14) && took < secs(30), "about half of 30 s, not the deadline: {took:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_deploys_wait_is_still_its_time_left_less_the_cpu_limit() {
        let sched = Scheduler::new(1, 30);
        let _held = sched.acquire_lazy(None).await.expect("a free slot");
        for (left, want) in [(secs(30), 0), (secs(40), 10)] {
            let t = tokio::time::Instant::now();
            assert!(sched.acquire("k", Some(left)).await.is_err(), "the one slot stays held");
            let took = t.elapsed();
            assert!(took >= secs(want) && took < secs(want) + secs(1), "{left:?} left: waited {took:?}");
        }
    }

    type Waiting = tokio::task::JoinHandle<Option<Lease>>;

    /// Spawn one first use and let it reach the queue.
    async fn queue_first_use(sched: &Arc<Scheduler>, left: Duration) -> Waiting {
        let before = sched.priority_waiting();
        let s = sched.clone();
        let h = tokio::spawn(async move { s.acquire_lazy(Some(left)).await });
        while sched.priority_waiting() == before && !h.is_finished() {
            tokio::task::yield_now().await;
        }
        assert!(!h.is_finished(), "a first use under the limit waits");
        h
    }

    /// A first use asked of a full queue answers without waiting.
    async fn assert_refused_at_once(sched: &Arc<Scheduler>, when: &str) {
        let t = tokio::time::Instant::now();
        assert!(sched.acquire_lazy(Some(secs(60))).await.is_none(), "{when}: the one slot stays held");
        assert!(t.elapsed() < secs(1), "{when}: refused after {:?}, not at once", t.elapsed());
    }

    /// The slots held, and the most first uses that may wait, each with 60 s left.
    async fn full_of_waiting_first_uses(slots: usize) -> (Arc<Scheduler>, Vec<Lease>, Vec<Waiting>) {
        let sched = Scheduler::new(slots, 30);
        let mut held = Vec::new();
        for _ in 0..slots {
            held.push(sched.acquire_lazy(Some(secs(60))).await.expect("a free slot is not a wait"));
        }
        let mut waiting = Vec::new();
        for _ in 0..MAX_WAITING_FIRST_USES {
            waiting.push(queue_first_use(&sched, secs(60)).await);
        }
        (sched, held, waiting)
    }

    #[tokio::test(start_paused = true)]
    async fn a_first_use_past_the_waiting_limit_is_refused_at_once() {
        assert_eq!(MAX_WAITING_FIRST_USES, 64);
        // Two slots: the first uses that took them are not counted.
        let (sched, _held, _waiting) = full_of_waiting_first_uses(2).await;
        assert_refused_at_once(&sched, "64 waiting").await;
        assert_eq!(sched.priority_waiting(), MAX_WAITING_FIRST_USES, "the refused one left nothing queued");
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_first_use_that_leaves_frees_its_place() {
        let (sched, mut held, mut waiting) = full_of_waiting_first_uses(1).await;

        // Dropped.
        let gone = waiting.pop().expect("a waiter");
        gone.abort();
        let _ = gone.await;
        waiting.push(queue_first_use(&sched, secs(60)).await);
        assert_refused_at_once(&sched, "after a drop").await;

        // Granted: the first in the queue takes the slot and keeps it.
        drop(held.pop());
        let granted = waiting.remove(0).await.expect("waiter").expect("the freed slot");
        waiting.push(queue_first_use(&sched, secs(60)).await);
        assert_refused_at_once(&sched, "after a grant").await;

        // Timed out: one with less time left than the others gives up first.
        let gone = waiting.pop().expect("a waiter");
        gone.abort();
        let _ = gone.await;
        let short = queue_first_use(&sched, secs(40)).await;
        assert!(short.await.expect("waiter").is_none(), "the slot stays held");
        waiting.push(queue_first_use(&sched, secs(60)).await);
        assert_refused_at_once(&sched, "after a timeout").await;
        drop(granted);
    }

    #[tokio::test(start_paused = true)]
    async fn reloads_and_the_operator_reset_wait_past_the_first_use_limit() {
        let (sched, _held, _waiting) = full_of_waiting_first_uses(1).await;
        let t = tokio::time::Instant::now();
        assert!(sched.acquire_priority().await.is_none(), "the slot stays held");
        assert!(t.elapsed() >= sched.backstop() - secs(1), "the reset waits its backstop: {:?}", t.elapsed());

        let (sched, _held, _waiting) = full_of_waiting_first_uses(1).await;
        let t = tokio::time::Instant::now();
        let joined = sched.join_reload("s", "k", Some(Instant::now() + secs(60))).await;
        assert!(matches!(joined, Joined::Busy), "the slot stays held");
        assert!(t.elapsed() >= secs(29), "a reload waits its share: {:?}", t.elapsed());
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_resets_and_reloads_take_no_first_use_place() {
        let sched = Scheduler::new(1, 30);
        let _held = sched.acquire_lazy(None).await.expect("a free slot");
        let mut others = Vec::new();
        for i in 0..MAX_WAITING_FIRST_USES {
            let (a, b) = (sched.clone(), sched.clone());
            others.push(tokio::spawn(async move { drop(a.acquire_priority().await) }));
            others.push(tokio::spawn(async move {
                drop(b.join_reload(&format!("s{i}"), "k", Some(Instant::now() + secs(60))).await)
            }));
        }
        while sched.priority_waiting() < MAX_WAITING_FIRST_USES {
            tokio::task::yield_now().await;
        }
        let _first = queue_first_use(&sched, secs(60)).await;
    }

    /// A slot file held elsewhere makes the no-wait take give its count back, and the caller then waits for the file.
    #[tokio::test(start_paused = true)]
    async fn a_first_use_whose_slot_file_is_held_waits_for_the_file() {
        use crate::compile_cache::slots::SlotFiles;
        let d = tempfile::tempdir().unwrap();
        let files = || SlotFiles::new(d.path().to_path_buf(), 1);
        let sched = Scheduler::with_slot_files(1, 30, files());
        let held = files().try_acquire().expect("a fresh file is free");
        assert!(sched.try_lazy().is_none(), "the file is held elsewhere");
        assert_eq!(sched.running(), 0, "the count was not given back");
        let t = tokio::time::Instant::now();
        let (lease, ()) = tokio::join!(sched.acquire_lazy(Some(secs(60))), async {
            tokio::time::sleep(secs(2)).await;
            drop(held)
        });
        assert!(lease.is_some(), "the freed file grants the slot");
        assert!(t.elapsed() >= secs(2), "not before the file was free: {:?}", t.elapsed());
        assert_eq!(sched.running(), 1);
        assert!(files().try_acquire().is_none(), "the lease holds the file");
    }

    /// A waiter past its wait rule is never picked, so a shared reload whose only waiters are past it, with no
    /// run in flight, is dead: it must leave at once, not hold the scheduler "servable" until their deadlines.
    #[test]
    fn a_reload_only_late_waiters_remain_on_is_dropped_when_its_run_ends_unshared() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        rt.block_on(async {
            let sched = Scheduler::new(1, 2);
            let Joined::Run(lease, run) = sched.join_reload("s", "ka", None).await else {
                panic!("a free slot runs the first waiter")
            };
            let s2 = sched.clone();
            // Its 2 s wait (its 4 s deadline less the 2 s CPU limit, also half) lapses while A runs: B goes late.
            let b =
                tokio::spawn(
                    async move { s2.join_reload("s", "kb", Some(Instant::now() + Duration::from_secs(4))).await },
                );
            tokio::time::sleep(Duration::from_secs(3)).await;
            drop(lease);
            drop(run);
            let granted =
                tokio::time::timeout(Duration::from_millis(300), sched.acquire("kc", Some(Duration::from_secs(2))))
                    .await;
            assert!(matches!(granted, Ok(Ok(_))), "an idle host grants a deploy at once, not after B's deadline");
            drop(granted);
            let again = tokio::time::timeout(
                Duration::from_millis(300),
                sched.join_reload("s", "kb", Some(Instant::now() + Duration::from_secs(10))),
            )
            .await;
            assert!(matches!(again, Ok(Joined::Run(..))), "a fresh waiter of B's key runs the compile");
            let b = tokio::time::timeout(Duration::from_millis(300), b).await;
            assert!(matches!(b, Ok(Ok(Joined::Busy))), "the late waiter answers busy at once");
        });
    }

    /// A run that ends unshared with no waiter left must not leave its item in the key's FIFO.
    #[test]
    fn a_run_ending_unshared_with_no_waiters_leaves_no_stale_fifo_entry() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        rt.block_on(async {
            let sched = Scheduler::new(1, 1);
            let Joined::Run(lease, run) = sched.join_reload("s", "ka", None).await else {
                panic!("a free slot runs the first waiter")
            };
            let s2 = sched.clone();
            let a2 = tokio::spawn(async move { s2.join_reload("s", "ka", None).await });
            tokio::time::sleep(Duration::from_millis(100)).await;
            a2.abort();
            let _ = a2.await;
            drop(lease);
            drop(run);
            let st = sched.state.lock_safe();
            let stale = st.queues.values().flatten().any(|e| matches!(e, Entry::Item(s) if s == "s"));
            assert!(!stale, "no Item(s) may stay queued once nothing waits on it");
        });
    }

    /// A run that ends unshared while a waiter of its own key joined during the run must not queue the item a
    /// second time in that key's FIFO: the waiter's push already stands for it.
    #[test]
    fn a_run_ending_unshared_beside_a_same_key_waiter_queues_the_item_once() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        rt.block_on(async {
            let sched = Scheduler::new(1, 1);
            let Joined::Run(lease, run) = sched.join_reload("s", "ka", None).await else {
                panic!("a free slot runs the first waiter")
            };
            let s2 = sched.clone();
            let a2 = tokio::spawn(async move { s2.join_reload("s", "ka", None).await });
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(lease);
            drop(run);
            tokio::time::sleep(Duration::from_millis(100)).await;
            // The waiter was picked for the freed slot, which consumed one entry; none may be left over.
            let left = sched
                .state
                .lock_safe()
                .queues
                .get("ka")
                .map_or(0, |q| q.iter().filter(|e| matches!(e, Entry::Item(s) if s == "s")).count());
            assert_eq!(left, 0, "no duplicate entry stays queued");
            drop(a2.await);
        });
    }

    /// A picked waiter takes its slot file within its own deadline, not what is left of the wait rule's window.
    #[test]
    fn a_picked_waiter_waits_for_its_slot_file_until_its_deadline() {
        use crate::compile_cache::slots::SlotFiles;
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        rt.block_on(async {
            let d = tempfile::tempdir().unwrap();
            let sched = Scheduler::with_slot_files(2, 1, SlotFiles::new(d.path().to_path_buf(), 1));
            let held = SlotFiles::new(d.path().to_path_buf(), 1).acquire(Duration::from_millis(100)).unwrap();
            // A 2 s deadline less the 1 s CPU limit is a 1 s wait rule; the file frees at 1.5 s, inside the deadline.
            let (joined, ()) =
                tokio::join!(sched.join_reload("s", "ka", Some(Instant::now() + Duration::from_secs(2))), async {
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                    drop(held)
                });
            assert!(matches!(joined, Joined::Run(..)), "a picked waiter runs the compile to its end, not busy");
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
