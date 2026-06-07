//! The object-listing endpoint (`GET /v1`, ADR-0028).
//!
//! Enumerates the client-addressable objects that have stored data, filtered to
//! those the caller may read — so a listing never reveals a path that
//! `GET /v1/<obj>` would not. The object data plane (the noun itself) lives in
//! `data_plane.rs`; this is just the collection view over it.

use super::*;

/// Default page size when the caller doesn't specify one.
pub(crate) const DEFAULT_PAGE_SIZE: usize = 1000;
/// Hard upper bound on a page, so one request can never force unbounded work
/// (review PERF-1): the listing does one `object_get` (a state-file read under
/// `FsStore`) per object, so an uncapped enumeration is an asymmetric-cost DoS.
pub(crate) const MAX_PAGE_SIZE: usize = 1000;

/// `GET /v1` — list the objects that have stored data and are readable by
/// `principal`, paginated (AIP-158). Response:
/// `{ "objects": [ { "path": <str>, "properties": <n> }, … ], "nextPageToken"?: <str> }`,
/// sorted by path (`object_paths` is sorted).
///
/// An object is included only when `object_get` returns a **non-empty** readable
/// map for this caller — the same per-property read ACL the data plane enforces —
/// so the listing is a subset of what `GET /v1/<obj>` would reveal (ADR-0028 /
/// review: listing ⊆ readable). `page_token` resumes strictly *after* the path it
/// names; `nextPageToken` is the last path on a full page and is present **only**
/// when at least one further readable object exists (never a silent truncation).
pub(crate) fn list_objects_op(
    state: &Arc<AppState>,
    principal: &Principal,
    page_size: Option<usize>,
    page_token: Option<&str>,
) -> Response {
    let limit = page_size.unwrap_or(DEFAULT_PAGE_SIZE).clamp(1, MAX_PAGE_SIZE);
    let mut objects: Vec<serde_json::Value> = Vec::new();
    let mut next_token: Option<String> = None;
    for path in state.exec.object_paths() {
        // Paths are sorted; resume strictly after the caller's continuation token.
        if let Some(tok) = page_token {
            if path.as_str() <= tok {
                continue;
            }
        }
        let Some(readable) = state.exec.object_get(&path, principal) else {
            continue;
        };
        if readable.is_empty() {
            // An object with no readable properties. List it only to its OWNER —
            // this surfaces an auto-created (ADR-0030) or otherwise-empty object the
            // caller owns, while never revealing an object whose every property is
            // read-denied to a non-owner (preserving listing ⊆ readable). The owner
            // can always read their own object, so the invariant holds.
            let owned =
                state.exec.object_owner(&path).map(|o| o == principal.label()).unwrap_or(false);
            if !owned {
                continue;
            }
        }
        if objects.len() == limit {
            // A further readable object exists beyond this page → emit a
            // continuation token (the last path we included) rather than silently
            // dropping the rest (review: no silent caps).
            next_token = objects.last().and_then(|o| o["path"].as_str()).map(String::from);
            break;
        }
        objects.push(serde_json::json!({ "path": path, "properties": readable.len() }));
    }
    let mut body = serde_json::json!({ "objects": objects });
    if let Some(t) = next_token {
        body["nextPageToken"] = serde_json::Value::String(t);
    }
    json_response(StatusCode::OK, body)
}
