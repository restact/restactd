//! The verb-property management plane and resolution accessors.
//!
//! Backs `GET/PUT/DELETE :verb/{code,policy,meta,props}`: reading and replacing a
//! verb's code/source/policy/properties (each re-persisting and re-indexing),
//! plus the cheap resolvers the HTTP layer needs (kind, produces, descriptors,
//! registered script languages) and the per-tenant quota shims.

use super::*;
use crate::executors::{DeclarationOverlap, OverlapKind, PropsWrite, RefusedName};
use crate::http_verb::webhook::account::CostAccount;
use crate::policy::Decision;
use crate::registry::Declaration;
use std::collections::{BTreeMap, HashMap, HashSet};

/// The entries of `props` under each name, in their order.
fn by_name(props: &[PropertyDefRecord]) -> HashMap<&str, Vec<&PropertyDefRecord>> {
    let mut found: HashMap<_, Vec<_>> = HashMap::new();
    for p in props {
        found.entry(p.name.as_str()).or_default().push(p);
    }
    found
}

/// What `entries` declare, with the defaults applied, so two spellings of one rule compare equal.
fn declared_as(entries: Option<&Vec<&PropertyDefRecord>>) -> Vec<serde_json::Value> {
    let entries = entries.into_iter().flatten();
    entries.map(|p| serde_json::json!(PropertyDefRecord::from_def(&p.to_def()))).collect()
}

/// The names `props` declares `shared`.
fn shared_names(props: &[PropertyDefRecord]) -> HashSet<&str> {
    props.iter().filter(|p| PropScope::from_str(&p.scope) == PropScope::Shared).map(|p| p.name.as_str()).collect()
}

/// `other` as it stands against the verb whose `shared` names are `own_shared`.
fn overlap_of(other: Declaration, own_shared: &HashSet<&str>) -> DeclarationOverlap {
    let kind = if other.deeper {
        OverlapKind::Deeper
    } else if !other.shared && own_shared.contains(other.name.as_str()) {
        OverlapKind::InstanceOverShared
    } else {
        OverlapKind::SameLevel
    };
    DeclarationOverlap { name: other.name, kind, route: other.route, policy: other.policy }
}

/// Whether `written` declares exactly the names of `stored`, each as stored except that a closed one may become
/// `instance` with `read: ["public"]`, and at least one does. A stored reserved name declares nothing. A stored
/// matcher this host does not know equals nothing a write may hold.
pub(crate) fn only_opens(stored: &[PropertyDefRecord], written: &[PropertyDefRecord]) -> bool {
    let sorted = |props: &[PropertyDefRecord]| {
        let mut defs: Vec<PropertyDef> = props.iter().map(PropertyDefRecord::to_def).collect();
        defs.sort_by(|a, b| a.name.cmp(&b.name));
        defs
    };
    let (mut stored, written) = (sorted(stored), sorted(written));
    stored.retain(|d| !is_reserved_property(&d.name));
    if stored.len() != written.len() {
        return false;
    }
    let rendered = |d: &PropertyDef| serde_json::json!(PropertyDefRecord::as_stored(d));
    let mut opened = false;
    for (was, now) in stored.into_iter().zip(written) {
        if rendered(&was) == rendered(&now) {
            continue;
        }
        if !was.closed() || rendered(&open_form(was)) != rendered(&now) {
            return false;
        }
        opened = true;
    }
    opened
}

/// The bytes and options a rollback deploys.
struct RollbackPlan {
    bytes: Vec<u8>,
    want_wasm: bool,
    opts: DeployOptions,
}

/// What a `PUT :verb/code` writes.
pub enum CodeTarget {
    /// The verb stored at the route.
    Edit,
    /// The saver's own definition, from the one the route inherits (ADR-0215).
    Override(InheritedDefinition),
    Nothing,
}

/// The definition a route inherits, taken once and passed by value from the checks to the commit (ADR-0215).
pub struct InheritedDefinition {
    route: String,
    dv: Arc<DeployedVerb>,
}

/// What the saver of an override brings to it; none of it comes from the inherited definition.
pub struct OverrideWrite {
    pub owner: String,
    /// `None` for a wasm component, else the source's media type.
    pub media_type: Option<String>,
    /// The host's per-verb limit ceiling now, which the kept limits are clamped to.
    pub ceiling: Limits,
    pub deployed_by: Option<String>,
    pub via: Option<crate::store::DelegatedWrite>,
}

/// What an override stored.
pub struct Overridden {
    pub info: DeployInfo,
    pub kind: VerbKind,
    pub grants: DeclaredGrants,
    pub http: Option<crate::http_verb::HttpDecl>,
    pub produces: Option<String>,
    pub fuel: u64,
}

impl InheritedDefinition {
    pub(crate) fn new(route: &str, dv: Arc<DeployedVerb>) -> Self {
        InheritedDefinition { route: route.to_string(), dv }
    }

    pub fn policy(&self) -> &Policy {
        &self.dv.policy
    }

    /// The authority the inherited verb has that a copy of it cannot be given; `None` when it has none.
    pub fn special_authority(&self) -> Option<String> {
        let mut why = owner_only_reasons(
            is_lifecycle_hook(split_route(&self.route).1),
            self.dv.runs_as_owner,
            self.dv.http.as_ref().is_some_and(|h| h.verify.is_some()),
            self.dv.invoker_grant,
        );
        // Every grant is named, so a new capability stops the build until someone decides.
        let DeclaredGrants { compose: _, data: _, event, llm, held: _, settled: _ } = self.dv.declared.carried();
        if event {
            why.push("is granted event");
        }
        if llm {
            why.push("is granted llm");
        }
        if self.dv.native.is_some() {
            why.push("is provided by the server");
        }
        (!why.is_empty()).then(|| why.join(", "))
    }
}

/// Why a verb's code is its owner's alone to change: a lifecycle hook (ADR-0109 D6 c), `runs_as=owner`
/// (ADR-0060 D3), a verify-gated receiver (ADR-0161 D22) or an invoker grant (ADR-0084).
pub(crate) fn owner_only_reasons(hook: bool, runs_as_owner: bool, verify: bool, invoker: bool) -> Vec<&'static str> {
    [
        (hook, "is a lifecycle hook"),
        (runs_as_owner, "runs as its owner"),
        (verify, "is verify-gated"),
        (invoker, "is granted invoker"),
    ]
    .into_iter()
    .filter_map(|(on, why)| on.then_some(why))
    .collect()
}

/// The options a copy of an inherited definition is stored with: what grants authority is the saver's or off, what
/// declares the verb's shape is kept. Every field is named, with no `..`, so a new one stops the build.
pub(crate) fn override_options(dv: &DeployedVerb, copy: &OverrideWrite) -> DeployOptions {
    let DeployedVerb {
        sha256: _,
        kind,
        limits,
        imports: _,
        allowed_calls,
        action_calls: _,
        call_owners: _,
        policy,
        granted_compose: _,
        granted_data: _,
        granted_event: _,
        granted_llm: _,
        declared,
        http,
        source_media_type: _,
        source_sha256: _,
        produces,
        description,
        requires,
        schemas,
        data_properties: _,
        runs_as_owner: _,
        invoker_grant: _,
        invoker_via: _,
        elevated: _,
        paused: _,
        owner_authored: _,
        code_writer: _,
        anonymous_code: _,
        code_fault: _,
        native: _,
    } = dv;
    let Policy { owner: _, read, execute, write: _ } = policy;
    let DeclaredGrants { compose, data, event: _, llm: _, held: _, settled: _ } = declared.carried();
    let http = http.as_ref().map(|h| {
        let crate::http_verb::HttpDecl {
            request_headers,
            request_query,
            request_query_any,
            produces,
            redirects,
            verify: _,
        } = h;
        crate::http_verb::HttpDecl {
            request_headers: request_headers.clone(),
            request_query: request_query.clone(),
            request_query_any: *request_query_any,
            produces: produces.clone(),
            redirects: *redirects,
            verify: None,
        }
    });
    DeployOptions {
        kind: *kind,
        limits: limits.clamped_to(&copy.ceiling),
        allowed_calls: allowed_calls.clone(),
        source_media_type: copy.media_type.clone().unwrap_or_else(|| "application/wasm".to_string()),
        policy: Policy {
            owner: copy.owner.clone(),
            read: read.clone(),
            execute: execute.clone(),
            write: vec![crate::policy::Subject::Owner],
        },
        grant_compose: compose,
        grant_data: data,
        grant_event: false,
        grant_llm: false,
        produces: produces.clone(),
        description: description.clone(),
        requires: requires.clone(),
        schemas: schemas.clone(),
        runs_as_owner: false,
        invoker_grant: false,
        paused: false,
        deployed_by: copy.deployed_by.clone(),
        http,
        stamp: crate::store::StampCtx {
            via: copy.via.clone(),
            rollback_of: None,
            authored: crate::store::Authored::Deployment,
        },
    }
}

/// The route a definition at `def_path` is stored under.
fn definition_route(def_path: &str, verb: &str) -> String {
    if def_path.is_empty() {
        format!(":{verb}")
    } else {
        format!("{def_path}:{verb}")
    }
}

/// A stored-code read that failed for a reason a retry can clear; the store's text goes to the log only.
fn code_read_fault(e: &std::io::Error) -> DeployError {
    tracing::error!(target: crate::telemetry::facade::TARGET_MGMT, "a verb write could not read the stored code: {e}");
    DeployError::Unavailable(STORE_FAULT_DETAIL.into(), Retry::Invited)
}

/// Why a rollback has no plan: the target is not (or no longer) in the history, or something else refused.
enum PlanRefusal {
    NotInHistory,
    Other(DeployError),
}

/// The most property names a refusal over closed declarations lists before counting the rest.
const LISTED_CLOSED_NAMES: usize = 16;

fn sorted_names<'a>(names: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut names: Vec<String> = names.map(str::to_string).collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// The write that would remove a closed rule.
#[derive(Clone, Copy)]
enum DroppingWrite {
    CodeDelete,
    PropsWrite,
}

fn quoted_names(names: &[String]) -> String {
    let mut list = names.iter().take(LISTED_CLOSED_NAMES).map(|n| format!("'{n}'")).collect::<Vec<_>>().join(", ");
    if names.len() > LISTED_CLOSED_NAMES {
        list.push_str(&format!(" and {} more", names.len() - LISTED_CLOSED_NAMES));
    }
    list
}

/// The stored matchers no `PUT …/props` may hold that the write opening the names `held` of `rec` would repeat, each
/// with its place. That write replaces only the `read` lists of those names.
pub(super) fn unaccepted_matchers(rec: &DeploymentRecord, held: &[String]) -> Vec<String> {
    let mut found = Vec::new();
    for p in rec.data_properties.iter().filter(|p| !is_reserved_property(&p.name)) {
        let read: &[String] = if held.contains(&p.name) { &[] } else { &p.acl.read };
        for (list, words) in [("read", read), ("write", &p.acl.write[..])] {
            for word in words.iter().filter(|w| !crate::policy::Subject::accepted_in_list(w)) {
                let word: String = word.chars().flat_map(char::escape_default).take(64).collect();
                found.push(format!("'{word}' in the {list} list of '{}'", p.name));
            }
        }
    }
    found
}

/// The step before an opening write that would repeat the matchers `unaccepted`; nothing where there is none.
/// `only_opening` where a verb may take no other write of its declarations ([`ExecCtx::may_take_only_opening`]).
pub(super) fn correct_first(unaccepted: &[String], only_opening: bool) -> String {
    let Some(named) = unaccepted.first() else { return String::new() };
    let more = match unaccepted.len() - 1 {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    let stuck = if only_opening {
        "Where this server takes no such write, because the verb's name is reserved or its path begins with {…} under \
         strict object binding, the operator has to change that setting first; once the stored objects are deleted, no \
         rule has to be opened. "
    } else {
        ""
    };
    format!(
        "whoever may write the declarations has to correct each matcher this server does not accept, because a PUT \
         that repeats it is refused: {named}{more}. {stuck}"
    )
}

/// What the refusal of a `PUT …/props` says in place of a stored matcher.
const UNNAMED_MATCHER: &str =
    "the stored declarations hold at least one, which GET /act/<verb>/props shows to whoever may read them";

/// Why closed declarations may not go (ADR-0222). It names the properties, for a code delete also a matcher to
/// correct, and no verb, object, owner or value. `correct` is the [`correct_first`] step of the verb.
fn closed_rules_detail(
    write: DroppingWrite,
    names: &[String],
    overlapped: Option<&Overlapped>,
    correct: &str,
) -> String {
    let list = quoted_names(names);
    let one = names.len() == 1;
    let is = if one { "is" } else { "are" };
    let (dropped, then) = match write {
        DroppingWrite::CodeDelete => {
            let noun = if one { "property" } else { "properties" };
            (format!("the verb was not removed: its data {noun} {list} {is}"), "delete the verb's code")
        }
        DroppingWrite::PropsWrite => {
            (format!("nothing was stored: the write leaves out {list}, which {is}"), "repeat the write")
        }
    };
    let (rules, these, named) =
        if one { ("its rule", "this rule", "that name") } else { ("their rules", "these rules", "those names") };
    let first = if correct.is_empty() { "First".to_string() } else { format!("First, {correct}Then") };
    let way_on = match overlapped {
        None => format!(
            "{first} GET /act/<verb>/props and PUT that list back with its ETag as If-Match, changing only {these} to \
             scope instance and read [\"public\"] and leaving every other name and field as it is, because a PUT \
             replaces the whole list; everyone who may read an object can then read a value it holds under {named}. \
             Then {then}."
        ),
        Some(o) => {
            let (whose, overlap, them) = if o.names.len() == 1 {
                ("Another verb's rule for", "overlaps this one", "it")
            } else {
                ("Other verbs' rules for", "overlap these", "them")
            };
            let list = quoted_names(&o.names);
            if o.higher {
                let (belongs, theirs) =
                    if o.names.len() == 1 { ("belongs", "that rule") } else { ("belong", "those rules") };
                let or_same = if o.remove_only { String::new() } else { format!(" or give {them} the same read list") };
                format!(
                    "{whose} {list} {overlap} and {belongs} to a higher owner, so opening {them} here is refused. That \
                     owner has to remove {theirs}{or_same} first; opening theirs is not enough."
                )
            } else {
                format!("{whose} {list} {overlap}, so opening {them} here is refused.")
            }
        }
    };
    format!(
        "{dropped} shared or not readable by public, and objects {rules} may cover are stored. {way_on} This is not \
         retryable: resubmitting the request unchanged will not succeed."
    )
}

/// `def` as the write that opens it declares it.
fn open_form(mut def: PropertyDef) -> PropertyDef {
    def.scope = PropScope::Instance;
    def.acl.read = vec![crate::policy::Subject::Public];
    def
}

/// Whether two declarations of an `instance` property let the same people read an object, `owner` being its owner.
fn same_readers(a: &PropertyDef, b: &PropertyDef) -> bool {
    let within = |x: &PropertyDef, y: &PropertyDef| x.acl.read.iter().all(|s| y.acl.read.contains(s));
    a.scope == b.scope && within(a, b) && within(b, a)
}

/// The closed declarations whose opening write the overlap rule refuses (ADR-0220).
pub(super) struct Overlapped {
    pub(super) names: Vec<String>,
    /// One of the rules in the way is a higher owner's.
    pub(super) higher: bool,
    /// A higher owner's rule stays in the way even with the same read list.
    pub(super) remove_only: bool,
}

impl ExecCtx {
    /// Other verbs' declarations of `names` on patterns that overlap `route`'s (ADR-0220). A multi-node
    /// host reads uploads from the shared store, natives being identical on every node.
    fn overlapping_declarations(
        &self,
        route: &str,
        names: &[String],
        deeper: bool,
    ) -> std::io::Result<Vec<Declaration>> {
        let store = self.coordinator.spans_nodes().then_some(&*self.store);
        crate::registry::overlapping_declarations(&self.registry, store, route, names, deeper)
    }

    /// The declaration of `name` the verb at `route` serves, read where [`Self::overlapping_declarations`] reads it.
    /// `rec` keeps the stored record for the verb's other names, so it is read at most once.
    fn declared_at(
        &self,
        route: &str,
        name: &str,
        rec: &mut Option<Option<DeploymentRecord>>,
    ) -> std::io::Result<Option<Arc<PropertyDef>>> {
        let spans_nodes = self.coordinator.spans_nodes();
        if let Some(def) = self.registry.declared_at(route, name, spans_nodes) {
            return Ok(Some(def));
        }
        if !spans_nodes {
            return Ok(None);
        }
        let rec = match rec {
            Some(rec) => rec,
            None => rec.insert(self.store.deployment(route)?),
        };
        Ok(rec.as_ref().and_then(|r| r.data_properties.iter().find(|p| p.name == name).map(|p| Arc::new(p.to_def()))))
    }

    /// For each `(route, closed declarations)` of `going`, the names that must be kept: every `shared` one, and each
    /// that no verb that stays declares, with the same readers, for every object the going one may cover. Rules of one
    /// level add up (ADR-0220), so one such verb is enough whatever the other rules say. `gone` lists every verb that
    /// goes in the same write. A doubt keeps the name.
    pub(super) fn names_held(
        &self,
        going: &[(&str, Vec<PropertyDef>)],
        gone: &[String],
    ) -> std::io::Result<Vec<Vec<String>>> {
        let mut kept: Vec<Vec<bool>> = going.iter().map(|(_, defs)| vec![false; defs.len()]).collect();
        // By staying verb, the places in `going` it may keep: each verb is read once, and one at a time.
        let mut keepers: BTreeMap<Arc<str>, Vec<(usize, usize)>> = BTreeMap::new();
        for (verb, (route, defs)) in going.iter().enumerate() {
            let route = crate::registry::canonical_route(route);
            // A shared value is stored under its declaring pattern (`@shared/<def-path>`), so it is always kept.
            let instance = || defs.iter().enumerate().filter(|(_, d)| d.scope != PropScope::Shared);
            let names = sorted_names(instance().map(|(_, d)| d.name.as_str()));
            if names.is_empty() {
                continue;
            }
            for other in self.overlapping_declarations(&route, &names, false)? {
                if gone.iter().any(|g| g.as_str() == &*other.route) || !crate::registry::takes_in(&other.route, &route)
                {
                    continue;
                }
                let places = instance().filter(|(_, d)| d.name == other.name).map(|(i, _)| (verb, i));
                keepers.entry(other.route).or_default().extend(places);
            }
        }
        for (route, places) in keepers {
            let mut rec = None;
            for (verb, i) in places {
                let (Some((_, defs)), Some(done)) = (going.get(verb), kept.get_mut(verb).and_then(|k| k.get_mut(i)))
                else {
                    continue;
                };
                if !*done {
                    let theirs = self.declared_at(&route, &defs[i].name, &mut rec)?;
                    *done = theirs.is_some_and(|theirs| same_readers(&defs[i], &theirs));
                }
            }
        }
        let held = |(kept, (_, defs)): (Vec<bool>, &(&str, Vec<PropertyDef>))| {
            sorted_names(defs.iter().zip(kept).filter(|(_, kept)| !kept).map(|(d, _)| d.name.as_str()))
        };
        Ok(kept.into_iter().zip(going).map(held).collect())
    }

    /// Whether the verb `route` may take no write of its declarations but the one that opens them: its name is
    /// reserved, or its path begins with `{…}`, where strict binding refuses the others.
    pub(super) fn may_take_only_opening(&self, route: &str) -> bool {
        let (path, verb) = split_route(route);
        self.registry.is_reserved(verb) || (!path.is_empty() && crate::registry::concrete_ancestor(route).is_none())
    }

    /// Whether the write that opens the declarations `held` of `rec` is itself refused (ADR-0220).
    pub(super) fn opening_refused(
        &self,
        rec: &DeploymentRecord,
        held: &[String],
    ) -> std::result::Result<Option<Overlapped>, DeployError> {
        let opened: Vec<PropertyDefRecord> = rec
            .data_properties
            .iter()
            .map(|p| match p.to_def() {
                def if def.closed() && held.contains(&p.name) => PropertyDefRecord::as_stored(&open_form(def)),
                _ => p.clone(),
            })
            .collect();
        let others = self.overlapping_declarations(&rec.route, held, false).map_err(|e| {
            tracing::error!(target: crate::telemetry::facade::TARGET_MGMT, "verb write: the stored declarations could not be read: {e}");
            DeployError::Unavailable(STORE_FAULT_DETAIL.into(), Retry::Invited)
        })?;
        let refused = self.refused_declarations(rec, &opened, &others)?;
        if refused.is_empty() {
            return Ok(None);
        }
        let mut owners = HashMap::new();
        let own_shared = shared_names(&rec.data_properties);
        let shared_rules: HashSet<(&str, &str)> =
            others.iter().filter(|o| o.shared).map(|o| (o.name.as_str(), &*o.route)).collect();
        let (mut higher, mut remove_only) = (false, false);
        for rule in &refused {
            let (mut above, mut same_list) = (false, false);
            for other in &rule.covered_by {
                if other.policy.owner == rec.owner
                    || self.outranks(rec, &other.route, &other.policy.owner, &mut owners)? != Some(false)
                {
                    continue;
                }
                above = true;
                // The same read list keeps the name in an `instance` rule that covers every object of this one, and
                // on this very pattern no declaration of the name is accepted.
                same_list |= !own_shared.contains(rule.name.as_str())
                    && !shared_rules.contains(&(rule.name.as_str(), &*other.route))
                    && split_route(&other.route).0 != split_route(&crate::registry::canonical_route(&rec.route)).0
                    && crate::registry::takes_in(&other.route, &rec.route);
            }
            higher |= above;
            remove_only |= above && !same_list;
        }
        Ok(Some(Overlapped { names: refused.into_iter().map(|r| r.name).collect(), higher, remove_only }))
    }

    /// The names whose new or changed declaration another verb's already covers (ADR-0220): the same
    /// pattern, a `shared` declaration, or an owner above `rec`'s. An unchanged one is not judged again.
    /// `others` is ordered by name.
    fn refused_declarations(
        &self,
        rec: &DeploymentRecord,
        props: &[PropertyDefRecord],
        others: &[Declaration],
    ) -> std::result::Result<Vec<RefusedName>, DeployError> {
        let own = split_route(&rec.route).0;
        // Each object's owner is read at most once in a save.
        let mut owners = HashMap::new();
        // The answer is the same for every name the other verb declares.
        let mut higher: HashMap<(&str, &str), bool> = HashMap::new();
        let own_shared = shared_names(props);
        let (new, stored) = (by_name(props), by_name(&rec.data_properties));
        let mut refused = Vec::new();
        for group in others.chunk_by(|a, b| a.name == b.name) {
            let Some(name) = group.first().map(|d| d.name.as_str()) else { continue };
            if declared_as(new.get(name)) == declared_as(stored.get(name)) {
                continue;
            }
            let shared = own_shared.contains(name);
            let mut covered_by = Vec::new();
            for other in group {
                let mut covered = shared || split_route(&other.route).0 == own;
                if !covered && other.policy.owner != rec.owner {
                    let key = (&*other.route, other.policy.owner.as_str());
                    covered = !match higher.get(&key) {
                        Some(known) => *known,
                        None => {
                            let first = self.outranks(rec, &other.route, &other.policy.owner, &mut owners)?;
                            let outranks = first == Some(true);
                            higher.insert(key, outranks);
                            outranks
                        }
                    };
                }
                if covered {
                    covered_by.push(overlap_of(other.clone(), &own_shared));
                }
            }
            if !covered_by.is_empty() {
                refused.push(RefusedName { name: name.to_string(), shared, covered_by });
            }
        }
        Ok(refused)
    }

    /// Whose the first object is, from the top of the literal path the two patterns share, that either owner owns:
    /// `true` for `rec`'s owner, `false` for `other_owner`. No such object is a tie.
    fn outranks(
        &self,
        rec: &DeploymentRecord,
        other_route: &str,
        other_owner: &str,
        owners: &mut HashMap<String, Option<String>>,
    ) -> std::result::Result<Option<bool>, DeployError> {
        for path in crate::registry::shared_object_paths(&rec.route, other_route) {
            if !owners.contains_key(&path) {
                let owner = self.object_owner(&path).map_err(|_| {
                    DeployError::Unavailable(
                        "an object's owner could not be read from the store; retry".into(),
                        Retry::Invited,
                    )
                })?;
                owners.insert(path.clone(), owner);
            }
            match owners.get(&path).and_then(Option::as_ref) {
                Some(owner) if *owner == rec.owner => return Ok(Some(true)),
                Some(owner) if *owner == other_owner => return Ok(Some(false)),
                _ => {}
            }
        }
        Ok(None)
    }
}

impl WasmtimeExecutor {
    // ---- Verb-property management plane (Milestone F-1) --------------------

    /// The resolved verb's authorization policy (for an access check).
    pub fn verb_policy(&self, route: &str) -> Option<Policy> {
        let (op, v) = split_route(route);
        self.ctx.registry.resolve(op, v).map(|dv| dv.policy.clone())
    }

    /// The accounts the resolved verb's policy lists in `invokerVia` (ADR-0084 rule 7).
    pub fn invoker_via(&self, route: &str) -> Vec<String> {
        let (op, v) = split_route(route);
        self.ctx.registry.resolve(op, v).map(|dv| dv.invoker_via.clone()).unwrap_or_default()
    }

    /// What a `PUT :verb/code` at `route` writes. Decided from the stored record, since the registry holds
    /// natives and can lag the store; `None` when the two disagree about the exact route.
    pub fn code_target(&self, route: &str) -> std::io::Result<Option<CodeTarget>> {
        let (op, v) = split_route(route);
        let stored = self.store.deployment(&crate::registry::canonical_route(route))?.is_some();
        Ok(match (stored, self.ctx.registry.resolve_exact(op, v).is_some()) {
            (true, true) => Some(CodeTarget::Edit),
            (false, false) => Some(
                self.ctx
                    .registry
                    .resolve(op, v)
                    .map_or(CodeTarget::Nothing, |dv| CodeTarget::Override(InheritedDefinition::new(route, dv))),
            ),
            _ => None,
        })
    }

    /// [`Self::prepare_replace`] for an override.
    pub fn prepare_override(
        &self,
        from: &InheritedDefinition,
        copy: &OverrideWrite,
        bytes: &[u8],
    ) -> Option<PreparedReplace> {
        let want_wasm = copy.media_type.is_none();
        // A component compiles under the scheduler when a child does the work, never here.
        if want_wasm && self.deploy_compiler().is_some() {
            return None;
        }
        Some(self.prepare_for_replace(&from.route, bytes, want_wasm, &override_options(&from.dv, copy)))
    }

    /// Store the saver's own definition at the route `from` was inherited by. It is refused if a record is
    /// already there.
    pub fn commit_override(
        &self,
        from: &InheritedDefinition,
        copy: &OverrideWrite,
        bytes: &[u8],
        hint: Option<PreparedReplace>,
    ) -> std::result::Result<Overridden, DeployError> {
        let opts = override_options(&from.dv, copy);
        let prepared = self.prepared_or_fresh(&from.route, bytes, copy.media_type.is_none(), &opts, hint)?;
        let grants = DeclaredGrants {
            compose: opts.grant_compose,
            data: opts.grant_data,
            event: opts.grant_event,
            llm: opts.grant_llm,
            held: Default::default(),
            settled: true,
        };
        let (kind, http, produces, fuel) = (opts.kind, opts.http.clone(), opts.produces.clone(), opts.limits.fuel);
        #[cfg(test)]
        self.ctx.seams.pass(crate::compile_cache::GateStage::OverrideCommit);
        let held = Some(from.dv.declared.held);
        let info = self.commit_deploy_with(&from.route, bytes, prepared, opts, EdgeKinds::Record, held)?;
        Ok(Overridden { info, kind, grants, http, produces, fuel })
    }

    /// The verb registered EXACTLY at `route` — no ancestor walk (ADR-0060 D1).
    pub fn verb_registration_at(&self, route: &str) -> Option<crate::executors::ExactRegistration> {
        let (op, v) = split_route(route);
        self.ctx.registry.resolve_exact(op, v).map(|dv| crate::executors::ExactRegistration {
            policy: dv.policy.clone(),
            code_sha: dv.source_sha256.as_ref().unwrap_or(&dv.sha256).clone(),
            runs_as_owner: dv.runs_as_owner,
            invoker_grant: dv.invoker_grant,
            http: dv.http.clone(),
            declared: dv.declared,
        })
    }

    /// Whether a `write` at `route` collides with a native verb (see [`crate::registry::Registry::native_conflict`]).
    pub fn native_write_conflict(
        &self,
        route: &str,
        write: crate::registry::NativeWrite,
    ) -> Option<crate::registry::NativeConflict> {
        let (op, v) = split_route(route);
        self.ctx.registry.native_conflict(op, v, write)
    }

    #[cfg(test)]
    pub fn verb_code(&self, route: &str) -> Option<(Vec<u8>, String)> {
        self.try_verb_code(route).ok().flatten()
    }

    /// The resolved verb's component bytes + content hash (the `code` property), with a read fault a retry can
    /// clear told apart from absent or damaged bytes.
    pub fn try_verb_code(&self, route: &str) -> std::io::Result<Option<(Vec<u8>, String)>> {
        let (op, v) = split_route(route);
        let Some(dv) = self.ctx.registry.resolve(op, v) else { return Ok(None) };
        let bytes = self.stored_bytes(&dv.sha256, crate::store::BlobClass::Component)?;
        Ok(bytes.map(|b| (b, dv.sha256.clone())))
    }

    /// A stored blob: `None` when absent or failing verification, `Err` for a fault a retry can clear.
    fn stored_bytes(&self, sha256: &str, class: crate::store::BlobClass) -> std::io::Result<Option<Vec<u8>>> {
        match crate::store::read_blob(&*self.store, sha256, class) {
            Err(e) if crate::store::is_blob_integrity_fault(&e) => Ok(None),
            read => read,
        }
    }

    /// The stored bytes a policy write rebuilds the verb from.
    fn rewrite_bytes(&self, sha256: &str, class: crate::store::BlobClass) -> Result<Vec<u8>, DeployError> {
        match self.stored_bytes(sha256, class) {
            Ok(Some(b)) => Ok(b),
            Ok(None) => Err(DeployError::Unavailable(BLOB_MISSING_DETAIL.into(), Retry::Withheld)),
            Err(e) => Err(code_read_fault(&e)),
        }
    }

    #[cfg(test)]
    pub fn verb_source(&self, route: &str) -> Option<(Vec<u8>, String, String)> {
        self.try_verb_source(route).ok().flatten()
    }

    /// The resolved verb's SOURCE representation (bytes, source hash, media type) for a source-language verb
    /// (ADR-0024); `None` for a wasm verb. Read faults as [`Self::try_verb_code`].
    pub fn try_verb_source(&self, route: &str) -> std::io::Result<Option<(Vec<u8>, String, String)>> {
        let (op, v) = split_route(route);
        let Some(dv) = self.ctx.registry.resolve(op, v) else { return Ok(None) };
        let Some(src_sha) = dv.source_sha256.clone() else { return Ok(None) };
        let bytes = self.stored_bytes(&src_sha, crate::store::BlobClass::Source)?;
        Ok(bytes.map(|b| (b, src_sha, dv.source_media_type.clone())))
    }

    /// The resolved verb's descriptor (the `meta` property).
    pub fn verb_info(&self, route: &str) -> Option<VerbInfo> {
        let (op, v) = split_route(route);
        self.ctx.registry.info(op, v)
    }

    /// Set the feature tokens this server advertises (see `ExecCtx::advertised`).
    pub fn set_advertised_features(&self, features: Arc<std::collections::BTreeSet<String>>) {
        *self.ctx.advertised.lock_safe() = Some(features);
    }

    /// The advertised set last given to [`Self::set_advertised_features`].
    pub fn advertised_features(&self) -> Option<Arc<std::collections::BTreeSet<String>>> {
        self.ctx.advertised.lock_safe().clone()
    }

    /// The options a replacement of `dv`'s code is deployed with: everything the registration
    /// carries is preserved, and only the code, its media type and the stamp change.
    fn replace_options(
        dv: &DeployedVerb,
        source_media_type: String,
        deployed_by: Option<String>,
        stamp: crate::store::StampCtx,
    ) -> DeployOptions {
        DeployOptions {
            kind: dv.kind,
            limits: dv.limits,
            allowed_calls: dv.allowed_calls.clone(),
            source_media_type,
            policy: dv.policy.clone(),
            grant_compose: dv.declared.carried().compose,
            grant_data: dv.declared.carried().data,
            grant_event: dv.declared.carried().event,
            grant_llm: dv.declared.carried().llm,
            produces: dv.produces.clone(),
            description: dv.description.clone(),
            requires: dv.requires.clone(),
            schemas: dv.schemas.clone(),
            runs_as_owner: dv.runs_as_owner,
            invoker_grant: dv.invoker_grant,
            paused: false,
            deployed_by,
            http: dv.http.clone(),
            stamp,
        }
    }

    /// Replace an existing verb's code, preserving its kind/limits/call-graph/
    /// policy/grant. Returns None without a registration at exactly `route`: an inherited
    /// definition's owner and authority flags are never copied to another path. `deployed_by`
    /// (ADR-0089) is the identity performing THIS replace call — recorded only
    /// if the code actually changed (see `DeploymentRecord::apply_history`).
    /// `hint` is a [`Self::prepare_replace`] result computed ahead of the caller's locks;
    /// it is used only if the registration still matches what it was computed from.
    pub fn replace_code(
        &self,
        route: &str,
        wasm: &[u8],
        deployed_by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
        hint: Option<PreparedReplace>,
    ) -> Option<std::result::Result<DeployInfo, DeployError>> {
        let (op, v) = split_route(route);
        let dv = self.ctx.registry.resolve_exact(op, v)?;
        let opts = Self::replace_options(
            &dv,
            "application/wasm".to_string(),
            deployed_by,
            crate::store::StampCtx { via, rollback_of: None, authored: crate::store::Authored::Code },
        );
        Some(self.deploy_hinted(route, wasm, true, opts, hint))
    }

    /// Replace a source-language verb's source (ADR-0024), preserving its
    /// kind/limits/policy/grants and binding to the runtime for `media_type`.
    /// None if the verb does not exist. `deployed_by` and `hint` — see `replace_code`.
    pub fn replace_source(
        &self,
        route: &str,
        source: &[u8],
        media_type: &str,
        deployed_by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
        hint: Option<PreparedReplace>,
    ) -> Option<std::result::Result<DeployInfo, DeployError>> {
        let (op, v) = split_route(route);
        let dv = self.ctx.registry.resolve_exact(op, v)?;
        let opts = Self::replace_options(
            &dv,
            media_type.to_string(),
            deployed_by,
            crate::store::StampCtx { via, rollback_of: None, authored: crate::store::Authored::Code },
        );
        Some(self.deploy_hinted(route, source, false, opts, hint))
    }

    /// The commit half of a replacement: prepare unless `hint` still applies, then commit.
    fn deploy_hinted(
        &self,
        route: &str,
        bytes: &[u8],
        want_wasm: bool,
        opts: DeployOptions,
        hint: Option<PreparedReplace>,
    ) -> std::result::Result<DeployInfo, DeployError> {
        let prepared = self.prepared_or_fresh(route, bytes, want_wasm, &opts, hint)?;
        self.commit_deploy(route, bytes, prepared, opts)
    }

    /// Compile a replacement of `route`'s code ahead of the locks that serialize it, so the
    /// slow half runs outside them. `media_type` is `None` for a wasm component, else the
    /// source language. `None` without a registration at exactly `route`.
    pub fn prepare_replace(&self, route: &str, bytes: &[u8], media_type: Option<&str>) -> Option<PreparedReplace> {
        // A component compiles under the scheduler when a child does the work, never here.
        if media_type.is_none() && self.deploy_compiler().is_some() {
            return None;
        }
        let (op, v) = split_route(route);
        let dv = self.ctx.registry.resolve_exact(op, v)?;
        let opts = Self::replace_options(
            &dv,
            media_type.unwrap_or("application/wasm").to_string(),
            None,
            crate::store::StampCtx { via: None, rollback_of: None, authored: crate::store::Authored::Code },
        );
        Some(self.prepare_for_replace(route, bytes, media_type.is_none(), &opts))
    }

    /// [`Self::prepare_replace`] for a rollback to the history entry the hash triple names.
    /// `None` when the verb or the target cannot be resolved; the rollback itself then reports
    /// why.
    pub fn prepare_rollback(
        &self,
        route: &str,
        target_sha256: &str,
        target_source_sha256: Option<&str>,
        target_source_media_type: Option<&str>,
    ) -> Option<PreparedReplace> {
        let plan = self
            .rollback_plan(route, target_sha256, target_source_sha256, target_source_media_type, None, None)?
            .ok()?;
        if plan.want_wasm && self.deploy_compiler().is_some() {
            return None;
        }
        Some(self.prepare_for_replace(route, &plan.bytes, plan.want_wasm, &plan.opts))
    }

    /// Replace a verb's policy, preserving its code/kind/limits/grant. Returns
    /// None if the verb does not exist. `deployed_by` is the caller performing
    /// this policy rewrite — it is passed through to `deploy`/`deploy_source`
    /// but, per ADR-0089 D2, is discarded there in favor of the prior record's
    /// `deployed_by` (the code is unchanged, so its deployer of record is too).
    pub fn set_policy(
        &self,
        route: &str,
        policy: Policy,
        deployed_by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
    ) -> Option<std::result::Result<(), DeployError>> {
        self.set_policy_hinted(route, policy, None, deployed_by, via, None)
    }

    /// [`Self::set_policy`] with the component its plan compiled under the scheduler. With a plan the stored
    /// code is neither read nor compiled here: the carried component is checked against the record's digest,
    /// and a mismatch is the write's race. `None` when no definition is at exactly `route`: an inherited one is
    /// never copied there (ADR-0215 D9). `invoker_via` replaces the verb's `invokerVia` list; `None` keeps it.
    pub fn set_policy_hinted(
        &self,
        route: &str,
        policy: Policy,
        invoker_via: Option<Vec<String>>,
        deployed_by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
        hint: Option<PreparedReplace>,
    ) -> Option<std::result::Result<(), DeployError>> {
        let (op, v) = split_route(route);
        let dv = self.ctx.registry.resolve_exact(op, v)?;
        // ADR-0111 D1: ownership is fixed; a policy replacement never changes
        // the verb's owner.
        if policy.owner != dv.policy.owner {
            return Some(Err(DeployError::Conflict("a verb's owner cannot be changed (ownership is fixed)".into())));
        }
        // A source-backed verb's `sha256` is the SHARED runner — re-`deploy`ing
        // that blob as code would orphan the source and break invocation (the
        // runner expects a framed payload). Re-persist via deploy_source instead,
        // preserving the source binding while swapping the policy.
        if let Some(src_sha) = &dv.source_sha256 {
            let source = match self.rewrite_bytes(src_sha, crate::store::BlobClass::Source) {
                Ok(b) => b,
                Err(e) => return Some(Err(e)),
            };
            // Bound to the runner this verb's record already names, so a verb on a
            // withdrawn tier stays manageable.
            let bound = ScriptRuntime { sha256: dv.sha256.clone(), imports: dv.imports.clone() };
            return Some(
                self.deploy_source_bound(
                    route,
                    &source,
                    DeployOptions {
                        kind: dv.kind,
                        limits: dv.limits,
                        allowed_calls: dv.allowed_calls.clone(),
                        source_media_type: dv.source_media_type.clone(),
                        policy,
                        grant_compose: dv.declared.carried().compose,
                        grant_data: dv.declared.carried().data,
                        grant_event: dv.declared.carried().event,
                        grant_llm: dv.declared.carried().llm,
                        produces: dv.produces.clone(),
                        description: dv.description.clone(),
                        requires: dv.requires.clone(),
                        schemas: dv.schemas.clone(),
                        runs_as_owner: dv.runs_as_owner,
                        invoker_grant: dv.invoker_grant,
                        paused: dv.paused,
                        deployed_by,
                        http: dv.http.clone(),
                        stamp: crate::store::StampCtx {
                            via: via.clone(),
                            rollback_of: None,
                            authored: crate::store::Authored::Nothing,
                        },
                    },
                    Some(bound),
                    EdgeKinds::Keep(dv.action_calls.clone(), dv.call_owners.clone(), invoker_via),
                )
                .map(|_| ()),
            );
        }
        let opts = DeployOptions {
            kind: dv.kind,
            limits: dv.limits,
            allowed_calls: dv.allowed_calls.clone(),
            source_media_type: dv.source_media_type.clone(),
            policy,
            grant_compose: dv.declared.carried().compose,
            grant_data: dv.declared.carried().data,
            grant_event: dv.declared.carried().event,
            grant_llm: dv.declared.carried().llm,
            produces: dv.produces.clone(),
            description: dv.description.clone(),
            requires: dv.requires.clone(),
            schemas: dv.schemas.clone(),
            runs_as_owner: dv.runs_as_owner,
            invoker_grant: dv.invoker_grant,
            paused: dv.paused,
            deployed_by,
            http: dv.http.clone(),
            stamp: crate::store::StampCtx {
                via: via.clone(),
                rollback_of: None,
                authored: crate::store::Authored::Nothing,
            },
        };
        // The plan found the record's own code gone. If the record is unchanged and a fresh read still shows the
        // bytes gone or failing verification, that is stored-code loss, which is ADR-0089 D7's 409 and never clears
        // on retry. A changed record is a real race and any other read error is a fault the client may retry: both
        // are the 503 below.
        if hint.as_ref().and_then(PreparedReplace::recheck_sha256) == Some(dv.sha256.as_str())
            && match crate::store::read_blob(&*self.store, &dv.sha256, crate::store::BlobClass::Component) {
                Ok(None) => true,
                Err(e) => crate::store::is_blob_integrity_fault(&e),
                Ok(Some(_)) => false,
            }
        {
            return Some(Err(DeployError::Conflict(format!(
                "code blob '{}' is missing or failed content-address verification (that version's bytes are gone)",
                dv.sha256
            ))));
        }
        if let Some(h) = hint.filter(PreparedReplace::planned) {
            let prepared = match self.prepared_for_stored(route, &dv.sha256, &opts, h) {
                Ok(p) => p,
                Err(e) => return Some(Err(e)),
            };
            return Some(
                self.commit_deploy_stored(
                    route,
                    &dv.sha256,
                    prepared,
                    opts,
                    EdgeKinds::Keep(dv.action_calls.clone(), dv.call_owners.clone(), invoker_via),
                )
                .map(|_| ()),
            );
        }
        let bytes = match self.rewrite_bytes(&dv.sha256, crate::store::BlobClass::Component) {
            Ok(b) => b,
            Err(e) => return Some(Err(e)),
        };
        let prepared = match self.prepare_deploy(route, &bytes, true, &opts) {
            Ok(p) => p,
            Err(e) => return Some(Err(e)),
        };
        Some(
            self.commit_deploy_with(
                route,
                &bytes,
                prepared,
                opts,
                EdgeKinds::Keep(dv.action_calls.clone(), dv.call_owners.clone(), invoker_via),
                None,
            )
            .map(|_| ()),
        )
    }

    /// The digest of the stored code a policy write on `route` would re-validate, for the plan to compile or
    /// open by digest. `None` for a verb that is absent or source-backed (its policy write compiles nothing).
    pub(crate) fn plan_policy_digest(&self, route: &str) -> Option<crate::compile_cache::StoredDigest> {
        let (op, v) = split_route(route);
        let dv = self.ctx.registry.resolve_exact(op, v)?;
        if dv.source_sha256.is_some() {
            return None;
        }
        crate::compile_cache::StoredDigest::of_record(&dv)
    }

    /// The digest of the history entry a rollback names, for the plan. The entry's own field is used, never the
    /// caller's text, so a sha outside this verb's history yields `Ok(None)`: no cache entry opened, no blob
    /// read. `Ok(None)` also for a source target, whose validation runs in the commit. A store error is `Err`,
    /// so the write is not planned on a guess.
    pub(crate) fn plan_rollback_digest(
        &self,
        route: &str,
        target_sha256: &str,
        target_source_sha256: Option<&str>,
        target_source_media_type: Option<&str>,
    ) -> std::result::Result<Option<crate::compile_cache::StoredDigest>, DeployError> {
        let (op, v) = split_route(route);
        if self.ctx.registry.resolve(op, v).is_none() {
            return Ok(None);
        }
        let rec = match self.store.deployment(&crate::registry::canonical_route(route)) {
            Ok(Some(r)) => r,
            Ok(None) => return Ok(None),
            Err(e) => return Err(DeployError::store(&e)),
        };
        let Some(entry) = rec.history.iter().find(|e| {
            e.sha256 == target_sha256
                && e.source_sha256.as_deref() == target_source_sha256
                && e.source_media_type.as_deref() == target_source_media_type
        }) else {
            return Ok(None);
        };
        if entry.source_sha256.is_some() {
            return Ok(None);
        }
        Ok(crate::compile_cache::StoredDigest::of_entry(entry))
    }

    /// The stored blob a plan named, read once the compile slot is held.
    pub(crate) fn read_stored_blob(&self, digest: &crate::compile_cache::StoredDigest) -> Option<Vec<u8>> {
        crate::store::read_blob(&*self.store, &digest.hex(), crate::store::BlobClass::Component).ok().flatten()
    }

    /// The full deployment record at EXACT `route` — current triple, owner, attribution, and the bounded
    /// history ring (ADR-0089 D3), never blob bytes. `None` if no verb is deployed there; a failed record read
    /// is an `Err`.
    pub fn try_verb_history(&self, route: &str) -> std::io::Result<Option<DeploymentRecord>> {
        // `history` is a read, like `code`/`meta`/`policy` GET: it resolves up the ancestor walk to the
        // effective (possibly inherited) definition, the same one `code` GET's `Content-Location` names, so an
        // instance path of a wildcard verb finds the record stored at the wildcard. A native is the definition at
        // its own key and has no record: a stored record there is dormant and is not served under the native's policy.
        let (object_path, verb) = split_route(route);
        let Some((_, def_path)) =
            self.ctx.registry.resolve_def(object_path, verb).filter(|(dv, _)| dv.native.is_none())
        else {
            return Ok(None);
        };
        let defining = definition_route(&def_path, verb);
        self.store.deployment(&crate::registry::canonical_route(&defining))
    }

    /// Roll a verb back to a prior deployment named by its full hash triple —
    /// `(sha256, source_sha256, source_media_type)` — which MUST currently
    /// appear in `route`'s history ring (ADR-0089 D4). Refuses
    /// (`DeployError::Conflict`) a stale echo that no longer matches any entry
    /// (a concurrent redeploy shifted history). `None` if the verb does not
    /// exist. Preserves the CURRENTLY REGISTERED kind/limits/call-graph/
    /// policy/grants exactly as `replace_code`/`replace_source` do — rollback
    /// rebinds code and nothing else (D5); it is never a policy or ownership
    /// channel. `deployed_by` is the caller performing the rollback.
    #[allow(clippy::too_many_arguments)]
    pub fn rollback(
        &self,
        route: &str,
        target_sha256: &str,
        target_source_sha256: Option<&str>,
        target_source_media_type: Option<&str>,
        deployed_by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
        hint: Option<PreparedReplace>,
    ) -> Option<std::result::Result<DeployInfo, DeployError>> {
        let planned = hint.as_ref().is_some_and(PreparedReplace::planned);
        let plan = match self.rollback_plan(
            route,
            target_sha256,
            target_source_sha256,
            target_source_media_type,
            deployed_by,
            via,
        )? {
            Ok(p) => p,
            // A planned rollback whose target left the history lost a race with another write; the retry
            // plans again. Without a plan this is the caller's stale echo, a 409 as ever.
            Err(PlanRefusal::NotInHistory) if planned => {
                return Some(Err(DeployError::Busy(super::deploy::WRITE_RACE_DETAIL.to_string())))
            }
            Err(PlanRefusal::NotInHistory) => {
                return Some(Err(DeployError::Conflict(
                    "rollback target does not match any entry currently in the deployment \
                     history (it may have been superseded by a concurrent deploy)"
                        .to_string(),
                )))
            }
            // A listed entry whose blob is gone is ADR-0089 D7's 409, whatever the hint.
            Err(PlanRefusal::Other(e)) => return Some(Err(e)),
        };
        Some(self.deploy_hinted(route, &plan.bytes, plan.want_wasm, plan.opts, hint))
    }

    /// What a rollback to the named history entry deploys: the target's bytes and the options
    /// of the CURRENTLY registered verb. `None` when the verb does not exist.
    fn rollback_plan(
        &self,
        route: &str,
        target_sha256: &str,
        target_source_sha256: Option<&str>,
        target_source_media_type: Option<&str>,
        deployed_by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
    ) -> Option<std::result::Result<RollbackPlan, PlanRefusal>> {
        let (op, v) = split_route(route);
        let dv = self.ctx.registry.resolve(op, v)?;
        let rec = match self.store.deployment(&crate::registry::canonical_route(route)) {
            Ok(Some(r)) => r,
            Ok(None) => return None,
            Err(e) => return Some(Err(PlanRefusal::Other(DeployError::store(&e)))),
        };
        let target = match rec.history.iter().find(|e| {
            e.sha256 == target_sha256
                && e.source_sha256.as_deref() == target_source_sha256
                && e.source_media_type.as_deref() == target_source_media_type
        }) {
            Some(t) => t.clone(),
            None => return Some(Err(PlanRefusal::NotInHistory)),
        };
        // ADR-0109 D6 c: a rollback re-applies the TARGET version's origin.
        let stamp = crate::store::StampCtx {
            via,
            rollback_of: Some(target.delegation.version.clone()),
            authored: crate::store::Authored::Code,
        };
        if let Some(src_sha) = &target.source_sha256 {
            // Source-language verb: re-run the source-deploy path against the
            // CURRENT runner for its media type — never resurrect the prior
            // runner blob (runners are host-integrity artifacts, re-registered
            // at startup; the semantic unit of a source verb is its source).
            let source = match self.stored_bytes(src_sha, crate::store::BlobClass::Source) {
                Ok(Some(b)) => b,
                Err(e) => return Some(Err(PlanRefusal::Other(code_read_fault(&e)))),
                Ok(None) => {
                    // ADR-0089 D7: after `/admin/reset` or checkpoint-restore, a
                    // history entry can legitimately name a blob that no longer
                    // exists — an EXPECTED post-reset state, not a server fault.
                    // 409/`conflict` (PR #71 review item 5): the same status the
                    // stale-echo refusal above uses, since both are "the
                    // requested rollback target cannot be satisfied against the
                    // server's current state" — never 500, which would wrongly
                    // suggest a transient/operator-fixable failure.
                    return Some(Err(PlanRefusal::Other(DeployError::Conflict(format!(
                        "rollback source blob '{src_sha}' is missing or failed \
                         content-address verification (that version's bytes are gone)"
                    )))));
                }
            };
            let media_type = target.source_media_type.clone().unwrap_or_else(|| dv.source_media_type.clone());
            let opts = Self::replace_options(&dv, media_type, deployed_by, stamp);
            Some(Ok(RollbackPlan { bytes: source, want_wasm: false, opts }))
        } else {
            // Wasm verb: rebind `code` to the prior blob. `read_blob` re-verifies
            // the content address on read, so a corrupted/missing blob fails
            // loud here rather than silently no-op'ing (ADR-0089 D7).
            let bytes = match self.stored_bytes(&target.sha256, crate::store::BlobClass::Component) {
                Ok(Some(b)) => b,
                Err(e) => return Some(Err(PlanRefusal::Other(code_read_fault(&e)))),
                Ok(None) => {
                    // See the source branch above: 409/`conflict`, not 500.
                    return Some(Err(PlanRefusal::Other(DeployError::Conflict(format!(
                        "rollback code blob '{}' is missing or failed content-address \
                         verification (that version's bytes are gone)",
                        target.sha256
                    )))));
                }
            };
            // The target is WASM (no source): the rebuilt record's
            // `source_media_type` must say so explicitly — `dv.source_media_type`
            // is the CURRENTLY LIVE registration's, which is stale/wrong here
            // when the live verb is presently source-backed (PR #71 review item
            // 9) and would otherwise leave `source_sha256: None` paired with a
            // leftover `"text/javascript"`-style media type.
            let opts = Self::replace_options(&dv, "application/wasm".to_string(), deployed_by, stamp);
            Some(Ok(RollbackPlan { bytes, want_wasm: true, opts }))
        }
    }

    /// Remove a verb (its `code` property → the verb on that object).
    /// `None` if it didn't exist; `Some(Ok(()))` on success; `Some(Err(_))` if
    /// the durable store refused the write (I-1) — the same
    /// `Option<Result<(), DeployError>>` house shape `set_policy`/
    /// `set_properties`/`rollback` already use. The store write happens
    /// FIRST and its error propagates; the registry entry (and the peer
    /// notify) is only touched after the store accepts, so a refused delete
    /// never desyncs the in-memory cache from disk — the verb stays served,
    /// exactly as it was before the refused call.
    pub fn remove(&self, route: &str) -> Option<Result<(), DeployError>> {
        let (op, v) = split_route(route);
        if !self.ctx.registry.exists_exact_uploaded(op, v) {
            return None;
        }
        // The store keys deployments by the canonical route (the server refuses to boot
        // on any other layout), so that is the one row to delete.
        let canon = crate::registry::canonical_route(route);
        // Judged on the stored record: a fenced entry can hold older declarations than the store.
        let stored = match self.stored_for_write(&canon) {
            Ok(rec) => rec,
            Err(e) => return Some(Err(e)),
        };
        if let Some(rec) = stored {
            let closed =
                sorted_names(rec.data_properties.iter().filter(|p| p.to_def().closed()).map(|p| p.name.as_str()));
            match self.closed_rules_refusal(DroppingWrite::CodeDelete, &rec, &closed) {
                Ok(None) => {}
                Ok(Some(detail)) => return Some(Err(DeployError::Conflict(detail))),
                Err(e) => return Some(Err(e)),
            }
        }
        if let Err(e) = self.store.delete_deployment(&canon) {
            return Some(Err(DeployError::store(&e)));
        }
        let (_, gone) = self.ctx.registry.remove_exact_gone(op, v);
        self.ctx.drop_unreferenced(gone);
        // Tell peer nodes to drop this route too (ADR-0050); no-op single-node.
        self.ctx.coordinator.notify_registry_change(&canon);
        Some(Ok(()))
    }

    /// The stored record of `canon`, for a write that decides on it. A failed read is `503` with nothing changed.
    fn stored_for_write(&self, canon: &str) -> std::result::Result<Option<DeploymentRecord>, DeployError> {
        self.store.deployment(canon).map_err(|e| {
            tracing::error!(target: crate::telemetry::facade::TARGET_MGMT, "verb write: the verb could not be read: {e}");
            DeployError::Unavailable("the verb could not be read from the store; retry".into(), Retry::Invited)
        })
    }

    /// The `409` detail where `write` would drop closed declarations of `rec`, among `dropped`, that must be kept while
    /// an object they may cover is stored; `None` where the write goes on. A failed lookup is `503`, nothing changed.
    fn closed_rules_refusal(
        &self,
        write: DroppingWrite,
        rec: &DeploymentRecord,
        dropped: &[String],
    ) -> std::result::Result<Option<String>, DeployError> {
        if dropped.is_empty() {
            return Ok(None);
        }
        let fault = |e: std::io::Error| {
            tracing::error!(target: crate::telemetry::facade::TARGET_MGMT, "verb write: the stored objects or declarations could not be read: {e}");
            DeployError::Unavailable(STORE_FAULT_DETAIL.into(), Retry::Invited)
        };
        if !self.ctx.rule_may_cover_stored(&rec.route).map_err(fault)? {
            return Ok(None);
        }
        let defs = rec.data_properties.iter().map(PropertyDefRecord::to_def);
        let going: Vec<PropertyDef> = defs.filter(|d| d.closed() && dropped.contains(&d.name)).collect();
        let held = self.ctx.names_held(&[(rec.route.as_str(), going)], &[]).map_err(fault)?.concat();
        if held.is_empty() {
            return Ok(None);
        }
        let overlapped = self.ctx.opening_refused(rec, &held)?;
        let only_opening = self.ctx.may_take_only_opening(&rec.route);
        let mut unaccepted = unaccepted_matchers(rec, &held);
        // A `write` grant does not include reading the declarations; a delete needs `manage`, which also sets who may.
        if matches!(write, DroppingWrite::PropsWrite) && !unaccepted.is_empty() {
            unaccepted = vec![UNNAMED_MATCHER.into()];
        }
        let correct = correct_first(&unaccepted, only_opening);
        Ok(Some(closed_rules_detail(write, &held, overlapped.as_ref(), &correct)))
    }

    /// Read a verb's declared data properties (the `props` property).
    pub fn verb_props(&self, route: &str) -> Option<Vec<PropertyDefRecord>> {
        let (op, v) = split_route(route);
        self.ctx
            .registry
            .resolve(op, v)
            .map(|dv| dv.data_properties.iter().map(|p| PropertyDefRecord::as_stored(p)).collect())
    }

    /// Replace a verb's declared data properties (the `props` property), keeping
    /// its code/policy/etc. Re-persists the record and re-indexes. None if the
    /// verb does not exist. The check against other verbs' declarations (ADR-0220) lives here, inside
    /// the caller's `props:` lock.
    pub fn set_properties(
        &self,
        route: &str,
        props: Vec<PropertyDefRecord>,
        writer: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
    ) -> Option<std::result::Result<PropsWrite, DeployError>> {
        let canon = crate::registry::canonical_route(route);
        let mut rec = match self.stored_for_write(&canon) {
            Ok(r) => r?,
            Err(e) => return Some(Err(e)),
        };
        let mut names: Vec<String> = props.iter().map(|p| p.name.clone()).collect();
        names.sort_unstable();
        names.dedup();
        // Decided before anything is changed, so one refused name stores nothing (ADR-0220).
        let others = match self.ctx.overlapping_declarations(&canon, &names, false) {
            Ok(others) => others,
            Err(e) => {
                tracing::error!(target: crate::telemetry::facade::TARGET_MGMT, "props write: the stored declarations could not be read: {e}");
                return Some(Err(DeployError::Unavailable(
                    "the verb declarations could not be read from the store; retry".into(),
                    Retry::Invited,
                )));
            }
        };
        match self.ctx.refused_declarations(&rec, &props, &others) {
            Ok(refused) if refused.is_empty() => {}
            Ok(refused) => return Some(Ok(PropsWrite::Refused(refused))),
            Err(e) => return Some(Err(e)),
        }
        // A closed declaration is not left out while an object it may cover is stored.
        let written: HashSet<&str> = props.iter().map(|p| p.name.as_str()).collect();
        let left_out = rec.data_properties.iter().filter(|p| p.to_def().closed() && !written.contains(p.name.as_str()));
        let dropped = sorted_names(left_out.map(|p| p.name.as_str()));
        match self.closed_rules_refusal(DroppingWrite::PropsWrite, &rec, &dropped) {
            Ok(None) => {}
            Ok(Some(detail)) => return Some(Ok(PropsWrite::Closed(detail))),
            Err(e) => return Some(Err(e)),
        }
        let own_shared = shared_names(&props);
        let overlaps = others.into_iter().map(|d| overlap_of(d, &own_shared)).collect();
        rec.data_properties = props;
        // ADR-0109 D6 c: any verb-property write is a stamping write. A props
        // write never changes the owner, so `rec.owner` is the owner at the
        // time of the write.
        let (_, verb_name) = split_route(route);
        rec.delegation.stamp = crate::store::next_stamp(
            rec.delegation.stamp.as_ref(),
            &rec.owner,
            writer.as_deref().unwrap_or("anonymous"),
            rec.runs_as_owner || is_lifecycle_hook(verb_name),
            &crate::store::StampCtx { via, rollback_of: None, authored: crate::store::Authored::Nothing },
        );
        rec.props_written_by = writer.clone();
        crate::http_verb::stamp_record(&mut rec);
        // The code is read before anything is persisted, so a verb whose code cannot be read (a fenced
        // record) refuses the write whole instead of storing declarations this node cannot index (ADR-0016).
        let bytes = match crate::store::read_blob(&*self.store, &rec.sha256, crate::store::BlobClass::Component) {
            Ok(Some(b)) => b,
            Ok(None) => return Some(Err(DeployError::Unavailable(BLOB_MISSING_DETAIL.into(), Retry::Withheld))),
            Err(e) if crate::store::is_blob_integrity_fault(&e) => {
                return Some(Err(DeployError::Unavailable(BLOB_MISSING_DETAIL.into(), Retry::Withheld)))
            }
            Err(e) => {
                tracing::error!(target: crate::telemetry::facade::TARGET_MGMT, "props write: the verb's code could not be read: {e}");
                return Some(Err(DeployError::Unavailable(STORE_FAULT_DETAIL.into(), Retry::Invited)));
            }
        };
        if let Err(e) = self.store.put_deployment(&rec) {
            return Some(Err(DeployError::store(&e)));
        }
        let indexed = self.index_record(&rec, &bytes);
        if indexed.is_ok() {
            // Tell peer nodes to reload this route's (changed) properties (ADR-0050).
            self.ctx.coordinator.notify_registry_change(&canon);
        }
        Some(indexed.map(|()| PropsWrite::Saved(overlaps)))
    }

    /// Visits other verbs' declarations that overlap those of `rec`, the ones on longer patterns
    /// included.
    pub fn visit_property_overlaps(
        &self,
        rec: &DeploymentRecord,
        visit: &mut dyn FnMut(DeclarationOverlap),
    ) -> std::io::Result<()> {
        let declared = rec.data_properties.iter().map(|p| p.name.as_str());
        let names: HashSet<&str> = declared.filter(|n| !is_reserved_property(n)).collect();
        if names.is_empty() {
            return Ok(());
        }
        let own_shared = shared_names(&rec.data_properties);
        let store = self.ctx.coordinator.spans_nodes().then_some(&*self.store);
        crate::registry::visit_overlapping_declarations(&self.ctx.registry, store, &rec.route, &names, true, &mut |d| {
            visit(overlap_of(d, &own_shared));
        })
    }

    /// ADR-0111 D3: reown ONE verb, `from` -> `to`, in a single deployment-record write. The
    /// caller holds the per-verb critical section. The record is read from the STORE, never the
    /// node-local registry, so a stale registry cannot re-persist a pre-reown owner. Sets
    /// `owner`, clears `runs_as_owner`, `invoker_grant` and `invoker_via`, and pauses a lifecycle hook.
    /// Policy actions, `deployed_by` and history are untouched (no `apply_history`).
    pub fn reown(
        &self,
        route: &str,
        from: &str,
        to: &str,
    ) -> Option<std::result::Result<crate::executors::ReownVerbOutcome, DeployError>> {
        use crate::reown::RecordMove;
        match crate::reown::reown_verb_record(self.store.as_ref(), route, from, to) {
            RecordMove::NotSelected => None,
            RecordMove::Refused(e) => Some(Err(e)),
            // The write was attempted: reload this node's registry from the store and tell peers,
            // so the registry and the store agree and a retry moves the verb. The caller holds the
            // cluster lock, so this is the held-key refresh: `reload_route` would wait on the
            // reconcile mutex under it (restact#1177). Best-effort: a failed read keeps the old entry, or renews its fence.
            RecordMove::Uncertain(e) => {
                self.refresh_held_best_effort(route);
                self.ctx.coordinator.notify_registry_change(route);
                Some(Err(e))
            }
            RecordMove::Moved { record, blob, outcome } => {
                if let Err(e) = self.index_record(&record, &blob) {
                    self.refresh_held_best_effort(route);
                    self.ctx.coordinator.notify_registry_change(route);
                    return Some(Err(e));
                }
                // Tell peer nodes to reload this route (ADR-0050).
                self.ctx.coordinator.notify_registry_change(route);
                Some(Ok(outcome))
            }
        }
    }

    fn refresh_held_best_effort(&self, route: &str) {
        if let Err(e) = self.refresh_held(route) {
            let route = crate::egress::escape_field(route);
            tracing::warn!(target: crate::telemetry::facade::TARGET_GUEST_WASM, "warning: reload of '{route}' after a failed reown: {e}");
        }
    }

    /// Verb descriptors for the discovery document.
    pub fn descriptors(&self) -> Vec<VerbInfo> {
        self.ctx.registry.descriptors()
    }

    /// The content hash of the runner registered for `media_type`, if any.
    #[cfg(test)]
    pub(crate) fn script_runner_sha(&self, media_type: &str) -> Option<String> {
        self.ctx.script_runtime(media_type).map(|r| r.sha256)
    }

    /// Registered source-language media types (ADR-0024), sorted. Empty if no
    /// interpreter runtime is built/registered.
    pub fn script_languages(&self) -> Vec<String> {
        let mut v: Vec<String> = self.ctx.script_runners.lock_safe().keys().cloned().collect();
        v.sort();
        v
    }

    /// The answer for a stored verb already known not to link, so a process-isolating parent can
    /// reply without spawning a worker. `None` when the route is unknown, is a script verb, is
    /// not of the `required` kind, or links as far as known.
    pub(crate) fn known_unlinkable(&self, route: &str, required: Option<VerbKind>) -> Option<InvokeError> {
        let (object_path, verb) = split_route(route);
        let (dv, _, pattern) = self.ctx.registry.resolve_def_route(object_path, verb)?;
        // A `runs_as=owner` verb is left to the worker, which applies the delegation checks first.
        if dv.source_sha256.is_some() || dv.runs_as_owner || required.is_some_and(|k| k != dv.kind) {
            return None;
        }
        let import = self.ctx.unlinkable.lock_safe().get(&dv.sha256)?.clone();
        Some(unlinkable_error(&pattern, &import))
    }

    /// What this (worker) executor's own link step refused during the request, as
    /// `(route pattern, component hash, import)`; what a worker reports to its parent.
    pub(crate) fn take_unlinkable_reports(&self) -> Vec<(String, String, String)> {
        std::mem::take(&mut *self.ctx.unlinkable_reports.lock_safe())
    }

    /// Record what a worker reported: a stored component its own link step refused. The hash must
    /// be the one this executor resolves the pattern to, so a worker can only mark the
    /// component a deployed verb really has. Logged once, here (a worker never logs it).
    pub(crate) fn note_worker_unlinkable(&self, route: &str, sha: &str, import: &str) {
        let (object_path, verb) = split_route(route);
        let Some((dv, _, pattern)) = self.ctx.registry.resolve_def_route(object_path, verb) else { return };
        if dv.source_sha256.is_none() && dv.sha256 == sha {
            self.ctx.remember_unlinkable(sha, &pattern, import);
        }
    }

    /// The in-process resolution step (ADR-0138 D7) for the isolation parent: the definition and its route pattern.
    pub(crate) fn resolve_call(&self, route: &str) -> Result<(Arc<DeployedVerb>, String), InvokeError> {
        let (object_path, verb) = split_route(route);
        resolve_route_def(&self.ctx.registry, object_path, verb).map(|(dv, _, pattern)| (dv, pattern))
    }

    /// Resolve a route to its verb kind (function/action), for OPTIONS.
    pub fn resolve_kind(&self, route: &str) -> Option<VerbKind> {
        let (object_path, verb) = split_route(route);
        if !object_path.is_empty() && !is_addressable_object_path(object_path) {
            return None;
        }
        self.ctx.registry.resolve(object_path, verb).map(|dv| dv.kind)
    }

    /// Whether the verb `route` resolves to was deployed with `http=true`.
    pub(crate) fn is_http_verb(&self, route: &str) -> bool {
        let (object_path, verb) = split_route(route);
        self.ctx.registry.resolve(object_path, verb).is_some_and(|dv| dv.http.is_some())
    }

    /// The refusal of `q` for a `required` call of the verb `route` resolves to, or `None` when the call is to
    /// go on and get its ordinary answer: no definition, a caller its execute policy refuses, a kind that
    /// differs, a held verb (it requires a feature no longer advertised), or an `account` over its quota. So a
    /// caller who may not run the verb gets the answer it would get without the parameter (restactd#2206). A
    /// policy that could not be decided is answered here: under isolation the worker's own check may admit, and
    /// would run the call with `q` unchecked. It reads the policy, so call it off the reactor.
    pub fn query_refusal(
        &self,
        route: &str,
        required: VerbKind,
        principal: &Principal,
        account: &CostAccount,
        q: &crate::query_params::ParsedQuery,
    ) -> Option<InvokeError> {
        if q.is_trivial_for(required) {
            return None;
        }
        let (object_path, verb) = split_route(route);
        let resolved = resolve_route_def(&self.ctx.registry, object_path, verb).ok()?;
        let dv = &resolved.0;
        let readers_resolver = crate::request::RequestScopedReaders(&self.ctx);
        if self.ctx.unadvertised_required(&dv.requires).is_some() || dv.kind != required {
            return None;
        }
        match dv.policy.allows(Action::Execute, principal, &readers_resolver) {
            Decision::Refuses => None,
            // After the policy, so a refused caller costs no quota read.
            _ if self.ctx.quotas.exceeded_account(account).is_some() => None,
            Decision::Unknown => Some(undecided_error()),
            Decision::Admits => crate::query_params::admit(dv.kind, dv.http.as_ref(), q)
                .err()
                .map(|r| InvokeError::BadParameter { parameter: r.parameter, detail: r.detail }),
        }
    }

    /// The route the verb is actually DEFINED on after ancestry resolution — it
    /// differs from `route` when the verb is inherited from an ancestor (MIN-10).
    /// Used to surface the defining object on a `GET :verb/code` of an inherited verb.
    pub fn resolve_defining_route(&self, route: &str) -> Option<String> {
        let (object_path, verb) = split_route(route);
        self.ctx.registry.resolve_def(object_path, verb).map(|(_, def_path)| definition_route(&def_path, verb))
    }

    /// What each deployed lifecycle hook's registrant may still spend, for a process-isolation
    /// worker to gate hooks on. `None` (no registry scan, no store read) when no cap is set.
    pub fn hook_allowances(&self) -> Option<Vec<crate::quota::HookAllowance>> {
        self.ctx.quotas.hook_allowances(|| self.hook_owners())
    }

    /// Every registrant of a deployed lifecycle hook: the store's (the hooks a worker loads, so
    /// a hook a peer node stored counts before this node's registry has it) together with this
    /// node's registry, which can hold a hook not yet stored. A store fault is logged and the
    /// registry alone answers. That is safe: the worker refuses a hook whose registrant is
    /// missing from the allowance map it was sent, so a hook the fallback leaves out does not
    /// run unmetered. The warning is logged at most once a minute, so an outage is not one line
    /// per invocation.
    pub fn hook_owners(&self) -> std::collections::HashSet<String> {
        static LAST_WARNED_SECS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let mut owners = self.ctx.registry.hook_owners();
        match self.ctx.store.lifecycle_hook_owners() {
            Ok(stored) => owners.extend(stored),
            Err(e) => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let last = LAST_WARNED_SECS.load(std::sync::atomic::Ordering::Relaxed);
                if (last == 0 || now.saturating_sub(last) >= 60)
                    && LAST_WARNED_SECS
                        .compare_exchange(
                            last,
                            now,
                            std::sync::atomic::Ordering::Relaxed,
                            std::sync::atomic::Ordering::Relaxed,
                        )
                        .is_ok()
                {
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_GUEST_WASM,
                        "warning: lifecycle hook registrants could not be read from the store: {e}"
                    );
                }
            }
        }
        owners
    }

    /// A worker's second look (ADR-0223 D9): after its commits, drop each queued event that what is stored
    /// now refuses.
    pub(crate) fn judge_held_publishes(&self) {
        self.ctx.event_bus.retain_held(|topic, who| self.ctx.check_publish(topic, who, false).is_ok());
    }

    /// Hook usage recorded by a worker's ledger, drained (see `Quotas::for_worker`).
    pub fn take_hook_usage(&self) -> Vec<(String, u64)> {
        self.ctx.quotas.take_hook_usage()
    }

    /// Per-tenant quota check (for a backend that enforces quota out-of-band,
    /// e.g. the process-isolation backend that runs the verb in a worker).
    pub fn quota_exceeded(&self, principal: &str) -> Option<crate::quota::QuotaHit> {
        self.ctx.quotas.exceeded(principal)
    }

    /// [`Self::quota_exceeded`] for a typed account (ADR-0161 D20).
    pub(crate) fn quota_exceeded_account(&self, account: &CostAccount) -> Option<crate::quota::QuotaHit> {
        self.ctx.quotas.exceeded_account(account)
    }

    /// [`Self::quota_debit`] for a typed account.
    pub(crate) fn quota_debit_account(&self, account: &CostAccount, fuel: u64) {
        self.ctx.quotas.debit_account(account, fuel);
    }

    /// Debit a tenant's quota by `fuel` compute units (and one invocation).
    pub fn quota_debit(&self, principal: &str, fuel: u64) {
        self.ctx.quotas.debit(principal, fuel);
    }

    /// ADR-0094 D6: is `principal` at or over an egress cap, counting the call
    /// about to run?
    pub fn quota_egress_exceeded(&self, principal: &str) -> Option<crate::quota::QuotaHit> {
        self.ctx.quotas.egress_exceeded(principal)
    }

    /// ADR-0094 D6: record one mediated call's measured facts.
    pub fn quota_debit_egress(&self, principal: &str, bytes: u64, wall_ms: u64) {
        self.ctx.quotas.debit_egress(principal, bytes, wall_ms);
    }

    /// Test seam (fix round 2, I4): the three egress tallies for `principal`,
    /// so an `egress.rs` test can assert what actually landed in the ledger
    /// after a call — not just that the returned `EgressError` carries the
    /// right numbers, which proved nothing about whether `meter` ran at all.
    #[cfg(test)]
    pub(crate) fn egress_usage_for_test(&self, principal: &str) -> (u64, u64, u64) {
        self.ctx.quotas.egress_usage(principal)
    }
}

#[cfg(test)]
mod remove_tests {
    use super::*;
    use std::collections::HashSet;
    use std::fs;

    /// A minimal, importless wasm COMPONENT built from WAT at test time (the
    /// same technique `deploy.rs::component_importing`/
    /// `store.rs::fsstore_checkpoint_copies_durable_state`'s sibling tests
    /// use) — valid enough to deploy, needs no build step, and avoids the
    /// unbuilt `demo.wasm`/`word_count.wasm` fixtures entirely.
    fn tiny_component() -> Vec<u8> {
        crate::tests::link_at_deploy_tests::verb_component("")
    }

    fn opts() -> DeployOptions {
        DeployOptions {
            http: None,
            kind: VerbKind::Action,
            limits: Limits::default(),
            allowed_calls: HashSet::new(),
            source_media_type: "application/wasm".to_string(),
            policy: Policy::default_for("anonymous"),
            grant_compose: false,
            grant_data: false,
            grant_event: false,
            grant_llm: false,
            produces: None,
            description: None,
            requires: Vec::new(),
            schemas: Default::default(),
            runs_as_owner: false,
            invoker_grant: false,
            paused: false,
            deployed_by: None,
            stamp: Default::default(),
        }
    }

    /// I-1: a refused `remove()` must (a) return an error
    /// rather than the old bare `false`/`true`, (b) leave the verb still
    /// served (the registry entry survives — a caller's next invocation of
    /// the route still resolves), and (c) leave `deployments.json`
    /// byte-for-byte unchanged on disk — the store write happens FIRST, so
    /// the registry is never touched when it refuses.
    #[test]
    fn remove_refused_by_a_corrupt_manifest_errors_and_leaves_the_verb_served_and_the_file_untouched() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn VerbStore> = Arc::new(crate::store::FsStore::open(dir.path()).expect("open FsStore"));
        let exec = WasmtimeExecutor::new(store).expect("executor");
        exec.deploy("thing:poke", &tiny_component(), opts()).expect("deploy");
        assert!(exec.resolve_kind("thing:poke").is_some(), "sanity: verb is served pre-refusal");

        let manifest_path = dir.path().join("deployments.json");
        let before = fs::read(&manifest_path).expect("read manifest before corruption");
        // Externally corrupt the manifest under the live store handle — the
        // same technique `store.rs`'s `corrupt_manifest_bytes`-based pins use.
        fs::write(&manifest_path, b"not json at all").expect("corrupt the manifest");

        let result = exec.remove("thing:poke");
        assert!(
            matches!(result, Some(Err(DeployError::Io(..)))),
            "a refused remove() must return Some(Err(DeployError::Io(..))), got {result:?}"
        );
        assert!(
            exec.resolve_kind("thing:poke").is_some(),
            "the verb must still be served after a refused remove() — the registry entry must \
             survive a store refusal, never desync from disk"
        );
        let after = fs::read(&manifest_path).expect("read manifest after refused remove");
        assert_eq!(after, b"not json at all", "a refused remove() must never touch the (corrupted) manifest file");
        // Not the corruption bytes captured for its own sake — just documents
        // that `before` (the pre-corruption, valid manifest) is distinct from
        // what's on disk now, so the byte-unchanged assertion above is
        // actually exercising the corrupted state, not a no-op comparison.
        assert_ne!(before, after);
    }

    /// I-1's sibling: removing a route that was never deployed reports
    /// not-found (`None`), same as before this fix — no store write is even
    /// attempted (the existence check runs first), so this must succeed even
    /// against a corrupt manifest.
    #[test]
    fn remove_of_an_undeployed_route_is_none_even_against_a_corrupt_manifest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn VerbStore> = Arc::new(crate::store::FsStore::open(dir.path()).expect("open FsStore"));
        let exec = WasmtimeExecutor::new(store).expect("executor");
        let manifest_path = dir.path().join("deployments.json");
        fs::write(&manifest_path, b"not json at all").expect("corrupt the manifest");

        assert!(
            exec.remove("nope:nope").is_none(),
            "removing a never-deployed route must report not-found without ever touching the \
             (already corrupt) store"
        );
    }
}

/// ADR-0111 D1, defense in depth below the HTTP parse: the executor's own
/// `set_policy` refuses to reassign a verb's owner, so no future caller can.
#[cfg(test)]
mod ownership_fixed_tests {
    use super::*;
    use std::collections::HashSet;

    fn tiny_component() -> Vec<u8> {
        crate::tests::link_at_deploy_tests::verb_component("")
    }

    fn opts() -> DeployOptions {
        DeployOptions {
            http: None,
            kind: VerbKind::Action,
            limits: Limits::default(),
            allowed_calls: HashSet::new(),
            source_media_type: "application/wasm".to_string(),
            policy: Policy::default_for("anonymous"),
            grant_compose: false,
            grant_data: false,
            grant_event: false,
            grant_llm: false,
            produces: None,
            description: None,
            requires: Vec::new(),
            schemas: Default::default(),
            runs_as_owner: false,
            invoker_grant: false,
            paused: false,
            deployed_by: None,
            stamp: Default::default(),
        }
    }

    /// `set_policy` naming a different owner returns `Conflict` and leaves the
    /// stored owner untouched. Red on `main` (it reassigns).
    #[test]
    fn set_policy_refuses_an_owner_change() {
        let store: Arc<dyn VerbStore> = Arc::new(crate::store::MemStore::new());
        let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        exec.deploy("thing:own", &tiny_component(), opts()).expect("deploy");

        let result = exec.set_policy("thing:own", Policy::default_for("bob"), None, None);
        assert!(
            matches!(result, Some(Err(DeployError::Conflict(_)))),
            "set_policy with a different owner must be Some(Err(Conflict)), got {result:?}"
        );
        let rec = store.deployment("thing:own").expect("store read").expect("record");
        assert_eq!(rec.owner, "anonymous", "the stored owner must be unchanged");
        let live = exec.resolve_kind("thing:own");
        assert!(live.is_some(), "the verb is still served");
    }
}
