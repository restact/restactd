//! The locks a write or a delete takes besides its own (ADR-0209): on its governing anchor, or on a folder
//! whose delete would be refused for what it leaves below (ADR-0226), so that it and a `DELETE` of that
//! object run one after the other; and for a creation on its missing parents, so that it and a parent's
//! own creation do.

use super::anchor_delete::Handing;
use super::data::{DeleteChecked, FolderAbove};
use super::{ExecCtx, InvokeError};
use crate::auth::Principal;
use crate::telemetry::facade::TARGET_ANCESTRY;
use serde_json::Value;
use std::cell::Cell;

/// What a write that lost its anchor or a parent to another write answers. It names no object.
pub(super) const MOVED_DETAIL: &str = "the policy that governs this object changed while the write was in progress";

/// The deepest parent a creation locks by name. Every deeper one is held as the path's prefix of
/// this many segments, so one creation names at most 5 keys (ADR-0209).
const PARENT_LOCK_DEPTH: usize = 4;

/// `path`'s first [`PARENT_LOCK_DEPTH`] segments, when it has more.
fn fold_prefix(path: &str) -> Option<&str> {
    path.match_indices('/').nth(PARENT_LOCK_DEPTH - 1).map(|(end, _)| &path[..end])
}

fn marked(policy: Option<&Value>) -> bool {
    policy.and_then(Value::as_str).is_some_and(crate::store::object_policy_marked_inherit)
}

/// Whether a stored `$policy` leaves reading, or part of it, to what is above the object (ADR-0062).
pub(super) fn takes_from_above(policy: Option<&Value>) -> bool {
    // Only a policy that can hold the word is parsed; a JSON escape can spell it.
    let raw = policy.and_then(Value::as_str).filter(|raw| raw.contains("inherited") || raw.contains('\\'));
    raw.and_then(crate::store::parse_object_policy)
        .is_some_and(|r| r.to_policy().read.contains(&crate::policy::Subject::Inherited))
}

/// What one write or delete holds and needs, across the passes of [`with_governor_hold`].
pub(super) struct GovernorHold<'a> {
    exclusive: &'a [&'a str],
    /// `(object, anchor)` of each newly governed object the first pass found.
    seen: Vec<(String, String)>,
    /// The keys for the missing parents of its creations.
    parents: Vec<String>,
    /// The prefixes its deep marked creations take exclusively.
    prefixes: Vec<String>,
    /// The second pass, which holds every key in the three above.
    second: bool,
    rerun: bool,
}

impl GovernorHold<'_> {
    /// Ask before storing a write that creates `object` or makes it newly governed. `anchor` is its
    /// nearest marked anchor now, given when newly governed; `missing` the parents a creation found
    /// nothing stored at; `marked_birth` whether it creates the object with a marked `$policy`.
    /// `Ok(true)`: store it. `Ok(false)`: store nothing, the body runs again with these held. A second
    /// pass that needs a key it does not hold, or finds another anchor, or none, is a `409 conflict`.
    pub(super) fn admit(
        &mut self,
        object: &str,
        anchor: Option<&str>,
        missing: &[String],
        marked_birth: bool,
        principal: &Principal,
    ) -> Result<bool, InvokeError> {
        let parents: Vec<&str> = missing.iter().map(|p| fold_prefix(p).unwrap_or(p)).collect();
        // A marked object deeper than the fold meets the creations below it on its prefix.
        let prefix = fold_prefix(object).filter(|_| marked_birth);
        if !self.second {
            let mut held = true;
            if let Some(anchor) = anchor {
                self.seen.push((object.to_string(), anchor.to_string()));
                held = self.exclusive.contains(&anchor);
            }
            for &parent in &parents {
                held &= self.exclusive.contains(&parent);
                self.parents.push(parent.to_string());
            }
            if let Some(prefix) = prefix {
                held &= self.exclusive.contains(&prefix);
                self.prefixes.push(prefix.to_string());
            }
            self.rerun |= !held;
            return Ok(held);
        }
        let expected = self.seen.iter().find(|(o, _)| o == object).map(|(_, a)| a.as_str());
        let exclusive = |key: &str| self.exclusive.contains(&key) || self.prefixes.iter().any(|p| p == key);
        let held = |key: &str| {
            exclusive(key) || self.seen.iter().any(|(_, a)| a == key) || self.parents.iter().any(|p| p == key)
        };
        let anchor_held = match anchor {
            None => expected.is_none(),
            Some(a) => expected.is_none_or(|e| e == a) && held(a),
        };
        if anchor_held && parents.iter().all(|p| held(p)) && prefix.is_none_or(exclusive) {
            return Ok(true);
        }
        let who = crate::egress::escape_field(principal.label());
        tracing::warn!(
            target: TARGET_ANCESTRY,
            "governing anchor or parent changed: refused write of '{}' by {who} (was below '{}')",
            crate::egress::escape_field(object),
            crate::egress::escape_field(expected.or(anchor).unwrap_or("(none)"))
        );
        Err(InvokeError::Refused { code: "conflict".into(), detail: MOVED_DETAIL.into() })
    }
}

/// A locked body's result.
type Held = Result<(), InvokeError>;

/// Set by a locked body whose refusal is made after the locks are released. Only
/// [`ExecCtx::with_hidden_answer`] makes one.
pub(super) struct MetHidden(Cell<bool>);

impl MetHidden {
    /// What the body returns in that refusal's place. It is never answered: the flag it sets replaces it.
    pub(super) fn refuse(&self) -> InvokeError {
        self.0.set(true);
        InvokeError::NotFound
    }
}

/// One acquisition around a body: the keys it takes exclusively, then shared.
type Lock<'a> = dyn FnMut(&[&str], &[&str], &mut dyn FnMut() -> Held) -> Held + 'a;

/// Run `body` under `lock(exclusive, [], body)`. When `body` asked for a key it does not hold, run it
/// once more under one new acquisition that holds those too. An ordinary refusal is never run again.
pub(super) fn with_governor_hold(
    exclusive: &[&str],
    lock: &mut Lock<'_>,
    body: &mut dyn FnMut(&mut GovernorHold<'_>) -> Held,
) -> Held {
    let mut hold = GovernorHold {
        exclusive,
        seen: Vec::new(),
        parents: Vec::new(),
        prefixes: Vec::new(),
        second: false,
        rerun: false,
    };
    lock(exclusive, &[], &mut || body(&mut hold))?;
    if !hold.rerun {
        return Ok(());
    }
    let prefixes = hold.prefixes.clone();
    let taken: Vec<&str> = exclusive.iter().copied().chain(prefixes.iter().map(String::as_str)).collect();
    // A key wanted both ways is asked for once, exclusively.
    let others: Vec<String> =
        (hold.seen.iter().map(|(_, a)| a)).chain(&hold.parents).filter(|k| !prefixes.contains(k)).cloned().collect();
    let shared: Vec<&str> = others.iter().map(String::as_str).collect();
    hold.second = true;
    lock(&taken, &shared, &mut || body(&mut hold))
}

impl ExecCtx {
    /// [`with_governor_hold`] under the coordinator's locks.
    pub(super) fn with_governed_locks(
        &self,
        exclusive: &[&str],
        body: &mut dyn FnMut(&mut GovernorHold<'_>) -> Held,
    ) -> Held {
        with_governor_hold(
            exclusive,
            &mut |exclusive, shared, locked| self.coordinator.with_locks_shared(exclusive, shared, locked),
            body,
        )
    }

    /// [`Self::with_governed_locks`] on `path`. Where `body` called [`MetHidden::refuse`], `answer` makes the
    /// refusal once the locked call has returned.
    pub(super) fn with_hidden_answer(
        &self,
        path: &str,
        answer: &dyn Fn() -> InvokeError,
        body: &mut dyn FnMut(&mut GovernorHold<'_>, &MetHidden) -> Held,
    ) -> Held {
        let met = MetHidden(Cell::new(false));
        let held = self.with_governed_locks(&[path], &mut |hold| body(hold, &met));
        if met.0.get() {
            return Err(answer());
        }
        held
    }

    /// Whether a write that takes an object's `$policy` from `before` to `after` puts it newly under
    /// an anchor above: created or left with no policy of its own, or with a `read` list that now takes the
    /// readers from above, or no longer a marked anchor, whose descendants then pass to the one above.
    pub(super) fn newly_governed(&self, created: bool, before: Option<&Value>, after: Option<&Value>) -> bool {
        self.policy_inheritance
            && match after {
                None => created || before.is_some(),
                Some(_) => {
                    (marked(before) && !marked(after))
                        || (takes_from_above(after) && (created || (before.is_some() && !takes_from_above(before))))
                }
            }
    }

    /// Whether this write creates an object with a marked `$policy`, on a host where the creations
    /// below it must wait for it (ADR-0209).
    pub(super) fn marked_birth(&self, created: bool, policy: Option<&Value>) -> bool {
        created && self.policy_inheritance && self.ancestry_guard.is_on() && marked(policy)
    }

    /// The folder above `object` whose delete would be refused (ADR-0226 D5) for what a write leaves there with no
    /// `$policy`, so the write holds it too. `open`: everyone would read and list `object` with nothing above it, or the
    /// write took its `$policy`, which passes what lies below it, whoever owns that, to the folder.
    pub(super) fn exposing_folder(&self, object: &str, open: bool) -> Result<Option<String>, InvokeError> {
        let above = |path: &str| self.folder_above(path, None).map_err(|e| self.anchor_walk_refusal(object, &e));
        let FolderAbove::Folder { path, record, .. } = above(object)? else { return Ok(None) };
        let handing = Handing::of(&record);
        if handing.admits_all() {
            return Ok(None);
        }
        Ok(match above(&path)? {
            FolderAbove::Anchor => None,
            // A folder that cannot be judged may hand down.
            FolderAbove::Folder { hands: Err(_), .. } => Some(path),
            FolderAbove::Folder { hands: Ok(above), .. } if handing.passes_to(above) => Some(path),
            FolderAbove::Folder { .. } | FolderAbove::Nothing => (handing.opens() && open).then_some(path),
        })
    }

    /// Hold, for a delete that takes a stored `$policy` away, the folder a write that removes one holds: two
    /// deletes that give new readers only together then run one after the other. `false` as for
    /// [`GovernorHold::admit`].
    pub(super) fn admit_delete(
        &self,
        hold: &mut GovernorHold<'_>,
        object: &str,
        checked: &DeleteChecked,
        principal: &Principal,
    ) -> Result<bool, InvokeError> {
        if !checked.stores_policy() {
            return Ok(true);
        }
        let governor = self.exposing_folder(object, true)?;
        hold.admit(object, governor.as_deref(), &[], false, principal)
    }

    /// The path of `object_path`'s nearest marked anchor, a failed walk refused as at the gate.
    pub(super) fn marked_anchor_path(&self, object_path: &str) -> Result<Option<String>, InvokeError> {
        let found = self.nearest_marked_anchor(object_path).map_err(|e| self.anchor_walk_refusal(object_path, &e))?;
        Ok(found.map(|(path, _)| path))
    }
}
