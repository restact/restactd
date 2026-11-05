//! restact_code consolidation, R3 (#1088): statuses of the egress/llm refusals that the table moves.

/// `llm` `complete` refused in a process-isolation worker is a fixed property of how the server is
/// configured, not a transient condition: 501, under the same code.
#[test]
fn typed_call_unavailable_under_isolation_is_501() {
    assert_eq!(
        crate::http_util::restact_status_for("typed-call-unavailable-under-isolation"),
        axum::http::StatusCode::NOT_IMPLEMENTED
    );
}

/// `secret-unresolvable` is a backend condition and keeps its 503.
#[test]
fn secret_unresolvable_stays_503() {
    assert_eq!(
        crate::http_util::restact_status_for("secret-unresolvable"),
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
}
