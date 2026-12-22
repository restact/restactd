//! The lock a write takes on its governing anchor, so that the write and a `DELETE` of that anchor
//! run one after the other (ADR-0209).

use super::{ExecCtx, InvokeError};
use crate::auth::Principal;
use crate::telemetry::facade::TARGET_ANCESTRY;
use serde_json::Value;

/// What a write that lost the anchor answers. It names no object.
pub(super) const MOVED_DETAIL: &str = "the policy that governs this object changed while the write was in progress";

/// What one write holds and needs, across the passes of [`with_governor_hold`].
pub(super) struct GovernorHold<'a> {
    exclusive: &'a [&'a str],
    /// `(object, anchor)` of each newly governed object the first pass found.
    seen: Vec<(String, String)>,
    /// The second pass, which holds every anchor in `seen`.
    second: bool,
    rerun: bool,
}

impl GovernorHold<'_> {
    /// Ask before storing a write that makes `object` newly governed, `anchor` being its nearest
    /// marked anchor now. `Ok(true)`: store it. `Ok(false)`: store nothing, the body runs again with
    /// the anchor held. A second pass that finds another anchor, or none, is a `409 conflict`.
    pub(super) fn admit(
        &mut self,
        object: &str,
        anchor: Option<&str>,
        principal: &Principal,
    ) -> Result<bool, InvokeError> {
        if !self.second {
            let Some(anchor) = anchor else { return Ok(true) };
            self.seen.push((object.to_string(), anchor.to_string()));
            let held = self.exclusive.contains(&anchor);
            self.rerun |= !held;
            return Ok(held);
        }
        let expected = self.seen.iter().find(|(o, _)| o == object).map(|(_, a)| a.as_str());
        let held = |a: &str| self.exclusive.contains(&a) || self.seen.iter().any(|(_, s)| s == a);
        match anchor {
            None if expected.is_none() => Ok(true),
            Some(a) if expected.is_none_or(|e| e == a) && held(a) => Ok(true),
            _ => {
                let who = crate::egress::escape_field(principal.label());
                tracing::warn!(
                    target: TARGET_ANCESTRY,
                    "governing anchor changed: refused write of '{}' by {who} (was below '{}')",
                    crate::egress::escape_field(object),
                    crate::egress::escape_field(expected.or(anchor).unwrap_or_default())
                );
                Err(InvokeError::Refused { code: "conflict".into(), detail: MOVED_DETAIL.into() })
            }
        }
    }
}

/// A locked body's result.
type Held = Result<(), InvokeError>;

/// One acquisition around a body: the write's own keys, and the shared ones it is given.
type Lock<'a> = dyn FnMut(&[&str], &mut dyn FnMut() -> Held) -> Held + 'a;

/// Run `body` under `lock(shared, body)`, which also holds the `exclusive` keys. When `body` asked
/// for an anchor it does not hold, run it once more under one new acquisition that holds the anchor
/// too. An ordinary refusal is never run again.
pub(super) fn with_governor_hold(
    exclusive: &[&str],
    lock: &mut Lock<'_>,
    body: &mut dyn FnMut(&mut GovernorHold<'_>) -> Held,
) -> Held {
    let mut hold = GovernorHold { exclusive, seen: Vec::new(), second: false, rerun: false };
    lock(&[], &mut || body(&mut hold))?;
    if !hold.rerun {
        return Ok(());
    }
    let anchors: Vec<String> = hold.seen.iter().map(|(_, a)| a.clone()).collect();
    let shared: Vec<&str> = anchors.iter().map(String::as_str).collect();
    hold.second = true;
    lock(&shared, &mut || body(&mut hold))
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
            &mut |shared, locked| self.coordinator.with_locks_shared(exclusive, shared, locked),
            body,
        )
    }

    /// Whether a write that takes an object's `$policy` from `before` to `after` puts it newly under
    /// an anchor above: created or left with no policy of its own, or no longer a marked anchor,
    /// whose descendants then pass to the one above.
    pub(super) fn newly_governed(&self, created: bool, before: Option<&Value>, after: Option<&Value>) -> bool {
        let marked =
            |p: Option<&Value>| p.and_then(Value::as_str).is_some_and(crate::store::object_policy_marked_inherit);
        self.policy_inheritance
            && match after {
                None => created || before.is_some(),
                Some(_) => marked(before) && !marked(after),
            }
    }

    /// The path of `object_path`'s nearest marked anchor, a failed walk refused as at the gate.
    pub(super) fn marked_anchor_path(&self, object_path: &str) -> Result<Option<String>, InvokeError> {
        let found = self.nearest_marked_anchor(object_path).map_err(|e| self.anchor_walk_refusal(object_path, &e))?;
        Ok(found.map(|(path, _)| path))
    }
}
