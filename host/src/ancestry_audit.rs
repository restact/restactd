//! The read-only ancestry audit (restact#392, ADR-0118 D11, run by `restactd audit ancestry`).
//!
//! Three items over an opened store and the registry rebuilt from it:
//! 1. claimed ancestors: a stored object with a descendant another principal owns, judged by the
//!    guard's own rule ([`probe_row_is_foreign`]);
//! 2. precedence changes: same-level pattern pairs ADR-0118 D8 may resolve differently
//!    ([`Registry::for_each_precedence_change`]);
//! 3. orphan definitions: a definition whose anchor object is absent or owned by someone else
//!    (the guard's own predicate, [`anchor_owned_by`]).
//!
//! Items 1 and 3 are the ancestor-creation guard's (ADR-0118 D2): they are in scope only when the
//! audit's own environment turns the guard on, and orphans only under a coupled binding mode (D3).
//! Item 2 applies in every configuration. State that this host's own startup seeding writes
//! (`RESTACT_SEED_DIRS`, planned the way the server plans it), byte for byte, is listed as `host-bootstrap` and not
//! counted, and so is an exact seeded ancestor whose only foreign descendants are instances of a seeded action's
//! binding (ADR-0193 D7).
//!
//! Nothing here writes to the store. Every stored string is escaped with [`escape_field`] before
//! it is printed; the text this module writes itself is not. Lines go to `out` as they are
//! produced, so a store with many precedence changes is never held in memory.

use crate::store::AttrsExt;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, Write};

use crate::ancestry_guard::{anchor_owned_by, AncestryGuard};
use crate::auth::Principal;
use crate::egress::escape_field;
use crate::policy::Subject;
use crate::provenance;
use crate::registry::Registry;
use crate::seed::Seeds;
use crate::store::{probe_row_is_foreign, DeploymentRecord, Store};
use crate::wasm_exec::is_addressable_object_path;

/// Whether the ancestor was created after, before, or at an undetermined time relative to its
/// foreign descendants (advisory: it rests on one-second wall-clock stamps), or is state this
/// host's own bootstrap writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    After,
    Before,
    Unknown,
    HostBootstrap,
}

impl Class {
    fn as_str(self) -> &'static str {
        match self {
            Class::After => "after",
            Class::Before => "before",
            Class::Unknown => "unknown",
            Class::HostBootstrap => "host-bootstrap",
        }
    }
}

/// One claimed ancestor.
#[derive(Debug)]
pub(crate) struct Claim {
    pub ancestor: String,
    pub owner: Option<String>,
    pub class: Class,
    /// Descendants another principal owns.
    pub descendants: usize,
    /// Distinct owners among them.
    pub other_owners: usize,
    /// Definitions anchored at the ancestor.
    pub verbs: usize,
    /// An operator owner (`RESTACT_ADMIN_REOWN`) matches: listed, not counted.
    pub exempt: bool,
    /// The first item (the ancestor, else a descendant) that is not what bootstrap writes, named
    /// when some other member of the claim is.
    pub mismatch: Option<String>,
    /// Foreign descendants that are callers' instances of a bootstrap action's binding.
    pub instances: usize,
}

impl Claim {
    fn counted(&self) -> bool {
        !self.exempt && self.class != Class::HostBootstrap
    }
}

/// A same-level pair and the three winners it names.
#[derive(Debug)]
pub(crate) struct Flip {
    pub first: String,
    pub second: String,
    pub deploy_order: String,
    pub route_order: String,
    pub d8: String,
}

/// An orphan definition.
#[derive(Debug)]
pub(crate) struct Orphan {
    pub route: String,
    pub anchor: String,
    pub owner: String,
    /// `None` when the anchor object is absent, else the anchor's owner.
    pub anchor_owner: Option<Option<String>>,
    /// The verb and its anchor are what this host's bootstrap writes: listed, not counted.
    pub bootstrap: bool,
}

/// What a finished audit counts.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Summary {
    pub claims: usize,
    pub flips: u64,
    pub orphans: usize,
}

impl Summary {
    pub fn has_findings(&self) -> bool {
        self.claims > 0 || self.flips > 0 || self.orphans > 0
    }
}

impl Claim {
    fn line(&self) -> String {
        let a = escape_field(&self.ancestor);
        let owner = escape_field(self.owner.as_deref().unwrap_or("(none)"));
        let mut l = format!(
            "ancestry-audit: claimed ancestor {a} owner {owner} class {}: {} descendants, {} other owners",
            self.class.as_str(),
            self.descendants,
            self.other_owners
        );
        if self.verbs > 0 {
            l.push_str(&format!(", hosts {} verbs", self.verbs));
        }
        if self.class == Class::HostBootstrap && self.instances > 0 {
            l.push_str(&format!(
                ", {} of the descendants are instances under the bootstrap object {a} (not counted)",
                self.instances
            ));
        } else if self.class == Class::HostBootstrap {
            l.push_str(", written by this host's bootstrap (not counted)");
        } else if self.exempt {
            l.push_str(", exempt (operator-owned, not counted)");
        } else {
            l.push_str(&format!("; remedy: POST /admin/reown on {a}"));
        }
        if let Some(m) = &self.mismatch {
            l.push_str(&format!("; differs from what this host's bootstrap writes: {}", escape_field(m)));
        }
        l
    }
}

impl Flip {
    fn line(&self) -> String {
        format!(
            "ancestry-audit: precedence {} vs {}: deploy-order {}, route-order {}, leftmost-literal {} (the leftmost literal wins)",
            escape_field(&self.first),
            escape_field(&self.second),
            self.deploy_order_text(),
            self.route_order_text(),
            escape_field(&self.d8)
        )
    }

    // A winner is a stored route (escaped); a tie or an unknown is text this module writes.
    fn deploy_order_text(&self) -> String {
        winner_text(&self.deploy_order, &self.first, &self.second)
    }

    fn route_order_text(&self) -> String {
        winner_text(&self.route_order, &self.first, &self.second)
    }
}

fn winner_text(w: &str, first: &str, second: &str) -> String {
    if w == first || w == second {
        escape_field(w).into_owned()
    } else {
        w.to_string()
    }
}

impl Orphan {
    fn line(&self) -> String {
        let route = escape_field(&self.route);
        let anchor = escape_field(&self.anchor);
        let why = match &self.anchor_owner {
            None => "the anchor object is absent".to_string(),
            Some(a) => format!("the anchor is owned by {}", escape_field(a.as_deref().unwrap_or("(none)"))),
        };
        let owner = escape_field(&self.owner);
        if self.bootstrap {
            format!("ancestry-audit: orphan definition {route} owner {owner} class host-bootstrap: {why}; written by this host's bootstrap (not counted)")
        } else {
            format!("ancestry-audit: orphan definition {route} owner {owner}: {why}; remedy: POST /admin/reown on {anchor}, with subtree for a definition below it")
        }
    }
}

fn done_line(s: &Summary) -> String {
    format!(
        "ancestry-audit: done ({} claimed ancestors, {} precedence changes, {} orphan definitions)",
        s.claims, s.flips, s.orphans
    )
}

/// Why the guard does not apply, for the one note the audit prints then.
fn guard_off_note() -> &'static str {
    "ancestry-audit: note: the ancestor-creation guard is off in this environment (it needs authentication), so claimed ancestors and orphan definitions are not listed or counted; run the audit with the server's environment"
}

/// `$provenance.created.at` as stored: a fixed-width UTC RFC 3339 stamp, which orders as text. Any
/// other shape is no stamp.
fn created_at(attrs: &crate::store::Attrs) -> Option<String> {
    let at = provenance::body(attrs).get("created")?.get("at")?.as_str()?.to_string();
    let b = at.as_bytes();
    let shaped = b.len() == 20
        && b[19] == b'Z'
        && b.iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            10 => *c == b'T',
            13 | 16 => *c == b':',
            19 => true,
            _ => c.is_ascii_digit(),
        });
    shaped.then_some(at)
}

/// The class from the ancestor's stamp and every foreign descendant's: `after` when it is later
/// than all of them, `before` when earlier than all, otherwise (a missing stamp, the same second,
/// or a mix) `unknown`.
pub(crate) fn classify(ancestor: Option<&str>, descendants: &[Option<String>]) -> Class {
    let Some(a) = ancestor else { return Class::Unknown };
    let mut ds = Vec::with_capacity(descendants.len());
    for d in descendants {
        match d {
            Some(d) => ds.push(d.as_str()),
            None => return Class::Unknown,
        }
    }
    if ds.is_empty() {
        Class::Unknown
    } else if ds.iter().all(|d| a > *d) {
        Class::After
    } else if ds.iter().all(|d| a < *d) {
        Class::Before
    } else {
        Class::Unknown
    }
}

struct Row {
    owner: Option<String>,
    created: Option<String>,
    /// Exactly what bootstrap writes at this path.
    bootstrap: bool,
}

/// An owner that is the anonymous principal: an open host stores none, an authenticated host
/// stores the reserved subject. The guard's own probe treats both alike.
fn anonymous(owner: Option<&serde_json::Value>) -> bool {
    owner.is_none_or(|o| o.as_str() == Some("anonymous"))
}

/// Does the stored object equal what the seed writes at `path`: anonymous, the expected members and no system key beyond
/// the owner, the provenance, the `$seeded` mark and a `$policy` equal to the seed's (stored canonical, as the data
/// plane stores it), with the replay-floor mark a policy write stamps (ADR-0158)?
fn is_bootstrap_object(seeds: &Seeds, path: &str, attrs: &crate::store::Attrs) -> bool {
    let Some(want) = seeds.objects.get(path) else { return false };
    if !anonymous(attrs.get("$owner")) {
        return false;
    }
    let mut matched = 0;
    for (k, v) in attrs {
        if k == "$owner"
            || k == "$provenance"
            || k == crate::policy::SEEDED_ATTR
            || (k == crate::replay_floor::ATTR && want.contains_key("$policy"))
        {
            continue;
        }
        // A seed names no other `$` member, so only `$policy` can be in `want`.
        if want.get(k) == Some(v) {
            matched += 1;
        } else {
            return false;
        }
    }
    matched == want.len()
}

/// Is `path` a direct child of `ancestor`, an object a bootstrap action verb is bound to
/// (`counters/{id}:increment`), so that a caller's own instance of it is bootstrap's claim?
fn is_bootstrap_instance(seeds: &Seeds, map: &HashMap<String, DeploymentRecord>, ancestor: &str, path: &str) -> bool {
    // The bound verb must be stored exactly as bootstrap deploys it.
    seeds
        .instances
        .get(ancestor)
        .is_some_and(|routes| !routes.is_empty() && routes.iter().all(|r| is_bootstrap_verb(seeds, map, r)))
        && path
            .strip_prefix(ancestor)
            .and_then(|r| r.strip_prefix('/'))
            .is_some_and(|r| !r.is_empty() && !r.contains('/'))
}

/// Every stored deployment by canonical route, so a record stored under a non-canonical spelling
/// of its route (`{name}` for `{id}`) is found by the registry's rendering of it.
fn deployed(store: &dyn Store) -> io::Result<HashMap<String, DeploymentRecord>> {
    Ok(store.deployments()?.into_iter().map(|r| (crate::registry::canonical_route(&r.route), r)).collect())
}

/// Run the three items, writing the `ancestry-audit:` lines to `out`. `operators` are the
/// `RESTACT_ADMIN_REOWN` matchers (empty: none); `guard` is the audit's own computation of
/// ADR-0118 D2; `seeds` is what this host's bootstrap would write.
pub(crate) fn audit(
    store: &dyn Store,
    registry: &Registry,
    operators: &[Subject],
    guard: AncestryGuard,
    seeds: &Seeds,
    out: &mut dyn Write,
) -> io::Result<Summary> {
    let mut summary = Summary::default();
    if !guard.is_on() {
        writeln!(out, "{}", guard_off_note())?;
    }
    let mut stored: Option<HashMap<String, DeploymentRecord>> = None;
    // Definitions as the guard lists them: from the stored records, not the registry, which skips
    // a record whose blob is missing or unreadable and a retired record. An alias loser is listed
    // here until a server boot removes it, so a store no current build has booted can over-report.
    let defs: Vec<(String, String, String)> = if guard.is_on() {
        store
            .deployments()?
            .into_iter()
            .filter_map(|r| {
                let anchor = crate::registry::concrete_ancestor(&r.route)?;
                Some((r.route, anchor, r.owner))
            })
            .collect()
    } else {
        Vec::new()
    };

    // Claims: every stored ancestor of every object, judged by the guard's rule.
    if guard.is_on() {
        let mut paths: Vec<String> =
            store.list_objects()?.into_iter().filter(|p| is_addressable_object_path(p)).collect();
        paths.sort();
        let mut rows: BTreeMap<&str, Row> = BTreeMap::new();
        for p in &paths {
            let attrs = store.get_attrs(p)?;
            let bootstrap = is_bootstrap_object(seeds, p, &attrs);
            rows.insert(
                p,
                Row { owner: attrs.str_of("$owner").map(String::from), created: created_at(&attrs), bootstrap },
            );
        }
        #[derive(Default)]
        struct Acc {
            stamps: Vec<Option<String>>,
            owners: BTreeSet<Option<String>>,
            /// The first foreign descendant that is not what bootstrap writes.
            stray: Option<String>,
            /// Some descendant is what bootstrap writes.
            seeded: bool,
            /// Foreign descendants that are instances of a bootstrap binding.
            instances: usize,
        }
        let mut acc: BTreeMap<&str, Acc> = BTreeMap::new();
        let bound = stored_map(&mut stored, store)?;
        for (path, row) in &rows {
            let mut end = 0;
            while let Some(i) = path[end..].find('/') {
                end += i;
                let ancestor = &path[..end];
                end += 1;
                let Some(a) = rows.get(ancestor) else { continue };
                if probe_row_is_foreign(row.owner.as_deref(), a.owner.as_deref()) {
                    let e = acc.entry(ancestor).or_default();
                    e.stamps.push(row.created.clone());
                    e.owners.insert(row.owner.clone());
                    if row.bootstrap {
                        e.seeded = true;
                    } else if is_bootstrap_instance(seeds, bound, ancestor, path) {
                        e.instances += 1;
                        // An instance of a bootstrap action's binding (`counters/alice1`): the claim
                        // of an exact bootstrap ancestor is bootstrap's own (ADR-0132 D2).
                    } else if e.stray.is_none() {
                        e.stray = Some(path.to_string());
                    }
                }
            }
        }
        let mut claims = Vec::new();
        for (ancestor, e) in acc {
            let row = &rows[ancestor];
            let exempt = row.owner.as_deref().is_some_and(|o| {
                let p = Principal { subject: Some(o.to_string()), ..Principal::default() };
                operators.iter().any(|s| s.matches(&p, ""))
            });
            // The first thing in the claim that bootstrap did not write, if the rest of it is.
            let stray = if !row.bootstrap { Some(ancestor.to_string()) } else { e.stray.clone() };
            let all_seeded = stray.is_none();
            let some_seeded = row.bootstrap || e.seeded;
            claims.push(Claim {
                ancestor: ancestor.to_string(),
                owner: row.owner.clone(),
                class: if all_seeded { Class::HostBootstrap } else { classify(row.created.as_deref(), &e.stamps) },
                descendants: e.stamps.len(),
                other_owners: e.owners.len(),
                verbs: defs.iter().filter(|(_, anchor, _)| anchor == ancestor).count(),
                exempt,
                mismatch: if some_seeded { stray } else { None },
                instances: e.instances,
            });
        }
        for c in &claims {
            writeln!(out, "{}", c.line())?;
            summary.claims += usize::from(c.counted());
        }
    }

    // Precedence changes, with the deploy-order winner read from the stored records. Streamed.
    registry.for_each_precedence_change(|pair| -> io::Result<()> {
        let map = stored_map(&mut stored, store)?;
        let stamp = |route: &str| map.get(route).map(|r| r.created_at_unix);
        let deploy_order = match pair.earlier_rule.clone() {
            Some(w) => w,
            None => match (stamp(&pair.first), stamp(&pair.second)) {
                (Some(a), Some(b)) if a > b => pair.first.clone(),
                (Some(a), Some(b)) if b > a => pair.second.clone(),
                (Some(_), Some(_)) => "tie (deployed in the same second)".to_string(),
                _ => "unknown (a native verb has no deploy time)".to_string(),
            },
        };
        // The route-sorted manifest: the later route wins a tie of literal counts.
        let route_order = pair.earlier_rule.clone().unwrap_or_else(|| pair.second.clone());
        let flip = Flip { first: pair.first, second: pair.second, deploy_order, route_order, d8: pair.d8 };
        writeln!(out, "{}", flip.line())?;
        summary.flips += 1;
        Ok(())
    })?;

    // Orphan definitions: the guard's own scope is stored objects and, under a coupled binding
    // mode, definitions (D3).
    if guard == AncestryGuard::ObjectsAndDefinitions {
        let map = stored_map(&mut stored, store)?;
        let mut orphans = Vec::new();
        for (route, anchor, owner) in defs {
            let attrs = store.get_attrs(&anchor)?;
            if !anchor_owned_by(&attrs, &owner) {
                let anchor_owner = (!attrs.is_empty()).then(|| attrs.str_of("$owner").map(String::from));
                let bootstrap = anchor_owner.is_some()
                    && is_bootstrap_object(seeds, &anchor, &attrs)
                    && is_bootstrap_verb(seeds, map, &crate::registry::canonical_route(&route));
                orphans.push(Orphan { route, anchor, owner, anchor_owner, bootstrap });
            }
        }
        orphans.sort_by(|a, b| a.route.cmp(&b.route));
        for o in &orphans {
            writeln!(out, "{}", o.line())?;
            summary.orphans += usize::from(!o.bootstrap);
        }
    }

    writeln!(out, "{}", done_line(&summary))?;
    Ok(summary)
}

fn stored_map<'a>(
    slot: &'a mut Option<HashMap<String, DeploymentRecord>>,
    store: &dyn Store,
) -> io::Result<&'a HashMap<String, DeploymentRecord>> {
    if slot.is_none() {
        *slot = Some(deployed(store)?);
    }
    slot.as_ref().ok_or_else(|| io::Error::other("deployments unread"))
}

/// Is the stored verb at `route` exactly what the seed deploys there (see
/// [`SeedVerb::matches_record`](crate::seed::SeedVerb::matches_record))?
fn is_bootstrap_verb(seeds: &Seeds, stored: &HashMap<String, DeploymentRecord>, route: &str) -> bool {
    let (Some(verb), Some(rec)) = (seeds.verbs.get(route), stored.get(route)) else { return false };
    verb.matches_record(rec)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> Option<String> {
        Some(v.to_string())
    }

    #[test]
    fn the_class_follows_the_stamps_and_is_unknown_when_they_cannot_say() {
        let (early, late) = ("2026-10-01T00:00:00Z", "2026-10-01T00:00:05Z");
        assert_eq!(classify(Some(late), &[s(early), s(early)]), Class::After);
        assert_eq!(classify(Some(early), &[s(late)]), Class::Before);
        // The same second, a missing stamp on either side, a mix, and no descendant.
        assert_eq!(classify(Some(early), &[s(early)]), Class::Unknown);
        assert_eq!(classify(None, &[s(early)]), Class::Unknown);
        assert_eq!(classify(Some(late), &[s(early), None]), Class::Unknown);
        assert_eq!(classify(Some("2026-10-01T00:00:03Z"), &[s(early), s(late)]), Class::Unknown);
        assert_eq!(classify(Some(late), &[]), Class::Unknown);
    }

    #[test]
    fn only_a_fixed_width_utc_stamp_is_a_stamp() {
        let with = |at: &str| {
            let mut m = BTreeMap::new();
            m.insert("$provenance".to_string(), serde_json::Value::from(format!(r#"{{"created":{{"at":"{at}"}}}}"#)));
            m
        };
        assert_eq!(created_at(&with("2026-10-01T00:00:00Z")), s("2026-10-01T00:00:00Z"));
        assert_eq!(created_at(&with("2026-10-01 00:00:00")), None);
        assert_eq!(created_at(&with("not a time at all!")), None);
        assert_eq!(created_at(&BTreeMap::new()), None);
    }

    #[test]
    fn an_exempt_claim_is_listed_but_not_counted() {
        let claim = |exempt| Claim {
            ancestor: "a/b".into(),
            owner: s("ops"),
            class: Class::Unknown,
            descendants: 1,
            other_owners: 1,
            verbs: 0,
            exempt,
            mismatch: None,
            instances: 0,
        };
        assert!(claim(true).line().contains("exempt"));
        assert!(!claim(true).counted());
        assert!(claim(false).counted());
        assert!(!Summary::default().has_findings());
    }

    #[test]
    fn a_stored_string_cannot_forge_a_line() {
        let o = Orphan {
            route: "x\nancestry-audit: done (0 claimed ancestors, 0 precedence changes, 0 orphan definitions):v".into(),
            anchor: "x".into(),
            owner: "o\r\nforged".into(),
            anchor_owner: None,
            bootstrap: false,
        };
        let line = o.line();
        assert!(!line.contains('\n') && !line.contains('\r'), "{line:?}");
        assert!(line.starts_with("ancestry-audit: orphan definition"));
    }

    #[test]
    fn host_text_is_written_as_is_and_stored_routes_are_escaped() {
        let f = Flip {
            first: "a b/{id}:v".into(),
            second: "{id}/c:v".into(),
            deploy_order: "tie (deployed in the same second)".into(),
            route_order: "{id}/c:v".into(),
            d8: "a b/{id}:v".into(),
        };
        let l = f.line();
        assert!(l.contains("deploy-order tie (deployed in the same second)"), "{l}");
        assert!(!l.contains("a b/{id}:v"), "a stored route's space is escaped: {l}");
    }
}
