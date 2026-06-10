//! The object-listing endpoint (`GET /v1`, ADR-0028) and its query refinement
//! (AIP-160 `filter=` + AIP-161 `read_mask=`, ADR-0029).
//!
//! Enumerates the client-addressable objects that have stored data, filtered to
//! those the caller may read — so a listing never reveals a path that
//! `GET /v1/<obj>` would not. The object data plane (the noun itself) lives in
//! `data_plane.rs`; this is just the collection view over it.
//!
//! `filter=<key>=<value>` keeps only objects whose **readable** property `<key>`
//! equals `<value>` (a property the caller cannot read never matches, so the
//! filter is no information-leak oracle). `read_mask=<a>,<b>` projects each
//! object's selected **readable** values into a `values` map. Both reuse the same
//! `object_get` per-property read ACL the data plane enforces, so projection can
//! never surface a value `GET /v1/<obj>` would withhold (ADR-0029).

use super::*;

/// Default page size when the caller doesn't specify one.
pub(crate) const DEFAULT_PAGE_SIZE: usize = 1000;
/// Hard upper bound on a page, so one request can never force unbounded work
/// (review PERF-1): the listing does one `object_get` (a state-file read under
/// `FsStore`) per object, so an uncapped enumeration is an asymmetric-cost DoS.
pub(crate) const MAX_PAGE_SIZE: usize = 1000;

/// A parsed `filter=` query (ADR-0029). The minimal grammar is a single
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

/// `GET /v1` — list the objects that have stored data and are readable by
/// `principal`, paginated (AIP-158). Response:
/// `{ "objects": [ { "path": <str>, "properties": <n>, "values"?: {…} }, … ], "nextPageToken"?: <str> }`,
/// sorted by path (`object_paths` is sorted).
///
/// An object is included only when `object_get` returns a **non-empty** readable
/// map for this caller — the same per-property read ACL the data plane enforces —
/// so the listing is a subset of what `GET /v1/<obj>` would reveal (ADR-0028 /
/// review: listing ⊆ readable). With `filter` (ADR-0029) an object is included
/// only when its readable value for the filter key equals the filter value; with
/// `read_mask` each entry carries a `values` map projecting the requested keys
/// that are readable. `page_token` resumes strictly *after* the path it names;
/// `nextPageToken` is the last path on a full page and is present **only** when at
/// least one further matching readable object exists (never a silent truncation).
pub(crate) fn list_objects_op(
    state: &Arc<AppState>,
    principal: &Principal,
    page_size: Option<usize>,
    page_token: Option<&str>,
    filter: Option<&str>,
    read_mask: Option<&str>,
) -> Response {
    let limit = page_size.unwrap_or(DEFAULT_PAGE_SIZE).clamp(1, MAX_PAGE_SIZE);

    // Parse the optional equality filter up front; a malformed filter is a 400
    // (AIP-160 / ADR-0029) rather than a silently-empty listing.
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
    // The projection mask: a comma-separated set of property names (AIP-161).
    let mask: Option<Vec<String>> = read_mask.map(|m| {
        m.split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect()
    });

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
        // AIP-160 filter: keep only objects whose READABLE filter-key value
        // matches. A property the caller cannot read is absent from `readable`,
        // so it never matches — the filter reveals nothing GET would not.
        if let Some(f) = &eq {
            if readable.get(&f.key).map(String::as_str) != Some(f.value.as_str()) {
                continue;
            }
        }
        if objects.len() == limit {
            // A further matching readable object exists beyond this page → emit a
            // continuation token (the last path we included) rather than silently
            // dropping the rest (review: no silent caps).
            next_token = objects.last().and_then(|o| o["path"].as_str()).map(String::from);
            break;
        }
        let mut entry = serde_json::json!({ "path": path, "properties": readable.len() });
        // AIP-161 read_mask: project the requested keys that are readable. Keys
        // outside the readable map (denied or absent) are simply omitted, so the
        // projection can never leak a value the data plane would withhold.
        if let Some(names) = &mask {
            let mut values = serde_json::Map::new();
            for name in names {
                if let Some(v) = readable.get(name) {
                    values.insert(name.clone(), serde_json::Value::String(v.clone()));
                }
            }
            entry["values"] = serde_json::Value::Object(values);
        }
        objects.push(entry);
    }
    let mut body = serde_json::json!({ "objects": objects });
    if let Some(t) = next_token {
        body["nextPageToken"] = serde_json::Value::String(t);
    }
    json_response(StatusCode::OK, body)
}
