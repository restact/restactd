//! The read-only ancestry audit (restact#392, ADR-0118 D11, run by `restactd audit ancestry`).
//!
//! Three items over an opened store and the registry rebuilt from it:
//! 1. claimed ancestors: a stored object with a descendant another principal owns, judged by the
//!    guard's own rule ([`probe_row_is_foreign`]);
//! 2. precedence changes: same-level pattern pairs ADR-0118 D8 may resolve differently
//!    ([`Registry::precedence_changes`], also the boot line's count);
//! 3. orphan definitions: a definition whose anchor object is absent or owned by someone else
//!    (the guard's own predicate, [`anchor_owned_by`]).
//!
//! Nothing here writes. Every stored string is escaped with [`escape_field`] before it is printed.

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use crate::ancestry_guard::anchor_owned_by;
use crate::auth::Principal;
use crate::egress::escape_field;
use crate::policy::Subject;
use crate::provenance;
use crate::registry::{PrecedencePair, Registry};
use crate::store::{probe_row_is_foreign, Store};
use crate::wasm_exec::is_addressable_object_path;

/// Whether the ancestor was created after, before, or at an undetermined time relative to its
/// foreign descendants. Advisory: it rests on one-second wall-clock stamps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    After,
    Before,
    Unknown,
}

impl Class {
    fn as_str(self) -> &'static str {
        match self {
            Class::After => "after",
            Class::Before => "before",
            Class::Unknown => "unknown",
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
}

#[derive(Debug, Default)]
pub(crate) struct Report {
    pub claims: Vec<Claim>,
    pub flips: Vec<Flip>,
    pub orphans: Vec<Orphan>,
}

impl Report {
    /// Claims that count: an operator-owned ancestor is by design no squat.
    pub fn counted_claims(&self) -> usize {
        self.claims.iter().filter(|c| !c.exempt).count()
    }

    pub fn has_findings(&self) -> bool {
        self.counted_claims() > 0 || !self.flips.is_empty() || !self.orphans.is_empty()
    }

    /// The `ancestry-audit:` lines, ending with the done line.
    pub fn lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        for c in &self.claims {
            let a = escape_field(&c.ancestor);
            let owner = escape_field(c.owner.as_deref().unwrap_or("(none)"));
            let mut l = format!(
                "ancestry-audit: claimed ancestor {a} owner {owner} class {}: {} descendants, {} other owners",
                c.class.as_str(),
                c.descendants,
                c.other_owners
            );
            if c.verbs > 0 {
                l.push_str(&format!(", hosts {} verbs", c.verbs));
            }
            if c.exempt {
                l.push_str(", exempt (operator-owned, not counted)");
            } else {
                l.push_str(&format!("; remedy: POST /admin/reown on {a}"));
            }
            out.push(l);
        }
        for f in &self.flips {
            out.push(format!(
                "ancestry-audit: precedence {} vs {}: deploy-order {}, route-order {}, D8 {} (ADR-0118 D8: the leftmost literal wins)",
                escape_field(&f.first),
                escape_field(&f.second),
                escape_field(&f.deploy_order),
                escape_field(&f.route_order),
                escape_field(&f.d8)
            ));
        }
        for o in &self.orphans {
            let route = escape_field(&o.route);
            let anchor = escape_field(&o.anchor);
            let why = match &o.anchor_owner {
                None => "the anchor object is absent".to_string(),
                Some(a) => format!("the anchor is owned by {}", escape_field(a.as_deref().unwrap_or("(none)"))),
            };
            out.push(format!(
                "ancestry-audit: orphan definition {route} owner {}: {why}; remedy: POST /admin/reown on {anchor}, with subtree for a definition below it",
                escape_field(&o.owner)
            ));
        }
        out.push(format!(
            "ancestry-audit: done ({} claimed ancestors, {} precedence changes, {} orphan definitions)",
            self.counted_claims(),
            self.flips.len(),
            self.orphans.len()
        ));
        out
    }
}

/// `$provenance.created.at` as stored: a fixed-width UTC RFC 3339 stamp, which orders as text. Any
/// other shape is no stamp.
fn created_at(attrs: &BTreeMap<String, String>) -> Option<String> {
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
}

/// Run the three items. `operators` are the `RESTACT_ADMIN_REOWN` matchers (empty: none).
pub(crate) fn audit(store: &dyn Store, registry: &Registry, operators: &[Subject]) -> io::Result<Report> {
    let mut paths: Vec<String> = store.list_objects()?.into_iter().filter(|p| is_addressable_object_path(p)).collect();
    paths.sort();
    let mut rows: BTreeMap<&str, Row> = BTreeMap::new();
    for p in &paths {
        let attrs = store.get_attrs(p)?;
        rows.insert(p, Row { owner: attrs.get("$owner").cloned(), created: created_at(&attrs) });
    }

    // Claims: every stored ancestor of every object, judged by the guard's rule.
    #[derive(Default)]
    struct Acc {
        stamps: Vec<Option<String>>,
        owners: BTreeSet<Option<String>>,
    }
    let mut acc: BTreeMap<&str, Acc> = BTreeMap::new();
    for (path, row) in &rows {
        let mut end = 0;
        while let Some(i) = path[end..].find('/') {
            end += i;
            let ancestor = &path[..end];
            end += 1;
            let Some(a) = rows.get(ancestor) else { continue };
            if probe_row_is_foreign(row.owner.as_ref(), a.owner.as_deref()) {
                let e = acc.entry(ancestor).or_default();
                e.stamps.push(row.created.clone());
                e.owners.insert(row.owner.clone());
            }
        }
    }
    let defs = registry.all_definitions();
    let mut claims = Vec::new();
    for (ancestor, e) in acc {
        let row = &rows[ancestor];
        let exempt = row.owner.as_deref().is_some_and(|o| {
            let p = Principal { subject: Some(o.to_string()), ..Principal::default() };
            operators.iter().any(|s| s.matches(&p, ""))
        });
        claims.push(Claim {
            ancestor: ancestor.to_string(),
            owner: row.owner.clone(),
            class: classify(row.created.as_deref(), &e.stamps),
            descendants: e.stamps.len(),
            other_owners: e.owners.len(),
            verbs: defs.iter().filter(|(_, anchor, _)| anchor == ancestor).count(),
            exempt,
        });
    }

    // Precedence changes, with the deploy-order winner read from the stored records.
    let mut flips = Vec::new();
    for PrecedencePair { first, second, d8, earlier_rule } in registry.precedence_changes() {
        let stamp = |route: &str| -> io::Result<Option<u64>> { Ok(store.deployment(route)?.map(|r| r.created_at_unix)) };
        let deploy_order = match earlier_rule.clone() {
            Some(w) => w,
            None => match (stamp(&first)?, stamp(&second)?) {
                (Some(a), Some(b)) if a > b => first.clone(),
                (Some(a), Some(b)) if b > a => second.clone(),
                (Some(_), Some(_)) => "tie (deployed in the same second)".to_string(),
                _ => "unknown (a native verb has no deploy time)".to_string(),
            },
        };
        // The route-sorted manifest: the later route wins a tie of literal counts.
        let route_order = earlier_rule.unwrap_or_else(|| second.clone());
        flips.push(Flip { first, second, deploy_order, route_order, d8 });
    }

    // Orphan definitions.
    let mut orphans = Vec::new();
    for (route, anchor, owner) in defs {
        let attrs = store.get_attrs(&anchor)?;
        if !anchor_owned_by(&attrs, &owner) {
            let anchor_owner = (!attrs.is_empty()).then(|| attrs.get("$owner").cloned());
            orphans.push(Orphan { route, anchor, owner, anchor_owner });
        }
    }
    orphans.sort_by(|a, b| a.route.cmp(&b.route));

    Ok(Report { claims, flips, orphans })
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
            m.insert("$provenance".to_string(), format!(r#"{{"created":{{"at":"{at}"}}}}"#));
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
        };
        let r = Report { claims: vec![claim(true)], ..Report::default() };
        assert!(!r.has_findings());
        let lines = r.lines();
        assert!(lines[0].contains("exempt"), "{lines:?}");
        assert_eq!(lines.last().unwrap(), "ancestry-audit: done (0 claimed ancestors, 0 precedence changes, 0 orphan definitions)");
        let r = Report { claims: vec![claim(false)], ..Report::default() };
        assert!(r.has_findings());
    }

    #[test]
    fn a_stored_string_cannot_forge_a_line() {
        let r = Report {
            orphans: vec![Orphan {
                route: "x\nancestry-audit: done (0 claimed ancestors, 0 precedence changes, 0 orphan definitions):v".into(),
                anchor: "x".into(),
                owner: "o\r\nforged".into(),
                anchor_owner: None,
            }],
            ..Report::default()
        };
        let lines = r.lines();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines.iter().all(|l| !l.contains('\n') && !l.contains('\r')));
    }
}
