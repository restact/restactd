//! The ancestor-creation guard's shared vocabulary (restact#292): the switch, the origin of a
//! creating write, the operator header and the one refusal text. The decision
//! itself is `ExecCtx::guard_creation` (`wasm_exec/ancestry.rs`).

use crate::store::AttrsExt;
use axum::http::HeaderMap;

use crate::app_state::AppState;
use crate::auth::Principal;

/// The `restact_code` of every refusal.
pub(crate) const CLAIM_CODE: &str = "ancestor-claim";

/// The header of an operator's own request, a comma-separated list (ADR-0118), and its entry that exempts from this
/// guard.
pub(crate) const SIGNAL_HEADER: &str = "x-restact-operator-exempt";
pub(crate) const SIGNAL_VALUE: &str = "ancestor-claim";
const RUN_ACCESSOR: &str = "run-accessor";
const SKIP_ACCESSOR: &str = "skip-accessor";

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

/// Whether a request is an operator's own: one of the `RESTACT_ADMIN_REOWN` subjects, neither sub-scoped nor under
/// delegation.
pub(crate) fn is_operator_request(state: &AppState, principal: &Principal, delegated: bool) -> bool {
    state.reown_policy.as_ref().is_some_and(|subs| subs.iter().any(|s| s.matches(principal, "")))
        && principal.sub_scope.is_none()
        && !delegated
}

/// Whether any field line of the operator header lists `entry`. Entries nobody asks for are ignored.
fn signalled(headers: &HeaderMap, entry: &str) -> bool {
    headers
        .get_all(SIGNAL_HEADER)
        .iter()
        .flat_map(|line| line.as_bytes().split(|b| *b == b','))
        .any(|e| e.trim_ascii() == entry.as_bytes())
}

/// What the operator header says about accessor dispatch (ADR-0031).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AccessorChoice {
    None,
    Run,
    Skip,
    Both,
}

impl AccessorChoice {
    pub(crate) fn from_headers(headers: &HeaderMap) -> AccessorChoice {
        match (signalled(headers, RUN_ACCESSOR), signalled(headers, SKIP_ACCESSOR)) {
            (false, false) => AccessorChoice::None,
            (true, false) => AccessorChoice::Run,
            (false, true) => AccessorChoice::Skip,
            (true, true) => AccessorChoice::Both,
        }
    }

    /// The header entries the choice stands for.
    pub(crate) fn entries(self) -> &'static str {
        match self {
            AccessorChoice::None => "",
            AccessorChoice::Run => RUN_ACCESSOR,
            AccessorChoice::Skip => SKIP_ACCESSOR,
            AccessorChoice::Both => "run-accessor, skip-accessor",
        }
    }
}

/// The origin of a direct request's creating writes: exempt when an operator's own request carries the signal.
pub(crate) fn operator_origin(
    state: &AppState,
    headers: &HeaderMap,
    principal: &Principal,
    delegated: bool,
) -> CreateOrigin {
    if !is_operator_request(state, principal, delegated) {
        return CreateOrigin::REQUEST;
    }
    let exempt = signalled(headers, SIGNAL_VALUE);
    CreateOrigin::Request { operator_exempt: exempt, signal_absent: !exempt }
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
