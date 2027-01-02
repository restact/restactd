//! In-memory verb registry (Phase 1 spike, hardened in Phase 4 Milestone A).
//!
//! A verb is DEFINED on an object-path (e.g. `docs/{id}`) under a verb name
//! (e.g. `wordCount`). Resolution walks up the path hierarchy per the draft
//! §Verb Resolution: invoking `docs/123:wordCount` searches `docs/123`, then
//! `docs`, then the root, and uses the first definition found. A definition
//! path segment may be a wildcard (`{id}`) that matches any single concrete
//! segment, giving bound-verb pattern matching.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::ControlFlow;
use std::sync::{Arc, RwLock};

use crate::policy::{Policy, PropScope, PropertyDef};
use crate::sync::RwLockExt;
use crate::wasm_exec::{Limits, VerbKind, HOOK_ON_CHANGE, HOOK_ON_CREATE, HOOK_ON_DELETE};

mod change_marks;
mod property_rule;
mod removal_trail;
use change_marks::Marks;
pub(crate) use property_rule::{rule_named, PropertyRule};
use property_rule::{Candidate, Level};
use removal_trail::Trail;
pub(crate) use removal_trail::TrailMark;

/// A verb's declared input/output JSON Schemas (ADR-0137): documentation only,
/// already validated at the management plane. `None` = none declared.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VerbSchemas {
    pub input: Option<Arc<serde_json::Value>>,
    pub output: Option<Arc<serde_json::Value>>,
}

/// One segment of a verb's definition path.
#[derive(Clone, Debug, Eq)]
#[cfg_attr(not(test), derive(PartialEq))]
pub enum Seg {
    /// A literal object-name segment.
    Lit(String),
    /// A `{id}` wildcard matching any single concrete segment.
    Wild,
}

/// Test-only work counters: how many `Seg` equality checks, `pattern_matches` calls, entry visits
/// (`Entries::iter`, `iter_all`, `indexed`) and trie nodes met by a look-up of a concrete path the current thread made.
/// They count comparisons, never time, so a test pins a cost shape without a clock.
#[cfg(test)]
pub(crate) mod work {
    use std::cell::Cell;

    thread_local! {
        pub(super) static SEG_EQ: Cell<u64> = const { Cell::new(0) };
        pub(super) static PATTERN_MATCH: Cell<u64> = const { Cell::new(0) };
        pub(super) static ENTRY_VISIT: Cell<u64> = const { Cell::new(0) };
        pub(super) static NODE_VISIT: Cell<u64> = const { Cell::new(0) };
    }

    pub(crate) fn reset() {
        SEG_EQ.with(|c| c.set(0));
        PATTERN_MATCH.with(|c| c.set(0));
        ENTRY_VISIT.with(|c| c.set(0));
        NODE_VISIT.with(|c| c.set(0));
    }

    /// `Seg` equality checks since the last reset: the entry comparisons of an exact-key scan.
    pub(crate) fn seg_eq() -> u64 {
        SEG_EQ.with(Cell::get)
    }

    /// `pattern_matches` calls since the last reset: the per-entry cost of a resolve walk.
    pub(crate) fn pattern_match() -> u64 {
        PATTERN_MATCH.with(Cell::get)
    }

    /// Entries counted since the last reset: each step of `iter` and `iter_all`, and each `indexed` call.
    pub(crate) fn entry_visit() -> u64 {
        ENTRY_VISIT.with(Cell::get)
    }

    /// Trie nodes met since the last reset by look-ups of a concrete path.
    pub(crate) fn node_visit() -> u64 {
        NODE_VISIT.with(Cell::get)
    }
}

#[cfg(test)]
impl PartialEq for Seg {
    fn eq(&self, other: &Self) -> bool {
        work::SEG_EQ.with(|c| c.set(c.get() + 1));
        match (self, other) {
            (Seg::Lit(a), Seg::Lit(b)) => a == b,
            (Seg::Wild, Seg::Wild) => true,
            _ => false,
        }
    }
}

/// Why a restored record carries no runnable code (ADR-0016): its blob read failed, or the blob is absent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeFault {
    ReadError,
    Missing,
}

/// The grants a verb's record holds (`?compose=`, `?object=`, `?event=`, `?llm=`), before the code's imports
/// narrow them. Mirrors the stored record's `granted_*` fields.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeclaredGrants {
    pub compose: bool,
    pub data: bool,
    pub event: bool,
    pub llm: bool,
    /// The capabilities the record holds a decision for; an omitted flag keeps the stored grant only for these.
    pub held: HeldGrants,
    /// False for a record stored before ADR-0205, whose grant for a capability it never declared is the old default.
    pub settled: bool,
}

impl DeclaredGrants {
    /// The grants a code or policy write carries forward: the stored ones, unchanged. A record stored before
    /// ADR-0205 gets the omitted-flag rule for a capability its code never declared, so code that first declares
    /// `event` or `llm` is not granted it by the old default.
    pub fn carried(self) -> Self {
        if self.settled {
            return self;
        }
        let h = self.held;
        Self {
            settled: true,
            compose: !h.compose || self.compose,
            data: !h.data || self.data,
            event: h.event && self.event,
            llm: h.llm && self.llm,
            held: h,
        }
    }
}

/// The gated capabilities that some deployment of a verb's code declared (ADR-0205). A replacement that omits a
/// flag keeps the record's grant for these, and applies the omitted-flag rule to any other.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeldGrants {
    pub compose: bool,
    pub data: bool,
    pub event: bool,
    pub llm: bool,
}

impl HeldGrants {
    pub(crate) fn union(self, o: Self) -> Self {
        Self {
            compose: self.compose || o.compose,
            data: self.data || o.data,
            event: self.event || o.event,
            llm: self.llm || o.llm,
        }
    }

    /// The grant-flag names, as the record stores them.
    pub(crate) fn names(self) -> Vec<String> {
        [("compose", self.compose), ("object", self.data), ("event", self.event), ("llm", self.llm)]
            .into_iter()
            .filter(|(_, on)| *on)
            .map(|(n, _)| n.to_string())
            .collect()
    }

    pub(crate) fn from_names(names: &[String]) -> Self {
        let has = |n: &str| names.iter().any(|x| x == n);
        Self { compose: has("compose"), data: has("object"), event: has("event"), llm: has("llm") }
    }
}

/// Who wrote a verb's current code, relative to its owner (ADR-0196 D2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CodeWriter {
    /// The owner, with a full-authority credential.
    OwnerFull,
    /// The owner, under a delegation.
    OwnerDelegated,
    /// Another principal, or none recorded.
    #[default]
    NotOwner,
}

/// A deployed verb.
pub struct DeployedVerb {
    /// Content hash: the lazy-compile cache key (and the content-addressed store
    /// key). Identical components share one compiled artifact / InstancePre.
    pub sha256: String,
    /// Invocation taxonomy: a function (GET) or an action (POST).
    pub kind: VerbKind,
    pub limits: Limits,
    /// Interface ids the component imports (the capability manifest).
    pub imports: Vec<String>,
    /// Verb ids this verb is permitted to invoke via `compose.invoke`.
    pub allowed_calls: HashSet<String>,
    /// The subset of `allowed_calls` recorded as action calls when the verb was written (ADR-0043).
    pub action_calls: HashSet<String>,
    /// The owner each exact declared edge resolved to when the verb was written (ADR-0197).
    pub call_owners: std::collections::BTreeMap<String, String>,
    /// Authorization policy (MOO subset; ADR-0017).
    pub policy: Policy,
    /// Whether the host GRANTS the compose capability: declared AND imported (E-3).
    pub granted_compose: bool,
    /// Whether the host GRANTS the object-data capability (⊆ declared; ADR-0023).
    pub granted_data: bool,
    /// Whether the host GRANTS the event-publish capability (⊆ declared; ADR-0030).
    pub granted_event: bool,
    /// Whether the host GRANTS the `llm` typed-connector capability (⊆
    /// declared; ADR-0095). A `function`-kind verb can never have this true in
    /// practice — deploy refuses a `function` that declares `llm` (D4).
    pub granted_llm: bool,
    /// The declared grants the four above are derived from. A code-only replacement or a policy write
    /// re-derives the effective grants from these, so an import a replacement drops and a later one
    /// restores does not withdraw the grant for good.
    pub declared: DeclaredGrants,
    /// The HTTP-verb declaration (ADR-0161 D4); `None` for a verb that is not one.
    pub http: Option<crate::http_verb::HttpDecl>,
    /// The source language the verb was authored in (MIME; ADR-0010), e.g.
    /// `application/wasm` or `text/javascript`. Surfaced in discovery.
    pub source_media_type: String,
    /// Content hash of the source representation for a source-language verb
    /// (ADR-0024); `sha256` is then the shared runner component. `None` for a
    /// wasm verb. Its presence is what marks a verb as interpreted.
    pub source_sha256: Option<String>,
    /// The output media type the author declared (e.g. `text/html`); `None` when none was. A response reads
    /// [`Self::effective_produces`].
    pub produces: Option<String>,
    /// Deployer-authored description (ADR-0102), declared at deploy
    /// (`?description=`). `None` for a verb with none declared, and always
    /// `None` for a native (host-registered) verb (that ADR carries no
    /// native-verb description surface).
    pub description: Option<String>,
    /// Feature tokens the verb requires (`requiresFeatures`); empty for a native verb.
    pub requires: Vec<String>,
    /// Declared input/output JSON Schemas (ADR-0137); none for a native verb.
    pub schemas: VerbSchemas,
    /// Declared data properties on this verb's object (ADR-0020). Empty = none.
    /// Shared with every reader, so an unused `default` is never copied.
    pub data_properties: Vec<Arc<PropertyDef>>,
    /// Runs-as-owner (ADR-0044): the verb executes with its OWNER's authority
    /// (setuid-style; the owner opted in at deploy with `?runs_as=owner`). The
    /// execute policy is still checked against the real caller, and billing
    /// stays the caller's. Default false = today's runs-as-caller.
    pub runs_as_owner: bool,
    /// The invoker grant (ADR-0084): this verb may read `identity.invoker()` —
    /// the frame originator of an authority-switched invocation — opted in at
    /// deploy with `?invoker=1`. Deny-by-default: false means `invoker()`
    /// is refused in every frame this verb runs in, regardless of whether an
    /// ancestor frame switched authority.
    pub invoker_grant: bool,
    /// The accounts whose calls pass the originator on to this verb (`invokerVia`, ADR-0084 rule 7, ADR-0241).
    pub invoker_via: Vec<String>,
    /// ADR-0109 D6 c: the elevated-code stamp (`elevatedUnderGrant`) -- the
    /// delegation under which this verb was last written while running as its
    /// owner (or as a lifecycle hook). Checked at every authority switch into
    /// it and every firing of it as a hook. `None` for an unstamped verb.
    pub elevated: Option<crate::store::DelegatedWrite>,
    /// ADR-0111 D4: a paused lifecycle hook is not fired. Never in `VerbInfo`.
    pub paused: bool,
    /// The owner wrote the verb's code, declarations and data-property declarations (ADR-0191 D7),
    /// derived from the record's writer fields. False for a native verb.
    pub owner_authored: bool,
    /// Who wrote the current code (ADR-0196 D3), from the record's writer fields. `NotOwner` for a native verb, which the
    /// lent-authority check never reads.
    pub code_writer: CodeWriter,
    /// Anonymous owns it and no named principal replaced its code, so a `code:` publish entry (ADR-0223 D3) and
    /// `invoker()` below it (ADR-0241 D3) take it as the owner's. The lent-authority check never reads this.
    pub anonymous_code: bool,
    /// Set on a fenced entry: the record is indexed for its declarations, policy and place in resolution,
    /// but its code could not be read, so it never runs (ADR-0016).
    pub code_fault: Option<CodeFault>,
    /// Native (host-implemented) verb (ADR-0052): when set, the verb is dispatched
    /// to this host Rust function instead of compiling/instantiating wasm — but
    /// still resolves, composes, ACL-gates, and bills like any verb. `None` for an
    /// ordinary wasm/source verb. Native verbs are registered at startup (never
    /// uploaded); an upload never takes their key, and shadows one at a more specific route only if it opted in.
    pub native: Option<crate::wasm_exec::NativeHandler>,
}

impl DeployedVerb {
    /// What the trusted-authors rule reads (ADR-0227).
    pub(crate) fn author_facts(&self) -> crate::policy::AuthorFacts<'_> {
        crate::policy::AuthorFacts {
            owner: &self.policy.owner,
            code_writer: self.code_writer,
            anonymous_code: self.anonymous_code,
            compose: self.granted_compose,
            data: self.granted_data,
            event: self.granted_event,
            llm: self.granted_llm,
            runs_as_owner: self.runs_as_owner,
            native: self.native.is_some(),
            verifies: self.http.as_ref().is_some_and(|h| h.verify.is_some()),
        }
    }

    /// The output media type a response carries when the verb sets none.
    pub(crate) fn effective_produces(&self) -> Option<String> {
        crate::write_rules::effective_produces(self.produces.as_deref(), &self.source_media_type)
    }
}

/// What a verb binds to (draft addressing forms), derived from its definition
/// path: a single `entity` (path ends in a `{id}` wildcard), a `collection`
/// (a literal object-path), or `unbound` (the service root).
#[derive(Clone, Copy, Debug)]
pub enum Binding {
    Entity,
    Collection,
    Unbound,
}

impl Binding {
    pub fn as_str(self) -> &'static str {
        match self {
            Binding::Entity => "entity",
            Binding::Collection => "collection",
            Binding::Unbound => "unbound",
        }
    }
}

/// A same-level pattern pair whose winner ADR-0118 D8 may have changed
/// ([`Registry::precedence_changes`]). Both fields are routes, `first` sorting before `second`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrecedencePair {
    pub first: String,
    pub second: String,
    /// The route that wins under D8: the leftmost literal.
    pub d8: String,
    /// The route the earlier literal-count rule picked, or `None` when the counts tie and the
    /// registry order decided.
    pub earlier_rule: Option<String>,
}

/// A read-only view of a deployed verb, for the discovery document.
pub struct VerbInfo {
    pub route: String,
    pub name: String,
    pub kind: VerbKind,
    pub binding: Binding,
    pub imports: Vec<String>,
    pub allowed_calls: Vec<String>,
    /// The subset of `allowed_calls` recorded as action calls (ADR-0043).
    pub action_calls: Vec<String>,
    pub limits: Limits,
    pub source_media_type: String,
    /// The hash `GET :verb/code` serves: of the source for a source-language verb, else of the component.
    pub code_sha256: String,
    /// Effective (granted) capability flags. For a source-language verb these are
    /// the EFFECTIVE caps (the shared runner imports the superset), so discovery
    /// can advertise the attenuated manifest rather than the runner's world.
    pub granted_compose: bool,
    pub granted_data: bool,
    pub granted_event: bool,
    pub granted_llm: bool,
    /// The HTTP-verb declaration (ADR-0161 D4), mirrored from the deployment record; nothing reads
    /// it until discovery lists HTTP verbs.
    #[allow(dead_code)]
    pub http: Option<crate::http_verb::HttpDecl>,
    /// Output media type the invocation response carries, a script's default included (ADR-0198); `None` →
    /// `application/octet-stream`.
    pub produces: Option<String>,
    /// Deployer-authored description (ADR-0102), surfaced in discovery as
    /// `description`. `None` for a verb with none declared — the key is then
    /// OMITTED from the descriptor, never emitted as `null`/`""`.
    pub description: Option<String>,
    /// Feature tokens the verb requires, surfaced as `requiresFeatures` when non-empty.
    pub requires: Vec<String>,
    /// Declared input/output schemas (ADR-0137), surfaced as `inputSchema`/`outputSchema`.
    pub schemas: VerbSchemas,
    pub data_properties: Vec<Arc<PropertyDef>>,
    /// Runs-as-owner (ADR-0044), surfaced in discovery as `runsAs: "owner"`.
    pub runs_as_owner: bool,
    /// The invoker grant (ADR-0084), surfaced in discovery as `invoker: true`.
    pub invoker_grant: bool,
    /// ADR-0109 D6 c: the elevated-code stamp, whole -- server-side use only
    /// (registration recording); the wire shows `elevated.actor` as `boundVia`
    /// on `meta` and never the grant id.
    pub elevated: Option<crate::store::DelegatedWrite>,
    /// The verb's execute/read/write policy (ADR-0139): discovery lists the verb only to a
    /// principal that policy admits. Read from the same registry entry as the rest of the descriptor.
    pub policy: crate::policy::Policy,
    /// Whether the owner wrote the code and every declaration (ADR-0191 D7); the ownership marker needs it.
    pub owner_authored: bool,
    /// A lifecycle hook paused by an operator reown (ADR-0111 D4); `meta` shows it, the descriptor never does.
    pub paused: bool,
    /// Who wrote the current code, `anonymous`'s code that nobody replaced, and a host-implemented verb: what the
    /// trusted-authors rule reads beside the fields above (ADR-0227).
    pub code_writer: CodeWriter,
    pub anonymous_code: bool,
    pub native: bool,
}

impl VerbInfo {
    /// Is this verb refused to signed-in callers other than its owner (ADR-0227 D7)? A hook's root and a delivery to a
    /// verifying verb never are.
    pub(crate) fn refused_to_others(&self, trusted: &crate::policy::TrustedAuthors) -> bool {
        let facts = self.author_facts();
        !(facts.verifies || crate::wasm_exec::is_lifecycle_hook(&self.name) || trusted.runs_for_others(&facts))
    }

    /// What the trusted-authors rule reads (ADR-0227).
    pub(crate) fn author_facts(&self) -> crate::policy::AuthorFacts<'_> {
        crate::policy::AuthorFacts {
            owner: &self.policy.owner,
            code_writer: self.code_writer,
            anonymous_code: self.anonymous_code,
            compose: self.granted_compose,
            data: self.granted_data,
            event: self.granted_event,
            llm: self.granted_llm,
            runs_as_owner: self.runs_as_owner,
            native: self.native,
            verifies: self.http.as_ref().is_some_and(|h| h.verify.is_some()),
        }
    }
}

/// How a definition write collides with a native verb (ADR-0052 sub-decision 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeConflict {
    /// The write names a native verb's own route; refused whatever the native's `shadow` says.
    Key,
    /// The write would define a route that wins over a `Shadow::Deny` native on some path.
    Shadow,
}

/// The kind of write whose conflict with a native verb is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeWrite {
    /// Defines or replaces code: `POST /act/modules`, `PUT :verb/code`, `POST :verb/rollback`.
    Define,
    /// `PUT :verb/policy`: also creates a definition at a route with no exact upload of its own (instance-path creation).
    Policy,
    /// Changes a definition that exists: `PUT :verb/props`.
    Edit,
    /// `DELETE :verb/code`.
    Remove,
}

struct Entry {
    /// The object-path the verb is DEFINED on, as a segment pattern.
    path: Vec<Seg>,
    verb: String,
    dv: Arc<DeployedVerb>,
    /// Whether this entry is a native (host-registered) verb (ADR-0052). An upload and a native may
    /// COEXIST at the same `(path, verb)` key (a record stored before the registration); the native is
    /// the definition there and the upload is dormant (see `Entries::dormant`).
    is_native: bool,
    /// For a native default: an upload that would win over it on some path is refused (`Shadow::Deny`).
    shadow_deny: bool,
    /// Registry write sequence at which this entry was last written (see [`Registry::mark`]).
    stamp: u64,
}

impl Entry {
    /// `def`, one of this entry's declarations, as it enters a property rule.
    fn candidate<'a>(&'a self, def: &'a Arc<PropertyDef>) -> Candidate<'a> {
        Candidate { def, path: &self.path, verb: &self.verb, owner: &self.dv.policy.owner, is_native: self.is_native }
    }
}

/// Clears the thread's reconcile floor when dropped (also on unwind).
struct FloorGuard(Option<u64>);

impl Drop for FloorGuard {
    fn drop(&mut self) {
        RECONCILE_FLOOR.with(|c| c.set(self.0));
    }
}

thread_local! {
    /// While set, an `insert` on this thread leaves an entry that was written locally after the
    /// floor alone (see [`Registry::with_floor`]).
    static RECONCILE_FLOOR: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// The stamps a verb's trie holds at one path: `[uploaded, native default]`.
type Slots = [Option<u64>; 2];

/// What a path trie holds at one path.
trait Held {
    fn is_none(&self) -> bool;
}

impl Held for Slots {
    fn is_none(&self) -> bool {
        self.iter().all(Option::is_none)
    }
}

impl Held for BTreeSet<u64> {
    fn is_none(&self) -> bool {
        self.is_empty()
    }
}

/// One node of a path trie: a literal segment's child, the wildcard child, and the stamps of the entries
/// defined at exactly this path. An exact key and a resolution step walk the path, never the entries.
#[derive(Default)]
struct Node<S = Slots> {
    lits: HashMap<String, Node<S>>,
    wild: Option<Box<Node<S>>>,
    slots: S,
}

impl<S: Held + Default> Node<S> {
    fn is_empty(&self) -> bool {
        self.lits.is_empty() && self.wild.is_none() && self.slots.is_none()
    }

    fn at(&self, path: &[Seg]) -> Option<&Self> {
        let mut n = self;
        for s in path {
            n = match s {
                Seg::Lit(l) => n.lits.get(l)?,
                Seg::Wild => n.wild.as_deref()?,
            };
        }
        Some(n)
    }

    fn at_or_insert(&mut self, path: &[Seg]) -> &mut Self {
        let mut n = self;
        for s in path {
            n = match s {
                Seg::Lit(l) => n.lits.entry(l.clone()).or_default(),
                Seg::Wild => n.wild.get_or_insert_with(Default::default),
            };
        }
        n
    }

    /// `take` something from what is held at `path`, dropping the nodes left empty.
    fn unset<T>(&mut self, path: &[Seg], take: impl FnOnce(&mut S) -> Option<T>) -> Option<T> {
        let Some((head, rest)) = path.split_first() else { return take(&mut self.slots) };
        match head {
            Seg::Lit(l) => {
                let c = self.lits.get_mut(l)?;
                let taken = c.unset(rest, take);
                if c.is_empty() {
                    self.lits.remove(l);
                }
                taken
            }
            Seg::Wild => {
                let c = self.wild.as_mut()?;
                let taken = c.unset(rest, take);
                if c.is_empty() {
                    self.wild = None;
                }
                taken
            }
        }
    }

    /// `each` pattern, with its depth, that covers `concrete` or an ancestor of it, until `each` breaks. A literal
    /// child comes before the wildcard: `Entries::walk` depends on that order.
    fn covering<'a>(
        &'a self,
        concrete: &[&str],
        depth: usize,
        each: &mut impl FnMut(usize, &'a S) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        #[cfg(test)]
        work::NODE_VISIT.with(|c| c.set(c.get() + 1));
        each(depth, &self.slots)?;
        let Some((head, rest)) = concrete.split_first() else { return ControlFlow::Continue(()) };
        if let Some(c) = self.lits.get(*head) {
            c.covering(rest, depth + 1, each)?;
        }
        if let Some(c) = &self.wild {
            c.covering(rest, depth + 1, each)?;
        }
        ControlFlow::Continue(())
    }

    /// `each` path of the trie.
    fn all<'a>(&'a self, each: &mut impl FnMut(&'a S)) {
        each(&self.slots);
        self.lits.values().chain(self.wild.as_deref()).for_each(|c| c.all(each));
    }
}

/// The registered entries, kept in write order, with the indexes that keep an insert, an exact lookup
/// and a resolution from scanning them (restactd#1787). Each entry costs one extra trie path (shared
/// among entries with a common prefix) and an 8-byte stamp slot, twice if it declares a property; a restore of N
/// records is O(N).
#[derive(Default)]
struct Entries {
    /// Write order: a replace moves an entry to the end, as a push after a removal would.
    by_stamp: BTreeMap<u64, Entry>,
    /// A trie per verb name.
    roots: HashMap<String, Node>,
    /// How many uploaded entries run each sha, so "no route references it" is a lookup.
    uploaded_refs: HashMap<String, usize>,
    /// Stamps of uploaded entries that sit at the exact key of a native verb. The native is the definition
    /// there (ADR-0052), so such an entry is never resolved, listed or served; it stays stored and becomes
    /// live again if the native is gone.
    dormant: std::collections::HashSet<u64>,
    /// How many natives with `shadow_deny` each verb name has, so a write of another name skips the shadow walk.
    deny_natives: HashMap<String, usize>,
    /// The entries that declare a property, of any verb name and a dormant upload included. A declaration missing
    /// here is an access rule not applied, so it changes with the entry itself: in `put`, `take` and `clear` alone.
    declaring: Node<BTreeSet<u64>>,
}

impl Entries {
    /// Whether a definition at exactly `path`, in one of `slots`, declares a `shared` property.
    fn shares_at(&self, path: &[Seg], slots: &[usize]) -> bool {
        self.entries_at(path, slots).any(|e| e.dv.data_properties.iter().any(|p| p.scope == PropScope::Shared))
    }

    /// The entries at exactly `path`, of any verb name, in one of `slots`.
    fn entries_at<'a>(&'a self, path: &'a [Seg], slots: &'a [usize]) -> impl Iterator<Item = &'a Entry> {
        self.roots
            .values()
            .filter_map(|root| root.at(path))
            .flat_map(|node| slots.iter().filter_map(|s| node.slots[*s]))
            .filter_map(|stamp| self.by_stamp.get(&stamp))
    }

    /// Every live entry in write order (a dormant upload is skipped). Each step is counted in tests, so an
    /// index regressing to a scan shows.
    fn iter(&self) -> impl Iterator<Item = &Entry> {
        let it = self.by_stamp.iter().filter(|(s, _)| !self.dormant.contains(s)).map(|(_, e)| e);
        #[cfg(test)]
        let it = it.inspect(|_| work::ENTRY_VISIT.with(|c| c.set(c.get() + 1)));
        it
    }

    /// Every entry, a dormant upload included.
    fn iter_all(&self) -> impl Iterator<Item = &Entry> {
        let it = self.by_stamp.values();
        #[cfg(test)]
        let it = it.inspect(|_| work::ENTRY_VISIT.with(|c| c.set(c.get() + 1)));
        it
    }

    /// The entry an index names. Counted in tests like a step of [`Self::iter`].
    fn indexed(&self, stamp: u64) -> &Entry {
        #[cfg(test)]
        work::ENTRY_VISIT.with(|c| c.set(c.get() + 1));
        &self.by_stamp[&stamp]
    }

    /// Depth and stamp of the entries that declare a property on a pattern covering `object_path` or an ancestor:
    /// the deepest patterns first, and in write order within a depth. A dormant upload counts, so registering a
    /// native never loosens who may read or write a property (ADR-0052).
    fn declaring_over(&self, object_path: &str) -> Vec<(Reverse<usize>, u64)> {
        let mut found = Vec::new();
        if !self.declaring.is_empty() {
            let _ = self.declaring.covering(&split_segments(object_path), 0, &mut |depth, stamps| {
                found.extend(stamps.iter().map(|s| (Reverse(depth), *s)));
                ControlFlow::Continue(())
            });
            found.sort_unstable();
        }
        found
    }

    /// Whether a native default with `shadow_deny` has a pattern that a definition at `q` would beat on some
    /// path: `q` is deeper, or of the same depth with the literal at the first segment where the two differ
    /// (they agree segment by segment otherwise). `q` equal to the native's own pattern is not a shadow.
    /// Walks only the verb's trie, down the segments of `q`.
    fn shadows_deny_native(&self, q: &[Seg], verb: &str) -> bool {
        if !self.deny_natives.contains_key(verb) {
            return false;
        }
        let Some(root) = self.roots.get(verb) else { return false };
        // `first_diff`: whether `q` holds the literal at the first segment where the paths differ.
        fn walk(es: &Entries, node: &Node, q: &[Seg], first_diff: Option<bool>) -> bool {
            let native_denies = node.slots[1].and_then(|s| es.by_stamp.get(&s)).is_some_and(|e| e.shadow_deny);
            if native_denies && (!q.is_empty() || first_diff == Some(true)) {
                return true;
            }
            let Some((head, rest)) = q.split_first() else { return false };
            match head {
                Seg::Lit(l) => {
                    node.lits.get(l).is_some_and(|c| walk(es, c, rest, first_diff))
                        || node.wild.as_deref().is_some_and(|c| walk(es, c, rest, first_diff.or(Some(true))))
                }
                Seg::Wild => {
                    node.lits.values().any(|c| walk(es, c, rest, first_diff.or(Some(false))))
                        || node.wild.as_deref().is_some_and(|c| walk(es, c, rest, first_diff))
                }
            }
        }
        walk(self, root, q, None)
    }

    /// The entry of the given kind at exactly `(path, verb)`.
    fn get(&self, path: &[Seg], verb: &str, native: bool) -> Option<&Entry> {
        let stamp = self.roots.get(verb)?.at(path)?.slots[usize::from(native)]?;
        self.by_stamp.get(&stamp)
    }

    fn take(&mut self, path: &[Seg], verb: &str, native: bool) -> Option<Entry> {
        let root = self.roots.get_mut(verb)?;
        let sibling = root.at(path).and_then(|n| n.slots[usize::from(!native)]);
        let stamp = root.unset(path, |slots| slots[usize::from(native)].take())?;
        if root.is_empty() {
            self.roots.remove(verb);
        }
        let e = self.by_stamp.remove(&stamp)?;
        if !e.dv.data_properties.is_empty() {
            let indexed = self.declaring.unset(path, |stamps| stamps.take(&stamp));
            debug_assert!(indexed.is_some(), "a declaring entry was not in the index");
        }
        self.dormant.remove(&stamp);
        if e.is_native {
            // The upload under a removed native is live again.
            if let Some(s) = sibling {
                self.dormant.remove(&s);
            }
            if e.shadow_deny {
                if let Some(n) = self.deny_natives.get_mut(verb) {
                    *n -= 1;
                    if *n == 0 {
                        self.deny_natives.remove(verb);
                    }
                }
            }
        }
        if !e.is_native {
            if let Some(n) = self.uploaded_refs.get_mut(&e.dv.sha256) {
                *n -= 1;
                if *n == 0 {
                    self.uploaded_refs.remove(&e.dv.sha256);
                }
            }
        }
        Some(e)
    }

    /// The definition that answers `verb` on `concrete`: the deepest, then the leftmost literal (the order of
    /// `covering`, see `rank`), then the native (ADR-0052).
    fn walk(&self, concrete: &[&str], verb: &str) -> Option<&Entry> {
        let mut won: Option<(usize, u64)> = None;
        let _ = self.roots.get(verb)?.covering(concrete, 0, &mut |depth, [uploaded, native]| {
            if let Some(stamp) = native.or(*uploaded) {
                if won.is_none_or(|(d, _)| depth > d) {
                    won = Some((depth, stamp));
                }
                if depth == concrete.len() {
                    return ControlFlow::Break(());
                }
            }
            ControlFlow::Continue(())
        });
        self.by_stamp.get(&won?.1)
    }

    /// Add `e`; its key's slot of that kind must be empty (`take` first).
    fn put(&mut self, e: Entry) {
        let node = self.roots.entry(e.verb.clone()).or_default().at_or_insert(&e.path);
        let sibling = node.slots[usize::from(!e.is_native)];
        let slot = &mut node.slots[usize::from(e.is_native)];
        debug_assert!(slot.is_none(), "put over an occupied slot: take it first");
        *slot = Some(e.stamp);
        // Of an upload and a native at one key, the upload is dormant.
        if let Some(s) = sibling {
            self.dormant.insert(if e.is_native { s } else { e.stamp });
        }
        if e.is_native && e.shadow_deny {
            *self.deny_natives.entry(e.verb.clone()).or_default() += 1;
        }
        if !e.is_native {
            *self.uploaded_refs.entry(e.dv.sha256.clone()).or_default() += 1;
        }
        if !e.dv.data_properties.is_empty() {
            self.declaring.at_or_insert(&e.path).slots.insert(e.stamp);
        }
        self.by_stamp.insert(e.stamp, e);
    }

    /// Drop every upload and keep the natives: they are the host's own registrations, not stored state, so
    /// a reset must not leave their keys open to a deployment.
    fn clear(&mut self) {
        let old = std::mem::take(self);
        let natives: Vec<Entry> = old.by_stamp.into_values().filter(|e| e.is_native).collect();
        for e in natives {
            self.put(e);
        }
    }

    /// Of `shas`, those no uploaded entry references (each once).
    fn unreferenced(&self, mut shas: Vec<String>) -> Vec<String> {
        shas.sort();
        shas.dedup();
        shas.retain(|s| !self.uploaded_refs.contains_key(s));
        shas
    }
}

/// A removed route's key: the verb and the rendered definition path (injective: a literal segment is never `{id}`).
type TombKey = (String, String);

/// Set in [`Registry`]'s state while the deployment list could not be read (ADR-0016). The other bits count
/// rebuilds, and the count is odd while one is in progress.
const LIST_UNREAD: u64 = 1 << 63;

/// Why a read that judges stored objects is refused (ADR-0016, ADR-0047).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unready {
    /// A rebuild (a reset's clear and wipe, or a resync) overlaps the read.
    Rebuilding,
    /// The deployment list could not be read.
    ListUnread,
}

impl Unready {
    fn of(state: u64) -> Option<Self> {
        if state % 2 == 1 {
            Some(Self::Rebuilding)
        } else {
            (state & LIST_UNREAD != 0).then_some(Self::ListUnread)
        }
    }
}

/// A rebuild in progress, from [`Registry::rebuild`] until [`Rebuild::settle`] or drop.
#[must_use]
pub(crate) struct Rebuild<'a> {
    state: &'a std::sync::atomic::AtomicU64,
    settled: bool,
}

impl Rebuild<'_> {
    /// The registry matches the store again, or the list fault is set.
    pub(crate) fn settle(mut self) {
        self.settled = true;
    }
}

impl Drop for Rebuild<'_> {
    fn drop(&mut self) {
        // An unsettled drop is a panic: the fault is set before the count turns even, so no read gets in between.
        if !self.settled {
            self.state.fetch_or(LIST_UNREAD, std::sync::atomic::Ordering::SeqCst);
        }
        self.state.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Thread-safe registry of verb definitions.
#[derive(Default)]
pub struct Registry {
    inner: RwLock<Entries>,
    /// Monotonic write sequence: every insert takes the next value as its entry's stamp.
    seq: std::sync::atomic::AtomicU64,
    /// Local removals newer than the oldest running reconcile's floor. An `insert` under a
    /// floor skips a key removed after it, so a read older than the removal cannot re-add the
    /// verb. Pruned at the start of each reconcile. Lock order: `inner`, then `tombs`.
    tombs: std::sync::Mutex<HashMap<TombKey, u64>>,
    /// Serializes reconciles (`reload_all`, `reload_route`, `refresh_route` and `refresh_definitions`): each takes its floor and reads
    /// the RECORDS it applies only while holding it, so a read is never older than an earlier reconcile's
    /// write. (`refresh_definitions` lists routes outside it, as candidates only, and re-reads each record under it.)
    reconcile: std::sync::Mutex<()>,
    /// Records that failed to index and were already logged (`route|sha`), so a record that stays
    /// unindexable is reported once, not at every reconcile.
    warned: std::sync::Mutex<HashSet<String>>,
    /// Whether the registry may be judged against the store: see [`LIST_UNREAD`].
    state: std::sync::atomic::AtomicU64,
    /// Which declarations changed. Set under `inner`'s write lock, so who resolves a new rule sees its mark.
    marks: Marks,
    /// Which declarations were removed, exactly. Pushed where `marks` is set.
    trail: Trail,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drops every native verb with its handler, for a process that is about to end without dropping the registry: a
    /// handler is an embedder's closure and may own a secret or a file. Nothing may resolve a verb afterwards.
    pub(crate) fn drop_native_verbs(&self) {
        self.inner.write_safe().by_stamp.retain(|_, e| !e.is_native);
    }

    /// Run `read`, which judges stored objects against the registry. It is refused when the registry is not
    /// ready before it, or changed while it ran.
    pub(crate) fn judged<T>(&self, read: impl FnOnce() -> T) -> Result<T, Unready> {
        let before = self.note();
        if let Some(why) = Unready::of(before) {
            return Err(why);
        }
        let out = read();
        self.since(before).map_or(Ok(out), Err)
    }

    /// Why the registry may not describe the store right now.
    pub(crate) fn unready(&self) -> Option<Unready> {
        Unready::of(self.state.load(std::sync::atomic::Ordering::SeqCst))
    }

    /// What [`since`](Self::since) compares against. Take it before a look-up.
    pub(crate) fn note(&self) -> u64 {
        self.state.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Why a look-up made after `note` may have missed what the store holds: `None` if the registry was ready
    /// then and has not changed.
    pub(crate) fn since(&self, note: u64) -> Option<Unready> {
        let after = self.state.load(std::sync::atomic::Ordering::SeqCst);
        Unready::of(note).or_else(|| (after != note).then(|| Unready::of(after).unwrap_or(Unready::Rebuilding)))
    }

    /// Whether the registry was ready at `note` and is ready now, changed in between or not.
    pub(crate) fn ready_since(&self, note: u64) -> bool {
        Unready::of(note).is_none() && self.unready().is_none()
    }

    /// Whether the list fault is set, a rebuild in progress or not.
    pub(crate) fn list_unread(&self) -> bool {
        self.state.load(std::sync::atomic::Ordering::SeqCst) & LIST_UNREAD != 0
    }

    pub(crate) fn set_list_unread(&self, unread: bool) {
        if unread {
            self.state.fetch_or(LIST_UNREAD, std::sync::atomic::Ordering::SeqCst);
        } else {
            self.state.fetch_and(!LIST_UNREAD, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Begin a rebuild, before the first entry or stored row is removed. Takes the reconcile guard.
    pub(crate) fn rebuild(&self, _reconcile: &std::sync::MutexGuard<'_, ()>) -> Rebuild<'_> {
        self.state.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Rebuild { state: &self.state, settled: false }
    }

    /// Refuse the reads now running, before a reconcile drops entries. Takes the reconcile guard.
    pub(crate) fn note_removal(&self, _reconcile: &std::sync::MutexGuard<'_, ()>) {
        self.state.fetch_add(2, std::sync::atomic::Ordering::SeqCst);
    }

    /// The current write sequence. A reconcile takes it BEFORE it reads the store: an entry whose
    /// stamp is above it was written on this node after that read began, so the read is older
    /// than the entry and must not overwrite or remove it (read-your-writes on the writing node).
    pub fn mark(&self) -> u64 {
        self.seq.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Run `f` with the reconcile floor `floor` (from [`mark`](Self::mark)) set on this thread:
    /// every `insert` inside `f` skips a same-key entry written after `floor`.
    pub fn with_floor<R>(&self, floor: u64, f: impl FnOnce() -> R) -> R {
        let _restore = FloorGuard(RECONCILE_FLOOR.with(|c| c.replace(Some(floor))));
        f()
    }

    /// Enter a reconcile: hold the returned guard for its whole duration. Returns the floor
    /// (taken after the lock, so before the store read) and drops tombstones at or below it,
    /// which no reconcile from here on can need.
    pub fn begin_reconcile(&self) -> (std::sync::MutexGuard<'_, ()>, u64) {
        let guard = self.reconcile.lock().unwrap_or_else(|e| e.into_inner());
        let floor = self.mark();
        self.tombs.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, stamp| *stamp > floor);
        (guard, floor)
    }

    /// True the first time `key` is reported (the caller logs); false until [`warned_clear`].
    pub fn warn_first(&self, key: String) -> bool {
        self.warned.lock().unwrap_or_else(|e| e.into_inner()).insert(key)
    }

    /// Forget a reported record once it indexes, so a later failure is reported again.
    pub fn warned_clear(&self, key: &str) {
        self.warned.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
    }

    /// The sha256 of the UPLOADED, runnable entry at exactly `(object_path, verb)`, if any. A fenced entry
    /// reports none, so a reload reads its code again.
    pub fn uploaded_sha(&self, object_path: &str, verb: &str) -> Option<String> {
        let path = parse_pattern(object_path);
        let r = self.inner.read_safe();
        r.get(&path, verb, false).filter(|e| e.dv.code_fault.is_none()).map(|e| e.dv.sha256.clone())
    }

    /// Whether a fenced entry (its code could not be read) for exactly `(object_path, verb)` carries `sha256`.
    pub fn is_fenced_at(&self, object_path: &str, verb: &str, sha256: &str) -> bool {
        let path = parse_pattern(object_path);
        let r = self.inner.read_safe();
        r.get(&path, verb, false).is_some_and(|e| e.dv.code_fault.is_some() && e.dv.sha256 == sha256)
    }

    /// Record a local removal, only while a reconcile that could undo it may be running.
    ///
    /// A reconcile takes its floor after acquiring `reconcile`, and every removal's store delete
    /// precedes this call. So a reconcile that has not yet started reads a store that already lacks
    /// the verb and cannot re-add it; only one holding the lock now (floor taken, snapshot possibly
    /// older than the delete) can. If the lock is free there is no such reconcile, and no tombstone
    /// is kept: the set stays empty on a backend that never reconciles or resets. The reset's clear
    /// records none; a removal racing a reset can leave one, which the next reconcile prunes.
    fn tombstone(&self, path: Vec<Seg>, verb: String) {
        let stamp = self.seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        if !matches!(self.reconcile.try_lock(), Err(std::sync::TryLockError::WouldBlock)) {
            return;
        }
        self.tombs.lock().unwrap_or_else(|e| e.into_inner()).insert((verb, render_path(&path)), stamp);
    }

    /// Tombstones currently held (tests).
    #[cfg(test)]
    pub fn tombstone_count(&self) -> usize {
        self.tombs.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Remove every uploaded entry (the operator clean-reset, ADR-0047); the natives stay. Subsequent
    /// resolves of an uploaded verb 404 until bootstrap / new deploys repopulate the index.
    ///
    /// Records no tombstones: the reset holds the reconcile lock across this clear and the store
    /// wipe, so no reconcile can read the store in between. A `refresh_held` takes no reconcile
    /// lock; every caller holds a wasm permit or a reset gate share, both held by the reset, except
    /// the seeder, which runs at boot or inside the reset's own reseed.
    pub fn clear(&self) {
        let mut w = self.inner.write_safe();
        for e in w.by_stamp.values().filter(|e| !e.is_native) {
            self.mark_changed(&e.path, Some(&e.dv), None);
        }
        w.clear();
    }

    /// The number to hold later changes against; note it before reading a row.
    pub(crate) fn declaration_mark(&self) -> u64 {
        self.marks.last()
    }

    /// Whether a declaration of `name` that can apply to `object_path` may have changed since `noted`.
    pub(crate) fn declaration_changed(&self, object_path: &str, name: &str, noted: u64) -> bool {
        self.marks.changed_since(object_path.split('/').find(|s| !s.is_empty()), name, noted)
    }

    /// The mark to hold later removals against; note it before reading a row.
    pub(crate) fn removal_mark(&self) -> TrailMark {
        self.trail.mark()
    }

    /// Whether a declaration of `name` covering `object_path` was removed since `since` and none covers it now.
    pub(crate) fn declaration_gone(&self, object_path: &str, name: &str, since: &TrailMark) -> bool {
        since.removed(name, |p| pattern_could_resolve(p, &split_segments(object_path)))
            && self.resolve_property(object_path, name).is_none()
    }

    /// Whether `stale` holds for `name`, or for a name the read lists of its rule at `object_path` take by
    /// `prop:`. Nothing is asked, and no rule resolved, while the mark stands at `noted`.
    pub(crate) fn any_read_name(
        &self,
        object_path: &str,
        name: &str,
        noted: u64,
        mut stale: impl FnMut(&str) -> bool,
    ) -> bool {
        if self.declaration_mark() == noted {
            return false;
        }
        // The rule first, then `name`: a rule that replaced the one the read was judged by has marked `name`.
        let rule = self.resolve_property(object_path, name);
        rule.is_some_and(|r| r.read_prop_names().any(&mut stale)) || stale(name)
    }

    /// [`Self::declaration_changed`] for all that judges a read of `name`.
    pub(crate) fn read_changed(&self, object_path: &str, name: &str, noted: u64) -> bool {
        self.any_read_name(object_path, name, noted, |n| self.declaration_changed(object_path, n, noted))
    }

    /// Marks each name whose declarations differ between the definition a key held and the one it holds now,
    /// or all of both when the owner, which the rules name, differs.
    fn mark_changed(&self, path: &[Seg], old: Option<&DeployedVerb>, new: Option<&DeployedVerb>) {
        fn declared(dv: Option<&DeployedVerb>) -> &[Arc<PropertyDef>] {
            dv.map_or(&[], |d| d.data_properties.as_slice())
        }
        let (before, after) = (declared(old), declared(new));
        let same_owner = matches!((old, new), (Some(a), Some(b)) if a.policy.owner == b.policy.owner);
        if same_owner && before == after {
            return;
        }
        let first = match path.first() {
            Some(Seg::Lit(l)) => Some(l.as_str()),
            _ => None,
        };
        let differs = |p: &&Arc<PropertyDef>| {
            let named = |d: &&Arc<PropertyDef>| d.name == p.name;
            !(same_owner && before.iter().filter(named).eq(after.iter().filter(named)))
        };
        self.marks.set(first, before.iter().chain(after).filter(differs).map(|p| p.name.as_str()));
        let removed: Vec<String> =
            before.iter().filter(|p| !after.iter().any(|a| a.name == p.name)).map(|p| p.name.clone()).collect();
        if !removed.is_empty() {
            self.trail.push(path, removed);
        }
    }

    /// The declaration of `name` at exactly `route`'s key, a native's before a dormant upload's. `natives_only`
    /// leaves uploads to the store (a multi-node host).
    pub(crate) fn declared_at(&self, route: &str, name: &str, natives_only: bool) -> Option<Arc<PropertyDef>> {
        let (object_path, verb) = crate::wasm_exec::split_route(route);
        let pattern = parse_pattern(object_path);
        let inner = self.inner.read_safe();
        let declares = |native| inner.get(&pattern, verb, native)?.dv.data_properties.iter().find(|p| p.name == name);
        declares(true).or_else(|| if natives_only { None } else { declares(false) }).cloned()
    }

    /// The verbs but `route`'s own that declare one of `names` on a pattern overlapping its own,
    /// ordered by route with a native first. `natives_only` leaves uploads to the store (a multi-node
    /// host).
    fn overlapping_verbs(
        &self,
        route: &str,
        names: &HashSet<&str>,
        deeper: bool,
        natives_only: bool,
    ) -> Vec<OverlappingVerb> {
        let (object_path, verb) = crate::wasm_exec::split_route(route);
        let pattern = parse_pattern(object_path);
        let mut found = Vec::new();
        for e in self.inner.read_safe().iter_all() {
            if (natives_only && !e.is_native) || (e.path == pattern && e.verb == verb) {
                continue;
            }
            let Some(longer) = overlap(&pattern, &e.path, deeper) else { continue };
            if e.dv.data_properties.iter().any(|p| names.contains(p.name.as_str())) {
                let route = render_route(&e.path, &e.verb);
                found.push(OverlappingVerb { route, is_native: e.is_native, deeper: longer, dv: e.dv.clone() });
            }
        }
        found.sort_by(|a, b| a.route.cmp(&b.route).then(b.is_native.cmp(&a.is_native)));
        found
    }

    /// Deploy `verb` defined on object-path `object_path` (e.g. `docs/{id}`,
    /// `demo`, or `""` for an unbound verb at the service root). Replaces an
    /// existing identical `(path, verb)` definition. Returns the shas the replacement left
    /// without a route.
    pub fn insert(&self, object_path: &str, verb: &str, dv: DeployedVerb) -> Vec<String> {
        self.insert_entry(object_path, verb, dv, false)
    }

    /// [`Registry::insert`] for a native default (`dv.native` set); `shadow_deny` refuses uploads that
    /// would win over it (ADR-0052).
    pub fn insert_native(&self, object_path: &str, verb: &str, dv: DeployedVerb, shadow_deny: bool) -> Vec<String> {
        self.insert_entry(object_path, verb, dv, shadow_deny)
    }

    /// How a `write` at `(object_path, verb)` collides with a registered native verb: at its own key
    /// (whatever its `shadow`), or by creating a definition that wins over a `Shadow::Deny` native on some
    /// path. Reads the registry only.
    pub fn native_conflict(&self, object_path: &str, verb: &str, write: NativeWrite) -> Option<NativeConflict> {
        let q = parse_pattern(object_path);
        let r = self.inner.read_safe();
        if r.get(&q, verb, true).is_some() {
            return Some(NativeConflict::Key);
        }
        let creates = match write {
            NativeWrite::Define => true,
            NativeWrite::Policy => r.get(&q, verb, false).is_none(),
            NativeWrite::Edit | NativeWrite::Remove => false,
        };
        (creates && r.shadows_deny_native(&q, verb)).then_some(NativeConflict::Shadow)
    }

    /// Whether a native verb of any name at exactly `def_path` declares a `shared` property. One trie walk per
    /// verb name.
    pub(crate) fn native_shares_at(&self, def_path: &str) -> bool {
        self.inner.read_safe().shares_at(&parse_pattern(def_path), &[1])
    }

    /// The first of the `missing` names that no definition at exactly `def_path` declares `shared`. With a `store`
    /// (a host that spans nodes) uploads are asked of it, and only natives are read here.
    pub(crate) fn undeclared_shared<'n>(
        &self,
        store: Option<&dyn crate::store::Store>,
        def_path: &str,
        mut missing: BTreeSet<&'n str>,
    ) -> std::io::Result<Option<&'n str>> {
        let at = parse_pattern(def_path);
        // An upload dormant under a native still declares its properties, so both slots count.
        let slots: &[usize] = if store.is_some() { &[1] } else { &[0, 1] };
        {
            let inner = self.inner.read_safe();
            let declared = inner.entries_at(&at, slots).flat_map(|e| &e.dv.data_properties);
            for p in declared.filter(|p| p.scope == PropScope::Shared) {
                missing.remove(p.name.as_str());
            }
        }
        if let Some(store) = store.filter(|_| !missing.is_empty()) {
            let keep = |route: &str| parse_pattern(crate::wasm_exec::split_route(route).0) == at;
            // Stored routes are canonical, so the pattern's own records share this prefix.
            store.visit_declarations(&[format!("{}:", render_path(&at))], &keep, &mut |rec| {
                for p in rec.declared.iter().filter(|p| PropScope::from_str(&p.scope) == PropScope::Shared) {
                    missing.remove(p.name.as_str());
                }
            })?;
        }
        Ok(missing.first().copied())
    }

    /// The rules in effect on `object_path` when a definition at exactly `def_path` declares a `shared` property,
    /// else `None`. The common `None` costs one trie walk per verb name and builds no rule.
    pub(crate) fn rules_if_shared_at(&self, object_path: &str, def_path: &str) -> Option<Vec<PropertyRule>> {
        // An upload dormant under a native still declares its properties, so both slots count.
        let declared = self.inner.read_safe().shares_at(&parse_pattern(def_path), &[0, 1]);
        declared.then(|| self.effective_properties(object_path))
    }

    /// The canonical route of every uploaded entry, a dormant one included.
    pub(crate) fn uploaded_routes(&self) -> Vec<String> {
        self.inner.read_safe().iter_all().filter(|e| !e.is_native).map(|e| render_route(&e.path, &e.verb)).collect()
    }

    fn insert_entry(&self, object_path: &str, verb: &str, dv: DeployedVerb, shadow_deny: bool) -> Vec<String> {
        let path = parse_pattern(object_path);
        let is_native = dv.native.is_some();
        let mut w = self.inner.write_safe();
        // Replace a prior entry of the SAME kind at this key (an upload replaces an
        // upload, a native default replaces a native default), but let an upload and
        // a native default COEXIST — resolution prefers the upload (ADR-0052).
        if let Some(floor) = RECONCILE_FLOOR.with(|c| c.get()) {
            if w.get(&path, verb, is_native).is_some_and(|e| e.stamp > floor) {
                return Vec::new();
            }
            if !is_native {
                let tombs = self.tombs.lock().unwrap_or_else(|e| e.into_inner());
                if !tombs.is_empty()
                    && tombs.get(&(verb.to_string(), render_path(&path))).is_some_and(|stamp| *stamp > floor)
                {
                    return Vec::new();
                }
            }
        } else if !is_native {
            let mut tombs = self.tombs.lock().unwrap_or_else(|e| e.into_inner());
            if !tombs.is_empty() {
                tombs.remove(&(verb.to_string(), render_path(&path)));
            }
        }
        let old = w.take(&path, verb, is_native);
        self.mark_changed(&path, old.as_ref().map(|e| e.dv.as_ref()), Some(&dv));
        // A native default holds no stored component.
        let replaced: Vec<String> = match old {
            Some(old) if !is_native => vec![old.dv.sha256.clone()],
            _ => Vec::new(),
        };
        let stamp = self.seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        w.put(Entry {
            path,
            verb: verb.to_string(),
            dv: Arc::new(dv),
            is_native,
            shadow_deny: is_native && shadow_deny,
            stamp,
        });
        w.unreferenced(replaced)
    }

    /// Resolve a verb invoked on the CONCRETE object-path `object_path`, walking
    /// up the hierarchy (target object → ancestors → root); the most-specific
    /// match wins. `object_path` is `""` for an unbound verb, resolving only at root.
    pub fn resolve(&self, object_path: &str, verb: &str) -> Option<Arc<DeployedVerb>> {
        // The deepest definition wins; within a level the leftmost literal-versus-wildcard
        // difference decides, so `counters/2` overrides `counters/{id}` (see `rank`).
        self.inner.read_safe().walk(&split_segments(object_path), verb).map(|e| e.dv.clone())
    }

    /// Like `resolve`, but also returns the DEFINITION path the verb matched on
    /// (the pattern, e.g. `counters/{id}` or `site`). This is the object a
    /// `shared` data property's single value is stored against (ADR-0020).
    pub fn resolve_def(&self, object_path: &str, verb: &str) -> Option<(Arc<DeployedVerb>, String)> {
        self.inner.read_safe().walk(&split_segments(object_path), verb).map(|e| (e.dv.clone(), render_path(&e.path)))
    }

    /// Like `resolve_def`, but ALSO returns the full deployed **route**
    /// (`{def_path}:{verb}`) rendered by [`render_route`] from the registry
    /// entry's OWN `verb` field, never re-spliced from the caller's verb
    /// token. The lookup reads `roots[verb]`, which holds only entries of that
    /// verb, so the two strings are byte-identical today, but a
    /// hand-spliced `format!("{def_path}:{verb}")` at the call site is sound
    /// only BECAUSE of that — this method sources the verb component
    /// from the entry itself, the same way `Registry::info` already does,
    /// so a call site building `restact.verb.route` (ADR-0100 D4) never
    /// depends on that coincidence. Every field this method returns comes
    /// straight from the matched entry `e`.
    pub fn resolve_def_route(&self, object_path: &str, verb: &str) -> Option<(Arc<DeployedVerb>, String, String)> {
        self.inner
            .read_safe()
            .walk(&split_segments(object_path), verb)
            .map(|e| (e.dv.clone(), render_path(&e.path), render_route(&e.path, &e.verb)))
    }

    /// The rule in effect for data property `name` on the object at `object_path`: the declarations at the nearest
    /// level, the object or an ancestor, that declares it (ADR-0020, ADR-0220). `None` → undeclared (the caller
    /// applies the instance-scoped, public-read default).
    pub(crate) fn resolve_property(&self, object_path: &str, name: &str) -> Option<PropertyRule> {
        // `$`- and `@`-prefixed names are host-reserved (ADR-0111 F5): never declarable, so
        // never resolved, even if a legacy record or an in-memory insert carries one.
        if crate::wasm_exec::props::is_reserved_property(name) {
            return None;
        }
        let r = self.inner.read_safe();
        let mut level = Level::new();
        for (Reverse(depth), stamp) in r.declaring_over(object_path) {
            if level.closed_to(depth) {
                break;
            }
            let e = r.indexed(stamp);
            for p in e.dv.data_properties.iter().filter(|p| p.name == name) {
                level.add(e.candidate(p));
            }
        }
        level.finish()
    }

    /// The declarations of `name` whose pattern can cover some row under the string prefix `prefix`: the
    /// pattern is an ancestor of, equal to, or below the prefix's path, wildcards matching any segment. A
    /// declaration elsewhere covers none of those rows, so it must not decide how this query orders them.
    /// These are raw definitions for one static question over many levels, not a rule: judge an object with
    /// [`Self::resolve_property`].
    pub fn declarations_named_under(&self, name: &str, prefix: &str) -> Vec<Arc<PropertyDef>> {
        if crate::wasm_exec::props::is_reserved_property(name) {
            return Vec::new();
        }
        let segs = split_segments(prefix);
        let partial = !prefix.is_empty() && !prefix.ends_with('/');
        let covers = |pattern: &[Seg]| {
            pattern.iter().zip(&segs).enumerate().all(|(i, (p, s))| match p {
                Seg::Wild => true,
                Seg::Lit(l) if partial && i + 1 == segs.len() => l.starts_with(*s),
                Seg::Lit(l) => l == s,
            })
        };
        let r = self.inner.read_safe();
        r.iter_all()
            .filter(|e| covers(&e.path))
            .flat_map(|e| e.dv.data_properties.iter())
            .filter(|p| p.name == name)
            .cloned()
            .collect()
    }

    /// The rule of every declared property in effect on `object_path`, sorted by name: a name is listed exactly when
    /// [`Self::resolve_property`] finds it.
    pub(crate) fn effective_properties(&self, object_path: &str) -> Vec<PropertyRule> {
        let r = self.inner.read_safe();
        let mut levels: BTreeMap<&str, Level> = BTreeMap::new();
        for (_, stamp) in r.declaring_over(object_path) {
            let e = r.indexed(stamp);
            for p in &e.dv.data_properties {
                if !crate::wasm_exec::props::is_reserved_property(&p.name) {
                    levels.entry(&p.name).or_insert_with(Level::new).add(e.candidate(p));
                }
            }
        }
        // The map yields name order, which [`rule_named`] searches.
        levels.into_values().filter_map(Level::finish).collect()
    }

    /// Resolve the verb registered EXACTLY at `(object_path, verb)` — no ancestor
    /// walk (ADR-0060 D1: a redeploy over an existing registration is gated on
    /// THAT registration's own policy, never an ancestor's). If an uploaded entry
    /// and a native coexist at the same key (ADR-0052), the native wins, as in
    /// [`Self::resolve`].
    pub fn resolve_exact(&self, object_path: &str, verb: &str) -> Option<Arc<DeployedVerb>> {
        let pattern = parse_pattern(object_path);
        let r = self.inner.read_safe();
        let native = r.get(&pattern, verb, true);
        native.or_else(|| r.get(&pattern, verb, false)).map(|e| e.dv.clone())
    }

    /// Every same-level pair of distinct patterns for one verb name that match a common path and
    /// whose winner is not fixed by the rule ADR-0118 replaced (ADR-0118 D11 item 2). That rule
    /// ranked by literal count and left a tie to registry order, so a pair is listed when the
    /// counts are equal, or when the leftmost-literal winner (D8) has fewer literals. Natives are
    /// included. Streamed to `each` in the order of the pair's routes (`first`, then `second`);
    /// the registry lock is released before the first call, so `each` may be slow.
    pub fn for_each_precedence_change<E>(
        &self,
        mut each: impl FnMut(PrecedencePair) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut shapes: Vec<(String, String, Vec<Seg>)> = self
            .inner
            .read_safe()
            .iter()
            .map(|e| (render_route(&e.path, &e.verb), e.verb.clone(), e.path.clone()))
            .collect();
        shapes.sort_by(|x, y| x.0.cmp(&y.0));
        // Only entries of one verb name and one length can cross; each bucket keeps route order.
        let mut buckets: std::collections::HashMap<(&str, usize), Vec<usize>> = std::collections::HashMap::new();
        for (i, (_, verb, path)) in shapes.iter().enumerate() {
            buckets.entry((verb.as_str(), path.len())).or_default().push(i);
        }
        for (i, (ra, verb, pa)) in shapes.iter().enumerate() {
            let members = &buckets[&(verb.as_str(), pa.len())];
            let at = members.partition_point(|m| *m <= i);
            for &j in &members[at..] {
                let (rb, _, pb) = &shapes[j];
                let Some(f) = precedence_facts(pa, pb) else { continue };
                let d8 = if f.d8_is_a { ra.clone() } else { rb.clone() };
                let earlier_rule = (f.la != f.lb).then(|| if f.la > f.lb { ra.clone() } else { rb.clone() });
                each(PrecedencePair { first: ra.clone(), second: rb.clone(), d8, earlier_rule })?;
            }
        }
        Ok(())
    }

    /// How many pairs [`for_each_precedence_change`](Self::for_each_precedence_change) would list, or
    /// `None` when `stop` was set first.
    /// Allocates per entry, never per pair: the entries are bucketed by verb name and segment count
    /// (only a bucket's members can cross) and each pair is judged in place. The registry lock is
    /// held only to copy the patterns, so a long count never delays a deploy or a lookup.
    pub fn precedence_change_count(&self, stop: &std::sync::atomic::AtomicBool) -> Option<u64> {
        let shapes: Vec<(String, Vec<Seg>)> =
            self.inner.read_safe().iter().map(|e| (e.verb.clone(), e.path.clone())).collect();
        let mut buckets: std::collections::HashMap<(&str, usize), Vec<&[Seg]>> = std::collections::HashMap::new();
        for (verb, path) in &shapes {
            buckets.entry((verb.as_str(), path.len())).or_default().push(path);
        }
        let mut n = 0u64;
        for members in buckets.values() {
            for (i, a) in members.iter().enumerate() {
                // Once per outer step: a stop request ends the count without a result.
                if stop.load(std::sync::atomic::Ordering::Acquire) {
                    return None;
                }
                for b in &members[i + 1..] {
                    if precedence_facts(a, b).is_some() {
                        n += 1;
                    }
                }
            }
        }
        Some(n)
    }

    /// The pairs of [`for_each_precedence_change`](Self::for_each_precedence_change), collected.
    #[cfg(test)]
    pub fn precedence_changes(&self) -> Vec<PrecedencePair> {
        let mut out = Vec::new();
        let _ = self.for_each_precedence_change::<()>(|p| {
            out.push(p);
            Ok(())
        });
        out
    }

    /// Distinct verb names invokable on the concrete `object_path` — every verb
    /// whose definition resolves up the path ancestry (`{id}` patterns and literal
    /// ancestors), as bare verb tails, sorted. This is
    /// the ancestor/wildcard walk `resolve` performs, so an entity instance
    /// (`things/1`) sees the verbs bound to its `things/{id}` pattern. Drives the
    /// `verbs` axis of `object.shape` (ADR-0033). Not policy-filtered: the verb
    /// tier uses [`visible_resolvable_verbs`](Self::visible_resolvable_verbs).
    pub fn resolvable_verbs(&self, object_path: &str) -> Vec<String> {
        let concrete = split_segments(object_path);
        let r = self.inner.read_safe();
        let mut names: Vec<String> = r.roots.keys().filter(|v| r.walk(&concrete, v).is_some()).cloned().collect();
        names.sort();
        names
    }

    /// [`resolvable_verbs`](Self::resolvable_verbs), keeping a name only when the verb that
    /// resolves for it at `object_path` (the most specific, as invocation picks) is visible to
    /// `principal` (ADR-0139 D4) and, under `trusted`, is one the principal is told of (ADR-0227 D6).
    pub fn visible_resolvable_verbs(
        &self,
        object_path: &str,
        principal: &crate::auth::Principal,
        readers: &dyn crate::policy::ReadersResolver,
        trusted: Option<&crate::policy::TrustedAuthors>,
    ) -> Vec<String> {
        self.resolvable_verbs(object_path)
            .into_iter()
            .filter(|name| {
                self.resolve(object_path, name).is_some_and(|dv| {
                    dv.policy.visible_to(principal, readers)
                        && crate::policy::trusted_author_lists(trusted, principal, &dv.author_facts())
                })
            })
            .collect()
    }

    /// Read-only existence check with the EXACT SAME filter [`Self::remove_exact`]
    /// applies (uploaded entry only, no ancestor walk, no native default) — used
    /// to decide whether a durable-store write is even attempted BEFORE any
    /// registry mutation (I-1: the store write must happen first,
    /// so the "does this exist" question has to be answerable without removing
    /// it). A route with only a native default (no uploaded verb) reports
    /// `false` here, matching `remove_exact`'s own no-op outcome for that case —
    /// using the ancestor-walking [`Self::resolve`]/[`Self::resolve_exact`]
    /// instead would wrongly report `true` for a native-default-only route.
    pub fn exists_exact_uploaded(&self, object_path: &str, verb: &str) -> bool {
        let path = parse_pattern(object_path);
        let r = self.inner.read_safe();
        r.get(&path, verb, false).is_some()
    }

    /// The canonical routes of every UPLOADED entry of `verb` that could resolve for a prefix of
    /// `object_path` (restact#1167), so a caller can re-read each from the store.
    pub fn matching_routes(&self, object_path: &str, verb: &str) -> Vec<String> {
        let concrete = split_segments(object_path);
        let r = self.inner.read_safe();
        let Some(root) = r.roots.get(verb) else { return Vec::new() };
        let mut stamps = Vec::new();
        let _ = root.covering(&concrete, 0, &mut |_, slots| {
            // Under a native the upload is dormant.
            if let [Some(uploaded), None] = slots {
                stamps.push(*uploaded);
            }
            ControlFlow::Continue(())
        });
        stamps.sort_unstable();
        stamps.into_iter().map(|s| r.indexed(s)).map(|e| render_route(&e.path, &e.verb)).collect()
    }

    /// Could any of the `failed` routes (definitions that could not be refreshed) be the one that
    /// resolves for `object_path`'s `verb`, or does nothing resolve? A candidate ranks like
    /// `resolve_def_route` walks: a longer pattern first, then `rank`; ties count as outranking.
    pub(crate) fn failed_could_outrank<'a>(
        &self,
        object_path: &str,
        verb: &str,
        failed: impl Iterator<Item = &'a str>,
    ) -> bool {
        let key = |p: &[Seg]| (p.len(), rank(p));
        let Some((_, resolved, _)) = self.resolve_def_route(object_path, verb) else { return true };
        let resolved = key(&parse_pattern(&resolved));
        let mut failed = failed;
        failed.any(|r| key(&parse_pattern(crate::wasm_exec::split_route(r).0)) >= resolved)
    }

    /// Remove the EXACT `(object-path, verb)` definition (no ancestor walk).
    /// Returns true if an entry was removed. The object-path is matched
    /// literally (a concrete path becomes a literal pattern). Removes only the
    /// UPLOADED entry (management/data-plane DELETE never targets a native default,
    /// ADR-0052), so un-deploying an upload re-exposes the native default beneath it.
    #[cfg(test)]
    pub fn remove_exact(&self, object_path: &str, verb: &str) -> bool {
        self.remove_exact_gone(object_path, verb).0
    }

    /// Drop a native, as a host started without it would: no running host does this.
    #[cfg(test)]
    pub(crate) fn remove_native(&self, object_path: &str, verb: &str) -> bool {
        let path = parse_pattern(object_path);
        let mut w = self.inner.write_safe();
        let taken = w.take(&path, verb, true);
        self.mark_changed(&path, taken.as_ref().map(|e| e.dv.as_ref()), None);
        taken.is_some()
    }

    /// [`remove_exact`](Self::remove_exact), also returning the shas no route references any more.
    pub fn remove_exact_gone(&self, object_path: &str, verb: &str) -> (bool, Vec<String>) {
        let path = parse_pattern(object_path);
        let mut w = self.inner.write_safe();
        let taken = w.take(&path, verb, false);
        self.mark_changed(&path, taken.as_ref().map(|e| e.dv.as_ref()), None);
        self.tombstone(path, verb.to_string());
        (taken.is_some(), w.unreferenced(taken.map(|e| e.dv.sha256.clone()).into_iter().collect()))
    }

    /// [`remove_exact_gone`](Self::remove_exact_gone), except an uploaded entry written after `floor` stays.
    pub fn remove_exact_unless_newer_gone(&self, object_path: &str, verb: &str, floor: u64) -> (bool, Vec<String>) {
        let path = parse_pattern(object_path);
        let mut w = self.inner.write_safe();
        if !w.get(&path, verb, false).is_some_and(|e| e.stamp <= floor) {
            return (false, Vec::new());
        }
        let taken = w.take(&path, verb, false);
        self.mark_changed(&path, taken.as_ref().map(|e| e.dv.as_ref()), None);
        (taken.is_some(), w.unreferenced(taken.map(|e| e.dv.sha256.clone()).into_iter().collect()))
    }

    /// Build a descriptor for a single resolved verb (for the `meta` property).
    pub fn info(&self, object_path: &str, verb: &str) -> Option<VerbInfo> {
        self.inner.read_safe().walk(&split_segments(object_path), verb).map(verb_info_of)
    }

    /// The registrants of every deployed lifecycle hook.
    pub fn hook_owners(&self) -> std::collections::HashSet<String> {
        let r = self.inner.read_safe();
        let mut owners = HashSet::new();
        for root in [HOOK_ON_CREATE, HOOK_ON_CHANGE, HOOK_ON_DELETE].iter().filter_map(|hook| r.roots.get(*hook)) {
            root.all(&mut |[uploaded, native]| {
                owners.extend(native.or(*uploaded).map(|s| r.indexed(s).dv.policy.owner.clone()));
            });
        }
        owners
    }

    /// Verb descriptors for the discovery document, sorted by route. One per route: at a native's key
    /// the native is the definition that runs, so a stored upload there is left out (ADR-0191 D2).
    pub fn descriptors(&self) -> Vec<VerbInfo> {
        let r = self.inner.read_safe();
        let mut v: Vec<VerbInfo> = r.iter().map(verb_info_of).collect();
        v.sort_by(|a, b| a.route.cmp(&b.route));
        v
    }
}

/// The one snapshot of a registry entry that discovery and `meta` both render from (ADR-0206).
fn verb_info_of(e: &Entry) -> VerbInfo {
    let mut calls: Vec<String> = e.dv.allowed_calls.iter().cloned().collect();
    calls.sort();
    VerbInfo {
        route: render_route(&e.path, &e.verb),
        name: e.verb.clone(),
        kind: e.dv.kind,
        binding: binding_of(&e.path),
        imports: e.dv.imports.clone(),
        allowed_calls: calls,
        action_calls: sorted_set(&e.dv.action_calls),
        limits: e.dv.limits,
        source_media_type: e.dv.source_media_type.clone(),
        code_sha256: e.dv.source_sha256.as_ref().unwrap_or(&e.dv.sha256).clone(),
        granted_compose: e.dv.granted_compose,
        granted_data: e.dv.granted_data,
        granted_event: e.dv.granted_event,
        granted_llm: e.dv.granted_llm,
        http: e.dv.http.clone(),
        produces: e.dv.effective_produces(),
        description: e.dv.description.clone(),
        requires: e.dv.requires.clone(),
        schemas: e.dv.schemas.clone(),
        data_properties: e.dv.data_properties.clone(),
        runs_as_owner: e.dv.runs_as_owner,
        invoker_grant: e.dv.invoker_grant,
        elevated: e.dv.elevated.clone(),
        policy: e.dv.policy.clone(),
        owner_authored: e.dv.owner_authored,
        paused: e.dv.paused,
        code_writer: e.dv.code_writer,
        anonymous_code: e.dv.anonymous_code,
        native: e.dv.native.is_some(),
    }
}

fn sorted_set(set: &HashSet<String>) -> Vec<String> {
    let mut v: Vec<String> = set.iter().cloned().collect();
    v.sort();
    v
}

fn binding_of(path: &[Seg]) -> Binding {
    match path.last() {
        None => Binding::Unbound,
        Some(Seg::Wild) => Binding::Entity,
        Some(Seg::Lit(_)) => Binding::Collection,
    }
}

/// Split an object-path into non-empty segments. `""` → no segments (root).
// MIRRORED by `cli/src/mcp/forge.rs::canonical_route` (a copy: the bridge does not depend on this crate); change both together.
pub(crate) fn split_segments(path: &str) -> Vec<&str> {
    path.split('/').filter(|s| !s.is_empty()).collect()
}

/// The deepest CONCRETE (wildcard-free) object path a verb route binds to — the
/// object whose existence the coupled object-binding gate checks (ADR-0030).
/// Takes the route's object-path (everything before the last colon) and returns
/// its maximal leading run of literal segments, stopping at the first `{id}`
/// wildcard. `None` means there is no concrete object to bind to — an unbound
/// (service-root) verb or one whose path begins with a wildcard — and is treated
/// as the always-present root (exempt from the gate). Examples: `zzz:yyy`→`zzz`;
/// `counters/{id}:inc`→`counters`; `docs:render`→`docs`; `a/{x}/b/{y}:v`→`a`;
/// `:bulkPing`→`None`.
pub fn concrete_ancestor(route: &str) -> Option<String> {
    let (object_path, _verb) = crate::wasm_exec::split_route(route);
    let mut segs: Vec<&str> = Vec::new();
    for s in split_segments(object_path) {
        if s.starts_with('{') && s.ends_with('}') {
            break; // first wildcard ends the concrete prefix
        }
        segs.push(s);
    }
    if segs.is_empty() {
        None
    } else {
        Some(segs.join("/"))
    }
}

/// The lock every write of the state at `@shared/<def_path>` takes: one for all the definitions anchored at one
/// object, so whoever removes them there needs one lock, not one each (ADR-0209). A definition with no anchor keeps
/// its own. Storage keys are not affected.
pub(crate) fn shared_lock_key(def_path: &str) -> String {
    // A dummy verb keeps a `:` inside the path from being read as the route's.
    let route = canonical_route(&format!("{def_path}:_"));
    match concrete_ancestor(&route) {
        Some(anchor) => format!("@shared/{anchor}"),
        None => format!("@shared/{}", crate::wasm_exec::split_route(&route).0),
    }
}

/// The records among `recs` ANCHORED at `object_path`: those whose concrete ancestor (the leading
/// run of literal segments, see [`concrete_ancestor`]) is exactly that path. They are the uploaded
/// verbs bound to the path itself and every `{id}` pattern beneath it, never a definition anchored
/// at a different object under it (`x/lit:v` for `x`). Drives the coupled object-DELETE cascade.
/// Unbound and leading-wildcard definitions have no anchor.
pub(crate) fn anchored_at(
    recs: Vec<crate::store::DeploymentRecord>,
    object_path: &str,
) -> Vec<crate::store::DeploymentRecord> {
    let want = split_segments(object_path).join("/");
    recs.into_iter().filter(|r| concrete_ancestor(&r.route).as_deref() == Some(want.as_str())).collect()
}

// MIRRORED by `cli/src/mcp/forge.rs::canonical_route` (a copy: the bridge does not depend on this crate); change both together.
fn parse_pattern(path: &str) -> Vec<Seg> {
    split_segments(path)
        .into_iter()
        .map(|s| if s.starts_with('{') && s.ends_with('}') { Seg::Wild } else { Seg::Lit(s.to_string()) })
        .collect()
}

/// Whether `path`, read as a definition path, has a wildcard segment.
pub(crate) fn has_wild_segment(path: &str) -> bool {
    parse_pattern(path).contains(&Seg::Wild)
}

/// Could the definition `route` (`pattern:verb`) resolve for some ancestor prefix of the concrete
/// `object_path` (root included)? The verb name is not compared. Same rule `resolve` walks.
pub(crate) fn route_could_resolve(route: &str, object_path: &str) -> bool {
    pattern_could_resolve(&parse_pattern(crate::wasm_exec::split_route(route).0), &split_segments(object_path))
}

fn pattern_could_resolve(pattern: &[Seg], concrete: &[&str]) -> bool {
    pattern.len() <= concrete.len() && pattern_matches(pattern, &concrete[..pattern.len()])
}

fn pattern_matches(pattern: &[Seg], concrete: &[&str]) -> bool {
    #[cfg(test)]
    work::PATTERN_MATCH.with(|c| c.set(c.get() + 1));
    pattern.len() == concrete.len()
        && pattern.iter().zip(concrete).all(|(p, c)| match p {
            Seg::Lit(l) => l == c,
            Seg::Wild => true,
        })
}

/// The same-level rank of a definition pattern: one flag per segment, `true` for a
/// literal. Among equal-length patterns that match the same concrete path, the
/// ranks compare segment by segment from the left, so at the first segment where
/// one pattern has a literal and the other a wildcard, the literal wins
/// (`counters/2` overrides `counters/{id}`, and `ws/1/{id}/{id}` overrides
/// `ws/{id}/pages/{id}`). Two distinct same-length patterns that match one path
/// differ in a literal-versus-wildcard position somewhere (the literals they
/// share are pinned by the path), so the order is total and never depends on
/// registry order.
/// What judging one same-level pair found.
struct PrecedenceFacts {
    /// D8's winner (the leftmost literal) is the first pattern.
    d8_is_a: bool,
    /// Literal counts.
    la: usize,
    lb: usize,
}

/// Does the pair of patterns of one verb name resolve differently under D8 than under the
/// literal-count rule? `None` for different lengths, the same pattern, no common path, or a pair
/// the old rule already ordered the way D8 does. Allocates nothing.
fn precedence_facts(a: &[Seg], b: &[Seg]) -> Option<PrecedenceFacts> {
    if a.len() != b.len() || a == b {
        return None;
    }
    let overlap = a.iter().zip(b).all(|(x, y)| match (x, y) {
        (Seg::Lit(l), Seg::Lit(m)) => l == m,
        _ => true,
    });
    if !overlap {
        return None;
    }
    let lit = |s: &Seg| matches!(s, Seg::Lit(_));
    let (la, lb) = (a.iter().filter(|s| lit(s)).count(), b.iter().filter(|s| lit(s)).count());
    let d8_is_a = a.iter().map(lit).cmp(b.iter().map(lit)) == std::cmp::Ordering::Greater;
    (la == lb || (la > lb) != d8_is_a).then_some(PrecedenceFacts { d8_is_a, la, lb })
}

fn rank(pattern: &[Seg]) -> Vec<bool> {
    pattern.iter().map(|s| matches!(s, Seg::Lit(_))).collect()
}

fn render_route(path: &[Seg], verb: &str) -> String {
    format!("{}:{}", render_path(path), verb)
}

/// The canonical spelling of a route: empty path segments dropped, every
/// `{name}` segment rendered `{id}` -- exactly how discovery and meta render the
/// registry key (restact#279 fix round 2).
pub(crate) fn canonical_route(route: &str) -> String {
    let (object_path, verb) = crate::wasm_exec::split_route(route);
    render_route(&parse_pattern(object_path), verb)
}

/// Rewrites the alias `/a/:x` to `/a:x`: joins a `:verb` segment onto a preceding name segment while the route
/// holds no verb. A leading, post-empty, `.`, `..` or `@` position is left for its own refusal.
pub(crate) fn join_verb_alias(route: &str) -> std::borrow::Cow<'_, str> {
    if !route.contains("/:") {
        return std::borrow::Cow::Borrowed(route);
    }
    let mut out = String::with_capacity(route.len());
    let mut verb_seen = false;
    let mut prev_name = false;
    for (i, seg) in route.split('/').enumerate() {
        let joined = i > 0 && seg.starts_with(':') && prev_name && !verb_seen;
        if i > 0 && !joined {
            out.push('/');
        }
        out.push_str(seg);
        let has_verb = joined || seg.contains(':');
        verb_seen |= has_verb;
        prev_name = !seg.is_empty() && !verb_seen && seg != "." && seg != ".." && !seg.starts_with('@');
    }
    std::borrow::Cow::Owned(out)
}

/// One verb's declaration of a data property, found on a pattern that overlaps another verb's.
#[derive(Clone)]
pub(crate) struct Declaration {
    pub name: String,
    /// The declaring verb's canonical route, and the policy a read of it is checked against.
    pub route: Arc<str>,
    pub policy: Arc<Policy>,
    pub shared: bool,
    /// The declaring pattern has more segments than the one asked about.
    pub deeper: bool,
}

/// A verb of this node's registry whose pattern overlaps the one asked about.
struct OverlappingVerb {
    route: String,
    is_native: bool,
    deeper: bool,
    dv: Arc<DeployedVerb>,
}

/// Whether `other` has as many segments as `own` (or, with `deeper`, more) and at each of `own`'s
/// positions the two are the same literal or one is a wildcard. `Some(true)`: it has more.
fn overlap(own: &[Seg], other: &[Seg], deeper: bool) -> Option<bool> {
    let longer = other.len() > own.len();
    if other.len() < own.len() || (longer && !deeper) {
        return None;
    }
    let meet = own.iter().zip(other).all(|(a, b)| matches!((a, b), (Seg::Wild, _) | (_, Seg::Wild)) || a == b);
    meet.then_some(longer)
}

/// Whether `other`'s pattern has as many segments as `route`'s and matches every path that one matches.
pub(crate) fn takes_in(other: &str, route: &str) -> bool {
    let pattern = |route| parse_pattern(crate::wasm_exec::split_route(route).0);
    let (other, own) = (pattern(other), pattern(route));
    other.len() == own.len() && other.iter().zip(&own).all(|(a, b)| matches!(a, Seg::Wild) || a == b)
}

/// The object paths made of the leading segments two routes' patterns spell as the same literal, top first.
pub(crate) fn shared_object_paths(a: &str, b: &str) -> Vec<String> {
    let pattern = |route| parse_pattern(crate::wasm_exec::split_route(route).0);
    let (a, b) = (pattern(a), pattern(b));
    let mut paths: Vec<String> = Vec::new();
    for (x, y) in a.iter().zip(&b) {
        let (Seg::Lit(x), Seg::Lit(y)) = (x, y) else { break };
        if x != y {
            break;
        }
        paths.push(paths.last().map_or_else(|| x.clone(), |p| format!("{p}/{x}")));
    }
    paths
}

/// Visits every other verb's declaration of one of `names` on a pattern that overlaps `route`'s: as
/// many segments, or with `deeper` also more. With `store` (a multi-node host) uploads are read from
/// it, since the registry may lag a peer. `visit` runs with no registry or store lock held.
pub(crate) fn visit_overlapping_declarations(
    registry: &Registry,
    store: Option<&dyn crate::store::Store>,
    route: &str,
    names: &HashSet<&str>,
    deeper: bool,
    visit: &mut dyn FnMut(Declaration),
) -> std::io::Result<()> {
    // The names declared by a native, which stands for its route over a record stored there.
    let mut native_names: HashMap<Arc<str>, HashSet<String>> = HashMap::new();
    let verbs = registry.overlapping_verbs(route, names, deeper, store.is_some());
    for at_route in verbs.chunk_by(|a, b| a.route == b.route) {
        let Some(first) = at_route.first() else { continue };
        let route: Arc<str> = first.route.as_str().into();
        let mut seen = HashSet::new();
        for verb in at_route {
            let policy = Arc::new(verb.dv.policy.clone());
            for p in verb.dv.data_properties.iter().filter(|p| names.contains(p.name.as_str())) {
                if seen.insert(p.name.as_str()) {
                    let shared = p.scope == PropScope::Shared;
                    let (name, route, policy) = (p.name.clone(), route.clone(), policy.clone());
                    visit(Declaration { name, route, policy, shared, deeper: verb.deeper });
                }
            }
        }
        if first.is_native {
            native_names.insert(route, seen.into_iter().map(str::to_string).collect());
        }
    }
    let Some(store) = store else { return Ok(()) };
    let own = parse_pattern(crate::wasm_exec::split_route(route).0);
    visit_stored_overlapping(store, route, deeper, &mut |rec| {
        let (object_path, verb) = crate::wasm_exec::split_route(&rec.route);
        let pattern = parse_pattern(object_path);
        let Some(longer) = overlap(&own, &pattern, deeper) else { return };
        let other: Arc<str> = render_route(&pattern, verb).into();
        let policy = Arc::new(rec.policy);
        let native = native_names.get(&other);
        let mut seen = HashSet::new();
        for p in rec.declared.iter().filter(|p| names.contains(p.name.as_str())) {
            if !native.is_some_and(|n| n.contains(&p.name)) && seen.insert(p.name.as_str()) {
                let shared = PropScope::from_str(&p.scope) == PropScope::Shared;
                let (name, route, policy) = (p.name.clone(), other.clone(), policy.clone());
                visit(Declaration { name, route, policy, shared, deeper: longer });
            }
        }
    })
}

/// [`visit_overlapping_declarations`] collected, ordered by name and route.
pub(crate) fn overlapping_declarations(
    registry: &Registry,
    store: Option<&dyn crate::store::Store>,
    route: &str,
    names: &[String],
    deeper: bool,
) -> std::io::Result<Vec<Declaration>> {
    let names: HashSet<&str> = names.iter().map(String::as_str).collect();
    let mut found = Vec::new();
    visit_overlapping_declarations(registry, store, route, &names, deeper, &mut |d| found.push(d))?;
    found.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.route.cmp(&b.route)));
    Ok(found)
}

/// Visits the stored records, other than `route`'s own, whose pattern overlaps it; only those are read.
fn visit_stored_overlapping(
    store: &dyn crate::store::Store,
    route: &str,
    deeper: bool,
    visit: &mut dyn FnMut(crate::store::StoredDeclarations),
) -> std::io::Result<()> {
    let own = canonical_route(route);
    let pattern = parse_pattern(crate::wasm_exec::split_route(&own).0);
    let keep = |r: &str| {
        let other = parse_pattern(crate::wasm_exec::split_route(r).0);
        r != own && overlap(&pattern, &other, deeper).is_some()
    };
    let mut prefixes = Vec::new();
    // Any first segment overlaps a wildcard one, so only a literal one narrows the listing.
    if let Some(Seg::Lit(first)) = pattern.first() {
        // A one-segment pattern is followed by its verb, a longer one by a further segment.
        let tails = [(pattern.len() == 1).then_some(':'), (pattern.len() > 1 || deeper).then_some('/')];
        for head in [first.as_str(), "{id}"] {
            prefixes.extend(tails.into_iter().flatten().map(|tail| format!("{head}{tail}")));
        }
    }
    store.visit_declarations(&prefixes, &keep, visit)
}

/// Render just the object-path of a definition pattern (`{id}` for wildcards).
// MIRRORED by `cli/src/mcp/forge.rs::canonical_route` (a copy: the bridge does not depend on this crate); change both together.
fn render_path(path: &[Seg]) -> String {
    let segs: Vec<String> = path
        .iter()
        .map(|s| match s {
            Seg::Lit(l) => l.clone(),
            Seg::Wild => "{id}".to_string(),
        })
        .collect();
    segs.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wasm_exec::Limits;

    /// `failed_could_outrank`: longer pattern first, then rank; a tie (or nothing resolving) counts.
    #[test]
    fn failed_could_outrank_cases() {
        let r = Registry::new();
        r.insert("a/{id}", "go", dv(VerbKind::Function));
        // Same length, failed ranked higher (literal) -> true; lower (the resolved is `a/{id}` itself, wildcard) .
        assert!(r.failed_could_outrank("a/x", "go", ["a/x:go"].into_iter()));
        assert!(!r.failed_could_outrank("a/x", "go", ["{id}/{id}:go"].into_iter()));
        assert!(!r.failed_could_outrank("a/x", "go", [":go"].into_iter()), "shorter never outranks");
        assert!(r.failed_could_outrank("a/x", "go", ["a/{id}:go"].into_iter()), "the same pattern ties");
        assert!(r.failed_could_outrank("a/x/y", "other", ["a:other"].into_iter()), "nothing resolves");
        let mut native = dv(VerbKind::Function);
        native.native = Some(Arc::new(|_| Ok(Vec::new())));
        r.insert("n/{id}", "go", native);
        assert!(
            r.failed_could_outrank("n/x", "go", ["n/{id}:go"].into_iter()),
            "a native that resolves ties with the same pattern"
        );
    }

    /// `canonical_route_collapses_aliases_and_nothing_more`: `canonical_route` collapses exactly the spellings the registry treats as one route
    /// (a wildcard's name, empty segments) and nothing else.
    ///
    /// `join_verb_alias_rewrites_only_the_alias`: `join_verb_alias` joins exactly the `/a/:x` alias and nothing else.
    ///
    /// `route_could_resolve_covers_every_level`: restact#1167: a definition could resolve for the path when its pattern matches a prefix of
    /// the path at ANY level (root included), the verb name aside.
    #[test]
    fn route_normalization_patterns_and_binding_helpers() {
        // canonical_route
        for (raw, want) in [
            ("a/{x}:go", "a/{id}:go"),
            ("a/{y}:go", "a/{id}:go"),
            ("a/{id}:go", "a/{id}:go"),
            ("a//b:go", "a/b:go"),
            ("/a/b:go", "a/b:go"),
            ("/:get", ":get"),
            (":get", ":get"),
            ("k//m:go", "k/m:go"),
            ("a/{x}/b:go", "a/{id}/b:go"),
            ("t/a{b}:v", "t/a{b}:v"),
            ("a/x:go", "a/x:go"),
        ] {
            assert_eq!(canonical_route(raw), want, "canonical_route({raw:?})");
            assert_eq!(canonical_route(want), want, "idempotent on {want:?}");
        }
        for (a, b) in
            [("a/x:go", "a/{x}:go"), ("t/a{b}:v", "t/{b}:v"), ("a/{x}/b:go", "a/{y}/c:go"), ("a/b:go", "a/b:run")]
        {
            assert_ne!(canonical_route(a), canonical_route(b), "{a:?} and {b:?} are different routes");
        }

        // join_verb_alias
        for (raw, want) in [
            ("a/:x", "a:x"),
            ("a/b/:x", "a/b:x"),
            ("a/b/:x/code", "a/b:x/code"),
            ("a/:x/meta", "a:x/meta"),
            ("things/{id}/:x", "things/{id}:x"),
            ("a/:x:y", "a:x:y"),
            ("*:x", "*:x"),
            ("*/:x", "*:x"),
            ("a:x", "a:x"),
            ("a/b", "a/b"),
            ("", ""),
            // A leading verb is the unbound root verb; an empty segment before one is left to its refusal.
            (":x", ":x"),
            ("/:x", "/:x"),
            ("a//:x", "a//:x"),
            ("a/b//:x", "a/b//:x"),
            // A second verb stays a second verb.
            ("a:x/:y", "a:x/:y"),
            ("a:x/meta/:y", "a:x/meta/:y"),
            ("a/:x/:y", "a:x/:y"),
            ("a/:x/meta/:y", "a:x/meta/:y"),
            ("a:x//:y", "a:x//:y"),
            ("t/../:x/:y", "t/../:x/:y"),
            ("t/./:x", "t/./:x"),
            ("t/@h/:x", "t/@h/:x"),
        ] {
            assert_eq!(join_verb_alias(raw), want, "join_verb_alias({raw:?})");
            assert_eq!(join_verb_alias(want), want, "idempotent on {want:?}");
        }

        // parse_pattern, pattern_matches, route_could_resolve, binding_of, concrete_ancestor
        assert_eq!(parse_pattern("counters/{id}"), vec![Seg::Lit("counters".into()), Seg::Wild]);
        assert_eq!(parse_pattern(""), Vec::<Seg>::new());
        assert!(pattern_matches(&parse_pattern("counters/{id}"), &["counters", "42"]));
        assert!(!pattern_matches(&parse_pattern("counters/{id}"), &["counters"]));
        assert!(!pattern_matches(&parse_pattern("counters/{id}"), &["widgets", "42"]));

        for r in [":go", "o:go", "o/{id}:go", "o/x/b/{id}:go", "{id}/{id}:go", "o/x/b/y:go", "{id}:go"] {
            assert!(route_could_resolve(r, "o/x/b/y"), "{r} could resolve for o/x/b/y");
        }
        for r in ["ox:go", "o/y:go", "o/x/b/y/z:go", "p/{id}:go"] {
            assert!(!route_could_resolve(r, "o/x/b/y"), "{r} cannot resolve for o/x/b/y");
        }

        assert!(matches!(binding_of(&parse_pattern("counters/{id}")), Binding::Entity));
        assert!(matches!(binding_of(&parse_pattern("docs")), Binding::Collection));
        assert!(matches!(binding_of(&parse_pattern("")), Binding::Unbound));

        for (route, want) in [
            ("zzz:yyy", Some("zzz")),
            ("docs:render", Some("docs")),
            ("a/b/c:v", Some("a/b/c")),
            ("counters/{id}:increment", Some("counters")),
            ("a/{x}/b/{y}:v", Some("a")),
            (":bulkPing", None),
            ("{id}:v", None),
            ("noColon", None),
        ] {
            assert_eq!(concrete_ancestor(route).as_deref(), want, "concrete_ancestor({route:?})");
        }
    }

    #[test]
    fn one_shared_lock_serves_every_definition_anchored_at_an_object() {
        for def in ["o", "o/{id}", "o/{x}", "o/{id}/a/{x}"] {
            assert_eq!(shared_lock_key(def), "@shared/o", "{def}");
        }
        assert_eq!(shared_lock_key("o/lit"), "@shared/o/lit");
        assert_eq!(shared_lock_key("o/lit/{id}"), "@shared/o/lit");
        assert_eq!(shared_lock_key("a:b/{id}"), "@shared/a:b");
        // With no object to anchor at, the definition's own, spelled one way for every taker.
        assert_eq!(shared_lock_key("{x}"), "@shared/{id}");
        assert_eq!(shared_lock_key("{x}/a"), "@shared/{id}/a");
        assert_eq!(shared_lock_key("{id}/a"), "@shared/{id}/a");
        assert_eq!(shared_lock_key(""), "@shared/");
    }

    fn dv(kind: VerbKind) -> DeployedVerb {
        DeployedVerb {
            call_owners: Default::default(),
            declared: Default::default(),
            owner_authored: false,
            code_writer: crate::registry::CodeWriter::NotOwner,
            anonymous_code: false,
            http: None,
            sha256: "deadbeef".into(),
            kind,
            limits: Limits { fuel: 1, memory_bytes: 1, wall_clock_ms: 1 },
            imports: vec![],
            allowed_calls: HashSet::new(),
            action_calls: Default::default(),
            policy: Policy::default_for("anonymous"),
            granted_compose: false,
            granted_data: false,
            granted_event: false,
            granted_llm: false,
            source_media_type: "application/wasm".into(),
            source_sha256: None,
            produces: None,
            description: None,
            requires: Vec::new(),
            schemas: Default::default(),
            data_properties: vec![],
            runs_as_owner: false,
            invoker_grant: false,
            invoker_via: Vec::new(),
            elevated: None,
            paused: false,
            code_fault: None,
            native: None,
        }
    }

    // ---- resolution / ancestor walk / exact ops ----------------------------

    /// `concrete_ancestor_takes_literal_prefix_up_to_first_wildcard`: Fully concrete paths return themselves.
    ///
    /// An entity pattern resolves to its concrete collection ancestor.
    ///
    /// Nested wildcards stop at the FIRST wildcard (deeper literals are not
    /// addressable objects and could never satisfy the gate).
    ///
    /// No concrete object: unbound (service-root) verb, or a leading wildcard.
    ///
    /// A bare verb with no colon is unbound (whole string is the verb name).
    #[test]
    fn resolution_ancestor_walk_specificity_and_exact_operations() {
        // Exact, ancestor walk, and resolve_exact (no ancestor walk).
        {
            let r = Registry::new();
            r.insert("docs", "ping", dv(VerbKind::Function));
            // exact
            assert!(r.resolve("docs", "ping").is_some());
            // A concrete descendant sees `ping` via `resolve`'s ancestor walk, but
            // NOT via `resolve_exact` — no registration exists at that precise key.
            // ancestor walk: a verb defined on `docs` resolves for a child object
            // ADR-0060 D1: resolve_exact answers ONLY the exact key — an ancestor
            // definition never satisfies it (unlike `resolve`).
            assert!(r.resolve("docs/123", "ping").is_some());
            // wrong verb name does not resolve
            assert!(r.resolve("docs", "nope").is_none());
            assert!(r.resolve_exact("docs", "ping").is_some());
            assert!(r.resolve_exact("docs/123", "ping").is_none());
            assert!(r.resolve_exact("docs", "nope").is_none());
        }

        // Wildcard entity, resolve_def, and remove_exact (literal only).
        {
            let r = Registry::new();
            r.insert("counters/{id}", "inc", dv(VerbKind::Action));
            assert!(r.resolve("counters/42", "inc").is_some());
            // the bare collection path doesn't match the 2-segment {id} pattern
            assert!(r.resolve("counters", "inc").is_none());
            let (_dv, def) = r.resolve_def("counters/42", "inc").unwrap();
            assert_eq!(def, "counters/{id}");
            // a concrete path is matched literally and does NOT remove the pattern
            assert!(!r.remove_exact("counters/42", "inc"));
            assert!(r.resolve("counters/42", "inc").is_some());
            // the exact definition pattern removes it
            assert!(r.remove_exact("counters/{id}", "inc"));
            assert!(r.resolve("counters/42", "inc").is_none());
        }

        // Most specific wins + insert replaces identical definition.
        {
            let r = Registry::new();
            r.insert("docs", "ping", dv(VerbKind::Function));
            r.insert("docs/{id}", "ping", dv(VerbKind::Action));
            // docs/5 should bind the more-specific docs/{id} definition (Action)
            assert_eq!(r.resolve("docs/5", "ping").unwrap().kind, VerbKind::Action);
            // docs (collection) only matches the ancestor definition (Function)
            assert_eq!(r.resolve("docs", "ping").unwrap().kind, VerbKind::Function);
            r.insert("docs", "ping", dv(VerbKind::Action));
            assert_eq!(r.resolve("docs", "ping").unwrap().kind, VerbKind::Action);
            assert_eq!(r.descriptors().len(), 2);
        }

        // Literal overrides same-depth wildcard regardless of insertion order.
        // A concrete entity definition (`counters/2`) must override a same-depth
        // wildcard (`counters/{id}`) — and the choice must NOT depend on which was
        // inserted first (the registry is rebuilt from a HashMap-ordered manifest
        // on every isolation worker). Assert both insertion orders pick `counters/2`.
        for wildcard_first in [true, false] {
            let r = Registry::new();
            if wildcard_first {
                r.insert("counters/{id}", "increment", dv(VerbKind::Function));
                r.insert("counters/2", "increment", dv(VerbKind::Action));
            } else {
                r.insert("counters/2", "increment", dv(VerbKind::Action));
                r.insert("counters/{id}", "increment", dv(VerbKind::Function));
            }
            // counters/2 → the specific (Action); any other id → the wildcard (Function).
            assert_eq!(r.resolve("counters/2", "increment").unwrap().kind, VerbKind::Action);
            assert_eq!(r.resolve("counters/9", "increment").unwrap().kind, VerbKind::Function);
            // resolve_def/info agree on the most-specific definition path.
            assert_eq!(r.resolve_def("counters/2", "increment").unwrap().1, "counters/2");
            assert_eq!(r.info("counters/2", "increment").unwrap().route, "counters/2:increment");
        }
    }

    fn dv_with_props(kind: VerbKind, props: Vec<PropertyDef>) -> DeployedVerb {
        DeployedVerb { data_properties: props.into_iter().map(Arc::new).collect(), ..dv(kind) }
    }

    fn pdef(name: &str) -> PropertyDef {
        PropertyDef {
            name: name.to_string(),
            scope: crate::policy::PropScope::Instance,
            final_: false,
            ty: None,
            default: None,
            inherit: true,
            acl: crate::policy::PropAcl::default_acl(),
        }
    }

    /// Only a `shared` declaration at exactly the asked definition counts as one.
    #[test]
    fn an_instance_declaration_does_not_declare_a_shared_name() {
        let r = Registry::new();
        let shared = |name: &str| PropertyDef { scope: PropScope::Shared, ..pdef(name) };
        r.insert("docs/{id}", "probe", dv_with_props(VerbKind::Action, vec![pdef("title"), shared("count")]));
        r.insert("docs", "list", dv_with_props(VerbKind::Function, vec![shared("title")]));
        let ask = |name| r.undeclared_shared(None, "docs/{id}", BTreeSet::from([name])).expect("no store is read");
        assert_eq!(ask("count"), None, "control: declared shared here");
        assert_eq!(ask("title"), Some("title"), "instance here, and shared only at the parent");
    }

    /// Reads and discovery share the stored declarations instead of copying them, unused defaults included
    /// (restactd#2360).
    #[test]
    fn declaration_cap_lookups_and_discovery_share_the_stored_declarations() {
        let r = Registry::new();
        let defs = (0..64).map(|i| PropertyDef { default: Some("d".repeat(1024).into()), ..pdef(&format!("p{i}")) });
        r.insert("docs/{id}", "view", dv_with_props(VerbKind::Function, defs.collect()));

        let (a, b) = (r.effective_properties("docs/1"), r.effective_properties("docs/1"));
        assert_eq!(a.len(), 64);
        for (x, y) in a.iter().zip(&b) {
            assert!(std::sync::Arc::ptr_eq(x.chosen_def(), y.chosen_def()), "'{}' was copied for a read", x.name());
        }
        let rule = r.resolve_property("docs/1", "p0").expect("declared");
        let one = rule.chosen_def();
        assert!(a.iter().any(|x| std::sync::Arc::ptr_eq(x.chosen_def(), one)), "one lookup copied the declaration");

        let (info, again) = (r.descriptors(), r.descriptors());
        assert_eq!(info[0].data_properties.len(), 64);
        for (x, y) in info[0].data_properties.iter().zip(&again[0].data_properties) {
            assert!(std::sync::Arc::ptr_eq(x, y), "discovery copied '{}'", x.name);
        }
        assert!(std::sync::Arc::ptr_eq(&info[0].data_properties[0], one), "discovery holds a second copy");
    }

    /// `resolve_property_is_none_for_declared_dollar_names`: ADR-0111 F5: `$`-prefixed names are host-reserved, so
    /// `resolve_property` returns None for them even when a verb in the registry
    /// declares one (a legacy record re-inserted by a redeploy). A non-reserved
    /// declaration on the same verb still resolves.
    #[test]
    fn resolvable_verbs_and_property_resolution() {
        // resolvable_verbs walks ancestors and wildcards.
        {
            // ADR-0033: the `shape` verbs axis lists every verb INVOKABLE on the
            // concrete path — the ancestor + `{id}`-wildcard walk `resolve` performs.
            let r = Registry::new();
            r.insert("", "ping", dv(VerbKind::Action));
            r.insert("counters", "list", dv(VerbKind::Function));
            r.insert("counters/{id}", "increment", dv(VerbKind::Action));
            r.insert("counters/2", "reset", dv(VerbKind::Action));
            r.insert("counters/2", "ping", dv(VerbKind::Action));
            // The concrete entity `counters/2` can invoke everything resolvable up its
            // ancestry: its own `reset` + `ping`, the `{id}`-pattern `increment`, the
            // ancestor collection's `list`, and the root `ping` — deduped, sorted,
            // tails only. (An ancestor/collection verb IS invokable on a descendant via
            // the same ancestor walk `resolve` performs.)
            assert_eq!(
                r.resolvable_verbs("counters/2"),
                vec!["increment".to_string(), "list".to_string(), "ping".to_string(), "reset".to_string()]
            );
            // A pattern-covered but unbound instance still sees the inherited verbs
            // (the `{id}` pattern, the collection, and root) — but not the concrete
            // `counters/2`'s own `reset`.
            assert_eq!(
                r.resolvable_verbs("counters/9"),
                vec!["increment".to_string(), "list".to_string(), "ping".to_string()]
            );
            // The collection sees its own `list` + the root `ping` (not the deeper
            // pattern/entity verbs).
            assert_eq!(r.resolvable_verbs("counters"), vec!["list".to_string(), "ping".to_string()]);
        }

        // effective_properties collects ancestry declarations.
        {
            let r = Registry::new();
            // A property declared on the collection ancestor and one on the entity pattern.
            r.insert("docs", "meta", dv_with_props(VerbKind::Function, vec![pdef("theme")]));
            r.insert("docs/{id}", "probe", dv_with_props(VerbKind::Action, vec![pdef("title")]));
            let names: Vec<String> = r.effective_properties("docs/123").iter().map(|p| p.name().to_string()).collect();
            // On the bare collection, only the collection-level declaration is in effect.
            assert_eq!(names, vec!["theme".to_string(), "title".to_string()]);
            let names: Vec<String> = r.effective_properties("docs").iter().map(|p| p.name().to_string()).collect();
            assert_eq!(names, vec!["theme".to_string()]);
            // A path with no declarations resolves to nothing.
            assert!(r.effective_properties("widgets/9").is_empty());
        }

        // resolve_property ignores host-reserved `$`-prefixed names.
        {
            let r = Registry::new();
            r.insert(
                "docs/{id}",
                "probe",
                dv_with_props(VerbKind::Action, vec![pdef("$policy"), pdef("$sys"), pdef("title")]),
            );
            assert!(r.resolve_property("docs/1", "$policy").is_none());
            assert!(r.resolve_property("docs/1", "$sys").is_none());
            assert!(r.resolve_property("docs/1", "title").is_some(), "control: normal names resolve");
        }
    }

    // ---- native verbs: default-vs-override precedence (ADR-0052) ----------

    fn dv_native(kind: VerbKind) -> DeployedVerb {
        // A native default carries a (no-op) handler; `kind` marks which entry won.
        let handler: crate::wasm_exec::NativeHandler =
            std::sync::Arc::new(|_ctx: &mut crate::wasm_exec::NativeCtx| Ok(Vec::new()));
        DeployedVerb { native: Some(handler), ..dv(kind) }
    }

    fn declaring(owner: &str, name: &str, read: crate::policy::Subject) -> DeployedVerb {
        let mut p = pdef(name);
        p.acl.read = vec![read];
        let mut d = dv_with_props(VerbKind::Action, vec![p]);
        d.policy.owner = owner.to_string();
        d
    }

    /// `every_change_of_an_entry_marks_its_declarations`: each way the entries change, taken on its own.
    #[test]
    fn every_change_of_an_entry_marks_its_declarations() {
        use crate::policy::Subject::{Owner, Public};
        let r = Registry::new();
        let marked = |what: &str, change: &dyn Fn()| {
            let before = r.declaration_mark();
            change();
            assert!(r.declaration_changed("docs/1", "x", before), "{what}");
        };
        let put = |dv: DeployedVerb| {
            r.insert("docs/{id}", "v", dv);
        };
        let native = || DeployedVerb { native: dv_native(VerbKind::Action).native, ..declaring("a", "x", Owner) };
        marked("a first definition", &|| put(declaring("a", "x", Public)));
        marked("another read list", &|| put(declaring("a", "x", Owner)));
        marked("another owner", &|| put(declaring("b", "x", Owner)));
        marked("a redeploy that drops it", &|| {
            put(DeployedVerb { data_properties: Vec::new(), ..declaring("b", "x", Owner) })
        });
        marked("a native", &|| {
            r.insert_native("docs/{id}", "n", native(), false);
        });
        marked("a native's removal", &|| {
            r.remove_native("docs/{id}", "n");
        });
        put(declaring("a", "x", Public));
        marked("a removal", &|| {
            r.remove_exact_gone("docs/{id}", "v");
        });
        put(declaring("a", "x", Public));
        marked("a reconcile's removal", &|| {
            r.remove_exact_unless_newer_gone("docs/{id}", "v", r.mark());
        });
        put(declaring("a", "x", Public));
        marked("a reset", &|| r.clear());
    }

    /// `equal_declarations_mark_nothing`: nor does a change that drops or moves no declaration.
    #[test]
    fn equal_declarations_mark_nothing() {
        use crate::policy::Subject::Public;
        let r = Registry::new();
        let native = || DeployedVerb { native: dv_native(VerbKind::Action).native, ..declaring("a", "kept", Public) };
        r.insert("docs/{id}", "v", declaring("a", "x", Public));
        r.insert("docs/{id}", "w", declaring("b", "x", Public));
        r.insert_native("docs/{id}", "n", native(), false);
        let before = r.declaration_mark();
        r.insert("docs/{id}", "v", declaring("a", "x", Public));
        r.insert("docs/{id}", "w", declaring("b", "x", Public));
        r.insert_native("docs/{id}", "n", native(), false);
        r.remove_exact_gone("docs/{id}", "absent");
        assert!(!r.remove_exact_unless_newer_gone("docs/{id}", "v", 0).0, "a newer entry stays");
        r.insert("docs/{id}", "bare", dv(VerbKind::Action));
        r.remove_exact_gone("docs/{id}", "bare");
        assert_eq!(r.declaration_mark(), before, "nothing marked");
        r.clear();
        assert!(!r.declaration_changed("docs/1", "kept", before), "a reset keeps the natives");
    }

    /// `a_mark_reaches_the_name_and_the_tree_its_pattern_covers`: a wildcard first segment or the root covers all.
    #[test]
    fn a_mark_reaches_the_name_and_the_tree_its_pattern_covers() {
        use crate::policy::Subject::Public;
        let r = Registry::new();
        let before = r.declaration_mark();
        r.insert("docs/{id}", "v", declaring("a", "x", Public));
        assert!(r.declaration_changed("docs/1", "x", before));
        assert!(!r.declaration_changed("docs/1", "y", before), "another name");
        assert!(!r.declaration_changed("notes/1", "x", before), "another tree");
        let before = r.declaration_mark();
        assert!(!r.declaration_changed("docs/1", "x", before), "nothing since");
        r.insert("{kind}/{id}", "w", declaring("a", "x", Public));
        assert!(r.declaration_changed("notes/1", "x", before), "a wildcard first segment");
        let before = r.declaration_mark();
        r.insert("", "z", declaring("a", "x", Public));
        assert!(r.declaration_changed("notes/1", "x", before), "the root, from below");
        assert!(r.declaration_changed("", "x", before), "the root itself");
    }

    /// Every way a definition goes records the names it declared; a changed or added declaration records none.
    #[test]
    fn the_trail_records_the_names_no_longer_declared() {
        use crate::policy::Subject::{Owner, Public};
        type Change = fn(&Registry);
        let ways: [(&str, bool, Change); 5] = [
            ("clear", false, |r| r.clear()),
            ("insert over a definition", false, |r| {
                r.insert("docs/{id}", "v", dv(VerbKind::Action));
            }),
            ("remove_native", true, |r| assert!(r.remove_native("docs/{id}", "v"))),
            ("remove_exact_gone", false, |r| assert!(r.remove_exact_gone("docs/{id}", "v").0)),
            ("remove_exact_unless_newer_gone", false, |r| {
                assert!(r.remove_exact_unless_newer_gone("docs/{id}", "v", u64::MAX).0)
            }),
        ];
        for (what, native, change) in ways {
            let r = Registry::new();
            if native {
                let handler = dv_native(VerbKind::Action).native;
                let declared = DeployedVerb { native: handler, ..declaring("a", "x", Public) };
                r.insert_native("docs/{id}", "v", declared, false);
            } else {
                r.insert("docs/{id}", "v", declaring("a", "x", Public));
            }
            let since = r.removal_mark();
            assert!(!since.removed("x", |_| true), "{what}: control: nothing removed yet");
            change(&r);
            assert!(since.removed("x", |_| true), "{what}");
        }

        let r = Registry::new();
        r.insert("docs/{id}", "v", dv_with_props(VerbKind::Action, vec![pdef("x"), pdef("y")]));
        let since = r.removal_mark();
        let gone = |name: &str| since.removed(name, |_| true);
        let mut changed = pdef("x");
        changed.scope = crate::policy::PropScope::Shared;
        changed.final_ = true;
        changed.acl.read = vec![Owner];
        let mut dv = dv_with_props(VerbKind::Action, vec![changed, pdef("y"), pdef("z")]);
        dv.policy.owner = "another".to_string();
        r.insert("docs/{id}", "v", dv);
        assert!(!gone("x") && !gone("y") && !gone("z"), "changed or added");
        r.insert("docs/{id}", "v", declaring("a", "x", Public));
        assert!(gone("y") && gone("z") && !gone("x"), "no longer declared");
    }

    /// `native_conflict_by_kind_of_write`: A policy write creates a definition at a route with no exact upload, so it is a shadow there; an edit
    /// of an existing definition (`DELETE code`, `PUT props`) conflicts only at a native's own key.
    ///
    /// `native_conflict_follows_segment_agreement_depth_and_literal_rules`: A native's own key conflicts whatever its opt-in; `{name}` is the same segment as `{id}`.
    ///
    /// Deeper, or the same depth with the literal where the native has `{id}`.
    ///
    /// A native that allows shadowing never conflicts below its own key.
    ///
    /// Shallower, unrelated, another name, or the native holds the literal where the upload has `{id}`.
    #[test]
    fn native_conflict_matrix_and_write_kinds() {
        use NativeConflict::{Key, Shadow};
        // Segment agreement, depth, and literal rules.
        {
            let r = Registry::new();
            r.insert_native("feed/{id}", "t", dv_native(VerbKind::Action), true);
            r.insert_native("open/{id}", "t", dv_native(VerbKind::Action), false);
            r.insert_native("mix/{id}/c", "t", dv_native(VerbKind::Action), true);
            for (path, verb, want) in [
                ("feed/{id}", "t", Some(Key)),
                ("feed/{x}", "t", Some(Key)),
                ("open/{id}", "t", Some(Key)),
                ("feed/{id}/sub", "t", Some(Shadow)),
                ("feed/7/sub/{id}", "t", Some(Shadow)),
                ("feed/7", "t", Some(Shadow)),
                ("mix/x/{id}", "t", Some(Shadow)),
                ("mix/x/c", "t", Some(Shadow)),
                ("open/7", "t", None),
                ("open/{id}/sub", "t", None),
                ("feed", "t", None),
                ("", "t", None),
                ("feeds/7", "t", None),
                ("feed/7", "other", None),
                ("mix/{id}/{id}", "t", None),
                ("mix/{id}/d", "t", None),
            ] {
                assert_eq!(r.native_conflict(path, verb, NativeWrite::Define), want, "conflict({path:?}, {verb:?})");
            }
        }

        // Root deny covers every deeper pattern of its name.
        {
            let r = Registry::new();
            r.insert_native("", "search", dv_native(VerbKind::Function), true);
            assert_eq!(r.native_conflict("a/b", "search", NativeWrite::Define), Some(Shadow));
            assert_eq!(r.native_conflict("", "search", NativeWrite::Define), Some(Key));
        }

        // Conflict by kind of write (Define / Policy / Edit).
        {
            let r = Registry::new();
            r.insert_native("feed/{id}", "t", dv_native(VerbKind::Action), true);
            r.insert("feed/7", "t", dv(VerbKind::Action));
            let c = |p: &str, w| r.native_conflict(p, "t", w);
            assert_eq!(c("feed/9", NativeWrite::Policy), Some(Shadow), "no exact upload: the write would create one");
            assert_eq!(c("feed/7", NativeWrite::Policy), None, "an upload that already wins is edited in place");
            assert_eq!(c("feed/9", NativeWrite::Edit), None);
            assert_eq!(c("feed/7", NativeWrite::Edit), None);
            for w in [NativeWrite::Define, NativeWrite::Policy, NativeWrite::Edit] {
                assert_eq!(c("feed/{id}", w), Some(Key), "{w:?}");
            }
            assert_eq!(c("feed/9", NativeWrite::Define), Some(Shadow));
        }
    }

    /// `a_stored_upload_at_a_native_key_is_dormant_and_the_native_answers`: At a native's exact key the native is the definition: a record stored before the native was registered
    /// (a restart over an old store) is dormant, never resolved or listed, and live again once the native is gone.
    /// Management admits no write there, and under a deny native none that is more specific (native_shadow_tests).
    ///
    /// `a_dormant_records_property_declarations_still_resolve_and_conflict`: A dormant record's property declarations stay in resolution, so registering a native at its key never
    /// loosens a property's ACL; the native still wins a same-name tie.
    ///
    /// `resolve_exact_prefers_native_over_coexisting_upload`: When a stored upload and a native coexist at the same key, resolve_exact answers
    /// with the native (same precedence as `resolve`); a bare native
    /// still resolves (natives count as registrations).
    ///
    /// A bare native (no upload) still resolves exactly.
    ///
    /// `a_stored_upload_at_a_native_key_is_dormant_and_the_native_answers`: The native is a Function; the stored upload is an Action — so the resolved
    /// `kind` tells us which one won, order-independently.
    ///
    /// `more_specific_upload_beats_native_and_native_beats_less_specific_upload`: A native default on the wildcard pattern, plus an uploaded verb on a
    /// concrete entity (more specific) and the root (less specific).
    #[test]
    fn native_precedence_dormant_uploads_and_clear() {
        // Coexisting upload at native key: native answers (resolve & resolve_exact), upload dormant until native removed.
        for native_first in [true, false] {
            let r = Registry::new();
            if native_first {
                r.insert("feed/{id}", "list", dv_native(VerbKind::Function));
                r.insert("feed/{id}", "list", dv(VerbKind::Action));
            } else {
                r.insert("feed/{id}", "list", dv(VerbKind::Action));
                r.insert("feed/{id}", "list", dv_native(VerbKind::Function));
            }
            let exact = r.resolve_exact("feed/{id}", "list").unwrap();
            assert!(exact.native.is_some(), "the exact match is the native");
            assert!(exact.kind == VerbKind::Function, "the native is a function");
            // Both coexist; the native answers and the upload is neither resolved nor listed.
            assert!(r.resolve("feed/7", "list").unwrap().native.is_some(), "the native wins");
            assert_eq!(r.resolve("feed/7", "list").unwrap().kind, VerbKind::Function);
            assert!(r.info("feed/7", "list").is_some());
            assert_eq!(r.descriptors().len(), 1, "one entry for the route");
            assert!(r.exists_exact_uploaded("feed/{id}", "list"), "the record is still held");

            // Without the native the record is live again.
            assert!(r.inner.write_safe().take(&parse_pattern("feed/{id}"), "list", true).is_some());
            let after = r.resolve("feed/7", "list").unwrap();
            assert!(after.native.is_none(), "the stored upload answers again");
            assert_eq!(after.kind, VerbKind::Action);
            assert_eq!(r.descriptors().len(), 1);
        }
        let r_bare = Registry::new();
        r_bare.insert("sys", "objects", dv_native(VerbKind::Function));
        assert!(r_bare.resolve_exact("sys", "objects").unwrap().native.is_some());

        // Dormant record's property declarations still resolve and conflict.
        for native_first in [true, false] {
            let r = Registry::new();
            let up = dv_with_props(VerbKind::Action, vec![pdef("secret")]);
            if native_first {
                r.insert_native("feed/{id}", "tally", dv_native(VerbKind::Function), true);
                r.insert("feed/{id}", "tally", up);
            } else {
                r.insert("feed/{id}", "tally", up);
                r.insert_native("feed/{id}", "tally", dv_native(VerbKind::Function), true);
            }
            assert!(r.resolve("feed/1", "tally").unwrap().native.is_some());
            assert!(r.resolve_property("feed/1", "secret").is_some());
            assert_eq!(r.effective_properties("feed/1").len(), 1);
            assert_eq!(r.declarations_named_under("secret", "feed/").len(), 1);
            let declared = overlapping_declarations(&r, None, "feed/{id}:other", &["secret".to_string()], false);
            let declared = declared.expect("no store is read");
            let routes: Vec<&str> = declared.iter().map(|d| &*d.route).collect();
            assert_eq!(routes, ["feed/{id}:tally"]);
        }

        // clear() keeps natives and drops uploads, rebuilding deny index.
        {
            let r = Registry::new();
            r.insert_native("feed/{id}", "tally", dv_native(VerbKind::Function), true);
            r.insert("feed/{id}", "tally", dv(VerbKind::Action));
            r.insert("docs", "ping", dv(VerbKind::Action));
            r.clear();
            assert!(r.resolve("docs", "ping").is_none());
            assert!(r.resolve("feed/1", "tally").unwrap().native.is_some());
            assert!(!r.exists_exact_uploaded("feed/{id}", "tally"));
            assert_eq!(r.native_conflict("feed/{id}", "tally", NativeWrite::Define), Some(NativeConflict::Key));
            assert_eq!(r.native_conflict("feed/7", "tally", NativeWrite::Define), Some(NativeConflict::Shadow));
            assert_eq!(r.descriptors().len(), 1);
        }

        // Specificity across native and uploads.
        {
            let r = Registry::new();
            r.insert("feed/{id}", "list", dv_native(VerbKind::Function));
            r.insert("feed/7", "list", dv(VerbKind::Action));
            r.insert("", "list", dv(VerbKind::Action));
            // feed/7: the more-specific concrete upload beats the native pattern default.
            assert!(r.resolve("feed/7", "list").unwrap().native.is_none());
            // feed/9: no concrete upload → the native pattern default beats the root upload.
            assert!(r.resolve("feed/9", "list").unwrap().native.is_some());
        }
    }

    #[test]
    fn exists_exact_uploaded_and_upload_native_replacement_rules() {
        // Native-only route reports false for exists_exact_uploaded and remove_exact.
        // `exists_exact_uploaded`'s `!e.is_native` filter is a hand-kept copy of `remove_exact`'s own (the manage
        // `remove` and the data cascade call it as the pre-check before a store-first delete). If the two ever
        // diverge, a native-only route would report "exists" while `remove_exact` finds nothing to remove: a false
        // 204/success. This pins the filter directly, independent of any store-first ordering.
        {
            let r = Registry::new();
            r.insert("feed/{id}", "list", dv_native(VerbKind::Function));
            // `resolve`-style lookups do see the native default...
            assert!(r.resolve("feed/{id}", "list").is_some());
            // ...but `exists_exact_uploaded` must say "nothing to remove": no uploaded
            // entry exists at this exact (path, verb), only a native one.
            assert!(!r.exists_exact_uploaded("feed/{id}", "list"));
            // Confirms the two filters agree: `remove_exact` also finds nothing here.
            assert!(!r.remove_exact("feed/{id}", "list"));
            r.insert("feed/{id}", "list", dv(VerbKind::Action));
            assert!(r.exists_exact_uploaded("feed/{id}", "list"));
        }

        // Upload and native replace only their own kind.
        for native_first in [true, false] {
            let r = Registry::new();
            let native = |name: &str| DeployedVerb { description: Some(name.into()), ..dv_native(VerbKind::Function) };
            if native_first {
                r.insert("n", "v", native("native-1"));
                r.insert("n", "v", dv_named(VerbKind::Action, "upload-1"));
            } else {
                r.insert("n", "v", dv_named(VerbKind::Action, "upload-1"));
                r.insert("n", "v", native("native-1"));
            }
            assert_eq!(who(r.resolve_exact("n", "v")), "native-1");
            r.insert("n", "v", native("native-2"));
            assert_eq!(who(r.resolve_exact("n", "v")), "native-2");
            assert!(r.exists_exact_uploaded("n", "v"));
            assert!(r.remove_exact("n", "v"));
            assert_eq!(who(r.resolve_exact("n", "v")), "native-2");
            assert_eq!(r.descriptors().len(), 1);
        }
    }

    #[test]
    fn a_removal_leaves_a_tombstone_only_while_a_reconcile_is_in_flight() {
        let r = Registry::new();
        for i in 0..50 {
            let path = format!("obj{i}");
            r.insert(&path, "act", dv(VerbKind::Action));
            assert!(r.remove_exact(&path, "act"));
        }
        assert_eq!(r.tombstone_count(), 0, "no reconcile ran, so no removal needs a tombstone");
        r.insert("held", "act", dv(VerbKind::Action));
        let (guard, floor) = r.begin_reconcile();
        r.remove_exact("held", "act");
        assert_eq!(r.tombstone_count(), 1, "a removal during a reconcile is remembered");
        r.with_floor(floor, || r.insert("held", "act", dv(VerbKind::Action)));
        assert!(!r.exists_exact_uploaded("held", "act"), "an older read cannot re-add it");
        drop(guard);
        let _next = r.begin_reconcile();
        assert_eq!(r.tombstone_count(), 0, "the next reconcile discards it");
    }

    // ---- definitions anchored at an object (coupled DELETE cascade) -------

    // ---- same-level precedence: the literal prefix decides ----------------

    fn dv_named(kind: VerbKind, name: &str) -> DeployedVerb {
        DeployedVerb { description: Some(name.to_string()), ..dv(kind) }
    }

    fn who(dv: Option<Arc<DeployedVerb>>) -> String {
        dv.and_then(|d| d.description.clone()).unwrap_or_else(|| "<none>".to_string())
    }

    /// `same_level_crossed_pair_resolves_to_the_leftmost_literal_in_both_deploy_orders`: `ws/1/{id}` and `ws/{id}/p` both match `ws/1/p` at the same depth with the same
    /// literal count. The pattern whose literal comes first (left to right) wins, whichever
    /// was deployed first.
    #[test]
    fn same_level_precedence_and_crossed_patterns() {
        // precedence_changes lists only pairs the literal-count rule left open.
        {
            let r = Registry::new();
            // Crossed, equal literal counts: the registry order must not decide.
            r.insert("px/{id}", "v", dv(VerbKind::Action));
            r.insert("{id}/leaf", "v", dv(VerbKind::Action));
            // More literals on the right, the leftmost literal on the left: the winner moved.
            r.insert("a/{id}/{id}", "w", dv(VerbKind::Action));
            r.insert("{id}/b/c", "w", dv(VerbKind::Action));
            // The count and D8 agree (b/c beats {id}/c): nothing changed. Disjoint literals: no overlap.
            r.insert("b/c", "x", dv(VerbKind::Action));
            r.insert("{id}/c", "x", dv(VerbKind::Action));
            r.insert("q/{id}", "y", dv(VerbKind::Action));
            r.insert("z/{id}", "y", dv(VerbKind::Action));
            // A different verb name is a different pair.
            r.insert("px/{id}", "other", dv(VerbKind::Action));
            let got: Vec<_> =
                r.precedence_changes().into_iter().map(|p| (p.first, p.second, p.d8, p.earlier_rule)).collect();
            assert_eq!(
                got,
                vec![
                    (
                        "a/{id}/{id}:w".to_string(),
                        "{id}/b/c:w".to_string(),
                        "a/{id}/{id}:w".to_string(),
                        Some("{id}/b/c:w".to_string())
                    ),
                    ("px/{id}:v".to_string(), "{id}/leaf:v".to_string(), "px/{id}:v".to_string(), None),
                ]
            );
        }

        // Crossed pair resolves to leftmost literal in both deploy orders (and after redeploy).
        for left_first in [true, false] {
            let r = Registry::new();
            if left_first {
                r.insert("ws/1/{id}", "x", dv_named(VerbKind::Function, "left"));
                r.insert("ws/{id}/p", "x", dv_named(VerbKind::Action, "right"));
            } else {
                r.insert("ws/{id}/p", "x", dv_named(VerbKind::Action, "right"));
                r.insert("ws/1/{id}", "x", dv_named(VerbKind::Function, "left"));
            }
            let tag = if left_first { "left deployed first" } else { "right deployed first" };
            assert_eq!(who(r.resolve("ws/1/p", "x")), "left", "resolve ({tag})");
            assert_eq!(r.resolve_def("ws/1/p", "x").unwrap().1, "ws/1/{id}", "resolve_def ({tag})");
            assert_eq!(r.resolve_def_route("ws/1/p", "x").unwrap().2, "ws/1/{id}:x", "resolve_def_route ({tag})");
            assert_eq!(r.info("ws/1/p", "x").unwrap().route, "ws/1/{id}:x", "info ({tag})");
            // A redeploy of either side does not flip it.
            r.insert("ws/{id}/p", "x", dv_named(VerbKind::Action, "right"));
            assert_eq!(who(r.resolve("ws/1/p", "x")), "left", "after redeploying the loser ({tag})");
            r.insert("ws/1/{id}", "x", dv_named(VerbKind::Function, "left"));
            assert_eq!(who(r.resolve("ws/1/p", "x")), "left", "after redeploying the winner ({tag})");
            // Each side still wins where only it matches.
            assert_eq!(who(r.resolve("ws/2/p", "x")), "right");
            assert_eq!(who(r.resolve("ws/1/q", "x")), "left");
        }

        // Earlier literal beats more literals further right.
        {
            // `a/b/{id}/{id}` has two literals, `a/{id}/c/d` has three. The first position where
            // they differ is the second segment, where the first has the literal: it wins, in
            // every deploy order. (Counting literals would pick the other one.)
            let a = ("a/b/{id}/{id}", VerbKind::Function, "early");
            let b = ("a/{id}/c/d", VerbKind::Action, "late");
            for order in [[a, b], [b, a]] {
                let r = Registry::new();
                for (pat, kind, name) in order {
                    r.insert(pat, "x", dv_named(kind, name));
                }
                assert_eq!(who(r.resolve("a/b/c/d", "x")), "early", "deploy order {:?}", order.map(|o| o.2));
            }
        }

        // Three-way crossed set picks leftmost literal across all 6 permutations.
        {
            let pats = [("x/{id}/{id}", "first"), ("{id}/y/{id}", "second"), ("{id}/{id}/z", "third")];
            let perms: [[usize; 3]; 6] = [[0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]];
            for perm in perms {
                let r = Registry::new();
                for i in perm {
                    r.insert(pats[i].0, "x", dv_named(VerbKind::Action, pats[i].1));
                }
                assert_eq!(who(r.resolve("x/y/z", "x")), "first", "deploy order {perm:?}");
            }
        }

        // Crossed data-property declarations resolve to leftmost literal.
        // Declared-property resolution follows the same rule (two different verbs on the
        // crossed patterns each declare `title`).
        for left_first in [true, false] {
            let r = Registry::new();
            let titled = |d: &str| PropertyDef { default: Some(d.into()), ..pdef("title") };
            let l = |r: &Registry| r.insert("ws/1/{id}", "pl", dv_with_props(VerbKind::Action, vec![titled("left")]));
            let rt = |r: &Registry| r.insert("ws/{id}/p", "pr", dv_with_props(VerbKind::Action, vec![titled("right")]));
            if left_first {
                l(&r);
                rt(&r);
            } else {
                rt(&r);
                l(&r);
            }
            let left = serde_json::json!("left");
            let rule = r.resolve_property("ws/1/p", "title").expect("declared");
            assert_eq!(rule.default_value(), Some(&left), "left_first={left_first}");
            let eff = r.effective_properties("ws/1/p");
            assert_eq!(eff.len(), 1);
            assert_eq!(eff[0].default_value(), Some(&left), "effective_properties agrees (left_first={left_first})");
        }

        // Native default takes part in the same leftmost-literal order.
        // The "uploaded beats a native default" rule applies at the SAME pattern only. A native
        // default on the leftmost-literal pattern still beats an upload on a crossed one.
        for native_first in [true, false] {
            let r = Registry::new();
            let native = DeployedVerb { description: Some("native-left".into()), ..dv_native(VerbKind::Function) };
            if native_first {
                r.insert("ws/1/{id}", "x", native);
                r.insert("ws/{id}/p", "x", dv_named(VerbKind::Action, "upload-right"));
            } else {
                r.insert("ws/{id}/p", "x", dv_named(VerbKind::Action, "upload-right"));
                r.insert("ws/1/{id}", "x", native);
            }
            assert_eq!(who(r.resolve("ws/1/p", "x")), "native-left", "native_first={native_first}");
        }
    }

    // ---- exact-key work: independent of how many other entries are deployed ----
    //
    // These count `Seg` comparisons, never time (see `work`). Every entry shares one verb name, so a scan that tests
    // the verb first still has to compare the path of each entry it passes.

    /// Entries per fill: well past any constant bound, small enough that a quadratic fill stays quick.
    const MANY: usize = 3000;
    /// Comparisons one exact-key operation may make however many entries exist: a hash lookup or a
    /// few probes, never a walk over the entries.
    const EXACT_KEY_BOUND: u64 = 16;

    fn dv_sha(kind: VerbKind, sha: &str) -> DeployedVerb {
        DeployedVerb { sha256: sha.into(), ..dv(kind) }
    }

    fn filled(n: usize) -> Registry {
        let r = Registry::new();
        for i in 0..n {
            r.insert(&format!("items/i{i:05}"), "run", dv_sha(VerbKind::Action, &format!("sha{i:05}")));
        }
        r
    }

    fn work_of(f: impl FnOnce()) -> u64 {
        work::reset();
        f();
        work::seg_eq()
    }

    /// Asking for the shared rules of one path never walks the entries.
    #[test]
    fn rules_if_shared_at_finds_a_shared_declaration_at_exactly_that_path() {
        let shared = |n: &str| PropertyDef { scope: PropScope::Shared, inherit: false, ..pdef(n) };
        let declares = |n: &str| dv_with_props(VerbKind::Action, vec![shared(n)]);
        let names = |r: &Registry, object: &str, def: &str| r.rules_if_shared_at(object, def).map(|rules| rules.len());

        let r = filled(MANY);
        r.insert("items/{id}", "decl", dv_with_props(VerbKind::Action, vec![pdef("own")]));
        r.insert("other/{id}", "decl", declares("s"));
        work::reset();
        assert_eq!(names(&r, "items/i01500", "items/i01500"), None);
        assert_eq!(names(&r, "items/i01500", "items/{id}"), None, "only an instance declaration there");
        assert_eq!(work::entry_visit(), 0, "a path without a shared declaration walked the entries");

        assert_eq!(names(&r, "other/1", "other/{id}"), Some(1), "a wildcard path");
        assert_eq!(names(&r, "other/1", "other/1"), None, "a literal path is another definition path");

        let r = Registry::new();
        r.insert("docs/1", "decl", declares("s"));
        r.insert("", "decl", declares("root"));
        assert_eq!(names(&r, "docs/1", "docs/1"), Some(2), "the root's declaration is in effect below it");
        assert_eq!(names(&r, "", ""), Some(1), "the root path");
        assert_eq!(names(&r, "docs/1", "docs"), None);

        let r = Registry::new();
        r.insert_native(
            "n/{id}",
            "decl",
            DeployedVerb { data_properties: vec![Arc::new(shared("s"))], ..dv_native(VerbKind::Action) },
            false,
        );
        assert_eq!(names(&r, "n/1", "n/{id}"), Some(1), "a native's declaration");

        let r = Registry::new();
        r.insert("d/{id}", "decl", declares("s"));
        r.insert_native("d/{id}", "decl", dv_native(VerbKind::Action), false);
        assert_eq!(names(&r, "d/1", "d/{id}"), Some(1), "an upload dormant under a native still declares");
    }

    /// A property look-up reads the definitions that declare something on a pattern covering the object, and no other.
    #[test]
    fn a_property_look_up_visits_only_the_declarations_over_its_object() {
        const FIELDS: usize = 20;
        let visits = |f: &dyn Fn() -> usize, found: usize| {
            work::reset();
            assert_eq!(f(), found, "control: what the look-up found");
            work::entry_visit()
        };
        let r = filled(MANY);
        assert_eq!(visits(&|| r.effective_properties("items/i00001").len(), 0), 0, "nothing declares");
        assert_eq!(visits(&|| r.resolve_property("items/i00001", "f00").iter().count(), 0), 0, "nothing declares");

        let fields = || (0..FIELDS).map(|i| pdef(&format!("f{i:02}"))).collect();
        for i in 0..MANY {
            r.insert(&format!("other/o{i:05}"), "decl", dv_with_props(VerbKind::Action, fields()));
        }
        r.insert("ws", "decl", dv_with_props(VerbKind::Action, vec![pdef("f00"), pdef("top")]));
        r.insert("ws/{id}", "decl", dv_with_props(VerbKind::Action, fields()));
        r.insert("ws/{id}", "run", dv(VerbKind::Action));
        assert_eq!(visits(&|| r.effective_properties("ws/o1").len(), FIELDS + 1), 2);
        assert_eq!(visits(&|| r.resolve_property("ws/o1", "f00").iter().count(), 1), 1, "the nearest level settles it");
        assert_eq!(visits(&|| r.resolve_property("ws/o1", "top").iter().count(), 1), 2);
        assert_eq!(visits(&|| r.resolve_property("ws/o1", "none").iter().count(), 0), 2);
        assert_eq!(visits(&|| r.effective_properties("items/i00001").len(), 0), 0);
    }

    /// The look-ups by verb name read that name's own definitions.
    #[test]
    fn look_ups_by_verb_name_visit_only_that_names_definitions() {
        let r = filled(MANY);
        r.insert("items/{id}", "run", dv(VerbKind::Action));
        for (path, hook) in [("a", "onCreate"), ("b/{id}", "onChange"), ("", "onDelete")] {
            let mut d = dv(VerbKind::Action);
            d.policy.owner = hook.to_string();
            r.insert(path, hook, d);
        }
        work::reset();
        assert_eq!(r.hook_owners().len(), 3);
        assert_eq!(work::entry_visit(), 3, "hook_owners");
        work::reset();
        assert_eq!(r.matching_routes("items/i00001/x", "run"), ["items/i00001:run", "items/{id}:run"]);
        assert_eq!(work::entry_visit(), 2, "matching_routes");
        work::reset();
        assert_eq!(r.resolvable_verbs("items/i00001"), ["onDelete", "run"]);
        assert_eq!(work::entry_visit(), 0, "resolvable_verbs asks each name's trie");
    }

    /// A definition's pattern may be as deep as the object path, so a walk that starts again at every ancestor
    /// level would cost their product.
    #[test]
    fn listing_the_resolvable_verbs_of_a_deep_path_meets_each_node_once() {
        const DEPTH: usize = 200;
        const NAMES: usize = 20;
        let r = Registry::new();
        let above = vec!["a"; DEPTH - 1].join("/");
        for i in 0..NAMES {
            r.insert(&format!("{above}/other"), &format!("v{i}"), dv(VerbKind::Action));
        }
        r.insert("a/{id}", "near", dv(VerbKind::Action));
        work::reset();
        assert_eq!(r.resolvable_verbs(&format!("{above}/mine")), ["near"]);
        let (met, most) = (work::node_visit(), (NAMES * DEPTH + 3) as u64);
        assert!(met >= DEPTH as u64, "control: the nodes are counted, {met}");
        assert!(met <= most, "{met} nodes met, at most {most}");

        // A definition far above the path, under a name that also has a deep pattern.
        r.insert("", "v0", dv(VerbKind::Action));
        work::reset();
        assert!(r.resolve(&format!("{above}/mine"), "v0").is_some());
        let met = work::node_visit();
        assert!((1..=DEPTH as u64).contains(&met), "resolve met {met} nodes, at most {DEPTH}");
    }

    /// Patterns that cross below one folder must not slow a call of the definition at the object's own path.
    #[test]
    fn a_definition_at_the_objects_own_path_ends_the_walk() {
        const DEPTH: usize = 6;
        let r = Registry::new();
        for mask in 0..1u32 << DEPTH {
            let segs: Vec<&str> = (0..DEPTH).map(|i| if mask >> i & 1 == 0 { "a" } else { "{x}" }).collect();
            r.insert(&segs.join("/"), "v", dv(VerbKind::Action));
        }
        let path = ["a"; DEPTH].join("/");
        work::reset();
        assert_eq!(r.resolve_def(&path, "v").map(|(_, p)| p), Some(path));
        assert_eq!(work::node_visit(), DEPTH as u64 + 1);
    }

    /// `resolve_work_is_independent_of_entry_count`: `resolve` walks a trie, so its per-entry `pattern_matches` cost does not grow with the entry count.
    #[test]
    fn exact_key_and_resolve_work_is_independent_of_entry_count() {
        let r = filled(MANY);

        // Read-only lookups share the filled registry.
        let mut got_sha = None;
        let w = work_of(|| got_sha = r.uploaded_sha("items/i01500", "run"));
        assert_eq!(got_sha.as_deref(), Some("sha01500"));
        assert!(w <= EXACT_KEY_BOUND, "uploaded_sha made {w} comparisons");

        let mut fenced = false;
        let w = work_of(|| fenced = r.is_fenced_at("items/i01500", "run", "sha01500"));
        assert!(!fenced);
        assert!(w <= EXACT_KEY_BOUND, "is_fenced_at made {w} comparisons");

        let mut got_exact = None;
        let w = work_of(|| got_exact = r.resolve_exact("items/i01500", "run"));
        assert_eq!(got_exact.unwrap().sha256, "sha01500");
        assert!(w <= EXACT_KEY_BOUND, "resolve_exact made {w} comparisons");

        work::reset();
        assert!(r.resolve("items/i01500", "run").is_some());
        let pw = work::pattern_match();
        assert!(pw <= EXACT_KEY_BOUND, "resolve made {pw} pattern matches");

        // Mutations on the same filled registry (disjoint / sequenced).
        let w = work_of(|| {
            r.insert("items/fresh", "run", dv_sha(VerbKind::Action, "fresh"));
        });
        assert!(w <= EXACT_KEY_BOUND, "insert new key made {w} comparisons");
        assert!(r.resolve_exact("items/fresh", "run").is_some());

        let floor = r.mark();
        let w = work_of(|| {
            r.with_floor(floor, || {
                r.insert("items/i01499", "run", dv_sha(VerbKind::Function, "floor-replacement"));
            });
        });
        assert!(w <= EXACT_KEY_BOUND, "reconcile-floor insert made {w} comparisons");

        let w = work_of(|| {
            r.insert("items/i01500", "run", dv_sha(VerbKind::Function, "replacement"));
        });
        assert!(w <= EXACT_KEY_BOUND, "insert replacing key made {w} comparisons");
        assert_eq!(r.resolve_exact("items/i01500", "run").unwrap().kind, VerbKind::Function);
    }

    /// Half the entries share ten shas, half run one sha each: the shape where a per-sha scan and a
    /// refcount differ most.
    fn mixed_sha(i: usize) -> String {
        if i.is_multiple_of(2) {
            format!("shared{:02}", i % 20)
        } else {
            format!("own{i:05}")
        }
    }

    fn mixed(n: usize) -> Registry {
        let r = Registry::new();
        for i in 0..n {
            r.insert(&format!("items/i{i:05}"), "run", dv_sha(VerbKind::Action, &mixed_sha(i)));
        }
        r
    }

    /// `removing_many_entries_walks_no_entries`: "No route runs this sha" is a refcount lookup: a mass remove or a reload that changes many shas
    /// walks no entries (a scan per sha would visit about MANY^2 / 2).
    #[test]
    fn mass_remove_and_sha_replace_walk_no_entries() {
        {
            let r = mixed(MANY);
            work::reset();
            let mut gone: Vec<String> = Vec::new();
            for i in 0..MANY {
                let (removed, g) = r.remove_exact_gone(&format!("items/i{i:05}"), "run");
                assert!(removed);
                gone.extend(g);
            }
            let w = work::entry_visit();
            assert!(w <= MANY as u64, "removing {MANY} entries visited {w} entries");
            gone.sort();
            assert_eq!(gone.len(), 10 + MANY / 2);
        }
        {
            let r = mixed(MANY);
            work::reset();
            let mut gone: Vec<String> = Vec::new();
            for i in 0..MANY {
                gone.extend(r.insert(
                    &format!("items/i{i:05}"),
                    "run",
                    dv_sha(VerbKind::Action, &format!("new{i:05}")),
                ));
            }
            let w = work::entry_visit();
            assert!(w <= MANY as u64, "re-pointing {MANY} entries at new shas visited {w} entries");
            assert_eq!(gone.len(), 10 + MANY / 2);
        }
    }

    // ---- behaviour the index must keep ------------------------------------

    #[test]
    fn insert_sha_eviction_isolation_and_descriptor_sorting() {
        // Later insert wins and returns unreferenced shas.
        {
            let r = Registry::new();
            assert!(r.insert("docs", "ping", dv_sha(VerbKind::Function, "A")).is_empty());
            assert_eq!(r.insert("docs", "ping", dv_sha(VerbKind::Action, "B")), vec!["A".to_string()]);
            assert_eq!(r.resolve_exact("docs", "ping").unwrap().sha256, "B");
            assert_eq!(r.uploaded_sha("docs", "ping").as_deref(), Some("B"));
            assert_eq!(r.descriptors().len(), 1);
            // A sha another route still runs is not left without one.
            r.insert("other", "ping", dv_sha(VerbKind::Action, "B"));
            assert!(r.insert("docs", "ping", dv_sha(VerbKind::Action, "C")).is_empty());
            assert_eq!(r.insert("other", "ping", dv_sha(VerbKind::Action, "C")), vec!["B".to_string()]);
        }

        // Replace leaves sibling verbs/paths untouched.
        {
            let r = Registry::new();
            r.insert("docs", "a", dv_sha(VerbKind::Action, "a1"));
            r.insert("docs", "b", dv_sha(VerbKind::Action, "b1"));
            r.insert("docs/{id}", "a", dv_sha(VerbKind::Action, "w1"));
            r.insert("docs", "a", dv_sha(VerbKind::Function, "a2"));
            assert_eq!(r.uploaded_sha("docs", "a").as_deref(), Some("a2"));
            assert_eq!(r.uploaded_sha("docs", "b").as_deref(), Some("b1"));
            assert_eq!(r.uploaded_sha("docs/{id}", "a").as_deref(), Some("w1"));
            assert_eq!(r.descriptors().len(), 3);
        }

        // Descriptors list routes in sorted order regardless of insert order.
        {
            let routes =
                [("zeta", "v"), ("alpha/{id}", "v"), ("alpha", "w"), ("alpha", "v"), ("", "root"), ("mid/1", "v")];
            let orders: Vec<Vec<usize>> =
                vec![(0..6).collect(), (0..6).rev().collect(), vec![3, 0, 5, 1, 4, 2], vec![2, 4, 1, 3, 5, 0]];
            let mut first: Option<Vec<String>> = None;
            for order in orders {
                let r = Registry::new();
                for i in order {
                    r.insert(routes[i].0, routes[i].1, dv(VerbKind::Action));
                }
                let got: Vec<String> = r.descriptors().into_iter().map(|d| d.route).collect();
                assert!(got.windows(2).all(|w| w[0] <= w[1]), "not sorted: {got:?}");
                assert_eq!(got.len(), routes.len());
                if let Some(f) = &first {
                    assert_eq!(&got, f, "listing order depends on insert order");
                }
                first = Some(got);
            }
        }
    }

    #[test]
    fn resolution_among_many_entries_keeps_most_specific_and_literal_over_wildcard() {
        let r = filled(500);
        r.insert("items", "run", dv_named(VerbKind::Action, "collection"));
        r.insert("items/{id}", "run", dv_named(VerbKind::Action, "wild"));
        r.insert("items/i00042", "run", dv_named(VerbKind::Action, "literal"));
        assert_eq!(who(r.resolve("items/i00042", "run")), "literal");
        assert_eq!(who(r.resolve("items/zz", "run")), "wild");
        assert_eq!(who(r.resolve("items/zz/child", "run")), "wild", "ancestor walk reaches the wildcard");
        assert_eq!(who(r.resolve("items", "run")), "collection");
        let (_, def) = r.resolve_def("items/zz", "run").unwrap();
        assert_eq!(def, "items/{id}", "resolve_def reports the definition pattern");
        assert!(r.resolve("elsewhere", "run").is_none());
    }

    /// The indexed registry against an oracle that scans the entries in write order exactly as a linear
    /// registry would: one `Vec`, a per-level most-specific pick, a scan for every exact key and sha.
    mod differential {
        use super::*;

        struct Lcg(u64);

        impl Lcg {
            fn next(&mut self) -> u64 {
                self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                self.0 >> 33
            }
            fn below(&mut self, n: usize) -> usize {
                (self.next() % n as u64) as usize
            }
        }

        const LITS: [&str; 3] = ["a", "b", "c"];
        const VERBS: [&str; 3] = ["get", "run", "onChange"];
        const PROPS: [&str; 4] = ["p", "q", "r", "$x"];
        const SHAS: [&str; 5] = ["s0", "s1", "s2", "s3", "s4"];

        #[derive(Clone)]
        struct OEntry {
            path: Vec<Seg>,
            verb: String,
            id: String,
            sha: String,
            native: bool,
            fenced: bool,
            stamp: u64,
            owner: String,
            props: Vec<Arc<PropertyDef>>,
        }

        /// None in half the definitions, else one to three, a name sometimes twice. The default names the definition,
        /// so two rules are equal only when the same declarations made them.
        fn some_props(rng: &mut Lcg, id: &str) -> Vec<Arc<PropertyDef>> {
            let n = [0, 0, 0, 1, 2, 3][rng.below(6)];
            (0..n)
                .map(|i| {
                    let mut p = pdef(PROPS[rng.below(4)]);
                    p.scope = if rng.below(3) == 0 { PropScope::Shared } else { PropScope::Instance };
                    p.final_ = rng.below(4) == 0;
                    p.default = Some(format!("{id}.{i}").into());
                    Arc::new(p)
                })
                .collect()
        }

        #[derive(Default)]
        struct Oracle {
            entries: Vec<OEntry>,
            tombs: Vec<(Vec<Seg>, String, u64)>,
            seq: u64,
            reconciling: bool,
        }

        fn matches(pattern: &[Seg], concrete: &[&str]) -> bool {
            pattern.len() == concrete.len()
                && pattern.iter().zip(concrete).all(|(p, c)| match p {
                    Seg::Lit(l) => l == c,
                    Seg::Wild => true,
                })
        }

        fn lit_flags(p: &[Seg]) -> Vec<bool> {
            p.iter().map(|s| matches!(s, Seg::Lit(_))).collect()
        }

        impl Oracle {
            fn unreferenced(&self, mut shas: Vec<String>) -> Vec<String> {
                shas.sort();
                shas.dedup();
                shas.retain(|s| !self.entries.iter().any(|e| !e.native && &e.sha == s));
                shas
            }

            fn take_where(&mut self, pred: impl Fn(&OEntry) -> bool) -> (bool, Vec<String>) {
                let shas: Vec<String> = self.entries.iter().filter(|e| pred(e)).map(|e| e.sha.clone()).collect();
                self.entries.retain(|e| !pred(e));
                (!shas.is_empty(), shas)
            }

            fn insert(&mut self, floor: Option<u64>, e: OEntry) -> Vec<String> {
                let same = |x: &OEntry| x.verb == e.verb && x.path == e.path;
                if let Some(floor) = floor {
                    if self.entries.iter().any(|x| same(x) && x.native == e.native && x.stamp > floor) {
                        return Vec::new();
                    }
                    if !e.native && self.tombs.iter().any(|t| t.1 == e.verb && t.0 == e.path && t.2 > floor) {
                        return Vec::new();
                    }
                } else if !e.native {
                    self.tombs.retain(|t| !(t.1 == e.verb && t.0 == e.path));
                }
                let (_, mut replaced) = self.take_where(|x| same(x) && x.native == e.native);
                if e.native {
                    replaced.clear();
                }
                self.seq += 1;
                self.entries.push(OEntry { stamp: self.seq, ..e });
                self.unreferenced(replaced)
            }

            fn remove(&mut self, path: &[Seg], verb: &str) -> (bool, Vec<String>) {
                let (removed, shas) = self.take_where(|e| e.verb == verb && e.path == path && !e.native);
                self.seq += 1;
                if self.reconciling {
                    self.tombs.push((path.to_vec(), verb.to_string(), self.seq));
                }
                (removed, self.unreferenced(shas))
            }

            fn remove_unless_newer(&mut self, path: &[Seg], verb: &str, floor: u64) -> (bool, Vec<String>) {
                let (removed, shas) =
                    self.take_where(|e| e.verb == verb && e.path == path && !e.native && e.stamp <= floor);
                (removed, self.unreferenced(shas))
            }

            fn best(&self, anc: &[&str], verb: &str) -> Option<&OEntry> {
                self.entries
                    .iter()
                    .filter(|e| e.verb == verb)
                    .filter(|e| matches(&e.path, anc))
                    .max_by_key(|e| (lit_flags(&e.path), usize::from(e.native)))
            }

            fn resolve(&self, concrete: &[&str], verb: &str) -> Option<&OEntry> {
                (0..=concrete.len()).rev().find_map(|n| self.best(&concrete[..n], verb))
            }

            /// Every entry in write order, a dormant one included, as a registry without an index reads them.
            fn rules(&self, concrete: &[&str]) -> Vec<PropertyRule> {
                let mut levels: BTreeMap<&str, Level> = BTreeMap::new();
                for e in &self.entries {
                    if e.path.len() > concrete.len() || !matches(&e.path, &concrete[..e.path.len()]) {
                        continue;
                    }
                    for def in e.props.iter().filter(|p| !p.name.starts_with('$')) {
                        levels.entry(&def.name).or_insert_with(Level::new).add(Candidate {
                            def,
                            path: &e.path,
                            verb: &e.verb,
                            owner: &e.owner,
                            is_native: e.native,
                        });
                    }
                }
                levels.into_values().filter_map(Level::finish).collect()
            }

            fn exact(&self, path: &[Seg], verb: &str, native: bool) -> Option<&OEntry> {
                self.entries.iter().find(|e| e.verb == verb && e.path == path && e.native == native)
            }
        }

        fn id_of(dv: &Option<Arc<DeployedVerb>>) -> Option<String> {
            dv.as_ref().map(|d| d.description.clone().unwrap())
        }

        struct Ctx {
            seed: u64,
            reg: usize,
            op: usize,
            log: Vec<String>,
        }

        impl Ctx {
            fn check<T: PartialEq + std::fmt::Debug>(&self, what: &str, at: &str, got: T, want: T) {
                if got != want {
                    panic!(
                        "differential mismatch: {what} at {at:?}\n  indexed: {got:?}\n  oracle:  {want:?}\n  seed {} registry {} op {}\n  ops so far:\n    {}",
                        self.seed,
                        self.reg,
                        self.op,
                        self.log.join("\n    ")
                    );
                }
            }
        }

        fn pattern_text(rng: &mut Lcg) -> String {
            let depth = [0, 1, 1, 2, 2, 3, 3, 4][rng.below(8)];
            let segs: Vec<String> = (0..depth)
                .map(|_| match rng.below(5) {
                    0 => "{id}".to_string(),
                    1 => "{x}".to_string(),
                    n => LITS[n % 3].to_string(),
                })
                .collect();
            segs.join("/")
        }

        fn concrete_text(rng: &mut Lcg) -> String {
            let depth = rng.below(6);
            // An empty segment is a leading, doubled or trailing slash; `{id}` is an ordinary name in an object's path.
            let segs: Vec<&str> = (0..depth)
                .map(|_| match rng.below(16) {
                    0 => "",
                    1 => "{id}",
                    n => ["a", "b", "c", "z"][n % 4],
                })
                .collect();
            segs.join("/")
        }

        fn compare_state(ctx: &Ctx, reg: &Registry, o: &Oracle, rng: &mut Lcg) {
            ctx.check("mark", "", reg.mark(), o.seq);
            {
                let held = reg.inner.read_safe();
                let mut indexed = Vec::new();
                held.declaring.all(&mut |stamps| indexed.extend(stamps.iter().copied()));
                indexed.sort_unstable();
                let declares = |e: &&Entry| !e.dv.data_properties.is_empty();
                let want: Vec<u64> = held.by_stamp.values().filter(declares).map(|e| e.stamp).collect();
                ctx.check("the index of declaring entries", "", indexed, want);
            }
            for _ in 0..8 {
                let path = concrete_text(rng);
                let concrete = split_segments(&path);
                let verb = VERBS[rng.below(3)];
                let want = o.resolve(&concrete, verb);
                ctx.check("resolve", &path, id_of(&reg.resolve(&path, verb)), want.map(|e| e.id.clone()));
                ctx.check(
                    "resolve_def",
                    &path,
                    reg.resolve_def(&path, verb).map(|(d, p)| (d.description.clone().unwrap(), p)),
                    want.map(|e| (e.id.clone(), render_path(&e.path))),
                );
                ctx.check(
                    "resolve_def_route",
                    &path,
                    reg.resolve_def_route(&path, verb).map(|(d, p, r)| (d.description.clone().unwrap(), p, r)),
                    want.map(|e| (e.id.clone(), render_path(&e.path), render_route(&e.path, &e.verb))),
                );
                ctx.check(
                    "info",
                    &path,
                    reg.info(&path, verb).map(|i| (i.route, i.description.unwrap())),
                    want.map(|e| (render_route(&e.path, &e.verb), e.id.clone())),
                );
                let rules = o.rules(&concrete);
                for name in PROPS {
                    let one = reg.resolve_property(&path, name);
                    ctx.check("resolve_property", &format!("{path} {name}"), one.as_ref(), rule_named(&rules, name));
                }
                ctx.check("effective_properties", &path, reg.effective_properties(&path), rules);
            }
            let hooks: HashSet<String> = o
                .entries
                .iter()
                .filter(|e| e.verb == "onChange" && (e.native || o.exact(&e.path, &e.verb, true).is_none()))
                .map(|e| e.owner.clone())
                .collect();
            ctx.check("hook_owners", "", reg.hook_owners(), hooks);
            // Exact lookups over every spelling the registry could hold, found or not.
            for _ in 0..8 {
                let text = pattern_text(rng);
                let pat = parse_pattern(&text);
                let verb = VERBS[rng.below(3)];
                let sha = SHAS[rng.below(5)];
                let up = o.exact(&pat, verb, false);
                ctx.check(
                    "resolve_exact",
                    &text,
                    id_of(&reg.resolve_exact(&text, verb)),
                    o.exact(&pat, verb, true).or(up).map(|e| e.id.clone()),
                );
                ctx.check(
                    "uploaded_sha",
                    &text,
                    reg.uploaded_sha(&text, verb),
                    up.filter(|e| !e.fenced).map(|e| e.sha.clone()),
                );
                ctx.check(
                    "is_fenced_at",
                    &text,
                    reg.is_fenced_at(&text, verb, sha),
                    up.is_some_and(|e| e.fenced && e.sha == sha),
                );
                ctx.check("exists_exact_uploaded", &text, reg.exists_exact_uploaded(&text, verb), up.is_some());
            }
            // Discovery order: by route; at a native's key the native lists alone.
            let mut want: Vec<(String, String)> = o
                .entries
                .iter()
                .filter(|e| e.native || o.exact(&e.path, &e.verb, true).is_none())
                .map(|e| (render_route(&e.path, &e.verb), e.id.clone()))
                .collect();
            want.sort_by(|a, b| a.0.cmp(&b.0));
            let got: Vec<(String, String)> =
                reg.descriptors().into_iter().map(|d| (d.route, d.description.unwrap())).collect();
            ctx.check("descriptors", "", got, want);
            let path = concrete_text(rng);
            let concrete = split_segments(&path);
            let mut names: Vec<String> = o
                .entries
                .iter()
                .filter(|e| e.path.len() <= concrete.len() && matches(&e.path, &concrete[..e.path.len()]))
                .map(|e| e.verb.clone())
                .collect();
            names.sort();
            names.dedup();
            ctx.check("resolvable_verbs", &path, reg.resolvable_verbs(&path), names);
            let verb = VERBS[rng.below(3)];
            let routes: Vec<String> = o
                .entries
                .iter()
                .filter(|e| {
                    e.verb == verb
                        && !e.native
                        && o.exact(&e.path, &e.verb, true).is_none()
                        && e.path.len() <= concrete.len()
                        && matches(&e.path, &concrete[..e.path.len()])
                })
                .map(|e| render_route(&e.path, &e.verb))
                .collect();
            ctx.check("matching_routes", &path, reg.matching_routes(&path, verb), routes);
        }

        fn run_registry(seed: u64, reg_no: usize, ops: usize) {
            let mut rng = Lcg(seed.wrapping_mul(0x9E3779B97F4A7C15) ^ reg_no as u64);
            let reg = Registry::new();
            let mut o = Oracle::default();
            let mut ctx = Ctx { seed, reg: reg_no, op: 0, log: Vec::new() };
            let mut guard: Option<(std::sync::MutexGuard<'_, ()>, u64)> = None;
            let mut next_id = 0u32;
            for op in 0..ops {
                ctx.op = op;
                let text = pattern_text(&mut rng);
                let pat = parse_pattern(&text);
                let verb = VERBS[rng.below(3)];
                let sha = SHAS[rng.below(5)];
                let mut mk = |native: bool, rng: &mut Lcg| {
                    next_id += 1;
                    let fenced = !native && rng.below(5) == 0;
                    let id = format!("v{next_id}");
                    let mut base = if native { dv_native(VerbKind::Action) } else { dv(VerbKind::Action) };
                    let owner = ["alice", "bob", "carol"][rng.below(3)].to_string();
                    let props = some_props(rng, &id);
                    base.policy.owner = owner.clone();
                    let d = DeployedVerb {
                        data_properties: props.clone(),
                        sha256: sha.to_string(),
                        description: Some(id.clone()),
                        code_fault: fenced.then_some(CodeFault::Missing),
                        ..base
                    };
                    let e = OEntry {
                        path: pat.clone(),
                        verb: verb.to_string(),
                        id,
                        sha: sha.to_string(),
                        native,
                        fenced,
                        stamp: 0,
                        owner,
                        props,
                    };
                    (d, e)
                };
                match rng.below(13) {
                    0..=3 => {
                        let (d, e) = mk(false, &mut rng);
                        ctx.log.push(format!("insert upload {text:?}:{verb} {} sha {sha} fenced {}", e.id, e.fenced));
                        ctx.check("insert returns", &text, reg.insert(&text, verb, d), o.insert(None, e));
                    }
                    4 | 5 => {
                        let (d, e) = mk(true, &mut rng);
                        ctx.log.push(format!("insert native {text:?}:{verb} {}", e.id));
                        ctx.check("insert returns", &text, reg.insert(&text, verb, d), o.insert(None, e));
                    }
                    6 | 7 => {
                        ctx.log.push(format!("remove {text:?}:{verb}"));
                        ctx.check("remove_exact_gone", &text, reg.remove_exact_gone(&text, verb), o.remove(&pat, verb));
                    }
                    8 => {
                        let floor = rng.below(o.seq as usize + 1) as u64;
                        ctx.log.push(format!("remove_unless_newer {text:?}:{verb} floor {floor}"));
                        ctx.check(
                            "remove_exact_unless_newer_gone",
                            &text,
                            reg.remove_exact_unless_newer_gone(&text, verb, floor),
                            o.remove_unless_newer(&pat, verb, floor),
                        );
                    }
                    9 => {
                        if guard.is_none() {
                            ctx.log.push("begin_reconcile".into());
                            let g = reg.begin_reconcile();
                            o.tombs.retain(|t| t.2 > g.1);
                            o.reconciling = true;
                            guard = Some(g);
                        } else {
                            ctx.log.push("end_reconcile".into());
                            guard = None;
                            o.reconciling = false;
                        }
                    }
                    10 | 11 => {
                        let floor = guard.as_ref().map_or_else(|| rng.below(o.seq as usize + 1) as u64, |g| g.1);
                        let native = rng.below(3) == 0;
                        let (d, e) = mk(native, &mut rng);
                        ctx.log.push(format!(
                            "insert under floor {floor} native {native} {text:?}:{verb} {} sha {sha}",
                            e.id
                        ));
                        let got = reg.with_floor(floor, || reg.insert(&text, verb, d));
                        ctx.check("insert under floor returns", &text, got, o.insert(Some(floor), e));
                    }
                    _ => {
                        if rng.below(8) == 0 {
                            ctx.log.push("clear".into());
                            reg.clear();
                            o.entries.retain(|e| e.native);
                        }
                    }
                }
                compare_state(&ctx, &reg, &o, &mut rng);
            }
        }

        #[test]
        fn the_indexed_registry_answers_as_a_scan_of_the_entries_does() {
            const SEED: u64 = 0x1787;
            for reg_no in 0..80 {
                run_registry(SEED, reg_no, 150);
            }
        }
    }
}
