//! restact#1026: a per-principal cap on concurrent wasm invocations.
//!
//! STUB (test-first): every function admits and every parser returns "disabled", so the
//! cells in this module and in `principal_inflight_http_tests.rs` fail on behaviour. The
//! implementer replaces the bodies (keeping the signatures) and wires the call sites.
use crate::app_state::AppState;
use crate::auth::Principal;
use axum::response::Response;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Live per-principal counts plus the two caps. `None` = that bucket is not capped.
pub(crate) struct PrincipalInflight {
    #[allow(dead_code)]
    cap: Option<u32>,
    #[allow(dead_code)]
    anon_cap: Option<u32>,
    #[allow(dead_code)]
    map: Mutex<HashMap<String, u32>>,
}

/// RAII slot: decrements on drop and removes the entry at zero.
pub(crate) struct Slot {
    _private: (),
}

impl PrincipalInflight {
    /// `cap`: authenticated principals (`RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL`);
    /// `anon_cap`: the shared anonymous bucket, applied only when auth is configured
    /// (`RESTACT_MAX_WASM_INFLIGHT_ANONYMOUS`).
    pub(crate) fn new(cap: Option<u32>, anon_cap: Option<u32>) -> Self {
        Self { cap, anon_cap, map: Mutex::new(HashMap::new()) }
    }

    /// Synchronous try-acquire. `Ok(None)` = exempt or disabled. `Err` = the 429 `quota`
    /// response (`Retry-After: 1`). Never waits.
    pub(crate) fn try_acquire(
        self: &Arc<Self>,
        _state: &AppState,
        _principal: &Principal,
    ) -> Result<Option<Slot>, Response> {
        Ok(None)
    }

    /// Number of keys currently holding a slot (the map must hold only live principals).
    pub(crate) fn live_keys(&self) -> usize {
        0
    }
}

/// Parse `RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL`. `global` is `RESTACT_MAX_WASM_INFLIGHT`
/// (0 = unbounded, treated as the 256 default). Unset: max(1, global/4). `0`/`off`: `Ok(None)`.
/// Anything else not a whole number >= 1: `Err` naming the variable.
pub(crate) fn parse_per_principal(_raw: Option<&str>, _global: usize) -> Result<Option<u32>, String> {
    Ok(None)
}

/// Parse `RESTACT_MAX_WASM_INFLIGHT_ANONYMOUS`. Unset: max(1, global/2). Otherwise as above.
pub(crate) fn parse_anonymous(_raw: Option<&str>, _global: usize) -> Result<Option<u32>, String> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_tests::{fresh_state, mk_state};
    use crate::store::MemStore;
    use crate::wasm_exec::WasmtimeExecutor;
    use axum::http::StatusCode;

    fn p(sub: &str) -> Principal {
        Principal { subject: Some(sub.to_string()), ..Principal::default() }
    }

    /// An HS256-configured state (auth on): anonymous callers are "anonymous under auth".
    fn authed() -> Arc<AppState> {
        let exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("exec");
        mk_state(Arc::new(exec), Some(b"pi-secret".to_vec()), Default::default())
    }

    fn pi(cap: Option<u32>, anon: Option<u32>) -> Arc<PrincipalInflight> {
        Arc::new(PrincipalInflight::new(cap, anon))
    }

    fn take(pi: &Arc<PrincipalInflight>, st: &AppState, who: &Principal) -> Slot {
        pi.try_acquire(st, who).expect("admitted").expect("a capped principal gets a slot")
    }

    #[test]
    fn admits_up_to_the_cap_then_refuses() {
        let st = authed();
        let pi = pi(Some(2), Some(2));
        let _a = take(&pi, &st, &p("alice"));
        let _b = take(&pi, &st, &p("alice"));
        let refused = pi.try_acquire(&st, &p("alice")).err().expect("third is refused");
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(refused.headers().get("retry-after").map(|v| v.as_bytes()), Some(&b"1"[..]));
    }

    #[test]
    fn refusal_is_a_quota_problem() {
        let st = authed();
        let pi = pi(Some(1), Some(1));
        let _a = take(&pi, &st, &p("alice"));
        let refused = pi.try_acquire(&st, &p("alice")).err().expect("refused");
        let body = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(axum::body::to_bytes(refused.into_body(), usize::MAX))
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["restact_code"], "quota", "{v}");
        assert_eq!(v["status"], 429);
    }

    #[test]
    fn drop_releases_the_slot() {
        let st = authed();
        let pi = pi(Some(1), Some(1));
        let a = take(&pi, &st, &p("alice"));
        assert!(pi.try_acquire(&st, &p("alice")).is_err(), "at the cap");
        drop(a);
        let _again = take(&pi, &st, &p("alice"));
    }

    #[test]
    fn the_map_holds_only_live_principals() {
        let st = authed();
        let pi = pi(Some(2), Some(2));
        assert_eq!(pi.live_keys(), 0);
        let a = take(&pi, &st, &p("alice"));
        let a2 = take(&pi, &st, &p("alice"));
        let b = take(&pi, &st, &p("bob"));
        assert_eq!(pi.live_keys(), 2, "one key per principal holding a slot");
        drop(a);
        assert_eq!(pi.live_keys(), 2, "alice still holds one");
        drop(a2);
        assert_eq!(pi.live_keys(), 1, "alice's entry is removed at zero");
        drop(b);
        assert_eq!(pi.live_keys(), 0, "no idle entries remain");
    }

    #[test]
    fn principals_are_independent() {
        let st = authed();
        let pi = pi(Some(1), Some(1));
        let _a = take(&pi, &st, &p("alice"));
        assert!(pi.try_acquire(&st, &p("alice")).is_err());
        let _b = take(&pi, &st, &p("bob"));
    }

    #[test]
    fn disabled_never_refuses() {
        let st = authed();
        let pi = pi(None, None);
        for _ in 0..1000 {
            assert!(pi.try_acquire(&st, &p("alice")).expect("never refused").is_none(), "disabled -> no slot");
            assert!(pi.try_acquire(&st, &Principal::anonymous()).expect("never refused").is_none());
        }
    }

    #[test]
    fn anonymous_under_auth_uses_its_own_cap() {
        let st = authed();
        // Authenticated cap 1, anonymous cap 3: the two are independent.
        let pi = pi(Some(1), Some(3));
        let anon = Principal::anonymous();
        let _s: Vec<Slot> = (0..3).map(|_| take(&pi, &st, &anon)).collect();
        assert!(pi.try_acquire(&st, &anon).is_err(), "the fourth anonymous call is refused");
        // The anonymous bucket does not consume alice's slot, nor the reverse.
        let _a = take(&pi, &st, &p("alice"));
        assert!(pi.try_acquire(&st, &p("alice")).is_err());
    }

    #[test]
    fn anonymous_cap_disabled_while_per_principal_is_on() {
        let st = authed();
        let pi = pi(Some(1), None);
        for _ in 0..50 {
            assert!(pi.try_acquire(&st, &Principal::anonymous()).expect("admitted").is_none());
        }
        let _a = take(&pi, &st, &p("alice"));
        assert!(pi.try_acquire(&st, &p("alice")).is_err());
    }

    #[test]
    fn anonymous_on_an_open_host_is_never_capped() {
        // `fresh_state` has no auth configured: everyone is anonymous.
        let st = fresh_state();
        let pi = pi(Some(1), Some(1));
        for _ in 0..50 {
            assert!(
                pi.try_acquire(&st, &Principal::anonymous()).expect("never refused on an open host").is_none(),
                "an open host exempts anonymous callers (no slot taken)"
            );
        }
        assert_eq!(pi.live_keys(), 0);
    }

    // ---- config parsing ----

    #[test]
    fn per_principal_default_is_a_quarter_of_the_global_cap() {
        assert_eq!(parse_per_principal(None, 256), Ok(Some(64)));
        assert_eq!(parse_per_principal(None, 100), Ok(Some(25)));
        // global 0 (unbounded) falls back to the 256 default.
        assert_eq!(parse_per_principal(None, 0), Ok(Some(64)));
    }

    #[test]
    fn anonymous_default_is_half_the_global_cap() {
        assert_eq!(parse_anonymous(None, 256), Ok(Some(128)));
        assert_eq!(parse_anonymous(None, 100), Ok(Some(50)));
        assert_eq!(parse_anonymous(None, 0), Ok(Some(128)));
    }

    #[test]
    fn defaults_floor_at_one_when_the_global_cap_is_small() {
        for g in [1usize, 2, 3] {
            assert_eq!(parse_per_principal(None, g), Ok(Some(1)), "per-principal, global={g}");
        }
        assert_eq!(parse_anonymous(None, 1), Ok(Some(1)));
        assert_eq!(parse_anonymous(None, 2), Ok(Some(1)));
        assert_eq!(parse_anonymous(None, 3), Ok(Some(1)));
        assert_eq!(parse_anonymous(None, 4), Ok(Some(2)));
    }

    #[test]
    fn explicit_numbers_are_taken_as_given() {
        assert_eq!(parse_per_principal(Some("7"), 256), Ok(Some(7)));
        assert_eq!(parse_per_principal(Some(" 7 "), 256), Ok(Some(7)));
        assert_eq!(parse_anonymous(Some("9"), 256), Ok(Some(9)));
        assert_eq!(parse_per_principal(Some("4294967295"), 256), Ok(Some(u32::MAX)));
    }

    #[test]
    fn zero_and_off_disable_each_cap() {
        for raw in ["0", "off"] {
            assert_eq!(parse_per_principal(Some(raw), 256), Ok(None), "per-principal {raw}");
            assert_eq!(parse_anonymous(Some(raw), 256), Ok(None), "anonymous {raw}");
        }
    }

    #[test]
    fn junk_is_an_error_naming_the_variable() {
        for raw in ["", "  ", "-1", "x", "1.5", "+3", "1e2", "4294967296", "OFF "] {
            let e = parse_per_principal(Some(raw), 256).expect_err(raw);
            assert!(e.contains("RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL"), "{raw:?}: {e}");
            let e = parse_anonymous(Some(raw), 256).expect_err(raw);
            assert!(e.contains("RESTACT_MAX_WASM_INFLIGHT_ANONYMOUS"), "{raw:?}: {e}");
        }
    }
}
