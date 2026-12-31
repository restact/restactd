//! The ancestor-creation guard's shared vocabulary (restact#292): the switch, the origin of a
//! creating write, the operator-exemption signal and the one refusal text. The decision
//! itself is `ExecCtx::guard_creation` (`wasm_exec/ancestry.rs`).

use crate::store::AttrsExt;
use axum::http::HeaderMap;

use crate::app_state::AppState;
use crate::auth::Principal;

/// The `restact_code` of every refusal.
pub(crate) const CLAIM_CODE: &str = "ancestor-claim";

/// The request header a direct operator request carries to be exempt, and its only value.
pub(crate) const SIGNAL_HEADER: &str = "x-restact-operator-exempt";
pub(crate) const SIGNAL_VALUE: &str = "ancestor-claim";

/// Whether the guard applies, and whether it also counts verb definitions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AncestryGuard {
    #[default]
    Off,
    /// Stored objects only (binding `implicit`).
    Objects,
    /// Stored objects and non-native definitions (a coupled binding mode).
    ObjectsAndDefinitions,
}

impl AncestryGuard {
    /// On wherever authentication is configured, since an ancestor's `$policy` can hand reading down in every
    /// mode (ADR-0226); definitions are counted under a coupled mode.
    pub fn from_config(auth_configured: bool, coupled: bool) -> AncestryGuard {
        if !auth_configured {
            AncestryGuard::Off
        } else if coupled {
            AncestryGuard::ObjectsAndDefinitions
        } else {
            AncestryGuard::Objects
        }
    }

    pub fn is_on(self) -> bool {
        self != AncestryGuard::Off
    }

    /// The value a parent hands its isolation workers.
    pub(crate) fn as_env(self) -> &'static str {
        match self {
            AncestryGuard::Off => "off",
            AncestryGuard::Objects => "objects",
            AncestryGuard::ObjectsAndDefinitions => "coupled",
        }
    }

    /// The worker's side, the only place the variable is read. A worker the parent did not hand a
    /// value is a broken spawn, and it refuses to start; an unrecognised value fails closed (the
    /// strictest).
    pub(crate) fn for_worker(v: Option<&str>) -> Result<AncestryGuard, String> {
        match v {
            None => Err("worker refused to start: RESTACT_ANCESTRY_GUARD is not set (the parent hands it to every isolation worker)".to_string()),
            Some("off") => Ok(AncestryGuard::Off),
            Some("objects") => Ok(AncestryGuard::Objects),
            Some(_) => Ok(AncestryGuard::ObjectsAndDefinitions),
        }
    }
}

/// Where a creating write comes from. The operator exemption exists only on a direct request:
/// a verb frame carries none, and nothing derives one for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreateOrigin {
    /// The server's own write for a request (a data-plane write or a deploy).
    /// `operator_exempt` is decided once, at the edge, by [`operator_origin`]; `signal_absent`
    /// records that the caller is an operator but sent no signal, for the operator log.
    Request { operator_exempt: bool, signal_absent: bool },
    /// Any write made by a verb or hook, wasm, script or native.
    VerbFrame,
    /// Startup seeding alone: a seeded object, or the one made for a seeded verb. The creation list is not asked
    /// (ADR-0085 D8); everything else judges it as [`CreateOrigin::REQUEST`]. `mark` puts `$seeded` on the record, or
    /// takes it off (ADR-0193).
    Seed { mark: bool },
}

impl CreateOrigin {
    /// A request write with no exemption: embedders among them.
    pub const REQUEST: CreateOrigin = CreateOrigin::Request { operator_exempt: false, signal_absent: false };

    /// Startup seeding on this server: without authentication every caller is the anonymous owner, so nothing is marked.
    pub(crate) fn seed(state: &AppState) -> CreateOrigin {
        CreateOrigin::Seed { mark: state.auth_configured() }
    }
}

/// The origin of a direct request's creating writes: exempt when the caller is one of the
/// `RESTACT_ADMIN_REOWN` subjects, is neither sub-scoped nor under delegation, and the request
/// carries the signal.
pub(crate) fn operator_origin(
    state: &AppState,
    headers: &HeaderMap,
    principal: &Principal,
    delegated: bool,
) -> CreateOrigin {
    let Some(subs) = state.reown_policy.as_ref() else { return CreateOrigin::REQUEST };
    if !subs.iter().any(|s| s.matches(principal, "")) || principal.sub_scope.is_some() || delegated {
        return CreateOrigin::REQUEST;
    }
    let signalled = headers.get(SIGNAL_HEADER).and_then(|v| v.to_str().ok()) == Some(SIGNAL_VALUE);
    CreateOrigin::Request { operator_exempt: signalled, signal_absent: !signalled }
}

/// Whether an anchor object's stored attributes name `def_owner` as its owner. An absent object has
/// none. The guard's orphan test and the ancestry audit (ADR-0118 D11) share it.
pub(crate) fn anchor_owned_by(attrs: &crate::store::Attrs, def_owner: &str) -> bool {
    attrs.str_of("$owner") == Some(def_owner)
}

/// The one detail text of every refusal; `x` is escaped for a single line.
pub(crate) fn claim_detail(x: &str) -> String {
    let x = crate::egress::escape_for_audit(x);
    format!(
        "cannot create '{x}': objects or verb definitions at or below it might belong to another \
         principal, and an object cannot be created above anything another principal owns. This is not \
         retryable: resubmitting the request unchanged will not succeed. Create the object at a different \
         path, or ask the host operator to create '{x}'."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_is_auth_and_definitions_are_counted_under_coupled() {
        for auth in [false, true] {
            for coupled in [false, true] {
                let g = AncestryGuard::from_config(auth, coupled);
                assert_eq!(g.is_on(), auth, "auth={auth} coupled={coupled}");
                assert_eq!(g == AncestryGuard::ObjectsAndDefinitions, auth && coupled);
            }
        }
    }

    #[test]
    fn the_worker_value_round_trips_and_fails_closed() {
        for g in [AncestryGuard::Off, AncestryGuard::Objects, AncestryGuard::ObjectsAndDefinitions] {
            assert_eq!(AncestryGuard::for_worker(Some(g.as_env())), Ok(g));
        }
        assert!(AncestryGuard::for_worker(None).is_err(), "a worker without the value refuses to start");
        assert_eq!(AncestryGuard::for_worker(Some("garbage")), Ok(AncestryGuard::ObjectsAndDefinitions));
    }
}
