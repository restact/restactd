//! The object-listing endpoint (`GET /act`, ADR-0028) and its query refinement
//! (AIP-160 `filter=` + AIP-161 `readMask=`, ADR-0038).
//!
//! Enumerates the client-addressable objects that have stored data, filtered to
//! those the caller may read, or those its `$policy.list` names where one decides (ADR-0228): an entry the
//! caller may not open is its path alone. The object data plane (the noun itself) lives in
//! `data_plane.rs`; this is just the collection view over it.
//!
//! `filter=<key>=<value>` keeps only objects whose **readable** property `<key>`
//! equals `<value>` (a property the caller cannot read never matches, so the
//! filter is no information-leak oracle). `readMask=<a>,<b>` projects each
//! object's selected **readable** values into a `values` map. Both reuse the same
//! `object_get` per-property read ACL the data plane enforces, so projection can
//! never surface a value `GET /act/<obj>` would withhold (ADR-0038).
//!
//! `prefix=<P>` (feature `object-listing-prefix`, ADR-0028 L2) narrows the
//! listing to paths that begin with P. P is empty or ends in `/`; anything else, or a P
//! no listable path can begin with, is `400 invalid-input`. The page token is bound to P.

use super::*;

/// Default page size when the caller doesn't specify one.
pub(crate) const DEFAULT_PAGE_SIZE: usize = 1000;
/// Hard upper bound on a page, so one request can never force unbounded work
/// (review PERF-1): the listing does one `object_get` (a state-file read under
/// `FsStore`) per object, so an uncapped enumeration is an asymmetric-cost DoS.
pub(crate) const MAX_PAGE_SIZE: usize = 1000;

/// A parsed `filter=` query (ADR-0038). The minimal grammar is a single
/// `key=value` equality; richer boolean/relational filters are deferred (the ADR
/// records why). `None` value means the filter was malformed.
struct EqFilter {
    key: String,
    value: String,
}

impl EqFilter {
    /// Parse `key=value`. The value may itself contain `=` (paths do not, but be
    /// permissive — split on the FIRST `=` only). A missing `=` or empty key is a
    /// client error (`None` → the handler returns 400).
    fn parse(raw: &str) -> Option<EqFilter> {
        let (key, value) = raw.split_once('=')?;
        if key.is_empty() {
            return None;
        }
        Some(EqFilter { key: key.to_string(), value: value.to_string() })
    }
}

/// Why `prefix` is outside the listing grammar, or `None` when it is empty or ends in '/' and could
/// begin some addressable object path. The text never carries the value (attacker-controlled).
/// `GET /act` and a verb's `query` both refuse with it, so the two planes agree.
pub(crate) fn prefix_refusal(prefix: &str) -> Option<&'static str> {
    if prefix.is_empty() {
        return None;
    }
    if !prefix.ends_with('/') {
        return Some("prefix must be empty or end in '/'");
    }
    if prefix.contains('\0') || !crate::wasm_exec::has_addressable_shape(prefix.strip_suffix('/').unwrap_or(prefix)) {
        return Some("prefix cannot begin any object path (a leading '/', an empty segment, a '.' or '..' segment, a segment starting with '@', or U+0000)");
    }
    None
}

/// The problem for a page that could not be made, of this listing and of `GET /secrets`.
pub(crate) fn page_token_problem(e: crate::PageTokenError) -> Response {
    match e {
        crate::PageTokenError::Refused => problem(
            StatusCode::BAD_REQUEST,
            "invalid-input",
            "pageToken is not a token this server issued for this listing and caller".into(),
            "",
        ),
        e @ crate::PageTokenError::Unready(_) => {
            let busy = crate::wasm_exec::InvokeError::Busy { detail: e.to_string(), retry_after_secs: 1 };
            crate::http_util::invoke_error_to_problem("", busy)
        }
        // The scan stops at the request's own deadline, and answers as the timeout layer does.
        crate::PageTokenError::DeadlinePassed => crate::http_util::deadline_problem(),
        crate::PageTokenError::StoreUnavailable => problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "the object store could not be read (see the server log)".into(),
            "",
        ),
        e => problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string(), ""),
    }
}

/// `GET /act` — list the objects that have stored data and are readable by
/// `principal`, paginated (AIP-158). Response:
/// `{ "objects": [ { "path": <str>, "properties"?: <n>, "values"?: {…} }, … ], "nextPageToken"?: <str> }`,
/// sorted by path (`object_paths` is sorted). An optional `prefix` (a string that is empty or
/// ends in '/', matched code point by code point, bound into the page token) narrows the
/// candidates to the objects under it (feature `object-listing-prefix`).
///
/// An object is included only when `object_get` returns a **non-empty** readable
/// map for this caller — the same per-property read ACL the data plane enforces —
/// so the listing is a subset of what `GET /act/<obj>` would reveal (ADR-0028), unless a `list` decides for
/// it (ADR-0228). With `filter` (ADR-0038) an object is included
/// only when its readable value for the filter key equals the filter value; with
/// `readMask` each entry carries a `values` map projecting the requested keys
/// that are readable. `page_token` is an opaque, SEALED token this server issued for this
/// listing and caller (ADR-0071 A1, restact#380); an empty one is the first page, any
/// other that was not issued for exactly this listing is `400 invalid-input`. `nextPageToken`
/// is present **only** when at least one further matching readable object exists (never a
/// silent truncation).
#[allow(clippy::too_many_arguments)]
pub(crate) fn list_objects_op(
    state: &Arc<AppState>,
    principal: &Principal,
    page_size: Option<usize>,
    page_token: Option<&str>,
    filter: Option<&str>,
    read_mask: Option<&str>,
    prefix: Option<&str>,
    deadline: Option<std::time::Instant>,
) -> Response {
    let limit = page_size.unwrap_or(DEFAULT_PAGE_SIZE).clamp(1, MAX_PAGE_SIZE);

    // Parse the optional equality filter up front; a malformed filter is a 400
    // (AIP-160 / ADR-0038) rather than a silently-empty listing.
    let eq = match filter {
        Some(raw) => match EqFilter::parse(raw) {
            Some(f) => Some(f),
            None => {
                return problem(
                    StatusCode::BAD_REQUEST,
                    "invalid-filter",
                    format!("filter must be of the form key=value, got '{raw}'"),
                    "",
                );
            }
        },
        None => None,
    };
    // The optional path prefix (ADR-0028 L4, restact#456). The refusal text never carries
    // the value (attacker-controlled).
    let prefix = prefix.unwrap_or("");
    if let Some(why) = prefix_refusal(prefix) {
        return problem(StatusCode::BAD_REQUEST, "invalid-input", why.into(), "");
    }
    // The projection mask: a comma-separated set of property names (AIP-161).
    let mask: Option<Vec<String>> =
        read_mask.map(|m| m.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()).map(String::from).collect());

    // `GET /act` orders by PATH. The prefix, filter and paging work is the shared page loop behind
    // `list_page` (ADR-0028 listing ⊆ readable preserved there). An empty `pageToken` is the first
    // page (AIP-158).
    let token = page_token.filter(|t| !t.is_empty());
    let predicate = eq.as_ref().map(|f| (f.key.as_str(), f.value.as_str()));
    let asked: std::collections::BTreeSet<String> = mask.iter().flatten().cloned().collect();
    let (rows, next) = match state.exec.list_page(prefix, predicate, &asked, limit, token, principal, deadline) {
        Ok(r) => r,
        Err(e) => return page_token_problem(e),
    };

    let objects: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|mut o| {
            // An object the caller may list and not read: a count or a value would say something about it (ADR-0228).
            let Some(members) = o.members else { return serde_json::json!({ "path": o.path }) };
            let mut entry = serde_json::json!({ "path": o.path, "properties": members });
            // AIP-161 readMask: project the requested keys that are readable. Keys
            // outside the readable map (denied or absent) are simply omitted.
            if let Some(names) = &mask {
                let mut values = serde_json::Map::new();
                for name in names {
                    if let Some(v) = o.values.remove(name) {
                        values.insert(name.clone(), v);
                    }
                }
                entry["values"] = serde_json::Value::Object(values);
            }
            entry
        })
        .collect();

    let mut body = serde_json::json!({ "objects": objects });
    if let Some(t) = next {
        body["nextPageToken"] = serde_json::Value::String(t);
    }
    json_response(StatusCode::OK, body)
}
