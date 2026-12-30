//! A composition tree's fuel, from the host's side (ADR-0162 H18). The ledger is the reference
//! algorithm a host ports; [`Tree`] drives a whole tree through the runner pair on it, and
//! [`DirectTree`] drives a tree natively on any [`Fuel`], so a test can hold the ledger to restactd's
//! own algorithm ([`Restactd`]). It does not run the pair: comparing the pair with a native run is
//! a test's job.
//!
//! A limited call draws on a pool of its own (docs/reference/wasm-runner.md, "Sharing fuel across a
//! composition tree"). The ledger has no clock: a host also applies `wall-ms`.
//!
//! What the ledger saw, in order, is [`Event`].
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use wasmtime::StoreContextMut;

use crate::bindings::rest_act::plugin::compose::CallLimits;
use crate::bindings::rest_act::plugin::types::InvocationError;
use crate::doubles::{Doubles, Failure};
use crate::direct::Direct;
use crate::engine::{Inv, LinkHook, State};
use crate::fixtures;
use crate::frame::{Envelope, RunHeader};
use crate::pair::Pair;

pub type FrameId = usize;

/// `Tree` is H18. `PerFrame` is a host without the ledger: every frame gets its verb's own fuel,
/// nothing is lent or settled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Tree,
    PerFrame,
}

/// What the ledger was asked, and what it did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// A frame started with `fuel` in its header.
    Grant { frame: FrameId, verb: String, fuel: u64 },
    /// A frame's grant was 0, so no frame was sent and the caller was answered `cpu-budget`.
    Refused { verb: String },
    /// A frame asked to lend `lent`; `taken` is what the ledger accepted.
    Lend { frame: FrameId, lent: u64, taken: u64 },
    /// The frame resumes with `back`.
    Back { frame: FrameId, back: u64 },
    /// A frame reported `left`; `credited` went back to the pool.
    Settle { frame: FrameId, left: u64, credited: u64 },
}

pub struct Ledger {
    mode: Mode,
    budget: u64,
    /// The tree's pool, then one for each limited call that is running, innermost last. Every step
    /// draws on and returns to the last.
    pools: Vec<u64>,
    held: Vec<u64>,
    /// The frames that were answered `call-limit`.
    limited: Vec<FrameId>,
    events: Vec<Event>,
}

impl Ledger {
    /// `budget` is the root verb's fuel B: the pool every frame of the tree draws from.
    pub fn new(budget: u64, mode: Mode) -> Self {
        Self { mode, budget, pools: vec![budget], held: Vec::new(), limited: Vec::new(), events: Vec::new() }
    }

    /// H18 step 2: the frame's grant is `min(pool, verb fuel)`. `None` when that is 0.
    pub fn start(&mut self, verb: &str, verb_fuel: u64) -> Option<(FrameId, u64)> {
        if self.mode == Mode::PerFrame {
            return self.start_fresh(verb, verb_fuel);
        }
        let grant = (*self.current()).min(verb_fuel);
        if grant == 0 {
            self.events.push(Event::Refused { verb: verb.into() });
            return None;
        }
        *self.current() -= grant;
        Some(self.grant(verb, grant))
    }

    /// A frame that gets its verb's own fuel and charges no pool: what a host without the ledger does.
    fn start_fresh(&mut self, verb: &str, verb_fuel: u64) -> Option<(FrameId, u64)> {
        if verb_fuel == 0 {
            self.events.push(Event::Refused { verb: verb.into() });
            return None;
        }
        Some(self.grant(verb, verb_fuel))
    }

    fn grant(&mut self, verb: &str, fuel: u64) -> (FrameId, u64) {
        self.held.push(fuel);
        let frame = self.held.len() - 1;
        self.events.push(Event::Grant { frame, verb: verb.into(), fuel });
        (frame, fuel)
    }

    /// H18 step 3a: the frame lends `min(lent, held)` to the tree and holds nothing.
    pub fn lend(&mut self, frame: FrameId, lent: u64) -> u64 {
        let taken = match self.mode {
            Mode::Tree => {
                let l = lent.min(self.held[frame]);
                *self.current() += l;
                self.held[frame] = 0;
                l
            }
            Mode::PerFrame => lent,
        };
        self.events.push(Event::Lend { frame, lent, taken });
        taken
    }

    /// H18 step 3d: the frame resumes with what the pool still holds of its loan.
    pub fn reclaim(&mut self, frame: FrameId, loan: u64) -> u64 {
        let back = match self.mode {
            Mode::Tree => {
                let b = (*self.current()).min(loan);
                *self.current() -= b;
                self.held[frame] = b;
                b
            }
            Mode::PerFrame => loan,
        };
        self.events.push(Event::Back { frame, back });
        back
    }

    /// H18 step 4: what the frame did not use goes back to the pool, never more than it holds.
    pub fn settle(&mut self, frame: FrameId, left: u64) {
        let credited = match self.mode {
            Mode::Tree => {
                let c = left.min(self.held[frame]);
                *self.current() += c;
                self.held[frame] = 0;
                c
            }
            Mode::PerFrame => 0,
        };
        self.events.push(Event::Settle { frame, left, credited });
    }

    fn current(&mut self) -> &mut u64 {
        self.pools.last_mut().expect("the tree's pool")
    }

    /// Start a limited call: move at most `fuel` into a pool of its own. Whether it got all of `fuel`.
    pub fn open_call(&mut self, fuel: u64) -> bool {
        assert_eq!(self.mode, Mode::Tree, "limited calls are modelled for the shared ledger only");
        let got = (*self.current()).min(fuel);
        *self.current() -= got;
        self.pools.push(got);
        got == fuel
    }

    /// End the innermost limited call: what is left goes back to the pool it came from. Whether the
    /// call had used it all.
    pub fn close_call(&mut self) -> bool {
        assert!(self.pools.len() > 1, "no limited call is running");
        let left = self.pools.pop().expect("the call's pool");
        *self.current() += left;
        left == 0
    }

    /// `frame` was answered `call-limit`.
    pub fn answer_call_limit(&mut self, frame: FrameId) {
        self.limited.push(frame);
    }

    /// Whether the host answered `frame` a `call-limit`. A verb that returns that code then fails with
    /// `cpu-budget`, so no verb passes it to its own caller.
    pub fn answered_call_limit(&self, frame: FrameId) -> bool {
        self.limited.contains(&frame)
    }

    /// What no frame holds: the tree's pool and the running calls'.
    pub fn pool(&self) -> u64 {
        self.pools.iter().sum()
    }
    pub fn held(&self, frame: FrameId) -> u64 {
        self.held[frame]
    }
    pub fn held_total(&self) -> u64 {
        self.held.iter().sum()
    }
    pub fn budget(&self) -> u64 {
        self.budget
    }
    /// H18 step 6. Whatever a frame held and never settled counts as spent.
    pub fn consumed(&self) -> u64 {
        self.budget - self.pool()
    }
    pub fn events(&self) -> &[Event] {
        &self.events
    }
}

/// One verb the tree can reach: its compiled artifact and the fuel and memory its deployment sets.
#[derive(Clone)]
pub struct Route {
    wasm: Arc<Vec<u8>>,
    envelope: Arc<Envelope>,
    pub fuel: u64,
    pub memory: u64,
}

#[derive(Clone, Default)]
struct Routes(Arc<BTreeMap<String, Route>>);

/// What a tree answered and what the ledger saw.
pub struct Outcome {
    pub result: Result<Vec<u8>, Inv>,
    pub consumed: u64,
    pub events: Vec<Event>,
}

impl Outcome {
    pub fn ok(&self) -> &[u8] {
        match &self.result {
            Ok(b) => b,
            Err(e) => panic!("expected success, got {}: {}", e.code, e.message),
        }
    }
    pub fn err(&self) -> &Inv {
        match &self.result {
            Err(e) => e,
            Ok(b) => panic!("expected an error, got {:?}", String::from_utf8_lossy(b)),
        }
    }
    pub fn grants(&self) -> Vec<(FrameId, String, u64)> {
        self.events.iter().filter_map(|e| if let Event::Grant { frame, verb, fuel } = e { Some((*frame, verb.clone(), *fuel)) } else { None }).collect()
    }
    pub fn lends(&self) -> Vec<(FrameId, u64)> {
        self.events.iter().filter_map(|e| if let Event::Lend { frame, taken, .. } = e { Some((*frame, *taken)) } else { None }).collect()
    }
    pub fn backs(&self) -> Vec<(FrameId, u64)> {
        self.events.iter().filter_map(|e| if let Event::Back { frame, back } = e { Some((*frame, *back)) } else { None }).collect()
    }
    pub fn settles(&self) -> Vec<(FrameId, u64)> {
        self.events.iter().filter_map(|e| if let Event::Settle { frame, left, .. } = e { Some((*frame, *left)) } else { None }).collect()
    }
}

/// A tree of verbs run through the runner pair, with a ledger standing behind its imports.
///
/// The runner's `fuel.compose` is answered by the ledger.
#[derive(Clone)]
pub struct Tree {
    routes: Routes,
    ledger: Arc<Mutex<Ledger>>,
    withheld: bool,
    corrupt_hash: bool,
}

fn forbidden() -> Failure {
    ("forbidden".into(), "capability 'compose' is not granted to this verb".into())
}

impl Tree {
    pub fn new(budget: u64, mode: Mode) -> Self {
        Self { routes: Routes::default(), ledger: Arc::new(Mutex::new(Ledger::new(budget, mode))), withheld: false, corrupt_hash: false }
    }

    /// Make `verb` reach `wasm` under `fuel` and the harness's usual memory.
    pub fn route(self, verb: &str, wasm: &[u8], fuel: u64) -> Self {
        self.route_with_memory(verb, wasm, fuel, fixtures::MEMORY)
    }

    /// `route` under a memory cap of `memory` bytes.
    pub fn route_with_memory(mut self, verb: &str, wasm: &[u8], fuel: u64, memory: u64) -> Self {
        let envelope = Arc::new(fixtures::compiled(wasm));
        let mut routes = (*self.routes.0).clone();
        routes.insert(verb.into(), Route { wasm: Arc::new(wasm.to_vec()), envelope, fuel, memory });
        self.routes = Routes(Arc::new(routes));
        self
    }

    /// Every compose is refused as a verb without the grant would be.
    pub fn withholding_compose(mut self) -> Self {
        self.withheld = true;
        self
    }

    /// Every frame's header carries a hash the artifact does not match, so the runner refuses it
    /// before it builds a store.
    pub fn with_wrong_hash(mut self) -> Self {
        self.corrupt_hash = true;
        self
    }

    pub fn ledger(&self) -> MutexGuard<'_, Ledger> {
        self.ledger.lock().expect("ledger")
    }

    /// Run `verb` as the root of the tree.
    pub fn run(&self, verb: &str, input: &str) -> Outcome {
        let reply = self.run_frame(verb, input.as_bytes());
        let ledger = self.ledger();
        match reply {
            Ok(r) => Outcome { result: r.result, consumed: ledger.consumed(), events: ledger.events().to_vec() },
            Err((code, message)) => Outcome { result: Err(Inv { code, message }), consumed: ledger.consumed(), events: ledger.events().to_vec() },
        }
    }

    /// What one frame of `verb` costs on this machine: the demo's `burn n`, measured natively.
    pub fn cost_of(verb_wasm: &[u8], input: &str) -> u64 {
        let (r, used) = Direct::get().run_measured(verb_wasm, input.as_bytes(), fixtures::FUEL, fixtures::MEMORY);
        r.ok();
        used
    }

    fn run_frame(&self, verb: &str, input: &[u8]) -> Result<crate::engine::Reply, Failure> {
        let route = self.routes.0.get(verb).ok_or_else(|| ("not-found".to_string(), format!("no route {verb}")))?.clone();
        let started = self.ledger().start(verb, route.fuel);
        let Some((frame, grant)) = started else {
            return Err(("cpu-budget".into(), "the tree's fuel is spent".into()));
        };
        Ok(self.run_granted(frame, grant, &route, input))
    }

    fn run_granted(&self, frame: FrameId, grant: u64, route: &Route, input: &[u8]) -> crate::engine::Reply {
        let mut sha = route.envelope.sha256;
        if self.corrupt_hash {
            sha[0] ^= 0x01;
        }
        let header = RunHeader { expected_sha256: sha, ..RunHeader::new(&route.envelope.artifact, grant, route.memory) };
        let mut reply = Pair::get().run(&header, &route.envelope.artifact, input, self.doubles(frame));
        if let Err(e) = &mut reply.result {
            // The runner does not mint `call-limit`, so the host refuses one the verb made up (H7).
            if e.code == "call-limit" {
                if self.ledger().answered_call_limit(frame) {
                    e.code = "cpu-budget".into();
                    e.message = "a call of this verb used up its fuel limit".into();
                } else {
                    e.message = crate::frame::forged_sentence("call-limit", &e.message);
                    e.code = "invalid-input".into();
                }
            }
        }
        reply
    }

    fn doubles(&self, frame: FrameId) -> Doubles {
        let (a, b) = (self.clone(), self.clone());
        Doubles::default()
            .with_metered(move |verb, input, limits, lent| match limits {
                Some(limits) => a.fuel_compose_limited(frame, verb, input, limits, lent),
                None => a.fuel_compose(frame, verb, input, lent),
            })
            .with_settle(move |left| b.ledger().settle(frame, left))
    }

    fn granted(&self) -> Result<(), Failure> {
        if self.withheld {
            Err(forbidden())
        } else {
            Ok(())
        }
    }

    fn answer(reply: crate::engine::Reply) -> Result<Vec<u8>, Failure> {
        reply.result.map_err(|e| (e.code, e.message))
    }

    /// `fuel.compose-limited` from `caller`: the checks of compose, then the limits, then the child and all
    /// below it in a pool of at most `limits.fuel`. A host without the ledger (`PerFrame`) is not modelled.
    pub fn fuel_compose_limited(
        &self,
        caller: FrameId,
        verb: &str,
        input: &[u8],
        limits: CallLimits,
        lent: u64,
    ) -> (Result<Vec<u8>, Failure>, u64) {
        let loan = self.ledger().lend(caller, lent);
        let reply = self.granted().and_then(|()| {
            if (limits.fuel, limits.wall_ms) == (None, None) || limits.fuel == Some(0) || limits.wall_ms == Some(0) {
                return Err(("invalid-input".into(), "a limited call needs a fuel or a time limit, each above zero".into()));
            }
            let whole = limits.fuel.map(|fuel| self.ledger().open_call(fuel));
            let reply = self.run_frame(verb, input).and_then(Self::answer);
            let used_up = whole.map(|whole| self.ledger().close_call() && whole);
            match reply {
                Err((code, _)) if code == "cpu-budget" && used_up == Some(true) => {
                    Err(("call-limit".into(), "the call used up its fuel limit".into()))
                }
                reply => reply,
            }
        });
        if reply.as_ref().is_err_and(|(code, _)| code == "call-limit") {
            self.ledger().answer_call_limit(caller);
        }
        let back = self.ledger().reclaim(caller, loan);
        (reply, back)
    }

    /// `fuel.compose` from `caller`, which has `lent` to spend on the child: H18 step 3.
    pub fn fuel_compose(&self, caller: FrameId, verb: &str, input: &[u8], lent: u64) -> (Result<Vec<u8>, Failure>, u64) {
        let loan = self.ledger().lend(caller, lent);
        let reply = self.granted().and_then(|()| self.run_frame(verb, input).and_then(Self::answer));
        let back = self.ledger().reclaim(caller, loan);
        (reply, back)
    }
}

/// Who answers for a tree's fuel in a native run. The ledger is one; [`Restactd`] is the other.
pub trait Fuel: Send + Sync {
    fn start(&self, verb: &str, verb_fuel: u64) -> Option<(FrameId, u64)>;
    fn lend(&self, frame: FrameId, store_fuel: u64) -> u64;
    fn reclaim(&self, frame: FrameId, loan: u64) -> u64;
    fn settle(&self, frame: FrameId, left: u64);
    fn consumed(&self) -> u64;
}

impl Fuel for Mutex<Ledger> {
    fn start(&self, verb: &str, verb_fuel: u64) -> Option<(FrameId, u64)> {
        self.lock().expect("ledger").start(verb, verb_fuel)
    }
    fn lend(&self, frame: FrameId, store_fuel: u64) -> u64 {
        self.lock().expect("ledger").lend(frame, store_fuel)
    }
    fn reclaim(&self, frame: FrameId, loan: u64) -> u64 {
        self.lock().expect("ledger").reclaim(frame, loan)
    }
    fn settle(&self, frame: FrameId, left: u64) {
        self.lock().expect("ledger").settle(frame, left);
    }
    fn consumed(&self) -> u64 {
        self.lock().expect("ledger").consumed()
    }
}

/// restactd's own algorithm, written from `reserve_fuel` and `refund_fuel` (`wasm_exec.rs`): there is
/// no per-frame record, because the store's fuel is the frame's holding.
pub struct Restactd {
    budget: u64,
    pool: Mutex<u64>,
}

impl Restactd {
    pub fn new(budget: u64) -> Self {
        Self { budget, pool: Mutex::new(budget) }
    }
    fn reserve(&self, want: u64) -> u64 {
        let mut p = self.pool.lock().expect("pool");
        let got = want.min(*p);
        *p -= got;
        got
    }
    fn refund(&self, n: u64) {
        *self.pool.lock().expect("pool") += n;
    }
}

impl Fuel for Restactd {
    fn start(&self, _verb: &str, verb_fuel: u64) -> Option<(FrameId, u64)> {
        let g = self.reserve(verb_fuel);
        (g > 0).then_some((0, g))
    }
    fn lend(&self, _frame: FrameId, store_fuel: u64) -> u64 {
        self.refund(store_fuel);
        store_fuel
    }
    fn reclaim(&self, _frame: FrameId, loan: u64) -> u64 {
        self.reserve(loan)
    }
    fn settle(&self, _frame: FrameId, left: u64) {
        self.refund(left);
    }
    fn consumed(&self) -> u64 {
        self.budget - *self.pool.lock().expect("pool")
    }
}

/// The same tree run natively, in restactd's engine shape, with a compose that lends the store's
/// fuel to `fuel` and takes back what it answers.
pub struct DirectTree {
    routes: Routes,
    fuel: Arc<dyn Fuel>,
}

impl DirectTree {
    pub fn new(fuel: Arc<dyn Fuel>) -> Self {
        Self { routes: Routes::default(), fuel }
    }

    pub fn route(mut self, verb: &str, wasm: &[u8], fuel: u64) -> Self {
        let mut routes = (*self.routes.0).clone();
        routes.insert(verb.into(), Route { wasm: Arc::new(wasm.to_vec()), envelope: Arc::new(Envelope { sha256: [0; 32], imports: vec![], functions: vec![], artifact: vec![] }), fuel, memory: fixtures::MEMORY });
        self.routes = Routes(Arc::new(routes));
        self
    }

    /// Run `verb` as the root. The answer, and the fuel the tree consumed.
    pub fn run(&self, verb: &str, input: &str) -> (Result<Vec<u8>, Inv>, u64) {
        let r = self.frame(verb, input.as_bytes()).map_err(|(code, message)| Inv { code, message });
        (r, self.fuel.consumed())
    }

    fn frame(&self, verb: &str, input: &[u8]) -> Result<Vec<u8>, Failure> {
        let route = self.routes.0.get(verb).ok_or_else(|| ("not-found".to_string(), format!("no route {verb}")))?;
        let (frame, grant) = self.fuel.start(verb, route.fuel).ok_or_else(|| ("cpu-budget".to_string(), "the tree's fuel is spent".to_string()))?;
        let (me, hook_fuel) = (self.clone_handle(), self.fuel.clone());
        let hook: LinkHook = Arc::new(move |l| {
            let (me, fuel) = (me.clone_handle(), hook_fuel.clone());
            l.allow_shadowing(true);
            l.instance("rest-act:plugin/compose@0.1.0")?.func_wrap(
                "invoke",
                move |mut c: StoreContextMut<'_, State>, (verb, input): (String, Vec<u8>)| -> wasmtime::Result<(Result<Vec<u8>, InvocationError>,)> {
                    let lent = c.get_fuel()?;
                    c.set_fuel(0)?;
                    let loan = fuel.lend(frame, lent);
                    let reply = me.frame(&verb, &input);
                    c.set_fuel(fuel.reclaim(frame, loan))?;
                    Ok((reply.map_err(|(code, message)| InvocationError { code, message }),))
                },
            )?;
            l.allow_shadowing(false);
            Ok(())
        });
        let called = Direct::get().run_hooked(&route.wasm, input, grant, route.memory, Doubles::default(), hook);
        self.fuel.settle(frame, called.fuel_left.unwrap_or(0));
        called.reply.result.map_err(|e| (e.code, e.message))
    }

    fn clone_handle(&self) -> Self {
        Self { routes: self.routes.clone(), fuel: self.fuel.clone() }
    }
}
