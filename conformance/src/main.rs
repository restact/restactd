//! REST:ACT black-box conformance suite.
//!
//! Drives any REST:ACT server over HTTP, reads its `/.well-known/restact`
//! discovery document to learn which OPTIONAL features it advertises, and
//! asserts the spec's mandatory core + each advertised optional feature. Every
//! check has an id and a label naming the specification document and section that define it
//! (the table in `checkdocs.rs`). Exit code is non-zero on any failure.
//!
//! `--profile core` runs only the checks whose defining document is the core, and requires the
//! core tokens to be advertised. `--format json` prints one JSON object per check per line
//! (`id`, `result`, `detail`) instead of the table. The table is uncoloured when stdout is not a
//! terminal or `NO_COLOR` is set. An unknown profile, format or flag exits 2 before any request.
//!
//! Config (env): `RESTACT_BASE_URL` (default http://127.0.0.1:8080),
//! `RESTACT_CONFORMANCE_TOKEN` (bearer), `RESTACT_CONFORMANCE_NO_SETUP=1` to skip
//! deploying fixtures (assume they exist), and fixture component paths
//! `RESTACT_FIX_DEMO` / `RESTACT_FIX_WC` / `RESTACT_FIX_NET` / `RESTACT_FIX_HTTP` / `RESTACT_FIX_HTTP_QUERY` / `RESTACT_FIX_OBJPROBE` / `RESTACT_FIX_OBJPROBE_EVENT` /
//! `RESTACT_FIX_BYTES` / `RESTACT_FIX_COUNTER`; unset, each falls back to `<exe dir>/../share/restact-conformance/fixtures/` (`demo.wasm`,
//! `word_count.wasm`, `netizen.wasm`, `http_probe.wasm`, `http_probe_query.wasm`, `obj_probe_wscope_sdk.wasm`, `obj_probe_sdk.wasm`, `bytes_sdk.wasm`, `counter.js`).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::Duration;

mod checkdocs;
mod client;
mod failure_detail;
mod guest_contract;
mod write_scope;
#[cfg(test)]
use checkdocs::{check_doc, CheckDoc, Doc, CHECK_DOCS, CORE_TOKENS};
use checkdocs::{check_label, colour, missing_core_tokens, parse_args, skips_for_token, Format, Profile};
use client::{Client, Resp, UNAVAILABLE};

#[derive(Clone, Copy)]
enum Level {
    Must,
    Should,
    Optional(&'static str), // the featureToken that must be advertised
}

enum Outcome {
    Pass,
    Fail(String),
    Skip(String),
    Warn(String),
}

/// What a passing check closure returns: nothing, or a note (the outcome the server gave, or a leg that did not run).
trait Passed {
    fn note(self) -> Option<String>;
    /// A SHOULD the server did not keep while every MUST held: the check is recorded as a warning.
    fn warning(&self) -> Option<String> {
        None
    }
}
impl Passed for () {
    fn note(self) -> Option<String> {
        None
    }
}
/// A pass with a note. A newtype, so a `run_cond` closure (whose `Some` is a skip) cannot
/// be passed to `run` and turn into a pass.
struct Note(String);
impl Passed for Option<Note> {
    fn note(self) -> Option<String> {
        self.map(|n| n.0)
    }
}
impl Passed for Note {
    fn note(self) -> Option<String> {
        Some(self.0)
    }
}
/// A pass whose `Some` is a SHOULD the server did not keep.
struct Should(Option<String>);
impl Passed for Should {
    fn note(self) -> Option<String> {
        None
    }
    fn warning(&self) -> Option<String> {
        self.0.clone()
    }
}

struct Record {
    id: String,
    /// `<document> §<section>`, from the check-to-document table.
    label: String,
    outcome: Outcome,
    /// Wall time of the check closure, in milliseconds (0 for a check that did not run).
    ms: u128,
    /// A passing check's note: which of several allowed outcomes the server gave, or a leg it did not run; shown on the PASS line.
    note: Option<String>,
}

impl Record {
    fn new(id: &str, outcome: Outcome) -> Record {
        Record { id: id.to_string(), label: check_label(id), outcome, ms: 0, note: None }
    }
}

struct Runner {
    c: Client,
    /// No `RESTACT_CONFORMANCE_TOKEN` was supplied: the checks run as the anonymous principal.
    anonymous: bool,
    features: HashSet<String>,
    profile: Profile,
    records: Vec<Record>,
}

impl Runner {
    /// `RESTACT_CONFORMANCE_ONLY=a,b` keeps only the checks whose id starts with one of the
    /// prefixes (used by the coupled-binding legs, whose host cannot take the shared fixtures).
    /// Under `--profile core` a check is kept only when its defining document is the core.
    fn selected(&self, id: &str) -> bool {
        self.profile.includes(id) && Self::only_filter(id)
    }

    /// A deploy made by a check about object binding is not anchored for it: the absent object is what those checks
    /// measure, and they create the objects they need themselves. Every other check gets its anchors made.
    fn anchoring(id: &str) -> bool {
        // Mirrors the coupled-binding leg's RESTACT_CONFORMANCE_ONLY list in scripts/conformance-test.sh; a shell list
        // cannot share this constant, so a change to one is made to both.
        const BINDING_CHECKS: &[&str] = &[
            "OPT/OBJBIND",
            "OPT/DELETE-REFUSE",
            "AUTHZ/FRESHKEY",
            "AUTHZ/WRITE-AUTHORITY",
            "AUTHZ/CASCADE",
            "AUTHZ/ANCESTOR-CLAIM",
            "AUTHZ/ROOT-SCOPE",
        ];
        client::coupled() && !BINDING_CHECKS.iter().any(|p| id.starts_with(p))
    }

    fn only_filter(id: &str) -> bool {
        match std::env::var("RESTACT_CONFORMANCE_ONLY") {
            Ok(v) if !v.trim().is_empty() => v.split(',').map(str::trim).any(|p| !p.is_empty() && id.starts_with(p)),
            _ => true,
        }
    }

    /// A check that is neither feature-gated nor always applicable: `Ok(Some(reason))` skips it,
    /// `Ok(None)` passes it. Used where the server's own answer decides whether the behaviour
    /// is offered at all (e.g. a verb description a server is free to decline).
    /// The reason, when `e` says the server could not run the check at all.
    fn unavailable(e: &str) -> Option<String> {
        e.strip_prefix(UNAVAILABLE).map(String::from)
    }

    fn failed(e: String) -> Outcome {
        Self::unavailable(&e).map_or(Outcome::Fail(e), Outcome::Skip)
    }

    fn run_cond(&mut self, id: &'static str, f: impl FnOnce(&Client) -> Result<Option<String>, String>) {
        if !self.selected(id) {
            return;
        }
        client::ANCHOR_DEPLOYS.store(Self::anchoring(id), std::sync::atomic::Ordering::Relaxed);
        let started = std::time::Instant::now();
        let outcome = match f(&self.c) {
            Ok(None) => Outcome::Pass,
            Ok(Some(why)) => Outcome::Skip(why),
            Err(e) => Self::failed(e),
        };
        client::ANCHOR_DEPLOYS.store(client::coupled(), std::sync::atomic::Ordering::Relaxed);
        let mut rec = Record::new(id, outcome);
        rec.ms = started.elapsed().as_millis();
        self.records.push(rec);
    }

    /// A check returns `Ok(Note(..))` to pass with a note: which allowed outcome the server gave, or a leg that did not run.
    fn run<T: Passed>(&mut self, id: &'static str, level: Level, f: impl FnOnce(&Client) -> Result<T, String>) {
        if !self.selected(id) {
            return;
        }
        client::ANCHOR_DEPLOYS.store(Self::anchoring(id), std::sync::atomic::Ordering::Relaxed);
        let started = std::time::Instant::now();
        let mut note = None;
        let mut warning = None;
        let mut pass = |r: Result<T, String>| -> Result<(), String> {
            r.map(|n| {
                warning = n.warning();
                note = n.note();
            })
        };
        let outcome = match level {
            Level::Optional(tok) if skips_for_token(self.profile, tok, &self.features) => {
                // `RESTACT_CONFORMANCE_REQUIRE_FEATURES=a,b` turns "a feature a
                // harness REQUIRES is not advertised" from a SKIP into a FAIL, so a
                // case written ahead of its implementation cannot pass by skipping.
                if require_features().iter().any(|t| t == tok) {
                    Outcome::Fail(format!(
                        "feature '{tok}' is required by RESTACT_CONFORMANCE_REQUIRE_FEATURES but not advertised"
                    ))
                } else {
                    Outcome::Skip(format!("feature '{tok}' not advertised"))
                }
            }
            Level::Should => match pass(f(&self.c)) {
                Ok(()) => Outcome::Pass,
                Err(e) => Self::unavailable(&e).map_or(Outcome::Warn(e), Outcome::Skip),
            },
            _ => match pass(f(&self.c)) {
                Ok(()) => Outcome::Pass,
                Err(e) => Self::failed(e),
            },
        };
        client::ANCHOR_DEPLOYS.store(client::coupled(), std::sync::atomic::Ordering::Relaxed);
        let outcome = match (outcome, warning) {
            (Outcome::Pass, Some(w)) => Outcome::Warn(w),
            (o, _) => o,
        };
        let mut rec = Record::new(id, outcome);
        rec.ms = started.elapsed().as_millis();
        rec.note = note;
        self.records.push(rec);
    }

    /// Record `id` as not run because feature `tok` is not advertised: a SKIP, or a FAIL when the
    /// harness requires the feature (the same rule `run` applies to `Level::Optional`). For a check
    /// that needs more than one token, whose run site names only one.
    fn absent(&mut self, id: &'static str, tok: &str) {
        if !self.selected(id) {
            return;
        }
        let outcome = if require_features().iter().any(|t| t == tok) {
            Outcome::Fail(format!(
                "feature '{tok}' is required by RESTACT_CONFORMANCE_REQUIRE_FEATURES but not advertised"
            ))
        } else {
            Outcome::Skip(format!("feature '{tok}' not advertised"))
        };
        self.records.push(Record::new(id, outcome));
    }

    fn fail(&mut self, id: &'static str, reason: &str) {
        if !self.selected(id) {
            return;
        }
        self.records.push(Record::new(id, Outcome::Fail(reason.to_string())));
    }

    fn skip(&mut self, id: &'static str, reason: &str) {
        if !self.selected(id) {
            return;
        }
        self.records.push(Record::new(id, Outcome::Skip(reason.to_string())));
    }

    /// Puts `note` on the PASS line of `id`, when that is the check just run.
    fn note_pass(&mut self, id: &str, note: &str) {
        let last = self.records.last_mut().filter(|rec| rec.id == id && matches!(rec.outcome, Outcome::Pass));
        if let Some(rec) = last {
            rec.note = Some(note.to_string());
        }
    }
}

fn forced_features() -> Vec<String> {
    std::env::var("RESTACT_CONFORMANCE_FORCE_FEATURES")
        .unwrap_or_default()
        .split(',')
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect()
}

fn require_features() -> Vec<String> {
    std::env::var("RESTACT_CONFORMANCE_REQUIRE_FEATURES")
        .unwrap_or_default()
        .split(',')
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect()
}

// ---- assertion helpers ----------------------------------------------------

fn status(r: &Resp, want: u16) -> Result<(), String> {
    if r.status == want {
        Ok(())
    } else {
        Err(format!("status {} (wanted {want}); body={}", r.status, truncate(&r.body)))
    }
}
/// A data-plane `PUT` that stored its object: `201` when it created the object, `200`/`204`
/// when it replaced one (RFC 9110 9.3.4). Checks that only need the write to have landed use
/// this, so they hold on a host that answers either way; `OPT/DATAPLANE-CREATE-201` pins the
/// create-vs-replace split.
fn stored(r: &Resp) -> Result<(), String> {
    if [200, 201, 204].contains(&r.status) {
        Ok(())
    } else {
        Err(format!("status {} (wanted 200, 201 or 204); body={}", r.status, truncate(&r.body)))
    }
}
/// A deploy on a route that already holds a verb replaces it (core draft, deployment profile). The draft
/// names no status for a replacement, so `200` and `201` both pass; a first deploy still wants `201`.
fn deploy_replaced(r: &Resp) -> Result<(), String> {
    if [200, 201].contains(&r.status) {
        Ok(())
    } else {
        Err(format!("status {} (wanted 200 or 201); body={}", r.status, truncate(&r.body)))
    }
}
/// A route naming a run id was not there before, so its deploy is `201`; a fixed route may hold a verb from
/// an earlier run. `route` is the `verb` value, further parameters allowed.
fn deployed(route: &str, r: &Resp) -> Result<(), String> {
    let name = route.split('&').next().unwrap_or(route);
    let ids = RUN_IDS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if ids.iter().any(|id| name.contains(id.as_str())) {
        status(r, 201)
    } else {
        deploy_replaced(r)
    }
}
/// A `PUT :verb/policy` that replaced the policy: the draft names no status, and RFC 9110 9.3.4
/// allows `200` with a body as well as `204`.
fn policy_written(r: &Resp) -> Result<(), String> {
    if [200, 204].contains(&r.status) {
        Ok(())
    } else {
        Err(format!("status {} (wanted 200 or 204); body={}", r.status, truncate(&r.body)))
    }
}
fn contains(hay: &str, needle: &str) -> Result<(), String> {
    if hay.contains(needle) {
        Ok(())
    } else {
        Err(format!("expected to contain '{needle}', got '{}'", truncate(hay)))
    }
}
/// The OpenAPI `paths` key the host emits for a discovery verb route.
///
/// OpenAPI 3.1 forbids repeated template names in one path, so the host renames
/// the 2nd, 3rd, ... `{id}` wildcard segment of a route's object path to
/// `{id2}`, `{id3}`, ... (mirrors `host/src/openapi_doc.rs::disambiguate_path_params`;
/// only segments that are exactly `{id}` are renamed, literals are untouched).
/// The route splits into object path and verb name on its LAST `:` (mirrors
/// `host/src/wasm_exec/types.rs::split_route`; no `:` means a verb on the empty
/// object path), and the key is `/act/<object path>:<verb>`, as `openapi_paths`
/// builds it. The spec mandates no key format, so this mirror lives in the
/// suite only.
fn openapi_path_key(route: &str) -> String {
    let (object_path, verb) = route.rsplit_once(':').unwrap_or(("", route));
    let mut count = 0usize;
    let segs: Vec<String> = object_path
        .split('/')
        .map(|seg| {
            if seg == "{id}" {
                count += 1;
                if count == 1 {
                    "{id}".to_string()
                } else {
                    format!("{{id{count}}}")
                }
            } else {
                seg.to_string()
            }
        })
        .collect();
    format!("/act/{}:{verb}", segs.join("/"))
}

/// The draft's two MUSTs: `caller-identity` brings `identity-subject-kind`, and a server that gives pairwise
/// subjects with object data access and `prop:` matchers offers `set-subject` (ADR-0173 D1, D7).
fn identity_consistency(f: &HashSet<String>) -> Result<(), String> {
    if !f.contains("caller-identity") {
        return Ok(());
    }
    if !f.contains("identity-subject-kind") {
        return Err("caller-identity is advertised without identity-subject-kind".into());
    }
    if f.contains("prop-matchers")
        && f.contains("object-data-access")
        && !f.contains("identity-real")
        && !f.contains("object-set-subject")
    {
        return Err("a pairwise server with prop-matchers and object-data-access needs object-set-subject".into());
    }
    Ok(())
}

/// Each pair is (advertised token, token it implies) in the Objects draft's read tier.
const READ_TIER_IMPLICATIONS: &[(&str, &str)] = &[
    ("object-data-access", "object-data-read"),
    ("object-self-path", "object-data-read"),
    ("object-binary", "object-data-read"),
    ("verb-object-query", "object-data-read"),
    ("object-cas", "object-data-access"),
    ("object-remove", "object-data-access"),
    ("object-delete", "object-data-access"),
    ("object-set-subject", "object-data-access"),
    ("object-binary-write", "object-data-access"),
];

fn read_tier_implications(features: &HashSet<String>) -> Result<(), String> {
    for (token, implied) in READ_TIER_IMPLICATIONS {
        if features.contains(*token) && !features.contains(*implied) {
            return Err(format!("{token} is advertised without {implied}"));
        }
    }
    Ok(())
}

/// Whether verbs read real names: a server advertising `identity-real`, or one that does not advertise
/// `identity-subject-kind` at all (the draft: such a server gives real identity).
fn reads_real(features: &HashSet<String>) -> bool {
    features.contains("identity-real") || !features.contains("identity-subject-kind")
}

/// A principal as a verb reads it (ADR-0173 D4): the name when `real` (see `reads_real`), otherwise a
/// pairwise identifier (`[A-Za-z0-9_-]`, at most 64 characters, and at least 128 bits of output, hence 22 or more) that is not the name.
fn reading_of(real: bool, got: &str, name: &str) -> Result<(), String> {
    let got = got.trim().trim_matches('"');
    if real {
        return if got == name { Ok(()) } else { Err(format!("identity-real host: want {name:?}, got {got:?}")) };
    }
    let shaped =
        (22..=64).contains(&got.len()) && got.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !shaped || got == name {
        return Err(format!("want a pairwise identifier for {name:?}, got {got:?}"));
    }
    Ok(())
}

/// The `{subj, inv}` an `IDENT/INVOKER` probe replies, as (subject, invoker); each is checked as a reading of
/// the name given (the invoker only when one is named).
fn invoker_probe_reading(real: bool, body: &str, subj: &str, inv: Option<&str>) -> Result<(String, String), String> {
    let v: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("probe JSON: {e}: {}", truncate(body)))?;
    let (s, i) = (v["subj"].as_str().unwrap_or("").to_string(), v["inv"].as_str().unwrap_or("").to_string());
    reading_of(real, &s, subj)?;
    if let Some(n) = inv {
        reading_of(real, &i, n)?;
        if !real && s == i {
            return Err(format!("the invoker is the real caller, not the switched subject: {}", truncate(body)));
        }
    }
    Ok((s, i))
}

/// Every string in a JSON value, member names included, at any depth.
fn json_strings(v: &serde_json::Value) -> Vec<&str> {
    match v {
        serde_json::Value::String(s) => vec![s.as_str()],
        serde_json::Value::Array(a) => a.iter().flat_map(json_strings).collect(),
        serde_json::Value::Object(o) => {
            o.iter().flat_map(|(k, v)| std::iter::once(k.as_str()).chain(json_strings(v))).collect()
        }
        _ => Vec::new(),
    }
}

/// A string that is wholly a base64url-alphabet token of 22 characters or more: a random id, hash or
/// pairwise subject, in which a short name can appear by chance.
fn token_shaped(s: &str) -> bool {
    s.len() >= 22 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Whether any string in `v` other than a whole token contains `needle`.
fn json_names(v: &serde_json::Value, needle: &str) -> bool {
    json_strings(v).iter().any(|s| !token_shaped(s) && s.contains(needle))
}

fn truncate(s: &str) -> String {
    if s.len() > 160 {
        // MIN-13: back off to the nearest char boundary ≤ 160 so slicing a multi-byte
        // UTF-8 character doesn't panic.
        let mut end = 160;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &s[..end])
    } else {
        s.to_string()
    }
}

/// PUT, PATCH and DELETE run no verb and mean nothing at a bare verb address (core "Verb invocation (the bare verb)").
fn other_methods(c: &Client, absent_code: bool) -> Result<(), String> {
    // Each body is one the method could take elsewhere, so the refusal is about the address.
    let sends: [(&str, &str, Option<&[u8]>); 3] = [
        ("PUT", "text/javascript", Some(br#"function invoke(i){ return "replaced"; }"#)),
        ("PATCH", "application/merge-patch+json", Some(br#"{"a":"b"}"#)),
        ("DELETE", "", None),
    ];
    for (method, content_type, body) in sends {
        let typed = [("content-type", content_type)];
        let headers: &[(&str, &str)] = if content_type.is_empty() { &[] } else { &typed };
        for path in ["/act/conf:wc", "/act/conf:run"] {
            let got = c.send(method, path, headers, body)?;
            vnd_problem(&got, 405, "method-not-allowed").map_err(|e| format!("{method} {path}: {e}"))?;
            if got.allow.is_none() {
                return Err(format!("{method} {path}: 405 without an Allow header"));
            }
        }
        let got = c.send(method, "/act/no:such", headers, body)?;
        status(&got, 404).map_err(|e| format!("{method} /act/no:such, where no verb is: {e}"))?;
        let code = problem_code(&got);
        if code != "not-found" && !(absent_code && code == "verb-not-deployed") {
            return Err(format!("{method} /act/no:such: wanted restact_code 'not-found', got '{}'", truncate(&code)));
        }
    }
    let got = c.send("GET", &qin("/act/conf:wc", "alpha beta gamma"), &[], None)?;
    status(&got, 200).and_then(|_| contains(&got.body, "3")).map_err(|e| format!("conf:wc after the refusals: {e}"))?;
    status(&c.send("POST", "/act/conf:run", &[], Some(b"echo hi"))?, 200)
        .map_err(|e| format!("conf:run after the refusals: {e}"))
}

/// About 3,000 bytes of ordinary segments under `short`: past a server's path limit, well within a request's.
fn long_prefix(short: &str) -> String {
    format!("{short}{}", "abcdefghijklmnopqrstuvwxyz012/".repeat(100))
}

/// A prefix is judged by its form and never its length (objects "Object collection listing").
fn listing_long_prefix(c: &Client) -> Result<(), String> {
    let h = [("content-type", "application/json")];
    stored(&c.send("PUT", "/act/confpfxl/1", &h, Some(br#"{"k":"v"}"#))?)?;
    if !listed_paths(c, "/act?prefix=confpfxl/")?.iter().any(|p| p == "confpfxl/1") {
        return Err("control: prefix=confpfxl/ must list confpfxl/1".into());
    }
    let long = long_prefix("confpfxl/");
    let n = long.len();
    let found = listed_paths(c, &format!("/act?prefix={long}")).map_err(|e| {
        let e = e.replace(&long, "<the prefix>");
        if e.starts_with(UNAVAILABLE) {
            return e;
        }
        format!("a {n}-byte prefix must list nothing with 200: {e}")
    })?;
    if found.is_empty() {
        Ok(())
    } else {
        Err(format!("a {n}-byte prefix holds no object and must list nothing, got {} entries", found.len()))
    }
}

/// The verb query's side of the same rule (objects "Object Data Access").
fn query_long_prefix(c: &Client) -> Result<(), String> {
    let h = [("content-type", "application/json")];
    stored(&c.send("PUT", "/act/confqpfxl/1", &h, Some(br#"{"k":"v"}"#))?)?;
    deploy_replaced(&c.send(
        "POST",
        "/act/modules?verb=confqpfxltool:q&kind=function&exec=public&lang=text/javascript&wall_ms=30000",
        &[("content-type", "text/javascript")],
        Some(br#"function invoke(i){ return JSON.stringify(obj.query(JSON.parse(i))); }"#),
    )?)?;
    let page = |prefix: &str, cursor: Option<&serde_json::Value>| -> Result<serde_json::Value, String> {
        let mut input = serde_json::json!({"prefix": prefix, "limit": 50});
        if let Some(cursor) = cursor {
            input["cursor"] = cursor.clone();
        }
        let got = c.send("GET", &qin("/act/confqpfxltool:q", &input.to_string()), &[], None)?;
        if got.status == 501 && problem_code(&got) == "unsupported-feature" {
            return Err(format!("{UNAVAILABLE}the server does not examine this many objects in one query"));
        }
        status(&got, 200)?;
        serde_json::from_str(&got.body).map_err(|e| format!("{e}: {}", truncate(&got.body)))
    };
    let control = page("confqpfxl/", None)?;
    let rows = control["objects"].as_array().ok_or("`objects` must be an array")?;
    if !rows.iter().any(|o| o["path"] == "confqpfxl/1") {
        return Err(format!("control: confqpfxl/ must list confqpfxl/1: {}", truncate(&control.to_string())));
    }
    let long = long_prefix("confqpfxl/");
    let n = long.len();
    // A server that bounds the objects one call examines may answer an empty page with a cursor.
    let mut cursor: Option<serde_json::Value> = None;
    for _ in 0..LISTING_PAGE_CAP {
        let got = page(&long, cursor.as_ref()).map_err(|e| {
            // The bound counts objects, so a short prefix that holds none meets it too.
            if e.starts_with(UNAVAILABLE) {
                return match page("confqpfxl/none/", None) {
                    Ok(_) => format!("a {n}-byte prefix is refused where a short one that holds nothing is not"),
                    Err(_) => e,
                };
            }
            format!("a {n}-byte prefix must answer an empty page: {e}")
        })?;
        if !got["objects"].as_array().is_some_and(Vec::is_empty) {
            return Err(format!("a {n}-byte prefix must answer no rows: {}", truncate(&got.to_string())));
        }
        let next = &got["cursor"];
        if next.is_null() {
            return Ok(());
        }
        if !next.is_object() {
            return Err(format!("`cursor` must be an object or null: {}", truncate(&next.to_string())));
        }
        if cursor.as_ref() == Some(next) {
            return Err(format!(
                "a {n}-byte prefix answers a cursor that does not advance: {}",
                truncate(&next.to_string())
            ));
        }
        cursor = Some(next.clone());
    }
    Err(format!("{UNAVAILABLE}the query of a {n}-byte prefix did not end within {LISTING_PAGE_CAP} pages"))
}

/// `path` with a function's input in `?input=`, percent-encoded; `GET` content is only a MAY.
fn qin(path: &str, input: &str) -> String {
    let mut out = format!("{path}?input=");
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Load a wasm fixture. A variable that is unset or names an unreadable file makes the checks
/// needing it SKIP (naming the variable) instead of aborting the run, so a server without the wasm
/// tier can still be judged on the rest of the suite.
fn fixture(var: &str) -> Result<Vec<u8>, String> {
    match fix_path(var) {
        Some(p) => {
            std::fs::read(&p).map_err(|e| format!("{UNAVAILABLE}fixture {var}={} is unreadable ({e})", p.display()))
        }
        None => Err(format!("{UNAVAILABLE}fixture path env {var} is not set")),
    }
}

/// Where a fixture comes from: the explicit variable always wins (even when broken); otherwise the file
/// shipped beside the binary, `<exe dir>/../share/restact-conformance/fixtures/<file>`, if it exists.
fn fix_path(var: &str) -> Option<std::path::PathBuf> {
    if let Some(p) = std::env::var_os(var) {
        return Some(p.into());
    }
    let file = match var {
        "RESTACT_FIX_DEMO" => "demo.wasm",
        "RESTACT_FIX_WC" => "word_count.wasm",
        "RESTACT_FIX_NET" => "netizen.wasm",
        "RESTACT_FIX_COUNTER" => "counter.js",
        "RESTACT_FIX_HTTP" => "http_probe.wasm",
        "RESTACT_FIX_HTTP_QUERY" => "http_probe_query.wasm",
        "RESTACT_FIX_OBJPROBE" => "obj_probe_wscope_sdk.wasm",
        "RESTACT_FIX_OBJPROBE_EVENT" => "obj_probe_sdk.wasm",
        "RESTACT_FIX_BYTES" => "bytes_sdk.wasm",
        _ => return None,
    };
    let exe = std::env::current_exe().ok()?;
    // Resolve a symlinked binary to its real location so the fixtures beside it are found.
    let exe = exe.canonicalize().unwrap_or(exe);
    let p = exe.parent()?.join("..").join("share/restact-conformance/fixtures").join(file);
    p.is_file().then_some(p)
}

/// The bytes of an optional fixture, or None when it is neither set nor installed nor readable.
fn fixture_opt(var: &str) -> Option<Vec<u8>> {
    fix_path(var).and_then(|p| std::fs::read(p).ok())
}

/// restact#342: every JS and Python fixture in this file carries `wall_ms=30000` (the reference-profile
/// parameter `conf:slow` already sends); none asserts timing, and the 2 s default 504s on a loaded runner.
/// Deploy a JavaScript action fixture (source) under `route_q` (URL-encoded);
/// the host interprets it via the shared runtime (ADR-0024).
fn dp_deploy(c: &Client, route_q: &str, bytes: &[u8]) -> Result<(), String> {
    let path = format!("/act/modules?verb={route_q}&kind=action&lang=text/javascript&wall_ms=30000");
    deployed(route_q, &c.send("POST", &path, &[("content-type", "text/javascript")], Some(bytes))?)
}

/// Declare data properties on a verb's object via the `props` management plane. `decls_json` is
/// the array of declarations; the wire body is the object that holds it as `dataProperties`.
fn dp_props(c: &Client, route_q: &str, decls_json: &str) -> Result<(), String> {
    let path = format!("/act/{route_q}/props");
    let h = &[("content-type", "application/json")];
    let body = format!(r#"{{"dataProperties":{decls_json}}}"#);
    status(&c.send("PUT", &path, h, Some(body.as_bytes()))?, 204)
}

/// A server with data properties need not expose `props`, and may restrict its methods (draft §Verb properties):
/// a check that uses it does not apply unless `OPTIONS` names every method it `needs` there.
fn props_exposed(c: &Client, route_q: &str, needs: &[&str]) -> Result<(), String> {
    props_answer(&c.send("OPTIONS", &format!("/act/{route_q}/props"), &[], None)?, needs)
}

/// `props_exposed` asked as `auth`: a server may answer `404` to anyone who may not see the verb.
fn props_exposed_as(c: &Client, auth: &str, route_q: &str, needs: &[&str]) -> Result<(), String> {
    let path = format!("/act/{route_q}/props");
    props_answer(&c.send("OPTIONS", &path, &[("authorization", auth)], None)?, needs)
}

fn props_answer(got: &Resp, needs: &[&str]) -> Result<(), String> {
    property_answer(got, "props", needs)
}

/// Judge the `OPTIONS` of a deployed verb's property. `404`, or an `Allow` without a needed method, says the check
/// does not apply; any other refusal fails the check, so a server's own error is not taken for an absent property.
fn property_answer(got: &Resp, property: &str, needs: &[&str]) -> Result<(), String> {
    match got.status {
        404 => Err(format!(
            "{UNAVAILABLE}the server does not expose {property} for a deployed verb (OPTIONS answered 404)"
        )),
        200..=299 => {
            let allow = got.allow.clone().unwrap_or_default();
            match needs.iter().find(|n| !allow.split(',').any(|m| m.trim().eq_ignore_ascii_case(n))) {
                None => Ok(()),
                Some(n) => {
                    Err(format!("{UNAVAILABLE}the server does not accept {n} on a verb's {property} (Allow: {allow})"))
                }
            }
        }
        s => Err(format!(
            "OPTIONS on a deployed verb's {property} must answer 2xx, or 404 where {property} is not exposed; got {s}; body={}",
            truncate(&got.body)
        )),
    }
}

/// Skips a check whose writes a deployed verb's properties do not take, by what their `OPTIONS` says.
fn properties_take(
    c: &Client,
    headers: &[(&str, &str)],
    route_q: &str,
    needs: &[(&str, &[&str])],
) -> Result<(), String> {
    for (property, methods) in needs {
        let got = c.send("OPTIONS", &format!("/act/{route_q}/{property}"), headers, None)?;
        property_answer(&got, property, methods)?;
    }
    Ok(())
}

/// The most pages one listing is followed for: far past any store a server is tested on, even in small pages.
const LISTING_PAGE_CAP: usize = 20_000;
/// The most empty pages in a row: a filtered page may be empty, but not this many on the way to an entry.
const LISTING_EMPTY_CAP: u32 = 1000;
/// The waits one listing is given when the server throttles it, and the longest of them in seconds.
const LISTING_WAITS: u32 = 10;
const LISTING_WAIT_CAP: u64 = 5;

/// Follows a listing's pages from `first`, handing each one's entries and `nextPageToken` to `visit` until it
/// answers `true` or the listing ends. `fetch` gets the page a token names and `what` names the listing. An
/// absence is read to the end, so a listing that stops advancing is an error.
fn read_pages(
    what: &str,
    first: Option<&str>,
    mut fetch: impl FnMut(Option<&str>) -> Result<serde_json::Value, String>,
    mut visit: impl FnMut(&[serde_json::Value], Option<&str>) -> Result<bool, String>,
) -> Result<(), String> {
    let mut next = first.map(String::from);
    let mut seen = HashSet::new();
    let mut stale = 0;
    let mut empty = 0;
    for _ in 0..LISTING_PAGE_CAP {
        let page = fetch(next.as_deref())?;
        let rows = page["objects"].as_array().ok_or_else(|| format!("{what}: `objects` must be an array"))?;
        let token = match &page["nextPageToken"] {
            serde_json::Value::Null => None,
            serde_json::Value::String(t) => Some(t.as_str()).filter(|t| !t.is_empty()),
            _ => return Err(format!("{what}: `nextPageToken` must be a string, null or absent")),
        };
        let done = visit(rows, token)?;
        let Some(token) = token.filter(|_| !done) else {
            return Ok(());
        };
        next = Some(token.to_string());
        // Judged by the paths, since a token may differ on every answer. An empty page says nothing either way.
        let mut fresh = false;
        for row in rows {
            fresh |= seen.insert(row["path"].to_string());
        }
        if rows.is_empty() {
            empty += 1;
        } else {
            empty = 0;
            stale = if fresh { 0 } else { stale + 1 };
        }
        if empty == LISTING_EMPTY_CAP {
            return Err(format!("{UNAVAILABLE}{what}: {LISTING_EMPTY_CAP} empty pages in a row did not end it"));
        }
        if stale == 3 {
            return Err(format!("{what}: three pages in a row brought no object not listed before"));
        }
    }
    Err(format!("{UNAVAILABLE}{what}: the listing did not end within {LISTING_PAGE_CAP} pages"))
}

/// `read_pages` over the object listing at `uri`, from the page `first` names.
fn read_listing_from(
    c: &Client,
    uri: &str,
    headers: &[(&str, &str)],
    first: Option<&str>,
    visit: impl FnMut(&[serde_json::Value], Option<&str>) -> Result<bool, String>,
) -> Result<(), String> {
    let join = if uri.contains('?') { '&' } else { '?' };
    let mut waits = 0;
    let fetch = |token: Option<&str>| -> Result<serde_json::Value, String> {
        let next = token.map_or_else(|| uri.to_string(), |t| format!("{uri}{join}pageToken={}", form_enc(t)));
        // A server may rate limit the listing, so a throttled page is asked for again.
        let got = loop {
            let got = c.send("GET", &next, headers, None)?;
            let after = got.header_values("retry-after").first().map(|v| v.trim().parse::<u64>().unwrap_or(1));
            if !(got.status == 429 || (got.status == 503 && after.is_some())) {
                break got;
            }
            if waits == LISTING_WAITS {
                return Err(format!(
                    "{UNAVAILABLE}GET {uri}: the server throttled the listing past {LISTING_WAITS} waits"
                ));
            }
            waits += 1;
            std::thread::sleep(Duration::from_secs(after.unwrap_or(1).min(LISTING_WAIT_CAP)));
        };
        status(&got, 200).map_err(|e| format!("GET {uri}: {e}"))?;
        serde_json::from_str(&got.body).map_err(|e| format!("GET {uri}: {e}"))
    };
    read_pages(&format!("GET {uri}"), first, fetch, visit)
}

/// The object listing at `uri` from its first page.
fn read_listing(
    c: &Client,
    uri: &str,
    headers: &[(&str, &str)],
    visit: impl FnMut(&[serde_json::Value], Option<&str>) -> Result<bool, String>,
) -> Result<(), String> {
    read_listing_from(c, uri, headers, None, visit)
}

/// The entry for `path` in the listing at `uri`, or `None` when no page holds it.
fn listed_object(
    c: &Client,
    uri: &str,
    headers: &[(&str, &str)],
    path: &str,
) -> Result<Option<serde_json::Value>, String> {
    let mut found = None;
    read_listing(c, uri, headers, |rows, _| {
        found = rows.iter().find(|o| o["path"] == path).cloned();
        Ok(found.is_some())
    })?;
    Ok(found)
}

/// As `listed_object`, for a `reader` who may not read `path`: a page token holding it as text reveals it too.
fn hidden_object(
    c: &Client,
    uri: &str,
    headers: &[(&str, &str)],
    reader: &str,
    path: &str,
) -> Result<Option<serde_json::Value>, String> {
    let mut found = None;
    read_listing(c, uri, headers, |rows, token| {
        if token.is_some_and(|t| t.contains(path)) {
            return Err(format!("a nextPageToken given to {reader} holds the hidden path {path} as plain text"));
        }
        found = rows.iter().find(|o| o["path"] == path).cloned();
        Ok(found.is_some())
    })?;
    Ok(found)
}

/// The paths of every entry of the listing at `uri`.
fn listed_paths(c: &Client, uri: &str) -> Result<Vec<String>, String> {
    let mut paths = Vec::new();
    read_listing(c, uri, &[], |rows, _| {
        paths.extend(rows.iter().map(|o| o["path"].as_str().unwrap_or_default().to_string()));
        Ok(false)
    })?;
    Ok(paths)
}

/// Every entry of the listing at `uri`, one per path and in path order, so two listings compare whatever their
/// order and paging.
fn listed_entries(c: &Client, uri: &str, headers: &[(&str, &str)]) -> Result<Vec<serde_json::Value>, String> {
    let mut entries = BTreeMap::new();
    read_listing(c, uri, headers, |rows, _| {
        entries.extend(rows.iter().map(|o| (o["path"].to_string(), o.clone())));
        Ok(false)
    })?;
    Ok(entries.into_values().collect())
}

/// Removes a check's fixtures whether it passed or failed; the outcome stands whatever these answer.
fn remove_fixtures(c: &Client, headers: &[(&str, &str)], paths: &[&str]) {
    for path in paths {
        let _ = c.send("DELETE", path, headers, None);
    }
}

// ---- event integrity (draft §Publishing events, §Delivering events to clients) --------------

/// A JS action that publishes whatever its JSON input names: `{"t": topic, "n": name, "d": data}`.
const EVT_PUBLISHER_SRC: &[u8] =
    br#"function invoke(i){ var a = JSON.parse(i); publish(a.t, a.n, a.d); return "ok"; }"#;

/// A verb to publish through, and a topic of its own. The topic is new on every run, so frames a
/// server retained from an earlier run against the same host cannot satisfy this run's checks.
struct Evt {
    topic: String,
    /// The path to invoke the bound publisher on (a concrete object id).
    route: String,
    /// The route the server must name as the publisher: the definition pattern, never `route`.
    pattern: String,
}

/// Deploy a JS action under `route_q` (URL-encoded). A redeploy by the same owner is fine too.
fn evt_deploy(c: &Client, route_q: &str, src: &[u8]) -> Result<(), String> {
    // `event` is granted only when the deployment names it.
    let path = format!("/act/modules?verb={route_q}&kind=action&event=allow&lang=text/javascript&wall_ms=30000");
    let resp = c.send("POST", &path, &[("content-type", "text/javascript")], Some(src))?;
    if matches!(resp.status, 200 | 201) {
        Ok(())
    } else {
        Err(format!("deploy of {route_q} answered {}; body={}", resp.status, truncate(&resp.body)))
    }
}

/// Create the topic object `<ns>/t<run>`.
fn evt_topic(c: &Client, ns: &str) -> Result<String, String> {
    let topic = format!("{ns}/t{}", run_uid());
    stored(&c.send(
        "PUT",
        &format!("/act/{topic}"),
        &[("content-type", "application/json")],
        Some(br#"{"k":"v"}"#),
    )?)?;
    Ok(topic)
}

/// Deploy the publisher at the pattern `<ns>/{id}:pub` and create a fresh topic.
fn evt_setup(c: &Client, ns: &str) -> Result<Evt, String> {
    evt_deploy(c, &format!("{ns}/%7Bid%7D:pub"), EVT_PUBLISHER_SRC)?;
    Ok(Evt { topic: evt_topic(c, ns)?, route: format!("/act/{ns}/1:pub"), pattern: format!("{ns}/{{id}}:pub") })
}

fn evt_publish_via(c: &Client, route: &str, topic: &str, name: &str, data: &str) -> Result<Resp, String> {
    let body = serde_json::json!({ "t": topic, "n": name, "d": data }).to_string();
    c.send("POST", route, &[("content-type", "application/json")], Some(body.as_bytes()))
}

fn evt_publish(c: &Client, e: &Evt, name: &str, data: &str) -> Result<Resp, String> {
    evt_publish_via(c, &e.route, &e.topic, name, data)
}

/// A publish the server must refuse: `status` and the `invalid-input` or `forbidden` code.
fn evt_refused(resp: &Resp, want: u16, code: &str) -> Result<(), String> {
    status(resp, want)?;
    contains(&resp.body, code)
}

/// Read `topic`'s event stream while `act` runs. `act` starts once the server has answered the
/// subscribe, so a server that starts at the live tail is observed as well as one that replays
/// retained events. Reading stops when `stop` says the frames are enough or after sixty seconds
/// (a passing check ends early through `stop`). When `act` fails, its error is returned at once.
fn evt_stream(
    c: &Client,
    topic: &str,
    headers: &[(&str, &str)],
    stop: impl Fn(&[client::SseFrame]) -> bool + Send + 'static,
    act: impl FnOnce() -> Result<(), String>,
) -> Result<Vec<client::SseFrame>, String> {
    use std::sync::mpsc;
    let (open_tx, open_rx) = mpsc::channel::<()>();
    let (res_tx, res_rx) = mpsc::channel();
    let reader = c.fresh();
    let path = format!("/act/{topic}");
    let hdrs: Vec<(String, String)> = headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    std::thread::spawn(move || {
        let h: Vec<(&str, &str)> = hdrs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let r = reader.sse_frames(
            &path,
            &h,
            Duration::from_secs(60),
            move || {
                let _ = open_tx.send(());
            },
            stop,
        );
        let _ = res_tx.send(r);
    });
    if open_rx.recv_timeout(Duration::from_secs(30)).is_err() {
        return Err(match res_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Err(e)) => e,
            _ => "the event stream did not open within 30s".to_string(),
        });
    }
    std::thread::sleep(Duration::from_millis(100));
    act()?;
    res_rx.recv_timeout(Duration::from_secs(65)).map_err(|_| "the stream reader did not finish".to_string())?
}

/// The `$publisher` member of a frame's data, which must be a JSON object holding one.
fn evt_publisher(f: &client::SseFrame) -> Result<serde_json::Value, String> {
    let v: serde_json::Value = serde_json::from_str(&f.data)
        .map_err(|e| format!("frame '{}' data is not JSON ({e}): {}", f.event, truncate(&f.data)))?;
    let obj =
        v.as_object().ok_or_else(|| format!("frame '{}' data is not a JSON object: {}", f.event, truncate(&f.data)))?;
    obj.get("$publisher")
        .filter(|p| p.is_object())
        .cloned()
        .ok_or_else(|| format!("frame '{}' carries no $publisher object: {}", f.event, truncate(&f.data)))
}

fn evt_has(frames: &[client::SseFrame], event: &str) -> bool {
    frames.iter().any(|f| f.event == event)
}

/// A frame named `event` whose data carries `mark`.
fn evt_has_marked(frames: &[client::SseFrame], event: &str, mark: &str) -> bool {
    frames.iter().any(|f| f.event == event && f.data.contains(mark))
}

fn pub_kind(p: &serde_json::Value) -> &str {
    p.get("kind").and_then(|k| k.as_str()).unwrap_or_default()
}

const EVT_RESERVED: [&str; 4] = ["onCreate", "onChange", "onDelete", "gap"];

/// `true` when the server advertises `tok`; otherwise record the check as skipped (or failed, when
/// the harness requires the feature) and return `false`.
fn gate(r: &mut Runner, id: &'static str, tok: &'static str) -> bool {
    if !skips_for_token(r.profile, tok, &r.features) {
        return true;
    }
    r.absent(id, tok);
    false
}

/// `gate` plus the JS tier the probe verbs are written in.
fn js_gate(r: &mut Runner, has_js: bool, id: &'static str, tok: &'static str) -> bool {
    if !gate(r, id, tok) {
        return false;
    }
    if !has_js {
        r.skip(id, "needs a JavaScript source tier to author the probe verb");
    }
    has_js
}

/// Publish a burst on a fresh topic, then resume from the first event's id: the frames a lagging
/// subscriber gets. The first element is the `gap` frame, when the server sent one.
/// The burst runs once per process; the signal and frame checks share its result.
fn evt_gap_probe(c: &Client) -> Result<Option<client::SseFrame>, String> {
    static PROBE: std::sync::OnceLock<Result<Option<client::SseFrame>, String>> = std::sync::OnceLock::new();
    PROBE.get_or_init(|| evt_gap_probe_run(c)).clone()
}

fn evt_gap_probe_run(c: &Client) -> Result<Option<client::SseFrame>, String> {
    evt_deploy(
        c,
        "confevtg:burst",
        br#"function invoke(i){ var a = JSON.parse(i); for (var k = 0; k < a.n; k++) { publish(a.t, "burst", "{}"); } return "ok"; }"#,
    )?;
    let e = evt_setup(c, "confevtg")?;
    let first =
        evt_stream(c, &e.topic, &[], |fs| evt_has(fs, "first"), || status(&evt_publish(c, &e, "first", "{}")?, 200))?;
    let id = first
        .iter()
        .find(|f| f.event == "first")
        .and_then(|f| f.id.clone())
        .ok_or("the 'first' frame carries no id, so a resume cursor cannot be formed")?;
    let burst = serde_json::json!({ "t": e.topic, "n": 600 }).to_string();
    status(
        &c.send("POST", "/act/confevtg:burst", &[("content-type", "application/json")], Some(burst.as_bytes()))?,
        200,
    )?;
    let frames = c.sse_frames(
        &format!("/act/{}", e.topic),
        &[("last-event-id", id.as_str())],
        Duration::from_secs(10),
        || {},
        |fs| evt_has(fs, "gap"),
    )?;
    Ok(frames.into_iter().find(|f| f.event == "gap"))
}

/// Any value in `v` stored under `$publisher` (looking inside JSON text held in a string too).
fn find_publisher(v: &serde_json::Value) -> Option<serde_json::Value> {
    match v {
        serde_json::Value::Object(m) => {
            if let Some(p) = m.get("$publisher").filter(|p| p.is_object()) {
                return Some(p.clone());
            }
            m.values().find_map(find_publisher)
        }
        serde_json::Value::Array(a) => a.iter().find_map(find_publisher),
        serde_json::Value::String(s) => serde_json::from_str::<serde_json::Value>(s)
            .ok()
            .filter(|j| j.is_object() || j.is_array())
            .and_then(|j| find_publisher(&j)),
        _ => None,
    }
}

fn event_integrity_checks(r: &mut Runner, has_js: bool) {
    // Draft §Publishing events, "Names the server keeps": a verb's publish of onCreate, onChange,
    // onDelete or gap is refused 403 forbidden, so on every topic such an event came from the
    // server. Case-sensitive: OnChange and onEnter are ordinary names. The stream proves the
    // refused events were not delivered and, through the two accepted names, that it is live.
    if js_gate(r, has_js, "OPT/EVENT-RESERVED-NAMES", "event-subscriptions") {
        r.run("OPT/EVENT-RESERVED-NAMES", Level::Optional("event-subscriptions"), |c| {
            let e = evt_setup(c, "confevtr")?;
            let mark = format!("forged-{}", run_uid());
            let data = format!(r#"{{"m":"{mark}"}}"#);
            let m = mark.clone();
            let frames = evt_stream(
                c,
                &e.topic,
                &[],
                move |fs| evt_has_marked(fs, "OnChange", &m) && evt_has_marked(fs, "onEnter", &m),
                || {
                    for name in EVT_RESERVED {
                        let resp = evt_publish(c, &e, name, &data)?;
                        evt_refused(&resp, 403, "forbidden")
                            .map_err(|x| format!("publishing reserved name '{name}': {x}"))?;
                    }
                    for name in ["OnChange", "onEnter"] {
                        let resp = evt_publish(c, &e, name, &data)?;
                        status(&resp, 200).map_err(|x| format!("publishing ordinary name '{name}': {x}"))?;
                    }
                    Ok(())
                },
            )?;
            if !(evt_has_marked(&frames, "OnChange", &mark) && evt_has_marked(&frames, "onEnter", &mark)) {
                return Err(
                    "the accepted control events never arrived on the stream, so the stream proves nothing".into()
                );
            }
            if let Some(f) = frames.iter().find(|f| EVT_RESERVED.contains(&f.event.as_str()) && f.data.contains(&mark))
            {
                return Err(format!("a verb's forged '{}' event reached the stream: {}", f.event, truncate(&f.data)));
            }
            Ok(())
        });
    }

    // Draft §Publishing events, "Names and payloads": a name is non-empty and has no control
    // character; a publish that breaks it fails invalid-input (422 through a verb) and the event
    // is neither retained nor delivered.
    if js_gate(r, has_js, "OPT/EVENT-NAME-RULE", "event-subscriptions") {
        r.run("OPT/EVENT-NAME-RULE", Level::Optional("event-subscriptions"), |c| {
            let e = evt_setup(c, "confevtn")?;
            let mark = format!("badname-{}", run_uid());
            let data = format!(r#"{{"m":"{mark}"}}"#);
            let bad = ["", "a\nb", "a\rb", "a\u{0}b", "a\u{1f}b", "a\u{7f}b"];
            let m = mark.clone();
            let frames = evt_stream(
                c,
                &e.topic,
                &[],
                move |fs| evt_has_marked(fs, "ping", &m),
                || {
                    for name in bad {
                        let resp = evt_publish(c, &e, name, &data)?;
                        evt_refused(&resp, 422, "invalid-input")
                            .map_err(|x| format!("publishing name {name:?}: {x}"))?;
                    }
                    status(&evt_publish(c, &e, "ping", &data)?, 200)
                },
            )?;
            if !evt_has_marked(&frames, "ping", &mark) {
                return Err(
                    "the accepted control event 'ping' never arrived on the stream, so the stream proves nothing"
                        .into(),
                );
            }
            if let Some(f) = frames.iter().find(|f| f.event != "ping" && f.data.contains(&mark)) {
                return Err(format!(
                    "an event with an invalid name was delivered as {:?}: {}",
                    f.event,
                    truncate(&f.data)
                ));
            }
            Ok(())
        });
    }

    // Draft §Publishing events, "Names and payloads": data is empty or one JSON object, with no
    // top-level member whose name begins with `$` (the escaped spelling included); the server
    // otherwise leaves the payload as written (member order, big integers, nested `$` names).
    if js_gate(r, has_js, "OPT/EVENT-PAYLOAD-OBJECT", "event-subscriptions") {
        r.run("OPT/EVENT-PAYLOAD-OBJECT", Level::Optional("event-subscriptions"), |c| {
            let e = evt_setup(c, "confevtd")?;
            let mark = format!("badpayload-{}", run_uid());
            let refused: Vec<String> = vec![
                format!(r#"["{mark}"]"#),
                format!(r#""{mark}""#),
                "1".into(),
                "null".into(),
                mark.clone(),
                format!("{{}} {mark}"),
                format!(r#"{{"$publisher":"{mark}"}}"#),
                format!(r#"{{"$x":"{mark}"}}"#),
                // The member name spelled with a JSON escape (backslash, u, 0024): the server
                // decodes it before it checks the name.
                format!("{{\"{}u0024publisher\":\"{mark}\"}}", '\\'),
            ];
            let accepted: [(&'static str, &str); 4] = [
                ("okempty", ""),
                ("okobj", "{}"),
                ("okdeep", r#"{"a":{"$publisher":"inner"}}"#),
                ("okbytes", r#"{"z":1,"n":12345678901234567890,"a":2}"#),
            ];
            let frames = evt_stream(
                c,
                &e.topic,
                &[],
                move |fs| ["okempty", "okobj", "okdeep", "okbytes"].iter().all(|n| evt_has(fs, n)),
                || {
                    for data in &refused {
                        let resp = evt_publish(c, &e, "ping", data)?;
                        evt_refused(&resp, 422, "invalid-input")
                            .map_err(|x| format!("publishing data {data:?}: {x}"))?;
                    }
                    for (name, data) in accepted {
                        let resp = evt_publish(c, &e, name, data)?;
                        status(&resp, 200).map_err(|x| format!("publishing acceptable data {data:?}: {x}"))?;
                    }
                    Ok(())
                },
            )?;
            for (name, _) in accepted {
                if !evt_has(&frames, name) {
                    return Err(format!(
                        "the accepted event '{name}' never arrived on the stream, so the stream proves nothing"
                    ));
                }
            }
            // Every refused publish was named `ping`, and no accepted one was.
            if let Some(f) = frames.iter().find(|f| f.event == "ping" || f.data.contains(&mark)) {
                return Err(format!(
                    "an event with a refused payload was delivered as '{}': {}",
                    f.event,
                    truncate(&f.data)
                ));
            }
            let frame = |n: &str| frames.iter().find(|f| f.event == n).ok_or_else(|| format!("no '{n}' frame"));
            let deep = frame("okdeep")?;
            evt_publisher(deep)?;
            contains(&deep.data, r#""a":{"$publisher":"inner"}"#)?;
            if deep.data.matches("\"$publisher\"").count() != 2 {
                return Err(format!(
                    "expected the server's stamp plus the publisher's nested member, got: {}",
                    truncate(&deep.data)
                ));
            }
            let bytes = frame("okbytes")?;
            evt_publisher(bytes)?;
            contains(&bytes.data, r#""z":1,"n":12345678901234567890,"a":2"#)?;
            for n in ["okempty", "okobj"] {
                evt_publisher(frame(n)?)?;
            }
            Ok(())
        });
    }

    // Draft §Publishing events ("The publisher") and §Delivering events to clients: every event
    // on the stream is an object with a server-set `$publisher`; an auto-published lifecycle event
    // carries kind host. Needs no scripting tier: a data-plane write publishes the event. A server
    // auto-publishes only when it supports targeted invalidation, so that token gates it too.
    if gate(r, "OPT/EVENT-PUBLISHER-SSE", "event-subscriptions")
        && gate(r, "OPT/EVENT-PUBLISHER-SSE", "targeted-invalidation")
    {
        r.run("OPT/EVENT-PUBLISHER-SSE", Level::Optional("event-subscriptions"), |c| {
            let topic = evt_topic(c, "confevth")?;
            let frames = evt_stream(
                c,
                &topic,
                &[],
                |fs| evt_has(fs, "onChange"),
                || {
                    status(
                        &c.send(
                            "PUT",
                            &format!("/act/{topic}"),
                            &[("content-type", "application/json")],
                            Some(br#"{"k":"w"}"#),
                        )?,
                        204,
                    )
                },
            )?;
            if !evt_has(&frames, "onChange") {
                return Err("no 'onChange' frame arrived for a data-plane write".into());
            }
            for f in &frames {
                let p = evt_publisher(f)?;
                if EVT_RESERVED.contains(&f.event.as_str()) && pub_kind(&p) != "host" {
                    return Err(format!("'{}' is the server's event and must carry kind host, got {p}", f.event));
                }
            }
            Ok(())
        });
    }

    // A binary write is an object write (ADR-0157): its lifecycle event reaches a subscriber with the JSON write's payload.
    if gate(r, "OPT/EVENT-BINARY", "event-subscriptions") && gate(r, "OPT/EVENT-BINARY", "binary-values") {
        r.run("OPT/EVENT-BINARY", Level::Optional("event-subscriptions"), |c| {
            let topic = format!("conf-evtbin/t{}", run_uid());
            let put = |bytes: &'static [u8]| -> Result<(), String> {
                let r = c.send("PUT", &format!("/act/{topic}"), &[("content-type", "image/png")], Some(bytes))?;
                if matches!(r.status, 200 | 201 | 204) {
                    Ok(())
                } else {
                    Err(format!("binary PUT answered {}; body={}", r.status, truncate(&r.body)))
                }
            };
            // A stream needs an object to subscribe to, so the creating write comes first and the
            // stream replays from the start of the object's life, then sees the live overwrite.
            put(&[0x89, b'P', b'N', b'G', 0x00, 0xff])?;
            let frames = evt_stream(
                c,
                &topic,
                &[("last-event-id", "0")],
                |fs| evt_has(fs, "onCreate") && evt_has(fs, "onChange"),
                || put(&[0xde, 0xad, 0x00, 0xbe, 0xef, 0xff]),
            )?;
            let names: Vec<&str> =
                frames.iter().map(|f| f.event.as_str()).filter(|n| matches!(*n, "onCreate" | "onChange")).collect();
            if names != ["onCreate", "onChange"] {
                return Err(format!(
                    "two binary PUTs must publish onCreate then onChange, the stream carried {names:?}"
                ));
            }
            for f in &frames {
                let p = evt_publisher(f)?;
                if pub_kind(&p) != "host" {
                    return Err(format!("'{}' is the server's event and must carry kind host, got {p}", f.event));
                }
                if f.data.contains("$blob") {
                    return Err(format!(
                        "the event of a binary write must not describe the value: {}",
                        truncate(&f.data)
                    ));
                }
            }
            Ok(())
        });
    }

    // The verb half: a verb's event carries kind verb and the route of the verb DEFINITION (its
    // `{id}` pattern), never the concrete path it was invoked on.
    if js_gate(r, has_js, "OPT/EVENT-PUBLISHER-VERB-SSE", "event-subscriptions") {
        r.run("OPT/EVENT-PUBLISHER-VERB-SSE", Level::Optional("event-subscriptions"), |c| {
            let e = evt_setup(c, "confevtp")?;
            let mark = format!("verbpub-{}", run_uid());
            let data = format!(r#"{{"m":"{mark}"}}"#);
            let m = mark.clone();
            let frames = evt_stream(
                c,
                &e.topic,
                &[],
                move |fs| evt_has_marked(fs, "ping", &m),
                || status(&evt_publish(c, &e, "ping", &data)?, 200),
            )?;
            for f in &frames {
                evt_publisher(f)?;
            }
            let f = frames
                .iter()
                .find(|f| f.event == "ping" && f.data.contains(&mark))
                .ok_or("no 'ping' frame arrived on the stream")?;
            let p = evt_publisher(f)?;
            if pub_kind(&p) != "verb" || p.get("verb").and_then(|v| v.as_str()) != Some(e.pattern.as_str()) {
                return Err(format!(
                    "a verb's event must carry kind verb and the pattern {:?} (not the concrete route), got {p}",
                    e.pattern
                ));
            }
            Ok(())
        });
    }

    // ADR-0158: a resume never replays events published before the latest change to the object's `$policy`;
    // it gets one `gap` without `missed`. Needs the server's automatic `onChange`, so `targeted-invalidation` gates it too.
    if gate(r, "OPT/EVENT-REPLAY-AUTHZ-FLOOR", "event-subscriptions")
        && gate(r, "OPT/EVENT-REPLAY-AUTHZ-FLOOR", "object-policy")
        && gate(r, "OPT/EVENT-REPLAY-AUTHZ-FLOOR", "targeted-invalidation")
    {
        r.run("OPT/EVENT-REPLAY-AUTHZ-FLOOR", Level::Optional("event-subscriptions"), |c| {
            let topic = evt_topic(c, "confevtf")?;
            let json = [("content-type", "application/json")];
            let put = |body: &[u8]| status(&c.send("PUT", &format!("/act/{topic}"), &json, Some(body))?, 204);
            // Two onChange events before the change; the first frame's id is the resume cursor.
            let before = evt_stream(
                c,
                &topic,
                &[],
                |fs| fs.iter().filter(|f| f.event == "onChange").count() >= 2,
                || {
                    put(br#"{"k":"a"}"#)?;
                    put(br#"{"k":"b"}"#)
                },
            )?;
            let first = before
                .first()
                .and_then(|f| f.id.clone())
                .ok_or("the first frame carries no id, so a resume cursor cannot be formed")?;
            let old_ids: Vec<String> =
                before.iter().filter(|f| f.event == "onChange").filter_map(|f| f.id.clone()).collect();
            if old_ids.len() < 2 {
                return Err(format!("{UNAVAILABLE}the server delivered fewer than two onChange events"));
            }
            put(br#"{"$policy":{"read":["public"],"write":["public"],"delete":["public"]}}"#)?;
            put(br#"{"k":"c"}"#)?;
            let frames = c.sse_frames(
                &format!("/act/{topic}"),
                &[("last-event-id", first.as_str())],
                Duration::from_secs(10),
                || {},
                |fs| {
                    fs.iter().any(|f| f.event == "onChange" && f.data.contains("\"c\""))
                        || fs.iter().filter(|f| f.event == "onChange").count() >= 3
                },
            )?;
            if let Some(f) = frames.iter().find(|f| f.id.as_ref().is_some_and(|i| old_ids.contains(i))) {
                return Err(format!(
                    "an event published before the policy change was replayed ('{}', id {:?})",
                    f.event, f.id
                ));
            }
            let gap = frames
                .iter()
                .find(|f| f.event == "gap")
                .ok_or("a resume that lost events to the policy change got no gap frame")?;
            let v: serde_json::Value = serde_json::from_str(&gap.data).map_err(|e| e.to_string())?;
            if v.get("missed").is_some() {
                return Err(format!("the gap must carry no 'missed' (withheld events are not counted): {}", gap.data));
            }
            if !frames.iter().any(|f| f.event == "onChange") {
                return Err("the events after the change did not arrive".into());
            }
            Ok(())
        });
    }

    // Draft §Publishing events ("The publisher"): the route travels as an escaped JSON string,
    // never pasted into the payload. A route whose object path holds `"` and `\` would break
    // out of the string or add a second `kind` if it were pasted.
    if js_gate(r, has_js, "OPT/EVENT-PUBLISHER-ESCAPE", "event-subscriptions") {
        r.run_cond("OPT/EVENT-PUBLISHER-ESCAPE", |c| {
            let topic = evt_topic(c, "confevte")?;
            let pat = "q\"x\\y/{id}:pub";
            let route_q = "q%22x%5Cy/%7Bid%7D:pub";
            let dep = c.send(
                "POST",
                &format!("/act/modules?verb={route_q}&kind=action&event=allow&lang=text/javascript&wall_ms=30000"),
                &[("content-type", "text/javascript")],
                Some(EVT_PUBLISHER_SRC),
            )?;
            if !matches!(dep.status, 200 | 201) {
                return Ok(Some(format!(
                    "the server does not accept a quote or backslash in an object path (deploy answered {})",
                    dep.status
                )));
            }
            let mark = format!("escape-{}", run_uid());
            let data = format!(r#"{{"m":"{mark}"}}"#);
            let m = mark.clone();
            let out = evt_stream(
                c,
                &topic,
                &[],
                move |fs| evt_has_marked(fs, "ping", &m),
                || status(&evt_publish_via(c, "/act/q%22x%5Cy/1:pub", &topic, "ping", &data)?, 200),
            );
            // Remove the verb whatever the outcome.
            let _ = c.send("DELETE", &format!("/act/{route_q}/code"), &[], None);
            let frames = out?;
            let f = frames
                .iter()
                .find(|f| f.event == "ping" && f.data.contains(&mark))
                .ok_or("no 'ping' frame arrived on the stream")?;
            let p = evt_publisher(f)?;
            if pub_kind(&p) != "verb" || p.get("verb").and_then(|k| k.as_str()) != Some(pat) {
                return Err(format!("expected kind verb with the pattern {pat:?} as one string, got {p}"));
            }
            Ok(None)
        });
    }

    // Draft §Delivering events to clients: a server SHOULD signal a gap to a lagging subscriber.
    // Missing it is a warning; the frame's shape, when one arrives, is checked separately.
    if js_gate(r, has_js, "OPT/EVENT-GAP-SIGNAL", "event-subscriptions") {
        r.run("OPT/EVENT-GAP-SIGNAL", Level::Should, |c| match evt_gap_probe(c)? {
            Some(_) => Ok(()),
            None => Err("no gap after 600 events behind a resume cursor (retention may hold them all)".into()),
        });
    }
    // A `gap` event's payload is an object carrying `$publisher` kind host, and `missed`, if
    // present, is a number of events.
    if js_gate(r, has_js, "OPT/EVENT-GAP-FRAME", "event-subscriptions") {
        r.run("OPT/EVENT-GAP-FRAME", Level::Optional("event-subscriptions"), |c| {
            let Some(gap) = evt_gap_probe(c)? else {
                return Err(format!("{UNAVAILABLE}the server sent no gap frame to inspect"));
            };
            let p = evt_publisher(&gap)?;
            if pub_kind(&p) != "host" {
                return Err(format!("the gap frame must carry kind host, got {p}"));
            }
            let v: serde_json::Value = serde_json::from_str(&gap.data).map_err(|e| e.to_string())?;
            match v.get("missed") {
                Some(m) if !m.is_u64() => Err(format!("'missed' is a number of events, got {m}")),
                _ => Ok(()),
            }
        });
    }

    // Draft §Verb subscriptions: the input a server passes to the target includes the event's
    // payload with its `$publisher` member. The target records its raw input, which the check
    // reads without assuming the input's shape: any value under `$publisher` counts, and the
    // delivery is picked by a mark it carries.
    // Both subscription checks register a subscription on a fresh topic whose target records its
    // raw input; `sub_run` is the shared body. The verb half needs only subscriptions and events;
    // the lifecycle half also needs the server to auto-publish, so it has its own id and gate.
    fn sub_run(c: &Client, lifecycle: bool) -> Result<(), String> {
        let e = evt_setup(c, "confsubp")?;
        let hj = [("content-type", "application/json")];
        evt_deploy(c, "confsubp:rec", br#"function invoke(i){ obj.set("input", i); return "ok"; }"#)?;
        reaped(c, |reap| {
            let reg = c.send(
                "POST",
                "/act/subscriptions",
                &hj,
                Some(format!(r#"{{"topic":"{}","target":"confsubp:rec"}}"#, e.topic).as_bytes()),
            )?;
            reap.add_own_registration("subscriptions", &reg);
            status(&reg, 201)?;
            // The target's recorded input, once it holds `needle`. `again` republishes about
            // once a second, since a server may space deliveries.
            let wait_for =
                |needle: &str, again: Option<&dyn Fn() -> Result<(), String>>| -> Result<serde_json::Value, String> {
                    for n in 0..300 {
                        if let Some(f) = again {
                            if n % 10 == 0 {
                                f()?;
                            }
                        }
                        let g = c.send("GET", "/act/confsubp", &[], None)?;
                        if let Some(input) = serde_json::from_str::<serde_json::Value>(&g.body)
                            .ok()
                            .and_then(|o| o.get("input").and_then(|s| s.as_str().map(String::from)))
                        {
                            if input.contains(needle) {
                                return Ok(serde_json::from_str(&input).unwrap_or(serde_json::Value::String(input)));
                            }
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    Err(format!("the subscription target never received a delivery carrying '{needle}' within 30s"))
                };
            if lifecycle {
                // A lifecycle event from a data-plane write is the server's.
                stored(&c.send("PUT", &format!("/act/{}", e.topic), &hj, Some(br#"{"k":"w"}"#))?)?;
                let input = wait_for(&e.topic, None)?;
                let p = find_publisher(&input).ok_or_else(|| {
                    format!("the delivery carries no $publisher object: {}", truncate(&input.to_string()))
                })?;
                if pub_kind(&p) != "host" {
                    return Err(format!("a delivered lifecycle event must carry kind host, got {p}"));
                }
                return Ok(());
            }
            let mark = format!("subpub-{}", run_uid());
            let data = format!(r#"{{"m":"{mark}"}}"#);
            let again = || status(&evt_publish(c, &e, "ping", &data)?, 200);
            let input = wait_for(&mark, Some(&again))?;
            let p = find_publisher(&input).ok_or_else(|| {
                format!("the delivery carries no $publisher object: {}", truncate(&input.to_string()))
            })?;
            if pub_kind(&p) != "verb" || p.get("verb").and_then(|v| v.as_str()) != Some(e.pattern.as_str()) {
                return Err(format!(
                    "a delivered verb event must carry kind verb and the pattern {:?}, got {p}",
                    e.pattern
                ));
            }
            Ok(())
        })
    }
    if gate(r, "REG/SUBSCRIPTION-PUBLISHER", "event-subscriptions")
        && js_gate(r, has_js, "REG/SUBSCRIPTION-PUBLISHER", "verb-subscriptions")
    {
        r.run("REG/SUBSCRIPTION-PUBLISHER", Level::Optional("verb-subscriptions"), |c| sub_run(c, false));
    }
    if gate(r, "REG/SUBSCRIPTION-PUBLISHER-HOST", "event-subscriptions")
        && gate(r, "REG/SUBSCRIPTION-PUBLISHER-HOST", "targeted-invalidation")
        && js_gate(r, has_js, "REG/SUBSCRIPTION-PUBLISHER-HOST", "verb-subscriptions")
    {
        r.run("REG/SUBSCRIPTION-PUBLISHER-HOST", Level::Optional("verb-subscriptions"), |c| sub_run(c, true));
    }
}

/// Core "API root", "A leading / in a name": a route or object path a server is given with one leading '/' is the
/// name without it, a second '/' is refused, and nothing stored or returned carries one. These are the places no
/// other check reaches; the listing and query prefix, the `readers:` path and the write-scope member are pinned in
/// their own checks.
fn leading_slash_checks(r: &mut Runner, has_js: bool) {
    if gate(r, "OPT/LEADSLASH-VERB", "object-data-access") && js_gate(r, has_js, "OPT/LEADSLASH-VERB", "composition") {
        r.run("OPT/LEADSLASH-VERB", Level::Optional("composition"), |c| {
            let ns = format!("conflsv{}", run_uid());
            let hj = [("content-type", "application/json")];
            // Neither verb publishes, so neither names `event`: a host without the capability refuses `event=allow`.
            dp_deploy(c, &format!("{ns}/t:ran"), br#"function invoke(i){ return "ran"; }"#)?;
            let src = br#"function invoke(i){ var a = JSON.parse(i);
              if (a.op === "set") { obj.setAt(a.p, "k", "one"); return "ok"; }
              if (a.op === "call") { return compose(a.p, ""); }
              return JSON.stringify(obj.getAt(a.p, "k")); }"#;
            dp_deploy(c, &format!("{ns}:io&calls={ns}/t:ran"), src)?;
            let io = |op: &str, p: String| {
                let body = serde_json::json!({"op": op, "p": p}).to_string();
                c.send("POST", &format!("/act/{ns}:io"), &hj, Some(body.as_bytes()))
            };
            // A write through '/<path>' lands on '<path>', and both spellings read it.
            status(&io("set", format!("/{ns}/o"))?, 200)?;
            let got = c.send("GET", &format!("/act/{ns}/o"), &[], None)?;
            status(&got, 200).and_then(|_| contains(&got.body, "one"))?;
            for p in [format!("{ns}/o"), format!("/{ns}/o")] {
                let got = io("get", p.clone())?;
                if got.status != 200 || got.body != "\"one\"" {
                    return Err(format!("get-at '{p}' must read the value: {} {}", got.status, truncate(&got.body)));
                }
            }
            // A second '/' is not an object path: the write is refused and nothing is stored.
            let got = io("set", format!("//{ns}/p"))?;
            if got.status == 200 {
                return Err("set-at with two leading '/' must be refused".into());
            }
            status(&c.send("GET", &format!("/act/{ns}/p"), &[], None)?, 404)?;
            // A composed route is compared with the declared one after the '/' is removed.
            let got = io("call", format!("/{ns}/t:ran"))?;
            if got.status != 200 || got.body != "ran" {
                return Err(format!(
                    "compose of '/<route>' must run the route: {} {}",
                    got.status,
                    truncate(&got.body)
                ));
            }
            if io("call", format!("//{ns}/t:ran"))?.status == 200 {
                return Err("compose of a route with two leading '/' must be refused".into());
            }
            Ok(())
        });
    }
    let verb_subs = r.features.contains("verb-subscriptions");
    if js_gate(r, has_js, "OPT/LEADSLASH-TOPIC", "event-subscriptions") {
        r.run("OPT/LEADSLASH-TOPIC", Level::Optional("event-subscriptions"), |c| {
            let e = evt_setup(c, "conflst")?;
            let mark = format!("ls-{}", run_uid());
            let data = format!(r#"{{"m":"{mark}"}}"#);
            let (m, slashed) = (mark.clone(), format!("/{}", e.topic));
            let frames = evt_stream(
                c,
                &e.topic,
                &[],
                move |fs| evt_has_marked(fs, "ping", &m),
                || {
                    let twice = evt_publish_via(c, &e.route, &format!("/{slashed}"), "ping", &data)?;
                    evt_refused(&twice, 422, "invalid-input").map_err(|x| format!("a topic with two '/': {x}"))?;
                    status(&evt_publish_via(c, &e.route, &slashed, "ping", &data)?, 200)
                },
            )?;
            if !evt_has_marked(&frames, "ping", &mark) {
                return Err("an event published to '/<topic>' must arrive on '<topic>'".into());
            }
            if !verb_subs {
                return Ok(());
            }
            // A subscription stores and returns the topic without the '/'.
            let hj = [("content-type", "application/json")];
            evt_deploy(c, "conflst:rec", br#"function invoke(i){ return "ok"; }"#)?;
            reaped(c, |reap| {
                let sub = |topic: &str| -> Result<Resp, String> {
                    let body = serde_json::json!({"topic": topic, "target": "conflst:rec"}).to_string();
                    let r = c.send("POST", "/act/subscriptions", &hj, Some(body.as_bytes()))?;
                    reap.add_own_registration("subscriptions", &r);
                    Ok(r)
                };
                status(&sub(&format!("/{slashed}"))?, 400)?;
                let reg = sub(&slashed)?;
                status(&reg, 201)?;
                let v: serde_json::Value = serde_json::from_str(&reg.body).map_err(|e| e.to_string())?;
                if v["topic"] != serde_json::json!(e.topic) {
                    return Err(format!("a subscription's topic has no leading '/': {}", truncate(&reg.body)));
                }
                Ok(())
            })
        });
    }
    if gate(r, "OPT/LEADSLASH-MCP", "mcp-facet") && gate(r, "OPT/LEADSLASH-MCP", "data-plane") {
        let has_listing = r.features.contains("object-listing");
        r.run("OPT/LEADSLASH-MCP", Level::Optional("mcp-facet"), |c| {
            let hj = [("content-type", "application/json")];
            for p in ["conflsm/a/1", "conflsm/a/2"] {
                stored(&c.send("PUT", &format!("/act/{p}"), &hj, Some(br#"{"k":"v"}"#))?)?;
            }
            let tool = |name: &str, args: serde_json::Value| -> Result<serde_json::Value, String> {
                let req = serde_json::json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}
                });
                let h = [("content-type", "application/json"), ("accept", "application/json, text/event-stream")];
                let got = c.send("POST", "/mcp", &h, Some(req.to_string().as_bytes()))?;
                status(&got, 200)?;
                httpv_mcp_result(&got)
            };
            let same = |name: &str, key: &str, plain: &str| -> Result<(), String> {
                let want = tool(name, serde_json::json!({key: plain}))?;
                if mcp_is_error(&want) {
                    return Err(format!("control: {name} {key}={plain} must succeed: {want}"));
                }
                let got = tool(name, serde_json::json!({key: format!("/{plain}")}))?;
                if got["structuredContent"] != want["structuredContent"] || mcp_is_error(&got) {
                    return Err(format!("{name}: {key}=/{plain} must answer as {key}={plain} does: {got}"));
                }
                if got.to_string().contains(&format!("\"/{plain}")) {
                    return Err(format!("{name}: a returned name has no leading '/': {got}"));
                }
                let twice = tool(name, serde_json::json!({key: format!("//{plain}")}))?;
                if !mcp_is_error(&twice) {
                    return Err(format!("{name}: {key}=//{plain} must be a tool error: {twice}"));
                }
                Ok(())
            };
            same("get_object", "path", "conflsm/a/1")?;
            if has_listing {
                same("list_objects", "prefix", "conflsm/a/")?;
            } else {
                mcp_no_listing(&tool("list_objects", serde_json::json!({"prefix": "conflsm/a/"}))?)?;
            }
            if has_js {
                let path = "/act/modules?verb=conflsm:hi&kind=function&exec=public&lang=text/javascript&wall_ms=30000";
                let src = br#"function invoke(i){ return JSON.stringify({ok: true}); }"#;
                deploy_replaced(&c.send("POST", path, &[("content-type", "text/javascript")], Some(src))?)?;
                same("call_function", "route", "conflsm:hi")?;
            }
            Ok(())
        });
    }
}

/// One JSON-RPC request at `/mcp`, as `auth` (a full `Bearer ...` value) or the configured bearer.
fn mcp_request(
    c: &Client,
    auth: Option<&str>,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let req = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
    let mut h = vec![
        ("content-type", "application/json"),
        ("accept", "application/json, text/event-stream"),
        // The revision the draft requires of every server.
        ("mcp-protocol-version", "2025-06-18"),
    ];
    let got = match auth {
        Some(a) => {
            h.push(("authorization", a));
            c.anonymous().send("POST", "/mcp", &h, Some(req.as_bytes()))?
        }
        None => c.send("POST", "/mcp", &h, Some(req.as_bytes()))?,
    };
    mcp_tool_result(&got)
}

fn mcp_call(c: &Client, auth: Option<&str>, tool: &str, args: serde_json::Value) -> Result<serde_json::Value, String> {
    mcp_request(c, auth, "tools/call", serde_json::json!({"name": tool, "arguments": args}))
}

/// `get_operation` takes exactly one argument, a required `name`.
fn mcp_operation_schema(c: &Client, auth: Option<&str>) -> Result<(), String> {
    let list = mcp_request(c, auth, "tools/list", serde_json::json!({}))?;
    let tool = list["tools"]
        .as_array()
        .and_then(|t| t.iter().find(|t| t["name"] == "get_operation"))
        .ok_or_else(|| format!("tools/list has no get_operation: {list}"))?;
    let schema = &tool["inputSchema"];
    let only_name = schema["properties"].as_object().is_some_and(|p| p.len() == 1 && p.contains_key("name"));
    if !only_name || schema["required"] != serde_json::json!(["name"]) {
        return Err(format!("get_operation must take exactly one required argument, name: {tool}"));
    }
    Ok(())
}

/// Poll the `conf:run` operation at `loc` until it is done; the last `GET`.
fn mcp_settled_get(c: &Client, loc: &str, headers: &[(&str, &str)]) -> Result<Resp, String> {
    let mut got = c.send_ref("GET", loc, "/act/conf:run", headers, None)?;
    for _ in 0..150 {
        status(&got, 200)?;
        if json_of(&got)["done"] == serde_json::json!(true) {
            return Ok(got);
        }
        std::thread::sleep(Duration::from_millis(100));
        got = c.send_ref("GET", loc, "/act/conf:run", headers, None)?;
    }
    Err("operation did not complete within 15s".into())
}

const OP_EVICTED: &str = "the server evicted the completed operation after one read";

/// A server may evict a completed operation once it was read: is it gone over HTTP too?
fn mcp_op_evicted(c: &Client, loc: &str, headers: &[(&str, &str)]) -> Result<bool, String> {
    Ok(c.send_ref("GET", loc, "/act/conf:run", headers, None)?.status == 404)
}

/// The revision that admits any JSON value as `structuredContent`; older ones admit only an object.
const MCP_ANY_VALUE_REVISION: &str = "2026-07-28";

/// `call_function` at `MCP_ANY_VALUE_REVISION`. `None`: the server does not negotiate that revision.
fn mcp_call_any_value(c: &Client, route: &str) -> Result<Option<serde_json::Value>, String> {
    let req = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "call_function", "arguments": {"route": route}, "_meta": {
            "io.modelcontextprotocol/protocolVersion": MCP_ANY_VALUE_REVISION,
            "io.modelcontextprotocol/clientInfo": {"name": "restact-conformance", "version": "0"},
            "io.modelcontextprotocol/clientCapabilities": {}
        }}
    });
    let h = [
        ("content-type", "application/json"),
        ("accept", "application/json, text/event-stream"),
        ("mcp-protocol-version", MCP_ANY_VALUE_REVISION),
        ("mcp-method", "tools/call"),
        ("mcp-name", "call_function"),
    ];
    let got = c.send("POST", "/mcp", &h, Some(req.to_string().as_bytes()))?;
    // A revision that is not negotiated gets an answer about it, or a 400 with no JSON-RPC error; -32020 is a header that
    // disagrees with the body.
    let text = got.body.to_ascii_lowercase().replace("protocol-version", "protocol version");
    let refused = text.contains("-32022")
        || ((text.contains("protocol version") || text.contains(MCP_ANY_VALUE_REVISION)) && !text.contains("-32020"))
        || (got.status == 400 && json_of(&got)["error"]["code"].is_null());
    match mcp_tool_result(&got) {
        Ok(v) => Ok(Some(v)),
        Err(_) if refused => Ok(None),
        Err(e) => Err(e),
    }
}

/// The result of a verb that declares no media type is not JSON, even when its bytes parse as JSON (mcp "Parity").
fn mcp_result_undeclared(c: &Client) -> Result<(), String> {
    let discovery = c.send("GET", "/.well-known/restact", &[], None)?;
    let defaulted = json_of(&discovery)["verbs"].as_array().is_some_and(|verbs| {
        verbs.iter().filter(|e| e["route"] == "conf:wc").any(|e| {
            let v = &e["verb"];
            !v["produces"].is_null() || v["httpVerb"]["produces"].as_array().is_some_and(|p| !p.is_empty())
        })
    });
    if defaulted {
        return Err(format!("{UNAVAILABLE}conf:wc's descriptor shows a default media type"));
    }
    let wc = fixture("RESTACT_FIX_WC")?;
    let control = format!("confmcpu{}:wc", run_uid());
    let deploy = format!("{control}&kind=function&exec=public&produces=application/json");
    deployed(
        &deploy,
        &c.send("POST", &format!("/act/modules?verb={deploy}"), &[("content-type", "application/wasm")], Some(&wc))?,
    )?;
    // The HTTP answer's bytes, and the tool result of the same call.
    let both = |route: &str| -> Result<(String, serde_json::Value, serde_json::Value), String> {
        let http = c.send("GET", &format!("/act/{route}"), &[], None)?;
        status(&http, 200)?;
        let value = serde_json::from_str(&http.body)
            .map_err(|_| format!("{UNAVAILABLE}the output of {route} is not JSON: {}", truncate(&http.body)))?;
        let result = mcp_call_any_value(c, route)?.ok_or_else(|| {
            // The control goes first, so a refusal after it is not about the revision.
            if route == "conf:wc" {
                return "call_function on conf:wc is refused where the control was answered".to_string();
            }
            format!("{UNAVAILABLE}the server does not negotiate MCP revision {MCP_ANY_VALUE_REVISION}")
        })?;
        if mcp_is_error(&result) {
            return Err(format!("call_function on {route} is a tool error: {result}"));
        }
        Ok((http.body, value, result))
    };
    let res = (|| {
        let (_, value, declared) = both(&control)?;
        if declared.get("structuredContent") != Some(&value) {
            return Err(format!(
                "control: the result of a verb that declares application/json must carry structuredContent {value}: \
                 {declared}"
            ));
        }
        let (bytes, _, result) = both("conf:wc")?;
        if result.get("structuredContent").is_some() {
            return Err(format!("conf:wc declares no media type, so its result has no structuredContent: {result}"));
        }
        let content = result["content"].as_array().map(Vec::as_slice).unwrap_or_default();
        match content {
            [one] if one["type"] == "text" && one["text"] == bytes.as_str() => Ok(()),
            _ => Err(format!("want one text item holding exactly the response's bytes {bytes:?}: {result}")),
        }
    })();
    remove_fixtures(c, &[], &[&format!("/act/{control}/code")]);
    res
}

fn mcp_tool_checks(r: &mut Runner, has_js: bool) {
    if gate(r, "OPT/MCP-RESULT-UNDECLARED", "mcp-facet") {
        r.run("OPT/MCP-RESULT-UNDECLARED", Level::Optional("mcp-facet"), mcp_result_undeclared);
    }
    if gate(r, "OPT/MCP-TOOLS", "mcp-facet") {
        r.run("OPT/MCP-TOOLS", Level::Optional("mcp-facet"), |c| {
            let list = mcp_request(c, None, "tools/list", serde_json::json!({}))?;
            let tools = list["tools"].as_array().ok_or_else(|| format!("no tools: {list}"))?;
            let mut names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
            names.sort_unstable();
            let want = ["call_action", "call_function", "get_object", "get_operation", "list_objects", "list_verbs"];
            if names != want {
                return Err(format!("tools/list must hold exactly {want:?}, got {names:?}"));
            }
            for t in tools {
                let a = &t["annotations"];
                let read_only = a["readOnlyHint"] == serde_json::json!(true);
                if t["name"] == "call_action" {
                    if read_only || a.get("destructiveHint").is_some() {
                        return Err(format!("call_action is not read-only and claims no destructiveHint: {t}"));
                    }
                } else if !read_only {
                    return Err(format!("every tool but call_action has readOnlyHint true: {t}"));
                }
            }
            Ok(())
        });
    }
    if gate(r, "OPT/MCP-RESULT-TEXT", "mcp-facet") && gate(r, "OPT/MCP-RESULT-TEXT", "data-plane") {
        r.run("OPT/MCP-RESULT-TEXT", Level::Optional("mcp-facet"), |c| {
            let u = run_uid();
            let (obj, path) = (format!("mcpt{u}"), format!("mcpt{u}/o"));
            let hj = [("content-type", "application/json")];
            for p in [&obj, &path] {
                stored(&c.send("PUT", &format!("/act/{p}"), &hj, Some(br#"{"b":1,"a":"x y"}"#))?)?;
            }
            // A success carries the bytes the HTTP response carries.
            let same = |what: &str, uri: &str, tool: &str, args: serde_json::Value| -> Result<(), String> {
                let before = c.send("GET", uri, &[], None)?;
                status(&before, 200)?;
                let v = mcp_call(c, None, tool, args)?;
                let after = c.send("GET", uri, &[], None)?;
                status(&after, 200)?;
                if before.body != after.body {
                    return Err(format!("control: two GETs of {uri} must agree"));
                }
                let text = mcp_only_text(&v, what)?;
                if mcp_is_error(&v) || text != before.body || json_of(&before) != v["structuredContent"] {
                    return Err(format!(
                        "{what}: want the response's bytes as the text item; facet {v}, http {}",
                        truncate(&before.body)
                    ));
                }
                Ok(())
            };
            same("get_object", &format!("/act/{path}"), "get_object", serde_json::json!({"path": path}))?;
            if has_js {
                // Odd spacing and member order, so a re-serialised body does not pass.
                let src = r#"function invoke(i){ return '{  "z": 1,\n "a" : [ ] }'; }"#;
                let verb = format!("{obj}:fn");
                let deploy = format!(
                    "/act/modules?verb={verb}&kind=function&exec=public&lang=text/javascript&produces=application/json&wall_ms=30000"
                );
                status(&c.send("POST", &deploy, &[("content-type", "text/javascript")], Some(src.as_bytes()))?, 201)?;
                same("call_function", &format!("/act/{verb}"), "call_function", serde_json::json!({"route": verb}))?;
            }
            let v = mcp_call(c, None, "get_object", serde_json::json!({"path": format!("mcpt{u}/absent")}))?;
            mcp_refusal_text(&v, "get_object on an absent object")
        });
    }
    if gate(r, "OPT/MCP-WRONG-KIND", "mcp-facet")
        && gate(r, "OPT/MCP-WRONG-KIND", "data-plane")
        && gate(r, "OPT/MCP-WRONG-KIND", "object-data-access")
    {
        if !has_js {
            r.skip("OPT/MCP-WRONG-KIND", "needs a JS source tier");
        } else {
            r.run("OPT/MCP-WRONG-KIND", Level::Optional("mcp-facet"), |c| {
                let u = run_uid();
                let (act, func, obj) = (format!("mcpk{u}:act"), format!("mcpk{u}:fn"), format!("mcpk{u}/o"));
                let hj = [("content-type", "application/json")];
                stored(&c.send("PUT", &format!("/act/mcpk{u}"), &hj, Some(br#"{"s":"v"}"#))?)?;
                stored(&c.send("PUT", &format!("/act/{obj}"), &hj, Some(br#"{"s":"v"}"#))?)?;
                let writer = format!(r#"function invoke(i){{ obj.setAt("{obj}","k","1"); return "wrote"; }}"#);
                let reader = r#"function invoke(i){ return "read"; }"#;
                for (verb, kind, src) in [(&act, "action", writer.as_str()), (&func, "function", reader)] {
                    let path =
                        format!("/act/modules?verb={verb}&kind={kind}&exec=public&lang=text/javascript&wall_ms=30000");
                    status(&c.send("POST", &path, &[("content-type", "text/javascript")], Some(src.as_bytes()))?, 201)?;
                }
                let written = || -> Result<bool, String> {
                    let got = c.send("GET", &format!("/act/{obj}"), &[], None)?;
                    status(&got, 200)?;
                    Ok(json_of(&got).get("k").is_some())
                };
                for (tool, route, other) in
                    [("call_function", &act, "call_action"), ("call_action", &func, "call_function")]
                {
                    let v = mcp_call(c, None, tool, serde_json::json!({"route": route}))?;
                    let p = &v["structuredContent"];
                    if !mcp_is_error(&v)
                        || p["status"] != serde_json::json!(405)
                        || p["restact_code"] != serde_json::json!("method-not-allowed")
                        || !p.to_string().contains(other)
                    {
                        return Err(format!(
                            "{tool} of the other kind must be a 405 method-not-allowed naming {other}: {v}"
                        ));
                    }
                }
                if written()? {
                    return Err(format!("the refused call ran {act}"));
                }
                // Control: the right tool runs the action, so the unchanged object above means something.
                let v = mcp_call(c, None, "call_action", serde_json::json!({"route": act}))?;
                if mcp_is_error(&v) || !written()? {
                    return Err(format!("control: call_action of {act} must run it: {v}"));
                }
                Ok(())
            });
        }
    }
    let both = |r: &mut Runner, id| gate(r, id, "mcp-facet") && gate(r, id, "async-operations");
    if both(r, "OPT/MCP-GET-OPERATION") {
        let anon = r.anonymous;
        r.run_cond("OPT/MCP-GET-OPERATION", |c| {
            mcp_operation_schema(c, None)?;
            let start = c.send("POST", "/act/conf:run", &[("prefer", "respond-async")], Some(b"echo mcp"))?;
            if anon && start.location.is_none() {
                return Ok(Some("the server declined Prefer: respond-async for the anonymous principal".into()));
            }
            status(&start, 202)?;
            let loc = start.location.ok_or("no Location for the async operation")?;
            let id = c.location_id(&loc, "/act/conf:run").ok_or("the Location names no operation id")?;
            let got = mcp_settled_get(c, &loc, &[])?;
            let v = mcp_call(c, None, "get_operation", serde_json::json!({"name": format!("operations/{id}")}))?;
            if mcp_is_error(&v) && mcp_op_evicted(c, &loc, &[])? {
                return Ok(Some(OP_EVICTED.into()));
            }
            if mcp_is_error(&v) || v["structuredContent"] != json_of(&got) {
                return Err(format!(
                    "get_operation must answer what the GET answers; facet {v}, http {}",
                    truncate(&got.body)
                ));
            }
            let absent = format!("conformance-absent-{}", run_uid());
            let http = c.send("GET", &format!("/operations/{absent}"), &[], None)?;
            status(&http, 404)?;
            let v = mcp_call(c, None, "get_operation", serde_json::json!({"name": format!("operations/{absent}")}))?;
            let p = &v["structuredContent"];
            if !mcp_is_error(&v)
                || p["status"] != json_of(&http)["status"]
                || p["restact_code"] != json_of(&http)["restact_code"]
            {
                return Err(format!(
                    "an unknown operation must be refused as the GET is; facet {v}, http {}",
                    truncate(&http.body)
                ));
            }
            Ok(None)
        });
    }
}

/// The `service.objectBinding` a discovery document advertises; an absent member means `implicit`, the draft's default.
fn advertised_binding(discovery: &str) -> String {
    serde_json::from_str::<serde_json::Value>(discovery)
        .ok()
        .and_then(|v| v.get("service").and_then(|s| s.get("objectBinding")).and_then(|m| m.as_str()).map(String::from))
        .unwrap_or_else(|| "implicit".to_string())
}

/// Set when the server refused the service-root fixture deploy to this credential.
static ROOT_DEPLOY_REFUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Deploy the conformance fixtures via the management plane (our host's upload
/// shim). A minimal server without it should pre-deploy them and run with
/// RESTACT_CONFORMANCE_NO_SETUP=1.
/// Returns why setup was skipped when a fixture it needs is unavailable.
fn setup(c: &Client, composes: bool) -> Option<String> {
    let (demo, wc) = match (fixture("RESTACT_FIX_DEMO"), fixture("RESTACT_FIX_WC")) {
        (Ok(d), Ok(w)) => (d, w),
        (d, w) => {
            let why: Vec<String> = [d.err(), w.err()]
                .into_iter()
                .flatten()
                .map(|e| e.trim_start_matches(UNAVAILABLE).to_string())
                .collect();
            let why = why.join("; ");
            eprintln!("note: skipping fixture setup, {why}");
            return Some(why);
        }
    };
    let deploy = |q: &str, bytes: &[u8]| {
        // Keeps `client::SETUP_ROUTES` (what a skipped setup blocks) in step with this list.
        let route = q.split('&').next().unwrap_or(q);
        debug_assert!(client::is_setup_route(&format!("/act/{route}")), "{route} missing from SETUP_ROUTES");
        let send = |q: &str| {
            c.send("POST", &format!("/act/modules?verb={q}"), &[("content-type", "application/wasm")], Some(bytes))
        };
        let without = |q: &str, name: &str| q.split('&').filter(|p| !p.starts_with(name)).collect::<Vec<_>>().join("&");
        // A server without `composition` may refuse `calls`; every check that composes is gated on the token.
        let mut q = if composes { q.to_string() } else { without(q, "calls=") };
        let mut r = send(&q);
        // A compute limit is optional, so a server that enforces none refuses the declaration with 501;
        // the fixture then goes up without it and keeps its wall-clock deadline.
        if matches!(&r, Ok(resp) if resp.status == 501) && q.contains("&fuel=") {
            q = without(&q, "fuel=");
            r = send(&q);
        }
        match r {
            Ok(resp) if deploy_replaced(&resp).is_ok() => {}
            Ok(resp) => {
                eprintln!(
                    "fatal: fixture deploy '{q}' returned {} (need 200 or 201); is this our reference host?",
                    resp.status
                );
                std::process::exit(2);
            }
            Err(e) => {
                eprintln!("fatal: fixture deploy '{q}' failed: {e}");
                std::process::exit(2);
            }
        }
    };
    // An explicit 2 s deadline (the reference default) so a runaway on a server without a compute
    // limit ends in 504 well inside the client's 30 s timeout (CORE/LIM-02, OPT/COMP-04).
    deploy("conf:run&kind=action&calls=conf:other&wall_ms=2000", &demo);
    deploy("conf:other&kind=action", &demo);
    deploy("conf:loop&kind=action&calls=conf:loop", &demo);
    deploy("conf:wc&kind=function", &wc);
    deploy("conf:tmp&kind=function", &wc); // throwaway, for the DELETE round-trip
    deploy("conf:htmlfn&kind=function&produces=text/html", &wc); // declared output media type
                                                                 // Resolution fixtures: a verb on a parent object, a {id} pattern, and an
                                                                 // unbound verb at the service root.
    deploy("conf:greet&kind=action", &demo); // resolved from a child path
    deploy("conf/%7Bid%7D:item&kind=function", &wc); // {id} wildcard (word-count)
                                                     // A LITERAL entity definition of the same verb on one concrete id: it must
                                                     // override the {id} wildcard for that id, deterministically and on every call
                                                     // (ADR-0029). Deployed AFTER the wildcard, so a first-match-wins resolver would
                                                     // pick the wildcard — the override only holds with the most-specific rule. Demo
                                                     // `echo` gives an output (the echoed token) word-count never produces.
    deploy("conf/7:item&kind=function", &demo); // literal override of conf/{id}:item
                                                // CORE/RES-05 fixtures: crossed same-level pairs, each pair deployed in the opposite order.
                                                // Both patterns match `conf/1/p`; demo `echo` marks the leftmost-literal one.
    deploy("conf/1/%7Bid%7D:crossa&kind=function", &demo); // leftmost literal, deployed first
    deploy("conf/%7Bid%7D/p:crossa&kind=function", &wc);
    deploy("conf/%7Bid%7D/p:crossb&kind=function", &wc); // crossed one deployed first
    deploy("conf/1/%7Bid%7D:crossb&kind=function", &demo);
    deploy("dp-default:carry&kind=function", &wc); // carrier for a default property (ADR-0040 / main ADR-0031)
                                                   // Unbound at root. A server may reserve service-root deploys to its operator
                                                   // (403 for this credential); CORE/RES-03 then skips instead of failing.
    let mut r =
        c.send("POST", "/act/modules?verb=:rootping&kind=action", &[("content-type", "application/wasm")], Some(&demo));
    if matches!(&r, Ok(resp) if resp.status == 403) {
        // The reference harness supplies the operator's token; use it for this one deploy.
        if let Some(op) = std::env::var("RESTACT_TOKEN_OPERATOR").ok().filter(|t| !t.is_empty()) {
            let auth = format!("Bearer {op}");
            r = c.send(
                "POST",
                "/act/modules?verb=:rootping&kind=action",
                &[("content-type", "application/wasm"), ("authorization", auth.as_str())],
                Some(&demo),
            );
            // The operator owns it now, and a new verb may be private to its owner: open
            // execution so this suite's own credential can resolve it.
            if matches!(&r, Ok(resp) if deploy_replaced(resp).is_ok()) {
                let opened = c.send(
                    "PUT",
                    "/act/:rootping/policy",
                    &[("content-type", "application/json"), ("authorization", auth.as_str())],
                    Some(br#"{"execute":"public"}"#),
                );
                if !matches!(&opened, Ok(resp) if resp.status == 204) {
                    eprintln!("fatal: could not open ':rootping' to execution as the operator");
                    std::process::exit(2);
                }
            }
        }
    }
    match r {
        Ok(resp) if deploy_replaced(&resp).is_ok() => {}
        Ok(resp) if resp.status == 403 => ROOT_DEPLOY_REFUSED.store(true, std::sync::atomic::Ordering::Relaxed),
        Ok(resp) => {
            eprintln!(
                "fatal: fixture deploy ':rootping' returned {} (need 200, 201 or 403); is this our reference host?",
                resp.status
            );
            std::process::exit(2);
        }
        Err(e) => {
            eprintln!("fatal: fixture deploy ':rootping' failed: {e}");
            std::process::exit(2);
        }
    }
    // A short wall-clock + huge fuel verb, so the wall-clock limit (504) fires
    // before the compute budget (429). A server with no compute limit gets it without the fuel.
    deploy("conf:slow&kind=action&fuel=50000000000&wall_ms=300", &demo);
    deploy("conf:fan&kind=action&calls=conf:other", &demo); // fans out to exceed the fan-out bound
                                                            // A declared call chain c0→c1→…→c8 to exceed the composition depth bound.
    for i in 0..9 {
        let q = if i < 8 {
            format!("conf:c{i}&kind=action&calls=conf:c{}", i + 1)
        } else {
            format!("conf:c{i}&kind=action")
        };
        deploy(&q, &demo);
    }
    None
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (profile, format) = match parse_args(&args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    let base = std::env::var("RESTACT_BASE_URL").unwrap_or_else(|_| "http://127.0.0.1:8080".into());
    let base = base.trim_end_matches('/').to_string();
    let token = std::env::var("RESTACT_CONFORMANCE_TOKEN").ok().filter(|s| !s.is_empty());
    let have_token = token.is_some();
    let c = Client::new(base.clone(), token);

    // Discovery first — it drives feature gating.
    let disc = match c.send("GET", "/.well-known/restact", &[], None) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("fatal: cannot reach {base}/.well-known/restact: {e}");
            std::process::exit(2);
        }
    };
    let mut features = parse_features(&disc.body);
    eprintln!("target: {base}");
    eprintln!("advertised features: {}", sorted(&features).join(", "));
    // `RESTACT_CONFORMANCE_FORCE_FEATURES=a,b` runs the checks gated on those tokens against a server that does not
    // advertise them, so a check written ahead of its implementation fails on the behaviour it asserts.
    let forced = forced_features();
    if !forced.is_empty() {
        eprintln!("forced features (not read from discovery): {}", forced.join(", "));
    }
    features.extend(forced);
    let coupled = matches!(advertised_binding(&disc.body).as_str(), "strict");
    client::COUPLED_BINDING.store(coupled, std::sync::atomic::Ordering::Relaxed);
    client::ANCHOR_DEPLOYS.store(coupled, std::sync::atomic::Ordering::Relaxed);

    let c = if std::env::var("RESTACT_CONFORMANCE_NO_SETUP").is_err() {
        match setup(&c, features.contains("composition")) {
            Some(why) => c.with_setup_skipped(why),
            None => c,
        }
    } else {
        c
    };

    let mut r = Runner { c, anonymous: !have_token, features, profile, records: Vec::new() };
    // A core server advertises every core token; the profile reports each one it lacks as a failure.
    for tok in missing_core_tokens(profile, &r.features) {
        r.records.push(Record {
            id: format!("CORE-TOKEN/{tok}"),
            label: "core §Conformance and Feature Discovery".to_string(),
            outcome: Outcome::Fail(format!(
                "the core requires the feature token '{tok}' and discovery does not advertise it"
            )),
            ms: 0,
            note: None,
        });
    }
    checks(&mut r, &disc);
    report_and_exit(&r.records, format);
}

/// The path prefix of the base URL, without surrounding slashes; empty for a root server.
fn base_prefix(base: &str) -> String {
    url::Url::parse(base).map(|u| u.path().trim_matches('/').to_string()).unwrap_or_default()
}

/// Every string leaf of a JSON value (a `$links` member may be a string or a list of them).
fn string_leaves(v: &serde_json::Value, out: &mut Vec<String>) {
    match v {
        serde_json::Value::String(s) => out.push(s.clone()),
        serde_json::Value::Array(a) => a.iter().for_each(|x| string_leaves(x, out)),
        serde_json::Value::Object(o) => o.values().for_each(|x| string_leaves(x, out)),
        _ => {}
    }
}

/// The rows of the CORS Header Fields registry (`registries/cors-header-fields.md` at restact/restact commit
/// bff40dbe7): (field, binding token; `None` is every server).
const CORS_REQUEST_ROWS: &[(&str, Option<&str>)] = &[
    ("authorization", None),
    ("content-type", None),
    ("if-match", None),
    ("if-none-match", None),
    ("idempotency-key", None),
    ("prefer", None),
    ("restact-write-scope", Some("invocation-write-scope")),
    ("last-event-id", Some("event-subscriptions")),
    ("mcp-protocol-version", Some("mcp-facet")),
];
const CORS_RESPONSE_ROWS: &[(&str, Option<&str>)] = &[
    ("etag", None),
    ("location", None),
    ("retry-after", None),
    ("link", None),
    ("allow", None),
    ("www-authenticate", None),
    ("restact-write-scope", Some("invocation-write-scope")),
    ("restact-read-set", Some("targeted-invalidation")),
    ("restact-read-set-coarse", Some("targeted-invalidation")),
    ("content-disposition", Some("verb-http-handler")),
    ("restact-webhook-replay", Some("webhook-verification")),
];

/// Core, Cross-origin scripts. `RESTACT_CONFORMANCE_CORS_ORIGIN` names an origin the server was told to allow;
/// unset, the server may allow none and the check skips. Set, a missing `Access-Control-Allow-Origin` fails.
fn cors_checks(r: &mut Runner) {
    let features = r.features.clone();
    r.run_cond("CORE/CORS-01", |c| {
        let Some(origin) = std::env::var("RESTACT_CONFORMANCE_CORS_ORIGIN").ok().filter(|s| !s.is_empty()) else {
            return Ok(Some("RESTACT_CONFORMANCE_CORS_ORIGIN is unset: no origin is known to be allowed".into()));
        };
        let bound = |rows: &[(&'static str, Option<&'static str>)]| -> Vec<&'static str> {
            rows.iter().filter(|(_, t)| t.is_none_or(|t| features.contains(t))).map(|(f, _)| *f).collect()
        };
        let listed = |resp: &Resp, name: &str| -> HashSet<String> {
            resp.header_values(name).iter().flat_map(|v| v.split(',')).map(|v| v.trim().to_ascii_lowercase()).collect()
        };
        let allows = |resp: &Resp, what: &str| -> Result<(), String> {
            match resp.header_values("access-control-allow-origin").as_slice() {
                [v] if *v == origin || *v == "*" => Ok(()),
                other => Err(format!("{what}: status {}, Access-Control-Allow-Origin {other:?}", resp.status)),
            }
        };
        let mut methods = vec!["GET", "HEAD", "POST"];
        if features.contains("data-plane") {
            methods.extend(["PUT", "DELETE"]);
        }
        let anonymous = c.anonymous();
        for path in ["/.well-known/restact", "/act/conf-cors-absent/x:nothing"] {
            for method in &methods {
                let what = format!("preflight {method} {path}");
                let p = anonymous.send(
                    "OPTIONS",
                    path,
                    &[("origin", &origin), ("access-control-request-method", method)],
                    None,
                )?;
                if !(200..300).contains(&p.status) {
                    return Err(format!("{what}: status {} (wanted 2xx)", p.status));
                }
                allows(&p, &what)?;
                let named = listed(&p, "access-control-allow-methods");
                if !named.contains(&method.to_ascii_lowercase()) && !named.contains("*") {
                    return Err(format!("{what}: Access-Control-Allow-Methods lacks {method}: {named:?}"));
                }
                let headers = listed(&p, "access-control-allow-headers");
                for field in bound(CORS_REQUEST_ROWS) {
                    if !headers.contains(field) {
                        return Err(format!("{what}: Access-Control-Allow-Headers lacks {field}: {headers:?}"));
                    }
                }
            }
        }
        // A 200, a 404 and a refused credential (401 where the server authenticates).
        let answers: [(&str, &[(&str, &str)]); 3] = [
            ("/.well-known/restact", &[]),
            ("/act/conf-cors-absent/x", &[]),
            ("/.well-known/restact", &[("authorization", "Bearer conf-not-a-token")]),
        ];
        for (path, extra) in answers {
            let mut h = vec![("origin", origin.as_str())];
            h.extend_from_slice(extra);
            let a = anonymous.send("GET", path, &h, None)?;
            let what = format!("GET {path} ({})", a.status);
            allows(&a, &what)?;
            let exposed = listed(&a, "access-control-expose-headers");
            for field in bound(CORS_RESPONSE_ROWS) {
                if !exposed.contains(field) {
                    return Err(format!("{what}: Access-Control-Expose-Headers lacks {field}: {exposed:?}"));
                }
            }
        }
        Ok(None)
    });
}

/// The checks a base URL with a path prefix turns on (core, Base URL). At the root they are not recorded.
fn base_url_checks(r: &mut Runner, disc: &Resp) {
    use Level::*;
    let base = r.c.base().to_string();
    let prefix = base_prefix(&base);
    if prefix.is_empty() {
        return;
    }
    let doc: serde_json::Value = serde_json::from_str(&disc.body).unwrap_or(serde_json::Value::Null);
    let disc_url = client::join_base(&base, "/.well-known/restact");
    let has_async = r.features.contains("async-operations");
    let has_data = r.features.contains("data-plane");

    r.run("CORE/BASE-01", Must, |_c| {
        let svc = doc
            .get("service")
            .filter(|s| s.is_object())
            .ok_or("the base's /.well-known/restact has no `service` object")?;
        if svc.get("features").is_some_and(|f| f.is_array()) {
            Ok(())
        } else {
            Err("the base's /.well-known/restact has no `service.features` list".into())
        }
    });

    // Under the base means the base's origin and its path prefix: a reference to another host is not the server's.
    let base_origin = url::Url::parse(&base).map(|u| u.origin());
    let under = |resolved: &str| {
        let Ok(u) = url::Url::parse(resolved) else { return false };
        if Ok(u.origin()) != base_origin {
            return false;
        }
        u.path().strip_prefix(&format!("/{prefix}")).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    };
    r.run("CORE/BASE-02", Must, |c| {
        // (what, URL of the request that returned it, the reference)
        let mut refs: Vec<(&str, String, String)> = Vec::new();
        if let Some(o) = doc.get("service").and_then(|s| s.get("openapi")).and_then(|o| o.as_str()) {
            refs.push(("service.openapi", disc_url.clone(), o.to_string()));
        }
        if has_async {
            let from = "/act/conf:run";
            let post = c.send("POST", from, &[("prefer", "respond-async")], Some(b"echo base"))?;
            if let Some(loc) = post.location.clone() {
                refs.push(("Location", client::join_base(&base, from), loc.clone()));
                let _ = c.send_ref("DELETE", &loc, from, &[], None);
            }
        }
        if has_data {
            let path = "/act/confbase/1";
            let put = c.send("PUT", path, &[("content-type", "application/json")], Some(br#"{"n":1}"#))?;
            if put.status < 300 {
                let got = c.send("GET", path, &[], None)?;
                let obj: serde_json::Value = serde_json::from_str(&got.body).unwrap_or(serde_json::Value::Null);
                for key in ["$links", "$verbs"] {
                    let mut vals = Vec::new();
                    if let Some(v) = obj.get(key) {
                        string_leaves(v, &mut vals);
                    }
                    for v in vals {
                        refs.push((key, client::join_base(&base, path), v));
                    }
                }
                let _ = c.send("DELETE", path, &[], None);
            }
        }
        for (what, from, reference) in &refs {
            let resolved = client::resolve_ref(from, reference);
            if !under(&resolved) {
                return Err(format!("{what} '{reference}' resolves to {resolved}, outside the base {base}"));
            }
        }
        Ok(())
    });

    // Read after setup: on a fresh server the fixtures are the only routes there are to examine.
    r.run_cond("CORE/BASE-03", |c| {
        let fresh = c.send("GET", "/.well-known/restact", &[], None)?;
        let fresh: serde_json::Value = serde_json::from_str(&fresh.body).unwrap_or(serde_json::Value::Null);
        let routes = fresh.get("verbs").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        if routes.is_empty() {
            return Ok(Some("discovery lists no verb route to examine".into()));
        }
        for v in &routes {
            let route = v.get("route").and_then(|x| x.as_str()).unwrap_or_default();
            if route.trim_start_matches('/').starts_with(&format!("{prefix}/")) {
                return Err(format!("discovery route '{route}' carries the base prefix /{prefix}"));
            }
        }
        Ok(None)
    });

    r.run("CORE/BASE-04", Must, |c| {
        let got = c.send("GET", "/act/conf:wc?input=a%20b", &[], None)?;
        status(&got, 200)?;
        let csp = got.csp.clone().unwrap_or_default();
        match csp_weakness(&csp) {
            None => Ok(()),
            Some(why) => Err(format!("verb output Content-Security-Policy is not strict ({why}): '{csp}'")),
        }
    });
}

/// Why `csp` does not allow no script, load no frames and submit no forms (core draft, Security
/// Considerations), or `None` when it is strict. `default-src` and `form-action` must each be
/// exactly `'none'` (`form-action` does not fall back to `default-src`); a script, worker, object
/// or frame directive that is present must be `'none'` too. A browser ignores `'none'` in a list
/// that holds other sources, so the value is compared whole, not searched.
fn csp_weakness(csp: &str) -> Option<String> {
    let dirs: Vec<(String, Vec<&str>)> = csp
        .split(';')
        .filter_map(|d| {
            let mut t = d.split_whitespace();
            t.next().map(|name| (name.to_ascii_lowercase(), t.collect()))
        })
        .collect();
    let get = |n: &str| dirs.iter().find(|(name, _)| name == n).map(|(_, v)| v);
    let none = |v: &Vec<&str>| v.len() == 1 && v[0].eq_ignore_ascii_case("'none'");
    for need in ["default-src", "form-action"] {
        match get(need) {
            Some(v) if none(v) => {}
            Some(v) => return Some(format!("{need} is '{}', not 'none'", v.join(" "))),
            None => return Some(format!("no {need}")),
        }
    }
    for (name, v) in &dirs {
        let gated = name.starts_with("script-src")
            || ["worker-src", "object-src", "frame-src", "child-src", "fenced-frame-src"].contains(&name.as_str());
        if gated && !none(v) {
            return Some(format!("{name} is '{}', not 'none'", v.join(" ")));
        }
    }
    None
}

/// Extract the advertised optional-feature set from the discovery document.
fn parse_features(body: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(body) {
        if let Some(arr) = v.get("service").and_then(|s| s.get("features")).and_then(|f| f.as_array()) {
            for f in arr {
                if let Some(s) = f.as_str() {
                    out.insert(s.to_string());
                }
            }
        }
    }
    out
}

fn sorted(s: &HashSet<String>) -> Vec<String> {
    let mut v: Vec<String> = s.iter().cloned().collect();
    v.sort();
    v
}

/// A request naming a reserved segment is refused; `404` is allowed beside `400 invalid-input`.
fn reserved_refused(method: &str, path: &str, r: &Resp) -> Result<(), String> {
    if r.status == 404 {
        return Ok(());
    }
    vnd_problem(r, 400, "invalid-input").map_err(|e| format!("{method} {path} names a reserved `@` segment: {e}"))
}

/// `CORE/ADDR-06` (draft §Grammar): `@`-prefixed segments, literal or percent-encoded, at any depth. An
/// absent object answers `404` anyway, so each probe is one a careless server would accept, and it
/// counts only beside a plain control that succeeds.
fn reserved_segments(c: &Client, data_plane: bool) -> Result<Option<Note>, String> {
    let mut ran = false;
    let mut not_run = Vec::new();
    // `conf:wc` resolves up the ancestry, so it answers below a reserved segment on a careless server.
    match c.send("GET", &qin("/act/conf/deep/x:wc", "a b"), &[], None) {
        Ok(control) if control.status == 200 => {
            ran = true;
            for path in ["/act/conf/@x:wc", "/act/conf/%40x:wc", "/act/conf/@deep/x:wc"] {
                reserved_refused("GET", path, &c.send("GET", &qin(path, "a b"), &[], None)?)?;
            }
        }
        Ok(control) => not_run.push(format!("verb leg not run: the control GET answered {}", control.status)),
        // No fixtures: the data-plane leg below needs no verb.
        Err(e) if e.starts_with(UNAVAILABLE) => {
            not_run.push(format!("verb leg not run: {}", e.trim_start_matches(UNAVAILABLE)));
        }
        Err(e) => return Err(e),
    }
    if data_plane {
        const PLAIN: &str = "/act/confaddr/plain";
        let json = [("content-type", "application/json")];
        let body = br#"{"x":"1"}"#;
        let control = c.send("PUT", PLAIN, &json, Some(body))?;
        if stored(&control).is_ok() {
            ran = true;
            let probed = (|| -> Result<(), String> {
                for path in ["/act/@confaddr", "/act/confaddr/@x", "/act/confaddr/%40x", "/act/confaddr/@x/child"] {
                    let r = c.send("PUT", path, &json, Some(body))?;
                    if (200..300).contains(&r.status) {
                        remove_fixtures(c, &[], &[path]);
                    }
                    reserved_refused("PUT", path, &r)?;
                }
                Ok(())
            })();
            remove_fixtures(c, &[], &[PLAIN]);
            probed?;
        } else {
            not_run.push(format!("data-plane leg not run: the control PUT answered {}", control.status));
        }
    }
    if !ran {
        return Err(format!(
            "{UNAVAILABLE}a refusal proves nothing without a plain control that succeeds: {}",
            not_run.join("; ")
        ));
    }
    Ok((!not_run.is_empty()).then(|| Note(not_run.join("; "))))
}

/// Registers `target` at the shortest interval the server accepts, so a check can observe a firing;
/// returns the interval and the `201`.
fn shortest_schedule(c: &Client, reap: &Reap, target: &str) -> Result<(u64, Resp), String> {
    let json = [("content-type", "application/json")];
    for secs in [1u64, 10] {
        let body = format!(r#"{{"target":"{target}","intervalSeconds":{secs}}}"#);
        let r = c.send("POST", "/act/schedules", &json, Some(body.as_bytes()))?;
        // Whatever the status: an answer that names an id may have made a schedule.
        reap.add_own_registration("schedules", &r);
        if r.status == 201 {
            return Ok((secs, r));
        }
        if r.status == 501 {
            return Err(format!("{UNAVAILABLE}schedules are not available on this server"));
        }
        status(&r, 400)?;
    }
    Err(format!("{UNAVAILABLE}the server's interval floor is above 10 s, so a firing cannot be observed in a check"))
}

/// `REG/SUBSCRIPTION-STRICT` (events draft §Registration resources): a create body outside the request
/// members is `400 invalid-input` and creates nothing, and an item is immutable.
fn subscription_strict(c: &Client) -> Result<(), String> {
    const TARGET: &str = "confsubstrict:onev";
    const TOPIC: &str = "confsubstrictobj/1";
    deploy_replaced(&c.send(
        "POST",
        &format!("/act/modules?verb={TARGET}&kind=action&lang=text/javascript&wall_ms=30000"),
        &[("content-type", "text/javascript")],
        Some(br#"function invoke(i){ return "ok"; }"#),
    )?)?;
    let json = [("content-type", "application/json")];
    stored(&c.send("PUT", &format!("/act/{TOPIC}"), &json, Some(br#"{"x":"0"}"#))?)?;
    // This caller's subscriptions on the check's own target or topic.
    let mine = || -> Result<Vec<String>, String> {
        let list = c.send("GET", "/act/subscriptions", &[], None)?;
        status(&list, 200)?;
        let body = json_of(&list);
        let items = body["subscriptions"].as_array().ok_or("the list has no subscriptions array")?;
        Ok(items
            .iter()
            .filter(|s| s["target"] == TARGET || s["topic"] == TOPIC)
            .filter_map(|s| s["id"].as_str().map(String::from))
            .collect())
    };
    let bad = [
        ("an unknown member", serde_json::json!({"target": TARGET, "topic": TOPIC, "bogus": 1})),
        ("a server-written member (createdAt)", serde_json::json!({"target": TARGET, "topic": TOPIC, "createdAt": 1})),
        ("a target that is not a string", serde_json::json!({"target": 1, "topic": TOPIC})),
        ("a topic that is not a string", serde_json::json!({"target": TARGET, "topic": 1})),
        ("a null member", serde_json::json!({"target": TARGET, "topic": TOPIC, "event": null})),
        ("no target", serde_json::json!({"topic": TOPIC})),
        ("no topic", serde_json::json!({"target": TARGET})),
        ("a body that is not an object", serde_json::json!([TARGET, TOPIC])),
    ];
    reaped(c, |reap| {
        let before = mine()?;
        // The list shows only what kept the target or the topic, so each answer's `id` is recorded too.
        let refused = bad.iter().try_for_each(|(case, body)| -> Result<(), String> {
            let r = c.send("POST", "/act/subscriptions", &json, Some(body.to_string().as_bytes()))?;
            reap.add_own_registration("subscriptions", &r);
            vnd_problem(&r, 400, "invalid-input").map_err(|e| format!("a create with {case}: {e}"))
        });
        let created: Vec<String> = mine()?.into_iter().filter(|id| !before.contains(id)).collect();
        for id in &created {
            remove_fixtures(c, &[], &[&format!("/act/subscriptions/{id}")]);
        }
        refused?;
        if !created.is_empty() {
            return Err(format!("{} subscription(s) were still created by the refused bodies", created.len()));
        }

        let good = serde_json::json!({"target": TARGET, "topic": TOPIC});
        let reg = c.send("POST", "/act/subscriptions", &json, Some(good.to_string().as_bytes()))?;
        reap.add_own_registration("subscriptions", &reg);
        status(&reg, 201)?;
        let item =
            format!("/act/subscriptions/{}", json_of(&reg)["id"].as_str().ok_or("registration must return an id")?);
        let immutable = (|| -> Result<(), String> {
            for m in ["PUT", "PATCH"] {
                let r = c.send(m, &item, &json, Some(br#"{"event":"onChange"}"#))?;
                vnd_problem(&r, 405, "method-not-allowed").map_err(|e| format!("{m} on a subscription item: {e}"))?;
                if !allow_names_get_delete_only(r.allow.as_deref()) {
                    let allow = r.allow;
                    return Err(format!(
                        "{m} on a subscription item must answer an Allow naming GET and DELETE: {allow:?}"
                    ));
                }
            }
            Ok(())
        })();
        let deleted = c.send("DELETE", &item, &[], None)?;
        immutable?;
        status(&deleted, 204)
    })
}

/// `REG/SCHEDULE-DUE-AT` (events draft §Schedules): each firing's input names the schedule and target, with
/// the due time it serves. The target stores its own input, so no client clock enters.
fn schedule_due_at(c: &Client, outcomes: bool) -> Result<(), String> {
    let uid = run_uid();
    let target = format!("confdue{uid}:record");
    let object = format!("/act/confdue{uid}");
    stored(&c.send("PUT", &object, &[("content-type", "application/json")], Some(b"{}"))?)?;
    deploy_replaced(&c.send(
        "POST",
        &format!("/act/modules?verb={target}&kind=action&lang=text/javascript&wall_ms=10000"),
        &[("content-type", "text/javascript")],
        // One property per firing, so a later firing replaces none.
        Some(
            br#"function invoke(i){ var f = JSON.parse(i);
            obj.set("firing-" + f.dueAt + "-" + f.firedAt, String(i)); return "ok"; }"#,
        ),
    )?)?;
    let checked = reaped(c, |reap| {
        let (interval, reg) = shortest_schedule(c, reap, &target)?;
        let reg = json_of(&reg);
        let id = reg["id"].as_str().ok_or("registration must return an id")?;
        let item = format!("/act/schedules/{id}");
        let created = reg["createdAt"].as_u64().ok_or("the 201 must carry an integer createdAt")?;
        let schedule = Watched { id, target: &target, object: &object, item: &item, created, interval };
        schedule.first_due_at(c, outcomes)
    });
    remove_fixtures(c, &[], &[&format!("/act/{target}/code"), &object]);
    checked
}

/// A registered schedule whose target stores each firing's input on `object`.
struct Watched<'a> {
    id: &'a str,
    target: &'a str,
    object: &'a str,
    item: &'a str,
    created: u64,
    interval: u64,
}

impl Watched<'_> {
    /// Waits for the firing that served the first due time, checking every stored input meanwhile. A firing
    /// that failed stored nothing, so its absence fails only where the server would have recorded the failure.
    fn first_due_at(&self, c: &Client, outcomes: bool) -> Result<(), String> {
        let first = self.created.saturating_add(self.interval);
        let mut others = 0;
        for _ in 0..600 {
            let firings = self.firings(c)?;
            self.check_due_times(&firings)?;
            if firings.iter().any(|&(_, due_at)| due_at == first) {
                return Ok(());
            }
            // The first firing may still be running beside a later one, for at most its wall limit of 10 s.
            others += u32::from(!firings.is_empty());
            if others > 120 {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let item = json_of(&c.send("GET", self.item, &[], None)?);
        if let Some(code) = item["lastError"]["code"].as_str() {
            return Err(format!(
                "{UNAVAILABLE}the first firing's dueAt cannot be observed: a firing failed or was skipped ({code})"
            ));
        }
        if others == 0 {
            return Err("no firing recorded its input within 60s".into());
        }
        if !outcomes {
            return Err(format!(
                "{UNAVAILABLE}no firing stored dueAt {first}, and without registration-outcomes a failed first \
                 firing cannot be told from a wrong dueAt"
            ));
        }
        Err(format!(
            "no firing served the first due time, createdAt + intervalSeconds ({first}), and none is recorded as \
             failed or skipped"
        ))
    }

    /// The `(firedAt, dueAt)` of each firing stored so far, in firing order, once its input's members hold.
    fn firings(&self, c: &Client) -> Result<Vec<(u64, u64)>, String> {
        let r = c.send("GET", self.object, &[], None)?;
        let data = if r.status == 200 { json_of(&r) } else { serde_json::Value::Null };
        let mut firings = Vec::new();
        for (key, value) in data.as_object().into_iter().flatten() {
            if !key.starts_with("firing-") {
                continue;
            }
            let input: serde_json::Value = match value {
                serde_json::Value::String(s) => {
                    serde_json::from_str(s).map_err(|e| format!("the firing input is not JSON: {e}"))?
                }
                value => value.clone(),
            };
            let due_at = input["dueAt"].as_u64().ok_or_else(|| format!("dueAt must be an integer: {input}"))?;
            let fired_at = input["firedAt"].as_u64().ok_or_else(|| format!("firedAt must be an integer: {input}"))?;
            if input["event"] != "schedule" {
                return Err(format!("the input's event {} must be the string schedule", input["event"]));
            }
            if input["schedule"] != self.id {
                return Err(format!("the input's schedule {} is not the schedule's id", input["schedule"]));
            }
            if input["target"] != self.target {
                return Err(format!("the input's target {} is not the schedule's target", input["target"]));
            }
            firings.push((fired_at, due_at));
        }
        firings.sort_unstable();
        Ok(firings)
    }

    /// No firing is taken before its due time, and none is due before the first due time.
    fn check_due_times(&self, firings: &[(u64, u64)]) -> Result<(), String> {
        let first = self.created.saturating_add(self.interval);
        for &(fired_at, due_at) in firings {
            if due_at > fired_at {
                return Err(format!("dueAt {due_at} is later than firedAt {fired_at}"));
            }
            if due_at < first {
                return Err(format!("dueAt {due_at} is before createdAt + intervalSeconds ({first})"));
            }
        }
        Ok(())
    }
}

// ---- the checks -----------------------------------------------------------

/// An `Allow` that names GET and DELETE and neither PUT nor PATCH (registrations are immutable).
fn allow_names_get_delete_only(allow: Option<&str>) -> bool {
    let Some(a) = allow else { return false };
    let set: Vec<&str> = a.split(',').map(str::trim).collect();
    set.contains(&"GET") && set.contains(&"DELETE") && !set.contains(&"PUT") && !set.contains(&"PATCH")
}

fn checks(r: &mut Runner, disc: &Resp) {
    use Level::*;

    // Mandatory core (every conformant server). Draft §Conformance.
    // A path with no `:verb` is not an invocation. On a server advertising the
    // Whether the host advertises the Python source language. `source-languages`
    // is advertised when EITHER scripting runtime is registered, so the Python
    // checks below gate on this finer signal to skip cleanly on a JS-only host.
    let has_py = disc.body.contains("text/x-python");

    base_url_checks(r, disc);
    cors_checks(r);

    // OPTIONAL data plane (draft §Object data), a bare path is the object noun
    // (GET/PUT) so a POST is 405; otherwise it is a malformed address (400).
    let has_data_plane = r.features.contains("data-plane");
    r.run("CORE/ADDR-01", Must, move |c| {
        let want = if has_data_plane { 405 } else { 400 };
        status(&c.send("POST", "/act/nocolon", &[], Some(b"x"))?, want)
    });
    r.run("CORE/ADDR-02", Must, |c| status(&c.send("POST", "/act/no:such", &[], Some(b"x"))?, 404));
    // Dot segments in the request path. A server that sees the raw target refuses them with
    // `400 invalid-input`; one whose platform normalizes first serves the normalized path
    // (`RESTACT_CONFORMANCE_NORMALIZED_PATHS=1`), yet never serves a dot name that remains.
    let normalized = std::env::var("RESTACT_CONFORMANCE_NORMALIZED_PATHS").is_ok_and(|v| v == "1" || v == "true");
    r.run("CORE/ADDR-03", Must, move |c| {
        dot_segments(
            c,
            normalized,
            &["/act/dotseg/x/../ok:probe", "/act/dotseg/./ok:probe"],
            &["/act/x/../conf:wc", "/act/./conf:wc"],
        )
    });
    r.run("CORE/ADDR-04", Must, move |c| {
        let raw = ["/act/dotseg/x/%2E%2E/ok:probe", "/act/dotseg/x/%2e%2E/ok:probe", "/act/dotseg/%2E/ok:probe"];
        dot_segments(c, normalized, &raw, &["/act/x/%2E%2E/conf:wc", "/act/x/%2e%2E/conf:wc", "/act/%2E/conf:wc"])
    });
    r.run("CORE/ADDR-05", Must, |c| {
        for path in ["/act/dotseg/..:noise", "/act/dotseg/%2E%2E:noise", "/act/dotseg/%2e:noise"] {
            let r = c.send("GET", path, &[], None)?;
            vnd_problem(&r, 400, "invalid-input").map_err(|e| format!("GET {path}: {e}"))?;
        }
        Ok(())
    });
    r.run("CORE/ADDR-06", Must, move |c| reserved_segments(c, has_data_plane));
    r.run("CORE/METH-01", Must, |c| {
        let r = c.send("GET", &qin("/act/conf:wc", "alpha beta gamma"), &[], None)?;
        status(&r, 200).and_then(|_| contains(&r.body, "3"))
    });
    r.run("CORE/METH-02", Must, |c| status(&c.send("POST", "/act/conf:wc", &[], Some(b"a b"))?, 405));
    r.run("CORE/METH-03", Must, |c| status(&c.send("GET", "/act/conf:run", &[], None)?, 405));
    let absent_code = r.features.contains("verb-not-deployed");
    r.run("CORE/METH-09", Must, move |c| other_methods(c, absent_code));
    // Query parameters: a verb takes only the names the draft admits, and a refused request does not run it. A name
    // that depends on the verb is not refused for a route that does not exist.
    r.run("CORE/QUERY-01", Must, |c| {
        let base = qin("/act/conf:wc", "alpha beta");
        status(&c.send("GET", &base, &[], None)?, 200)
            .map_err(|e| format!("control, a function with only input: {e}"))?;
        let f = c.send("GET", &format!("{base}&zz=1"), &[], None)?;
        vnd_problem(&f, 400, "invalid-input").map_err(|e| format!("a function with an undeclared name: {e}"))?;
        detail_names(&f, "zz")?;
        if f.body.contains("\"2\"") && !f.body.contains("restact_code") {
            return Err("the verb ran: the refusal carries its answer".into());
        }
        status(&c.send("POST", "/act/conf:run", &[], Some(b"echo hi"))?, 200)
            .map_err(|e| format!("control, an action with no query: {e}"))?;
        let a = c.send("POST", "/act/conf:run?zz=1", &[], Some(b"echo hi"))?;
        vnd_problem(&a, 400, "invalid-input").map_err(|e| format!("an action with an undeclared name: {e}"))?;
        detail_names(&a, "zz")?;
        if a.body.contains("hi") && !a.body.contains("restact_code") {
            return Err("the verb ran: the refusal carries its answer".into());
        }
        // A declared-looking name beside input is no excuse, and the first offender is named.
        let both = c.send("GET", &format!("{base}&yy=1&zz=2"), &[], None)?;
        vnd_problem(&both, 400, "invalid-input")?;
        detail_names(&both, "yy")
    });
    r.run("CORE/QUERY-02", Must, |c| {
        let base = qin("/act/conf:wc", "alpha beta");
        for (q, name) in [
            ("access_token=conf-secret-value", "access_token"),
            ("_x=1", "_x"),
            ("%5Fx=1", "_x"),
            ("access%5Ftoken=conf-secret-value", "access_token"),
        ] {
            for (method, path, body) in
                [("GET", format!("{base}&{q}"), None), ("POST", format!("/act/conf:run?{q}"), Some(&b"echo hi"[..]))]
            {
                let r = c.send(method, &path, &[], body)?;
                vnd_problem(&r, 400, "invalid-input").map_err(|e| format!("{method} ?{q}: {e}"))?;
                detail_names(&r, name).map_err(|e| format!("{method} ?{q}: {e}"))?;
                if r.body.contains("conf-secret-value") {
                    return Err(format!("{method} ?{q}: the refusal echoes the credential: {}", truncate(&r.body)));
                }
            }
        }
        Ok(())
    });
    r.run("CORE/QUERY-03", Must, |c| {
        let r = c.send("POST", "/act/conf:run?input=hi", &[], Some(b"echo hi"))?;
        vnd_problem(&r, 400, "invalid-input").map_err(|e| format!("input on an action: {e}"))?;
        detail_names(&r, "input")
    });
    r.run("CORE/QUERY-04", Must, |c| {
        // The refusal that depends on the verb comes after resolution: an unrouted path answers as it would without the name.
        status(&c.send("GET", "/act/no:such?zz=1", &[], None)?, 404).map_err(|e| format!("GET: {e}"))?;
        status(&c.send("POST", "/act/no:such?zz=1", &[], Some(b"x"))?, 404).map_err(|e| format!("POST: {e}"))?;
        // The kind check comes before it too: a POST to a function is 405 whatever the query holds.
        status(&c.send("POST", "/act/conf:wc?zz=1", &[], Some(b"a b"))?, 405)
    });
    // RFC 9110 15.5.6: a 405 MUST carry an Allow header listing the permitted
    // methods; OPTIONS on the same path reports the same set.
    r.run("CORE/METH-08", Should, |c| {
        let bad = c.send("POST", "/act/conf:wc", &[], Some(b"a b"))?;
        status(&bad, 405)?;
        let got = bad.allow.clone().ok_or("405 without an Allow header")?;
        let opt = c.send("OPTIONS", "/act/conf:wc", &[], None)?;
        let want = opt.allow.clone().ok_or("OPTIONS without an Allow header")?;
        let norm = |s: &str| {
            let mut v: Vec<String> = s.split(',').map(|t| t.trim().to_ascii_uppercase()).collect();
            v.sort();
            v
        };
        if norm(&got) == norm(&want) {
            Ok(())
        } else {
            Err(format!("405 Allow '{got}' differs from OPTIONS Allow '{want}'"))
        }
    });
    r.run("CORE/METH-04", Must, |c| {
        let r = c.send("POST", "/act/conf:run", &[], Some(b"echo hi"))?;
        status(&r, 200).and_then(|_| contains(&r.body, "hi"))
    });
    // Function purity (C2): a function MUST NOT invoke an action (also §Composition
    // rule 5), so a `GET` stays side-effect-free. A conformant server prevents this
    // either by REFUSING THE DEPLOY of a function that declares an action call (400
    // `invalid-call-graph`) or by REFUSING THE INVOCATION at runtime (403
    // `forbidden-side-effect`) — accept either enforcement point. `conf:other` is a
    // deployed action; `conf:fnpure` is the demo fixture deployed as a function that
    // declares (and, at runtime, attempts) a call to it.
    // A missing fixture is named whatever the server advertises.
    if fixture("RESTACT_FIX_DEMO").is_err() || gate(r, "CORE/METH-05", "composition") {
        r.run("CORE/METH-05", Must, |c| {
            let demo = fixture("RESTACT_FIX_DEMO")?;
            let ct = &[("content-type", "application/wasm")];
            let dep =
                c.send("POST", "/act/modules?verb=conf:fnpure&kind=function&calls=conf:other", ct, Some(&demo))?;
            if dep.status == 400 {
                // Rejected at deploy — the function can never reach the action.
                return contains(&dep.body, "restact_code");
            }
            deploy_replaced(&dep)?;
            // Deployed: the runtime MUST refuse when the function composes the action.
            let r = c.send("GET", &qin("/act/conf:fnpure", "call conf:other echo z"), &[], None)?;
            status(&r, 403).and_then(|_| contains(&r.body, "forbidden-side-effect"))
        });
    }
    // Function purity, the OTHER half. METH-05 above pins only the composition edge
    // (function → action). §taxonomy's rule is wider and the suite never asserted the
    // rest of it: "A server MUST NOT permit a `GET` invocation to mutate observable
    // state … a function … that attempts an observable side effect (writing object
    // data via the `object` capability's `set`/`set-at`, publishing an event, or
    // invoking an action) MUST be refused with status `403` and `restact_code`
    // `forbidden-side-effect`, and the mutation MUST NOT occur." §Event subscriptions
    // restates the publish half normatively.
    //
    // This gap is worth closing for a concrete reason: a consumer that cannot TEST a
    // guarantee cannot rely on it, and one downstream consumer of this suite carried a
    // written assumption that functions are NOT host-blocked from writes — and built
    // an application-level write scrub on top of that assumption. The refusal is the
    // load-bearing property; it belongs in the suite, not in a reference host's ADR.
    //
    // Both probes are authored inline as JS source verbs, so a server with no source
    // tier cannot be probed at all → SKIP, never FAIL (the r.skip idiom used
    // throughout). Both assert the negative directly: the write is refused AND the
    // target object is unchanged afterwards, because a 403 with the mutation already
    // committed would satisfy the status assertion alone.
    let has_js_purity = r.features.contains("source-languages");
    if has_js_purity && r.features.contains("object-data-access") {
        r.run("CORE/METH-06", Must, |c| {
            let hj = [("content-type", "application/json")];
            let hs = [("content-type", "text/javascript")];
            // Two objects: the function's OWN bound object and a foreign one. The
            // bound (`set`) and foreign (`set-at`) paths are distinct enforcement
            // points in a server, so both are probed.
            stored(&c.send("PUT", "/act/confpure", &hj, Some(br#"{"a":"1"}"#))?)?;
            stored(&c.send("PUT", "/act/confpurefgn", &hj, Some(br#"{"b":"1"}"#))?)?;
            // `eval` is deliberate: a write reached indirectly must be refused too,
            // since the refusal is the host's, not the source's.
            let src = br#"function invoke(i){ if (i === "at") { obj.setAt("confpurefgn","b","2"); } else { var e = eval; e('obj.set("a","2")'); } return "wrote"; }"#;
            // The same source deployed as an ACTION on its own object must succeed and
            // must actually change the data. Without this the two refusals below would
            // pass on a server whose write path is simply broken, or whose runner never
            // reached the write at all — the refusal must be attributable to the verb's
            // KIND, and nothing else.
            stored(&c.send("PUT", "/act/confpureact", &hj, Some(br#"{"a":"1"}"#))?)?;
            deploy_replaced(
                &c.send("POST", "/act/modules?verb=confpureact:actwrite&kind=action&lang=text/javascript&wall_ms=30000", &hs, Some(src))?,
            )?;
            status(&c.send("POST", "/act/confpureact:actwrite", &[], Some(b"own"))?, 200)?;
            let acted = c.send("GET", "/act/confpureact", &[], None)?;
            status(&acted, 200).and_then(|_| contains(&acted.body, "\"a\":\"2\""))?;
            deploy_replaced(
                &c.send("POST", "/act/modules?verb=confpure:fnwrite&kind=function&lang=text/javascript&wall_ms=30000", &hs, Some(src))?,
            )?;
            // Bound-object write.
            let bound = c.send("GET", &qin("/act/confpure:fnwrite", "own"), &[], None)?;
            status(&bound, 403).and_then(|_| contains(&bound.body, "forbidden-side-effect"))?;
            let after = c.send("GET", "/act/confpure", &[], None)?;
            status(&after, 200).and_then(|_| contains(&after.body, "\"a\":\"1\""))?;
            // Foreign-object write.
            let fgn = c.send("GET", &qin("/act/confpure:fnwrite", "at"), &[], None)?;
            status(&fgn, 403).and_then(|_| contains(&fgn.body, "forbidden-side-effect"))?;
            let after_fgn = c.send("GET", "/act/confpurefgn", &[], None)?;
            status(&after_fgn, 200).and_then(|_| contains(&after_fgn.body, "\"b\":\"1\""))
        });
    } else {
        r.skip("CORE/METH-06", "needs a JS source tier and object-data-access to author the probe");
    }
    if has_js_purity && r.features.contains("object-data-access") {
        // A verb may not write a property named in a reserved namespace: `set` and
        // `set-at` refuse a name starting with `@` or `$` with `forbidden`, and store
        // nothing. The control write of an ordinary name through the same verbs proves
        // the probe reaches the write, so the refusals are attributable to the name.
        r.run("OPT/OBJWRITE-RESERVED-NAME", Optional("source-languages"), |c| {
            let hj = [("content-type", "application/json")];
            let hs = [("content-type", "text/javascript")];
            stored(&c.send("PUT", "/act/cres748/1", &hj, Some(br#"{"seed":"0"}"#))?)?;
            deploy_replaced(
                &c.send(
                    "POST",
                    "/act/modules?verb=cres748tool:setat&kind=action&exec=public&lang=text/javascript&wall_ms=30000",
                    &hs,
                    Some(br#"function invoke(i){ obj.setAt("cres748/1", String(i), "z"); return "ok"; }"#),
                )?,
            )?;
            deploy_replaced(
                &c.send(
                    "POST",
                    "/act/modules?verb=cres748/%7Bid%7D:setbound&kind=action&exec=public&lang=text/javascript&wall_ms=30000",
                    &hs,
                    Some(br#"function invoke(i){ obj.set(String(i), "z"); return "ok"; }"#),
                )?,
            )?;
            // Control: an ordinary name is written by both verbs.
            status(&c.send("POST", "/act/cres748tool:setat", &[], Some(b"fine_at"))?, 200)?;
            status(&c.send("POST", "/act/cres748/1:setbound", &[], Some(b"fine_bound"))?, 200)?;
            for name in ["@x", "$x"] {
                let foreign = c.send("POST", "/act/cres748tool:setat", &[], Some(name.as_bytes()))?;
                status(&foreign, 403).and_then(|_| contains(&foreign.body, "forbidden"))
                    .map_err(|e| format!("set-at of '{name}': {e}"))?;
                let bound = c.send("POST", "/act/cres748/1:setbound", &[], Some(name.as_bytes()))?;
                status(&bound, 403).and_then(|_| contains(&bound.body, "forbidden"))
                    .map_err(|e| format!("bound set of '{name}': {e}"))?;
            }
            let got = c.send("GET", "/act/cres748/1", &[], None)?;
            status(&got, 200)?;
            contains(&got.body, "fine_at")?;
            contains(&got.body, "fine_bound")?;
            if got.body.contains("@x") || got.body.contains("$x") {
                return Err(format!("a refused reserved-name write persisted: {}", truncate(&got.body)));
            }
            Ok(())
        });
    } else {
        r.skip("OPT/OBJWRITE-RESERVED-NAME", "needs a JS source tier and object-data-access to author the probe");
    }
    if has_js_purity && r.features.contains("event-subscriptions") {
        r.run("OPT/EVENT-PURE-PUBLISH", Must, |c| {
            let hs = [("content-type", "text/javascript")];
            let src = br#"function invoke(i){ publish("confpurepub/1","ping","{}"); return "published"; }"#;
            // The same source deployed as an ACTION must succeed, so the refusal
            // below is attributable to the verb's KIND and not to a missing grant,
            // a bad topic, or a disabled event plane.
            deploy_replaced(&c.send(
                "POST",
                "/act/modules?verb=confpurepub:act&kind=action&event=allow&lang=text/javascript&wall_ms=30000",
                &hs,
                Some(src),
            )?)?;
            status(&c.send("POST", "/act/confpurepub:act", &[], Some(b""))?, 200)?;
            deploy_replaced(&c.send(
                "POST",
                "/act/modules?verb=confpurepub:fn&kind=function&event=allow&lang=text/javascript&wall_ms=30000",
                &hs,
                Some(src),
            )?)?;
            let refused = c.send("GET", "/act/confpurepub:fn", &[], Some(b""))?;
            status(&refused, 403).and_then(|_| contains(&refused.body, "forbidden-side-effect"))
        });
    } else {
        r.skip("OPT/EVENT-PURE-PUBLISH", "needs a JS source tier and event-subscriptions to author the probe");
    }
    r.run("CORE/ERR-01", Must, |c| {
        let r = c.send("POST", "/act/no:such", &[], Some(b"x"))?;
        let ct = r.ctype.clone().unwrap_or_default();
        contains(&ct, "application/problem+json")
            .and_then(|_| contains(&r.body, "restact_code"))
            .and_then(|_| contains(&r.body, "restact_verb"))
    });
    r.run("CORE/LIM-01", Must, |c| {
        let r = c.send("POST", "/act/conf:run", &[], Some(b"grow 100"))?;
        status(&r, 507).and_then(|_| contains(&r.body, "memory-limit"))
    });
    // The core makes a compute limit in a deterministic unit a SHOULD (wall-clock and memory limits
    // are MUST), so a server without one warns here rather than failing.
    r.run("CORE/LIM-02", Should, |c| {
        let r = c.send("POST", "/act/conf:run", &[], Some(b"loop"))?;
        status(&r, 429).and_then(|_| contains(&r.body, "cpu-budget"))
    });
    r.run("CORE/DISC-01", Must, |_c| {
        contains(&disc.body, "\"features\"").and_then(|_| contains(&disc.body, "\"consistency\""))
    });
    r.run("CORE/DISC-02", Must, |c| {
        let r = c.send("OPTIONS", "/act/conf:run", &[], None)?;
        status(&r, 204).and_then(|_| contains(&r.allow.clone().unwrap_or_default(), "POST"))
    });

    // Draft §taxonomy (Idempotency-Key): a server that advertises `idempotency-key` honours the key, so a
    // repeat with the same key replays the original result (or is refused for a different payload).
    // The draft lets a server ignore the key of the anonymous principal, so with no token a repeat that
    // re-executes is the server declining, not a failure; a server that replays still passes.
    let idem_anon = r.anonymous;
    r.run("REC/IDEM-01", Level::Optional("idempotency-key"), |c| {
        // A key from an earlier run would replay that run's answer.
        let key = format!("conf-K1-{}", run_uid());
        let h = &[("idempotency-key", key.as_str())];
        c.send("POST", "/act/conf:run", h, Some(b"echo one"))?;
        let replay = c.send("POST", "/act/conf:run", h, Some(b"echo two"))?;
        if replay.status == 200 && replay.body.contains("two") && !replay.body.contains("one") {
            if idem_anon {
                return Err(format!("{UNAVAILABLE}no RESTACT_CONFORMANCE_TOKEN: the server ignored an Idempotency-Key from the anonymous principal"));
            }
            return Err("the server advertises idempotency-key but the repeat re-executed".into());
        }
        // The repeat carries a different payload, which the draft lets a server refuse.
        if replay.status == 422 {
            return contains(&replay.body, "invalid-input");
        }
        status(&replay, 200)?;
        contains(&replay.body, "one")
    });

    if gate(r, "OPT/IDEM-IN-FLIGHT", "object-data-access") {
        r.run("OPT/IDEM-IN-FLIGHT", Level::Optional("idempotency-key"), |c| idempotency_in_flight_check(c, idem_anon));
    }

    // A deploy's `calls` entry is a verb route on this server, never a URL: a scheme-qualified entry is refused
    // whole and nothing is deployed. A path that is not UTF-8 once decoded is a client error with a problem body
    // on the data plane, and a `verb=` route that is not UTF-8 is refused at deploy.
    if gate(r, "CORE/CALLS-SCHEME-01", "composition") {
        r.run("CORE/CALLS-SCHEME-01", Must, |c| {
            let wc = fixture("RESTACT_FIX_WC")?;
            let ct = [("content-type", "application/wasm")];
            let d = c.send(
                "POST",
                "/act/modules?verb=conf-cs:a&kind=action&calls=https://other.example/act/a:b",
                &ct,
                Some(&wc),
            )?;
            vnd_problem(&d, 400, "invalid-input")?;
            let disc = c.send("GET", "/.well-known/restact", &[], None)?;
            if disc.body.contains("conf-cs:a") {
                return Err("the refused deploy reached discovery".into());
            }
            Ok(())
        });
    }
    r.run("CORE/PATH-UTF8-01", Must, |c| {
        let g = c.send("GET", "/act/conf-u8%FF", &[], None)?;
        vnd_problem(&g, 400, "invalid-input").map_err(|e| format!("GET: {e}"))?;
        let p = c.send("PUT", "/act/conf-u8%FF", &[("content-type", "application/json")], Some(b"{\"k\":\"v\"}"))?;
        vnd_problem(&p, 400, "invalid-input").map_err(|e| format!("PUT: {e}"))
    });
    r.run("CORE/PATH-UTF8-02", Must, |c| {
        let wc = fixture("RESTACT_FIX_WC")?;
        let ct = [("content-type", "application/wasm")];
        let d = c.send("POST", "/act/modules?verb=conf-u8d%FF:x&kind=action", &ct, Some(&wc))?;
        vnd_problem(&d, 400, "invalid-input")?;
        let disc = c.send("GET", "/.well-known/restact", &[], None)?;
        if disc.body.contains("conf-u8d") {
            return Err("the refused deploy reached discovery".into());
        }
        Ok(())
    });

    // Optional features, gated on the advertised set. Draft §Conformance.
    // Object data plane (the noun; draft §Object data): PUT stores a JSON object,
    // GET returns it; a non-object body is 400; an object with no data is 404.
    r.run("OPT/DATAPLANE-01", Optional("data-plane"), |c| {
        let put = c.send(
            "PUT",
            "/act/conf-things/1",
            &[("content-type", "application/json")],
            Some(br#"{"title":"hello"}"#),
        )?;
        stored(&put)?;
        let got = c.send("GET", "/act/conf-things/1", &[], None)?;
        status(&got, 200).and_then(|_| contains(&got.body, "hello"))
    });
    // RFC 9110 9.3.4 (restact#1017): a PUT that creates the target answers 201 Created; one that
    // replaces an existing object answers 200 or 204. The draft gives PUT its RFC 9110 meaning.
    r.run("OPT/DATAPLANE-CREATE-201", Optional("data-plane"), |c| {
        let j = &[("content-type", "application/json")];
        let path = format!("/act/conf-create201/j{}", run_uid());
        let first = c.send("PUT", &path, j, Some(br#"{"v":"1"}"#))?;
        if first.status != 201 {
            return Err(format!(
                "a PUT that creates the object must answer 201, got {}: {}",
                first.status,
                truncate(&first.body)
            ));
        }
        let second = c.send("PUT", &path, j, Some(br#"{"v":"2"}"#))?;
        if ![200, 204].contains(&second.status) {
            return Err(format!("a PUT that replaces the object must answer 200 or 204, got {}", second.status));
        }
        Ok(())
    });
    r.run("OPT/DATAPLANE-CREATE-201-BLOB", Optional("binary-values"), |c| {
        // A binary representation follows the same rule.
        let b = &[("content-type", "application/octet-stream")];
        let path = format!("/act/conf-create201/b{}", run_uid());
        let first = c.send("PUT", &path, b, Some(b"abc"))?;
        if first.status != 201 {
            return Err(format!("a binary PUT that creates the object must answer 201, got {}", first.status));
        }
        let second = c.send("PUT", &path, b, Some(b"abcd"))?;
        if ![200, 204].contains(&second.status) {
            return Err(format!("a binary PUT that replaces the object must answer 200 or 204, got {}", second.status));
        }
        Ok(())
    });
    r.run("OPT/DATAPLANE-02", Optional("data-plane"), |c| {
        status(&c.send("GET", "/act/conf-things/absent", &[], None)?, 404)
    });
    r.run("OPT/DATAPLANE-03", Optional("data-plane"), |c| {
        let r =
            c.send("PUT", "/act/conf-things/2", &[("content-type", "application/json")], Some(br#""not-an-object""#))?;
        status(&r, 400)
    });
    // A built-in object method takes no query parameter it did not name (draft §Object data).
    r.run("OPT/DATAPLANE-QUERY-01", Optional("data-plane"), |c| {
        let j = &[("content-type", "application/json")];
        let path = format!("/act/conf-query/a{}", run_uid());
        stored(&c.send("PUT", &path, j, Some(br#"{"v":"old"}"#))?)?;
        status(&c.send("GET", &path, &[], None)?, 200).map_err(|e| format!("control, no query: {e}"))?;
        let zz = format!("{path}?zz=1");
        let got = c.send("GET", &zz, &[], None)?;
        vnd_problem(&got, 400, "invalid-input").map_err(|e| format!("GET: {e}"))?;
        detail_names(&got, "zz")?;
        let put = c.send("PUT", &zz, j, Some(br#"{"v":"new"}"#))?;
        vnd_problem(&put, 400, "invalid-input").map_err(|e| format!("PUT: {e}"))?;
        let now = c.send("GET", &path, &[], None)?;
        status(&now, 200).and_then(|_| contains(&now.body, "old")).map_err(|e| format!("a refused PUT stored: {e}"))?;
        vnd_problem(&c.send("DELETE", &zz, &[], None)?, 400, "invalid-input").map_err(|e| format!("DELETE: {e}"))?;
        status(&c.send("GET", &path, &[], None)?, 200).map_err(|e| format!("a refused DELETE removed the object: {e}"))
    });
    // `access_token` and `_` names are refused however they are spelled, and the value is never echoed.
    r.run("OPT/DATAPLANE-QUERY-02", Optional("data-plane"), |c| {
        let j = &[("content-type", "application/json")];
        let path = format!("/act/conf-query/b{}", run_uid());
        stored(&c.send("PUT", &path, j, Some(br#"{"v":"old"}"#))?)?;
        for (cell, q) in
            ["access_token=sekrit9", "access%5Ftoken=sekrit9", "_x=sekrit9", "%5Fx=sekrit9"].into_iter().enumerate()
        {
            for (method, body) in [("GET", None), ("PUT", Some(&br#"{"v":"new"}"#[..]))] {
                let headers: &[(&str, &str)] = if body.is_some() { j } else { &[] };
                let got = c.send(method, &format!("{path}?{q}"), headers, body)?;
                if got.body.contains("sekrit9") {
                    return Err(format!("{method}, query {cell}: the value is echoed"));
                }
                vnd_problem(&got, 400, "invalid-input").map_err(|e| format!("{method}, query {cell}: {e}"))?;
            }
        }
        Ok(())
    });
    r.run("OPT/DATAPLANE-QUERY-03", Optional("data-plane"), |c| {
        status(&c.send("GET", &format!("/act/conf-query/absent{}?zz=1", run_uid()), &[], None)?, 404)
    });
    // The `$` and `@` prefixes are reserved property namespaces: a PUT whose body has a member
    // in either is refused `400 invalid-input` and nothing is stored, not even the ordinary
    // members beside it.
    r.run("OPT/DATAPLANE-RESERVED-01", Optional("data-plane"), |c| {
        reserved_member_puts(c, "conf-reserved", &[r#"{"a":"1","@x":"v"}"#, r#"{"a":"1","$x":"v"}"#])
    });
    // A `null` reserved member is refused the same way. Only a server where `null` removes gives
    // `null` a meaning to refuse; elsewhere a non-string value may answer `422`.
    r.run("OPT/DATAPLANE-RESERVED-02", Optional("put-null-removes"), |c| {
        reserved_member_puts(c, "conf-reserved-null", &[r#"{"@x":null}"#, r#"{"$x":null}"#])
    });
    // Object policy read-back (draft §Representations, ADR-0031): `$policy` stays out
    // of the representation but a manager reads its effective value through the
    // metadata channel `GET /act/<obj>?meta=policy`. The caller owns the object it
    // writes, so it is the manager; the read echoes `owner` + the effective tokens,
    // and an unknown facet is a 400.
    r.run("OPT/OBJPOL-READ-01", Optional("object-policy-read"), |c| {
        let put = c.send(
            "PUT",
            "/act/conf-pol/1",
            &[("content-type", "application/json")],
            Some(br#"{"a":"1","$policy":{"read":["public"],"write":["owner","role:admin"],"delete":["owner"]}}"#),
        )?;
        stored(&put)?;
        let got = c.send("GET", "/act/conf-pol/1?meta=policy", &[], None)?;
        status(&got, 200)?;
        contains(&got.body, "role:admin").and_then(|_| contains(&got.body, "\"owner\""))
    });
    r.run("OPT/OBJPOL-READ-02", Optional("object-policy-read"), |c| {
        // `$policy` must never leak into the plain representation.
        let got = c.send("GET", "/act/conf-pol/1", &[], None)?;
        status(&got, 200)?;
        match contains(&got.body, "$policy") {
            Ok(()) => Err("`$policy` must not appear in the representation".into()),
            Err(_) => Ok(()),
        }
    });
    r.run("OPT/OBJPOL-READ-03", Optional("object-policy-read"), |c| {
        // An unknown meta facet is a 400; a missing object is a 404.
        status(&c.send("GET", "/act/conf-pol/1?meta=bogus", &[], None)?, 400)?;
        status(&c.send("GET", "/act/conf-pol/absent?meta=policy", &[], None)?, 404)
    });
    r.run("OPT/OBJLIST-QUERY-01", Optional("object-listing"), |c| {
        status(&c.send("GET", "/act?pageSize=1", &[], None)?, 200).map_err(|e| format!("control: {e}"))?;
        let got = c.send("GET", "/act?zz=1", &[], None)?;
        vnd_problem(&got, 400, "invalid-input")?;
        detail_names(&got, "zz")
    });
    // Object collection listing (draft §Object collection listing): GET /act lists
    // the objects with stored data that the caller may read — each as a path +
    // readable-property count — so the object just written shows up.
    r.run("OPT/OBJLIST-01", Optional("object-listing"), |c| {
        let put = c.send("PUT", "/act/conf-list/1", &[("content-type", "application/json")], Some(br#"{"k":"v"}"#))?;
        stored(&put)?;
        // The entry carries a property count.
        let entry = listed_object(c, "/act", &[], "conf-list/1")?.ok_or("conf-list/1 missing from the listing")?;
        match entry["properties"].as_u64() {
            Some(n) if n >= 1 => Ok(()),
            _ => Err(format!("conf-list/1 `properties` must be an integer >= 1: {entry}")),
        }
    });
    // restact#291: a `nextPageToken` is opaque and server-issued. An issued token is
    // accepted; a client-built one (the bare path the old host used) must never be a
    // 5xx. A host may refuse it (`400 invalid-input`) or accept it: the draft forbids
    // clients to build tokens but does not require the refusal. Green on any compliant
    // host, so it is a pin, not a gap.
    r.run("OPT/OBJLIST-TOKEN-01", Optional("object-listing"), |c| {
        let h = [("content-type", "application/json")];
        for i in 1..=3 {
            stored(&c.send("PUT", &format!("/act/conf-tok/{i}"), &h, Some(br#"{"k":"v"}"#))?)?;
        }
        let first = c.send("GET", "/act?pageSize=1", &[], None)?;
        status(&first, 200)?;
        let v: serde_json::Value = serde_json::from_str(&first.body).map_err(|e| e.to_string())?;
        if let Some(tok) = v["nextPageToken"].as_str() {
            let second = c.send("GET", &format!("/act?pageSize=1&pageToken={}", form_enc(tok)), &[], None)?;
            status(&second, 200)?;
        }
        let built = c.send("GET", "/act?pageToken=conf-tok/1", &[], None)?;
        if built.status >= 500 {
            return Err(format!("a client-built pageToken must not be a 5xx, got {}", built.status));
        }
        if (400..500).contains(&built.status) {
            status(&built, 400)?;
            contains(&built.body, "invalid-input")?;
        }
        Ok(())
    });
    // Object collection query (ADR-0029): `filter=key=value` keeps only objects
    // whose readable property matches, and `readMask=a,b` projects those values.
    // Gated on the object-query feature. Draft §Object collection listing.
    r.run("OPT/OBJQUERY-01", Optional("object-query"), |c| {
        let h = [("content-type", "application/json")];
        // Two objects share a `group`; a third differs. Filtering on the shared
        // value must return exactly the first two, with names projected.
        stored(&c.send("PUT", "/act/confq/1", &h, Some(br#"{"group":"g","name":"one"}"#))?)?;
        stored(&c.send("PUT", "/act/confq/2", &h, Some(br#"{"group":"g","name":"two"}"#))?)?;
        stored(&c.send("PUT", "/act/confq/3", &h, Some(br#"{"group":"h","name":"three"}"#))?)?;
        let mut rows = Vec::new();
        read_listing(c, "/act?filter=group=g&readMask=name", &[], |page, _| {
            rows.extend(page.iter().filter(|o| o["path"] == "confq/1" || o["path"] == "confq/3").cloned());
            Ok(false)
        })?;
        // confq/3 (group=h) must be absent; confq/1 and confq/2 present with a
        // projected `values.name`.
        if rows.iter().any(|o| o["path"] == "confq/3") {
            return Err("filter group=g must exclude confq/3, which is listed".into());
        }
        let one = rows.iter().find(|o| o["path"] == "confq/1").ok_or("confq/1 missing from the filtered listing")?;
        if one["values"]["name"] != "one" {
            return Err(format!("readMask must project confq/1 name=one: {one}"));
        }
        // A malformed filter (no `=`) is a client error, not an empty result.
        status(&c.send("GET", "/act?filter=oops", &[], None)?, 400)
    });
    // `read_mask` is an alias of `readMask`. Both with one value count once; differing values are refused.
    r.run("OPT/OBJQUERY-MASK-01", Optional("object-query"), |c| {
        let h = [("content-type", "application/json")];
        stored(&c.send("PUT", "/act/confm/1", &h, Some(br#"{"group":"confm","name":"one"}"#))?)?;
        for query in [
            "readMask=name",
            "read_mask=name",
            "readMask=name&read_mask=name",
            "readMask=name%2Cgroup&read_mask=name,group",
        ] {
            let uri = format!("/act?filter=group=confm&{query}");
            let one = listed_object(c, &uri, &[], "confm/1")?
                .ok_or_else(|| format!("{query}: confm/1 missing from the listing"))?;
            if one["values"]["name"] != "one" {
                return Err(format!("{query} must project name=one: {one}"));
            }
        }
        for query in [
            "readMask=name&read_mask=group",
            "read_mask=name&readMask=group",
            "readMask=&read_mask=name",
            "readMask=name&read_mask=",
        ] {
            let got = c.send("GET", &format!("/act?filter=group=confm&{query}"), &[], None)?;
            status(&got, 400).map_err(|e| format!("{query}: {e}"))?;
            contains(&got.body, "invalid-input")?;
        }
        Ok(())
    });
    // An order-by property the caller may not read orders every row as absent, with the order-value
    // text("") (Objects, verb query). The control orders on a readable property, so a probe that never
    // reached the query cannot pass the empty values.
    if js_gate(r, disc.body.contains("text/javascript"), "OPT/OBJQUERY-ORDER-01", "verb-object-query") {
        r.run("OPT/OBJQUERY-ORDER-01", Optional("verb-object-query"), |c| {
            let hj = [("content-type", "application/json")];
            dp_deploy(c, "confqord/%7Bid%7D:decl", br#"function invoke(i){ return "x"; }"#)?;
            props_exposed(c, "confqord/%7Bid%7D:decl", &["PUT"])?;
            dp_props(
                c,
                "confqord/%7Bid%7D:decl",
                r#"[{"name":"secret","acl":{"read":["sub:nobody"],"write":["public"]}}]"#,
            )?;
            for (id, secret, rk) in [("1", "hidden-c", "b"), ("2", "hidden-a", "a"), ("3", "hidden-b", "c")] {
                let body = format!(r#"{{"secret":"{secret}","rk":"{rk}","body":"x"}}"#);
                stored(&c.send("PUT", &format!("/act/confqord/{id}"), &hj, Some(body.as_bytes()))?)?;
            }
            deploy_replaced(
                &c.send(
                    "POST",
                    "/act/modules?verb=confqordtool:q&kind=function&exec=public&lang=text/javascript&wall_ms=30000",
                    &[("content-type", "text/javascript")],
                    Some(br#"function invoke(i){ return JSON.stringify(obj.query(JSON.parse(i))); }"#),
                )?,
            )?;
            let rows = |c: &Client, by: &str, descending: bool| -> Result<Vec<(String, serde_json::Value)>, String> {
                let input = serde_json::json!({"prefix": "confqord/", "orderBy": by, "descending": descending, "limit": 50}).to_string();
                let got = c.send("GET", &qin("/act/confqordtool:q", &input), &[], None)?;
                status(&got, 200)?;
                if got.body.contains("hidden-") {
                    return Err(format!("an unreadable value reached the page: {}", truncate(&got.body)));
                }
                let v: serde_json::Value = serde_json::from_str(&got.body).map_err(|e| format!("{e}: {}", truncate(&got.body)))?;
                let a = v["objects"].as_array().ok_or("`objects` must be an array")?;
                Ok(a.iter().map(|o| (o["path"].as_str().unwrap_or_default().to_string(), o["orderValue"].clone())).collect())
            };
            let ctrl = rows(c, "rk", false)?;
            let want_ctrl: Vec<(String, serde_json::Value)> =
                [("confqord/2", "a"), ("confqord/1", "b"), ("confqord/3", "c")].iter().map(|(p, v)| (p.to_string(), serde_json::json!(v))).collect();
            if ctrl != want_ctrl {
                return Err(format!("control: orderBy a readable property must rank on its value: {ctrl:?}"));
            }
            for (descending, paths) in [(false, ["confqord/1", "confqord/2", "confqord/3"]), (true, ["confqord/3", "confqord/2", "confqord/1"])] {
                let got = rows(c, "secret", descending)?;
                let want: Vec<(String, serde_json::Value)> = paths.iter().map(|p| (p.to_string(), serde_json::json!(""))).collect();
                if got != want {
                    return Err(format!("orderBy an unreadable property (descending={descending}) must give path order with every order-value text(\"\"): {got:?}"));
                }
            }
            Ok(())
        });
    }
    // A row-dependent read ACL: a declaration that covers some rows and not others hides the property on
    // the covered row only, so that row sorts as absent (order-value text("")) among rows that order on their
    // stored value. Path order would put it elsewhere, so a server that drops the sort fails it.
    if js_gate(r, disc.body.contains("text/javascript"), "OPT/OBJQUERY-ORDER-02", "verb-object-query") {
        r.run("OPT/OBJQUERY-ORDER-02", Optional("verb-object-query"), |c| {
            let hj = [("content-type", "application/json")];
            dp_deploy(c, "confqordm/a/%7Bid%7D:decl", br#"function invoke(i){ return "x"; }"#)?;
            props_exposed(c, "confqordm/a/%7Bid%7D:decl", &["PUT"])?;
            dp_props(
                c,
                "confqordm/a/%7Bid%7D:decl",
                r#"[{"name":"secret","acl":{"read":["sub:nobody"],"write":["public"]}}]"#,
            )?;
            for (path, secret) in [("a/1", "hidden-zz"), ("b/1", "mm"), ("b/2", "aa")] {
                let body = format!(r#"{{"secret":"{secret}","body":"x"}}"#);
                stored(&c.send("PUT", &format!("/act/confqordm/{path}"), &hj, Some(body.as_bytes()))?)?;
            }
            deploy_replaced(
                &c.send(
                    "POST",
                    "/act/modules?verb=confqordmtool:q&kind=function&exec=public&lang=text/javascript&wall_ms=30000",
                    &[("content-type", "text/javascript")],
                    Some(br#"function invoke(i){ return JSON.stringify(obj.query(JSON.parse(i))); }"#),
                )?,
            )?;
            for (descending, want) in [
                (false, [("confqordm/a/1", ""), ("confqordm/b/2", "aa"), ("confqordm/b/1", "mm")]),
                (true, [("confqordm/b/1", "mm"), ("confqordm/b/2", "aa"), ("confqordm/a/1", "")]),
            ] {
                let input = serde_json::json!({"prefix": "confqordm/", "orderBy": "secret", "descending": descending, "limit": 50}).to_string();
                let got = c.send("GET", &qin("/act/confqordmtool:q", &input), &[], None)?;
                status(&got, 200)?;
                if got.body.contains("hidden-") {
                    return Err(format!("an unreadable value reached the page: {}", truncate(&got.body)));
                }
                let v: serde_json::Value = serde_json::from_str(&got.body).map_err(|e| format!("{e}: {}", truncate(&got.body)))?;
                let rows: Vec<(String, String)> = v["objects"]
                    .as_array()
                    .ok_or("`objects` must be an array")?
                    .iter()
                    .map(|o| (o["path"].as_str().unwrap_or_default().to_string(), o["orderValue"].as_str().unwrap_or("?").to_string()))
                    .collect();
                let want: Vec<(String, String)> = want.iter().map(|(p, v)| (p.to_string(), v.to_string())).collect();
                if rows != want {
                    return Err(format!(
                        "a row whose order-by property the caller may not read orders as absent with order-value text(\"\") among rows that order on their value (descending={descending}): wanted {want:?}, got {rows:?}"
                    ));
                }
            }
            Ok(())
        });
    }
    // Listing by prefix (ADR-0028 L2 and L4, restact#456): `prefix=P` (empty or ending in
    // '/') lists only objects whose path begins with P. A prefix that does not end in '/'
    // or that no object path can begin with is `400 invalid-input`. A page token is bound
    // to the prefix it was issued under. Gated on the object-listing-prefix feature.
    r.run("OPT/OBJLIST-PREFIX-01", Optional("object-listing-prefix"), |c| {
        let h = [("content-type", "application/json")];
        for p in ["confpfx/a/1", "confpfx/a/2", "confpfx/ab/1", "confpfx/b/1"] {
            stored(&c.send("PUT", &format!("/act/{p}"), &h, Some(br#"{"k":"v"}"#))?)?;
        }
        // Every page under the prefix: pagination is optional.
        let mut paths = listed_paths(c, "/act?prefix=confpfx/a/")?;
        paths.sort();
        if paths != ["confpfx/a/1", "confpfx/a/2"] {
            return Err(format!("prefix=confpfx/a/ must list exactly the two confpfx/a/* paths: {paths:?}"));
        }
        for bad in ["confpfx/a", "//confpfx/", "confpfx//a/", "confpfx/@x/"] {
            let got = c.send("GET", &format!("/act?prefix={bad}"), &[], None)?;
            status(&got, 400)?;
            contains(&got.body, "invalid-input")?;
        }
        // One leading '/' is not part of the prefix (core "API root"): the same listing.
        let objects = |uri: &str| listed_entries(c, uri, &[]).map(serde_json::Value::from);
        let (plain, slashed) = (objects("/act?prefix=confpfx/a/")?, objects("/act?prefix=/confpfx/a/")?);
        if plain != slashed || slashed.to_string().contains("\"/confpfx") {
            return Err(format!("prefix=/confpfx/a/ must list what prefix=confpfx/a/ lists: {slashed}"));
        }
        // Token sub-checks only when the host paginated. Its pages may come in any order, short or empty.
        let (mut first, mut token) = (BTreeSet::<String>::new(), None);
        read_listing(c, "/act?prefix=confpfx/a/&pageSize=1", &[], |rows, next| {
            first.extend(rows.iter().map(|o| o["path"].as_str().unwrap_or_default().to_string()));
            token = next.map(String::from);
            Ok(true)
        })?;
        if let Some(token) = token {
            // The token is bound to the prefix without its leading '/'.
            for prefix in ["confpfx/a/", "/confpfx/a/"] {
                let mut paths = first.clone();
                let uri = format!("/act?prefix={prefix}&pageSize=1");
                read_listing_from(c, &uri, &[], Some(&token), |rows, _| {
                    paths.extend(rows.iter().map(|o| o["path"].as_str().unwrap_or_default().to_string()));
                    Ok(false)
                })?;
                if !paths.iter().eq(["confpfx/a/1", "confpfx/a/2"]) {
                    return Err(format!(
                        "the first page and the pages from its token with prefix={prefix} must hold exactly the two \
                         confpfx/a/* paths: {paths:?}"
                    ));
                }
            }
            let tok = form_enc(&token);
            let other = c.send("GET", &format!("/act?prefix=confpfx/&pageSize=1&pageToken={tok}"), &[], None)?;
            status(&other, 400)?;
            contains(&other.body, "invalid-input")?;
            let none = c.send("GET", &format!("/act?pageSize=1&pageToken={tok}"), &[], None)?;
            status(&none, 400)?;
            contains(&none.body, "invalid-input")?;
        } else if !first.iter().eq(["confpfx/a/1", "confpfx/a/2"]) {
            return Err(format!("a page that leaves out objects must carry a `nextPageToken`: {first:?}"));
        }
        // '/' alone is the empty prefix. Other clients may write meanwhile, so only this check's objects count.
        for all in ["/act?prefix=/", "/act?prefix="] {
            let listed = listed_paths(c, all)?;
            for p in ["confpfx/a/1", "confpfx/a/2", "confpfx/ab/1", "confpfx/b/1"] {
                if !listed.iter().any(|l| l == p) {
                    return Err(format!("GET {all} is the empty prefix and must list {p}"));
                }
            }
        }
        Ok(())
    });
    r.run("OPT/OBJLIST-PREFIX-02", Optional("object-listing-prefix"), listing_long_prefix);
    // The verb tier's `query` prefix is empty or ends in '/', as the object-listing prefix; any other
    // prefix the object listing refuses fails the invocation with invalid-input (the Objects draft's
    // `query` rule). The control proves the probe verb reaches the query, so the refusals are the prefix
    // rule's.
    if r.features.contains("source-languages") && disc.body.contains("text/javascript") {
        r.run("OPT/OBJQUERY-PREFIX-01", Optional("verb-object-query"), |c| {
            let hj = [("content-type", "application/json")];
            for p in ["confqpfx/a/1", "confqpfx/a/2", "confqpfx/ab/1", "confqpfxz/1"] {
                stored(&c.send("PUT", &format!("/act/{p}"), &hj, Some(br#"{"k":"v"}"#))?)?;
            }
            deploy_replaced(&c.send(
                "POST",
                "/act/modules?verb=confqpfxtool:q&kind=function&exec=public&lang=text/javascript&wall_ms=30000",
                &[("content-type", "text/javascript")],
                Some(br#"function invoke(i){ return JSON.stringify(obj.query(JSON.parse(i))); }"#),
            )?)?;
            let page = |c: &Client, prefix: &str, limit: u32| -> Result<serde_json::Value, String> {
                let input = serde_json::json!({"prefix": prefix, "limit": limit}).to_string();
                let got = c.send("GET", &qin("/act/confqpfxtool:q", &input), &[], None)?;
                status(&got, 200)?;
                serde_json::from_str(&got.body).map_err(|e| format!("{e}: {}", truncate(&got.body)))
            };
            let ctrl = page(c, "confqpfx/a/", 50)?;
            let rows = ctrl["objects"].as_array().ok_or("`objects` must be an array")?;
            if rows.len() != 2 {
                return Err(format!("control: confqpfx/a/ must list its two objects: {ctrl}"));
            }
            let first = page(c, "confqpfx/a/", 1)?;
            if first["cursor"].is_null() {
                return Err(format!("control: a one-row page of two must carry a cursor: {first}"));
            }
            // One leading '/' is not part of the prefix (core "API root").
            let slashed = page(c, "/confqpfx/a/", 50)?;
            if slashed["objects"] != ctrl["objects"] {
                return Err(format!("/confqpfx/a/ must list what confqpfx/a/ lists: {slashed}"));
            }
            for bad in ["confqpfx", "confqpfx/a", "confqpfx/a/1", "//confqpfx/", "confqpfx//a/", "confqpfx/@x/"] {
                for limit in [1, 50] {
                    let input = serde_json::json!({"prefix": bad, "limit": limit}).to_string();
                    let got = c.send("GET", &qin("/act/confqpfxtool:q", &input), &[], None)?;
                    if got.status == 200 {
                        return Err(format!(
                            "prefix '{bad}' (limit {limit}) must fail the invocation, got 200: {}",
                            truncate(&got.body)
                        ));
                    }
                    contains(&got.body, "invalid-input")?;
                }
            }
            Ok(())
        });
        r.run("OPT/OBJQUERY-PREFIX-02", Optional("verb-object-query"), query_long_prefix);
    } else {
        r.skip("OPT/OBJQUERY-PREFIX-01", "needs a JS source tier to author the probe verb");
        r.skip("OPT/OBJQUERY-PREFIX-02", "needs a JS source tier to author the probe verb");
    }
    // Property removal on the data plane (ADR-0127 D2, restact#197): a JSON `null` member in a
    // PUT body removes that property. Gated on the put-null-removes feature.
    r.run("OPT/PUTNULL-01", Optional("put-null-removes"), |c| {
        let j = &[("content-type", "application/json")];
        stored(&c.send("PUT", "/act/confnull/1", j, Some(br#"{"a":"1","b":"2"}"#))?)?;
        let before = c.send("GET", "/act/confnull/1", &[], None)?;
        status(&before, 200)?;
        let e0 = before.etag.clone();
        // `a` is restated so a server whose PUT replaces rather than merges passes too.
        stored(&c.send("PUT", "/act/confnull/1", j, Some(br#"{"a":"1","b":null}"#))?)?;
        let after = c.send("GET", "/act/confnull/1", &[], None)?;
        status(&after, 200)?;
        let v: serde_json::Value = serde_json::from_str(&after.body).map_err(|e| e.to_string())?;
        if v.get("b").is_some() || v["a"] != "1" {
            return Err(format!("{{\"a\":\"1\",\"b\":null}} must remove b and keep a=1: {}", after.body));
        }
        if e0.is_some() && after.etag == e0 {
            return Err("the ETag did not change after a removal".into());
        }
        Ok(())
    });
    // A null for an absent member is a no-op write: still 204, nothing else changes.
    r.run("OPT/PUTNULL-02", Optional("put-null-removes"), |c| {
        let j = &[("content-type", "application/json")];
        stored(&c.send("PUT", "/act/confnull/2", j, Some(br#"{"a":"1"}"#))?)?;
        stored(&c.send("PUT", "/act/confnull/2", j, Some(br#"{"a":"1","nope":null}"#))?)?;
        let got = c.send("GET", "/act/confnull/2", &[], None)?;
        status(&got, 200)?;
        let v: serde_json::Value = serde_json::from_str(&got.body).map_err(|e| e.to_string())?;
        if v.get("nope").is_some() || v["a"] != "1" {
            return Err(format!("a null for an absent member must change nothing: {}", got.body));
        }
        Ok(())
    });
    // A PUT mixing a set and a removal is one write: one request, both effects.
    r.run("OPT/PUTNULL-03", Optional("put-null-removes"), |c| {
        let j = &[("content-type", "application/json")];
        stored(&c.send("PUT", "/act/confnull/3", j, Some(br#"{"a":"1","b":"2"}"#))?)?;
        stored(&c.send("PUT", "/act/confnull/3", j, Some(br#"{"a":"9","b":null,"c":"3"}"#))?)?;
        let got = c.send("GET", "/act/confnull/3", &[], None)?;
        status(&got, 200)?;
        let v: serde_json::Value = serde_json::from_str(&got.body).map_err(|e| e.to_string())?;
        if v.get("b").is_some() || v["a"] != "9" || v["c"] != "3" {
            return Err(format!("mixed PUT must set a=9, c=3 and remove b: {}", got.body));
        }
        Ok(())
    });
    // Ownership is fixed: a null `$owner` is refused, and the refused write leaves the object alone.
    r.run("OPT/PUTNULL-04", Optional("put-null-removes"), |c| {
        let j = &[("content-type", "application/json")];
        stored(&c.send("PUT", "/act/confnull/4", j, Some(br#"{"a":"1"}"#))?)?;
        let got = c.send("PUT", "/act/confnull/4", j, Some(br#"{"$owner":null,"a":"2"}"#))?;
        status(&got, 400)?;
        let after = c.send("GET", "/act/confnull/4", &[], None)?;
        status(&after, 200).and_then(|_| contains(&after.body, "\"a\":\"1\""))
    });
    // A non-null, non-string member never removes anything: it is refused (or coerced), and `a` survives.
    r.run("OPT/PUTNULL-05", Optional("put-null-removes"), |c| {
        let j = &[("content-type", "application/json")];
        stored(&c.send("PUT", "/act/confnull/5", j, Some(br#"{"a":"1"}"#))?)?;
        let put = c.send("PUT", "/act/confnull/5", j, Some(br#"{"a":1}"#))?;
        if ![204, 400, 422].contains(&put.status) {
            return Err(format!("PUT {{\"a\":1}} must be 204, 400 or 422, got {}: {}", put.status, put.body));
        }
        let got = c.send("GET", "/act/confnull/5", &[], None)?;
        status(&got, 200)?;
        let v: serde_json::Value = serde_json::from_str(&got.body).map_err(|e| e.to_string())?;
        if v.get("a").is_none() {
            return Err(format!("a non-null member must never remove a: {}", got.body));
        }
        Ok(())
    });
    // Typed property values (ADR-0136, feature `typed-values`): members keep their JSON types.
    r.run("OPT/TYPED-01", Optional("typed-values"), |c| {
        let j = &[("content-type", "application/json")];
        let put = c.send(
            "PUT",
            "/act/conftyped/1",
            j,
            Some(br#"{"n":5,"b":true,"a":[1,"x"],"o":{"x":null},"s":"str","w":5.0}"#),
        )?;
        if ![200, 201, 204].contains(&put.status) {
            return Err(format!("a typed PUT must be admitted, got {}: {}", put.status, put.body));
        }
        let got = c.send("GET", "/act/conftyped/1", &[], None)?;
        status(&got, 200)?;
        let v: serde_json::Value = serde_json::from_str(&got.body).map_err(|e| e.to_string())?;
        let want = serde_json::json!({"n":5,"b":true,"a":[1,"x"],"o":{"x":null},"s":"str","w":5});
        let Some(want) = want.as_object() else { return Err("want must be an object".to_string()) };
        for (k, w) in want {
            // serde_json number equality is variant-sensitive, so 5.0 stored as 5 passes and 5 vs "5" fails.
            if &v[k] != w {
                return Err(format!("member {k} must read back as {w}: {}", got.body));
            }
        }
        Ok(())
    });
    // The number rule: an integer beyond +-(2^53-1) and a non-finite literal are refused, nothing stored.
    r.run("OPT/TYPED-02", Optional("typed-values"), |c| {
        let j = &[("content-type", "application/json")];
        for (i, body) in [&br#"{"n":9007199254740993}"#[..], br#"{"n":1e400}"#].iter().enumerate() {
            let put = c.send("PUT", &format!("/act/conftyped/bad{i}"), j, Some(body))?;
            status(&put, 400)?;
            contains(&put.body, "invalid-input")?;
            status(&c.send("GET", &format!("/act/conftyped/bad{i}"), &[], None)?, 404)?;
        }
        Ok(())
    });
    // The filter literal matches a string byte for byte and a non-string by canonical JSON.
    if gate(r, "OPT/TYPED-03", "object-query") && gate(r, "OPT/TYPED-03", "object-listing-prefix") {
        r.run("OPT/TYPED-03", Optional("typed-values"), |c| {
            let j = &[("content-type", "application/json")];
            stored(&c.send("PUT", "/act/conftypedf/s", j, Some(br#"{"n":"5"}"#))?)?;
            stored(&c.send("PUT", "/act/conftypedf/n", j, Some(br#"{"n":5}"#))?)?;
            stored(&c.send("PUT", "/act/conftypedf/x", j, Some(br#"{"n":"abc"}"#))?)?;
            let five = listed_paths(c, "/act?prefix=conftypedf/&filter=n=5")?;
            for want in ["conftypedf/s", "conftypedf/n"] {
                if !five.iter().any(|p| p == want) {
                    return Err(format!("n=5 must match {want}"));
                }
            }
            if five.iter().any(|p| p == "conftypedf/x") {
                return Err("n=5 must not match \"abc\": conftypedf/x is listed".into());
            }
            let abc = listed_paths(c, "/act?prefix=conftypedf/&filter=n=abc")?;
            if !abc.iter().any(|p| p == "conftypedf/x") {
                return Err("n=abc must match conftypedf/x".into());
            }
            if let Some(p) = abc.iter().find(|p| *p == "conftypedf/s" || *p == "conftypedf/n") {
                return Err(format!("n=abc matches only the string, not {p}"));
            }
            Ok(())
        });
    }
    // A declared output media type (`produces`; ADR-0023) round-trips as the
    // response Content-Type, and an HTML response carries the hardening headers.
    r.run("OPT/PRODUCES-01", Optional("object-data-access"), |c| {
        let r = c.send("GET", &qin("/act/conf:htmlfn", "a b c"), &[], None)?;
        status(&r, 200)?;
        contains(&r.ctype.clone().unwrap_or_default(), "text/html")?;
        match r.nosniff.as_deref() {
            Some(v) if v.contains("nosniff") => Ok(()),
            _ => Err("text/html response missing X-Content-Type-Options: nosniff".to_string()),
        }?;
        match &r.csp {
            Some(_) => Ok(()),
            None => Err("text/html response missing Content-Security-Policy".to_string()),
        }
    });
    r.run("OPT/COMP-01", Optional("composition"), |c| {
        let r = c.send("POST", "/act/conf:run", &[], Some(b"call conf:other echo z"))?;
        status(&r, 200).and_then(|_| contains(&r.body, "z"))
    });
    r.run("OPT/COMP-02", Optional("composition"), |c| {
        let r = c.send("POST", "/act/conf:other", &[], Some(b"call conf:run x"))?;
        status(&r, 403).and_then(|_| contains(&r.body, "not-declared"))
    });
    r.run("OPT/COMP-03", Optional("composition"), |c| {
        let r = c.send("POST", "/act/conf:loop", &[], Some(b"call conf:loop echo x"))?;
        status(&r, 508).and_then(|_| contains(&r.body, "composition-cycle"))
    });
    // A runaway callee ends the whole tree: `429 cpu-budget` where the server enforces a compute
    // limit, else `504 timeout` at the tree's wall-clock deadline (draft §Composition).
    r.run("OPT/COMP-04", Optional("composition"), |c| {
        let r = c.send("POST", "/act/conf:run", &[], Some(b"call conf:other loop"))?;
        match r.status {
            429 => contains(&r.body, "cpu-budget"),
            504 => contains(&r.body, "timeout"),
            s => Err(format!(
                "a runaway callee must end the tree with 429 cpu-budget or 504 timeout, got {s}: {}",
                truncate(&r.body)
            )),
        }
    });

    r.run("OPT/CAP-01", Optional("code-management"), |c| {
        let net = fixture("RESTACT_FIX_NET")?;
        let r = c.send(
            "POST",
            "/act/modules?verb=conf:evil&kind=action",
            &[("content-type", "application/wasm")],
            Some(&net),
        )?;
        status(&r, 403).and_then(|_| contains(&r.body, "disallowed-import"))
    });
    // `:verb/code` validators are `verb-conditional-requests` (draft §verb-properties, "Conditional
    // management"); `conditional-requests` covers the data plane only.
    if gate(r, "OPT/CODE-01", "verb-conditional-requests") {
        r.run("OPT/CODE-01", Optional("code-management"), |c| {
            let r = c.send("GET", "/act/conf:wc/code", &[], None)?;
            status(&r, 200).and_then(
                |_| {
                    if r.etag.is_some() {
                        Ok(())
                    } else {
                        Err("no ETag on GET :verb/code".into())
                    }
                },
            )
        });
    }
    r.run("OPT/CODE-02", Optional("code-management"), |c| {
        status(&c.send("PUT", "/act/conf:wc/code", &[("content-type", "text/plain")], Some(b"x"))?, 415)
    });
    r.run("OPT/CODE-03", Optional("code-management"), |c| {
        let r = c.send("GET", "/act/conf:wc/meta", &[], None)?;
        status(&r, 200).and_then(|_| contains(&r.body, "function"))
    });

    // The `meta` body: `route` and `verb` equal the discovery entry the same caller is served, the optional
    // members agree with it, and every reader gets one body. Draft §Verb properties.
    let meta_has_cm = r.features.contains("code-management");
    let meta_has_dp = r.features.contains("data-properties");
    let meta_has_src = r.features.contains("source-languages");
    r.run("CORE/META-ENTRY", Must, |c| {
        let served = c.send("OPTIONS", "/act/conf:wc/meta", &[], None)?;
        if served.status == 404 || !served.allow.clone().unwrap_or_default().contains("GET") {
            return Err(format!("{UNAVAILABLE}the server does not serve GET on a verb's meta"));
        }
        let wasm = [("content-type", "application/wasm")];
        let entry_of = |route: &str| -> Result<serde_json::Value, String> {
            let d = c.send("GET", "/.well-known/restact", &[], None)?;
            let v: serde_json::Value = serde_json::from_str(&d.body).map_err(|e| e.to_string())?;
            v["verbs"]
                .as_array()
                .and_then(|a| a.iter().find(|e| e["route"].as_str() == Some(route)))
                .cloned()
                .ok_or_else(|| format!("{route} is missing from discovery"))
        };
        let meta_of = |route: &str| -> Result<(Resp, serde_json::Value), String> {
            let m = c.send("GET", &format!("/act/{route}/meta"), &[], None)?;
            status(&m, 200).map_err(|e| format!("{route}: {e}"))?;
            let v = json_of(&m);
            Ok((m, v))
        };
        let flags = ["compose", "object", "event", "llm", "webhook"];
        let check = |route: &str, deployed_as_wasm: bool| -> Result<serde_json::Value, String> {
            let (m, v) = meta_of(route)?;
            if !v.is_object() {
                return Err(format!("{route}: meta is not a JSON object: {}", truncate(&m.body)));
            }
            let entry = entry_of(route)?;
            if v["route"] != entry["route"] {
                return Err(format!("{route}: meta route {} is not the entry's {}", v["route"], entry["route"]));
            }
            if v["verb"] != entry["verb"] {
                return Err(format!(
                    "{route}: meta verb must equal the discovery entry's verb.\n meta:  {}\n entry: {}",
                    truncate(&v["verb"].to_string()),
                    truncate(&entry["verb"].to_string())
                ));
            }
            if v.get("ownedByCaller").is_some() {
                return Err(format!("{route}: ownedByCaller is not a meta member: {}", truncate(&m.body)));
            }
            if let Some(g) = v.get("grants") {
                let names: Vec<&str> = g
                    .as_array()
                    .ok_or_else(|| format!("{route}: grants is not an array: {g}"))?
                    .iter()
                    .map(|n| n.as_str().ok_or_else(|| format!("{route}: grants holds a non-string: {g}")))
                    .collect::<Result<_, _>>()?;
                let distinct: std::collections::HashSet<&&str> = names.iter().collect();
                if distinct.len() != names.len() || names.iter().any(|n| !flags.contains(n)) {
                    return Err(format!("{route}: grants must be distinct names from {flags:?}, got {g}"));
                }
            }
            if let Some(l) = v.get("limits") {
                for (k, val) in l.as_object().ok_or_else(|| format!("{route}: limits is not an object: {l}"))? {
                    let cap = &entry["verb"]["capabilities"][k];
                    if !cap.is_null() && cap != val {
                        return Err(format!("{route}: limits.{k} is {val} but capabilities.{k} is {cap}"));
                    }
                }
            }
            if deployed_as_wasm && v.get("sourceMediaType").is_some() {
                return Err(format!("{route}: a verb deployed as an executable has no top-level sourceMediaType"));
            }
            Ok(v)
        };
        check("conf:wc", true)?;
        if !meta_has_cm {
            return Err(format!("{UNAVAILABLE}one body for every reader needs code-management to open a verb's read"));
        }
        let probe = fixture("RESTACT_FIX_OBJPROBE")?;
        let up = |route: &str, query: &str, bytes: &[u8]| -> Result<(), String> {
            let r = c.send("POST", &format!("/act/modules?verb={route}&kind=action{query}"), &wasm, Some(bytes))?;
            if ![200, 201].contains(&r.status) {
                return Err(format!("{UNAVAILABLE}the server did not deploy {route} (answered {})", r.status));
            }
            Ok(())
        };
        up("confmeta:og", "", &probe)?;
        up("confmeta:od", "&object=deny", &probe)?;
        // One body for every reader: a verb is born owner-only, so open its read, then the run's credential, a
        // second credential and the anonymous caller must all be served the same bytes.
        let json = [("content-type", "application/json")];
        policy_written(&c.send("PUT", "/act/confmeta:og/policy", &json, Some(br#"{"read":"public"}"#))?)?;
        let meta_path = "/act/confmeta:og/meta";
        let bob = std::env::var("RESTACT_TOKEN_BOB").ok().filter(|s| !s.is_empty());
        let mut readers = vec![("the run's credential", c.send("GET", meta_path, &[], None)?)];
        readers.push(("the anonymous caller", c.anonymous().send("GET", meta_path, &[], None)?));
        if let Some(b) = &bob {
            let h = format!("Bearer {b}");
            readers.push(("bob", c.anonymous().send("GET", meta_path, &[("authorization", h.as_str())], None)?));
        }
        for (who, r) in &readers {
            status(r, 200).map_err(|e| format!("{who} reading a public verb's meta: {e}"))?;
            if r.body != readers[0].1.body {
                return Err(format!(
                    "meta must be one body for every reader; {who} was served a different one.\n first: {}\n {who}: {}",
                    truncate(&readers[0].1.body),
                    truncate(&r.body)
                ));
            }
        }
        // With no credential at all every reader is the anonymous caller, so equality proves nothing.
        let distinct_readers = c.has_credential() || bob.is_some();
        let granted = check("confmeta:og", true)?;
        let denied = check("confmeta:od", true)?;
        let holds_object = |route: &str| -> Result<bool, String> {
            Ok(entry_of(route)?["verb"]["capabilities"]["interfaces"]
                .as_array()
                .is_some_and(|a| a.iter().any(|i| i.as_str().is_some_and(|s| s.starts_with("rest-act:plugin/object")))))
        };
        // The server gates object when a deny removes the import a default deploy holds: it then owes the grants member.
        if holds_object("confmeta:og")? && !holds_object("confmeta:od")? {
            let names = |v: &serde_json::Value| -> Result<Vec<String>, String> {
                v["grants"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|n| n.as_str().map(String::from)).collect())
                    .ok_or_else(|| format!("a server that gates object must send grants: {}", truncate(&v.to_string())))
            };
            if !names(&granted)?.iter().any(|n| n == "object") {
                return Err("grants must name object for a verb that holds it".into());
            }
            if names(&denied)?.iter().any(|n| n == "object") {
                return Err("grants must not name object for a verb deployed with object=deny".into());
            }
        }
        let mut props_leg_not_run = None;
        if meta_has_dp {
            up("confmeta:props", "", &probe)?;
            match props_exposed(c, "confmeta:props", &["PUT"]) {
                Ok(()) => {
                    dp_props(
                        c,
                        "confmeta:props",
                        r#"[{"name":"apikey","default":"conf-secret","acl":{"read":["owner"],"write":["owner"]}}]"#,
                    )?;
                    check("confmeta:props", true)?;
                }
                // Only this leg needs `props`: the legs after it still run.
                Err(e) => props_leg_not_run = Some(e.strip_prefix(UNAVAILABLE).ok_or(&e)?.to_string()),
            }
        }
        if meta_has_src {
            let js = c.send(
                "POST",
                "/act/modules?verb=confmeta:js&kind=action&lang=text/javascript&wall_ms=30000",
                &[("content-type", "text/javascript")],
                Some(br#"function invoke(i){ return "x"; }"#),
            )?;
            if deploy_replaced(&js).is_ok() {
                let v = check("confmeta:js", false)?;
                if v.get("sourceMediaType").is_some_and(|s| s != "text/javascript") {
                    return Err(format!(
                        "a JavaScript verb's sourceMediaType is text/javascript: {}",
                        v["sourceMediaType"]
                    ));
                }
            }
        }
        // The other legs ran, so a leg that could not is a note on the pass.
        let one_reader = (!distinct_readers)
            .then(|| "no two distinct readers (no credential): one-body equality not exercised".to_string());
        let not_run: Vec<String> = [one_reader, props_leg_not_run].into_iter().flatten().collect();
        Ok((!not_run.is_empty()).then(|| Note(not_run.join("; "))))
    });

    // Every verb property that serves GET serves HEAD under the same authorization, and OPTIONS names it.
    r.run_cond("CORE/VPROP-HEAD", |c| {
        let mut compared = 0;
        for prop in ["code", "policy", "meta", "props", "history", "rollback"] {
            let path = format!("/act/conf:wc/{prop}");
            let o = c.send("OPTIONS", &path, &[], None)?;
            if o.status == 404 {
                continue;
            }
            let allow: Vec<String> =
                o.allow.clone().unwrap_or_default().split(',').map(|m| m.trim().to_ascii_uppercase()).collect();
            if !allow.iter().any(|m| m == "GET") {
                continue;
            }
            if !allow.iter().any(|m| m == "HEAD") {
                return Err(format!("{prop}: Allow names GET but not HEAD: {}", o.allow.clone().unwrap_or_default()));
            }
            let g = c.send("GET", &path, &[], None)?;
            let h = c.send("HEAD", &path, &[], None)?;
            if h.status != g.status {
                return Err(format!("{prop}: HEAD answered {} but GET answered {}", h.status, g.status));
            }
            if !h.body.is_empty() {
                return Err(format!("{prop}: HEAD carried a body: {}", truncate(&h.body)));
            }
            if g.etag.is_some() && h.etag != g.etag {
                return Err(format!("{prop}: HEAD ETag {:?} differs from GET's {:?}", h.etag, g.etag));
            }
            if g.status == 200 {
                compared += 1;
            }
        }
        if compared == 0 {
            return Ok(Some("no verb property answered a GET for conf:wc".into()));
        }
        Ok(None)
    });

    let vprop_deploys = r.features.contains("code-management") && r.features.contains("verb-reference-deployment");
    r.run("CORE/VPROP-QUERY", Must, |c| property_query_check(c, vprop_deploys));

    // `?input=` is a core rule (#1092): every server accepts a function's input from `?input=` and
    // advertises `query-input`, so these two are `Must`, not feature-gated.
    r.run("CORE/QINPUT-01", Must, |c| {
        // A function with an empty body reads its input from `?input=` — the
        // browser-reachable channel for GET function input (ADR-0021).
        let r = c.send("GET", "/act/conf:wc?input=alpha%20beta%20gamma", &[], None)?;
        status(&r, 200).and_then(|_| contains(&r.body, "3"))
    });
    r.run("CORE/QINPUT-02", Must, |c| {
        // Both `?input=` and content is ambiguous under a URL-keyed cache: refused, verb not run.
        let r = c.send_get_content("/act/conf:wc?input=alpha%20beta", &[], b"alpha beta gamma")?;
        status(&r, 400).and_then(|_| contains(&r.body, "invalid-input"))
    });
    // Presentation: `role: "view"` marks a function whose `produces` is the UI type, compared by type and subtype,
    // and a server refuses an action that declares the type, by `produces` or by `http_produces`.
    const UI_PLAIN: &str = "application%2Fvnd.restact.ui%2Bjson";
    const UI_MIXED: &str = "Application%2FVnd.Restact.UI%2BJSON%3B%20charset%3Dutf-8";
    let has_httpv = r.features.contains(HTTPV_TOKEN);
    r.run("OPT/PRES-VIEW-01", Optional("presentation-verbs"), |c| {
        let wc = fixture("RESTACT_FIX_WC")?;
        let ct = [("content-type", "application/wasm")];
        let deploys =
            [("confpres:mixedView", UI_MIXED), ("confpres:plain", "application%2Fjson"), ("confpres:get", UI_PLAIN)];
        for (route, produces) in deploys {
            let q = format!("/act/modules?verb={route}&kind=function&produces={produces}&wall_ms=30000");
            let up = c.send("POST", &q, &ct, Some(&wc))?;
            if ![200, 201].contains(&up.status) {
                return Err(format!("{UNAVAILABLE}the server did not deploy {route} (answered {})", up.status));
            }
        }
        let d = c.send("GET", "/.well-known/restact", &[], None)?;
        let v: serde_json::Value = serde_json::from_str(&d.body).map_err(|e| e.to_string())?;
        let role = |route: &str| {
            v["verbs"]
                .as_array()
                .and_then(|a| a.iter().find(|e| e["route"].as_str() == Some(route)))
                .map(|e| e["verb"]["role"].clone())
                .ok_or(format!("{route} is missing from discovery"))
        };
        let mixed = role("confpres:mixedView")?;
        if mixed != "view" {
            return Err(format!(
                "a function producing the UI type in another case and with a parameter has role {mixed}, not \"view\""
            ));
        }
        let plain = role("confpres:plain")?;
        if !plain.is_null() {
            return Err(format!("a function producing application/json has role {plain}"));
        }
        // A reserved name (here the `get` accessor) is never a view, whatever it produces.
        let reserved = role("confpres:get")?;
        if reserved == "view" {
            return Err("a function with the reserved name get, producing the UI type, is tagged \"view\"".into());
        }
        Ok(())
    });
    r.run("OPT/PRES-KIND-01", Optional("presentation-verbs"), move |c| {
        let wc = fixture("RESTACT_FIX_WC")?;
        let ct = [("content-type", "application/wasm")];
        let mut vectors = vec![
            ("confpres:act1", format!("kind=action&produces={UI_PLAIN}"), "produces"),
            ("confpres:act2", format!("kind=action&produces={UI_MIXED}"), "produces"),
        ];
        if has_httpv {
            vectors.push((
                "confpres:act3",
                format!("kind=action&http=true&http_produces=text%2Fcsv,{UI_PLAIN}"),
                "http_produces",
            ));
        }
        for (route, q, param) in vectors {
            let up = c.send("POST", &format!("/act/modules?verb={route}&{q}&wall_ms=30000"), &ct, Some(&wc))?;
            vnd_problem(&up, 400, "invalid-input").map_err(|e| format!("?{q}: {e}"))?;
            detail_names_any(&up, &[param]).map_err(|e| format!("?{q}: {e}"))?;
            httpv_not_deployed(c, route)?;
        }
        Ok(())
    });
    // Reserved names (#1092 items 1 and 2): the core reserves the Read-Set response headers and
    // the `restact-delegated` aud value. A server that does not advertise the feature owning
    // them must neither emit the headers nor honor the aud. Both skip where the feature is
    // advertised (the extension document governs); the core-minimal leg of
    // scripts/conformance-test.sh withdraws both features so these bite.
    let feat = |t: &str| r.features.contains(t);
    let (has_ti, has_dt, has_dp) = (feat("targeted-invalidation"), feat("delegated-tokens"), feat("data-plane"));
    let rs_js =
        ["source-languages", "object-data-access", "data-plane", "presentation-verbs", "verb-reference-deployment"]
            .iter()
            .all(|t| feat(t));
    r.run_cond("CORE/RESERVED-READSET-01", move |c| {
        if has_ti {
            return Ok(Some("targeted-invalidation advertised; the Events document governs the headers".into()));
        }
        let hj = [("content-type", "application/json")];
        let none = |what: &str, r: &Resp| match &r.read_set {
            Some(h) => Err(format!("{what} carried a reserved header without targeted-invalidation: {h}")),
            None => Ok(()),
        };
        none("discovery", &c.send("GET", "/.well-known/restact", &[], None)?)?;
        none("function invocation", &c.send("GET", "/act/conf:wc?input=a%20b", &[], None)?)?;
        if has_dp {
            stored(&c.send("PUT", "/act/confrs1092/data", &hj, Some(br#"{"k":"v"}"#))?)?;
            none("object GET", &c.send("GET", "/act/confrs1092/data", &[], None)?)?;
        }
        if rs_js {
            // The probe that makes restactd compute a read set: a ui+json function reading an object.
            let dep = c.send(
                "POST",
                "/act/modules?verb=confrs1092:view&kind=function&produces=application%2Fvnd.restact.ui%2Bjson&lang=text/javascript&wall_ms=30000",
                &[("content-type", "text/javascript")],
                Some(br#"function invoke(i){ obj.getAt("confrs1092/data","k"); return "{}"; }"#),
            )?;
            deploy_replaced(&dep)?;
            let v = c.send("GET", "/act/confrs1092:view", &[], None)?;
            status(&v, 200)?;
            if !v.ctype.as_deref().is_some_and(|t| t.starts_with("application/vnd.restact.ui+json")) {
                return Err(format!("the read-set probe did not answer ui+json (content-type {:?}); it did not run", v.ctype));
            }
            none("ui+json function that read an object", &v)?;
        }
        Ok(None)
    });
    r.run_cond("CORE/RESERVED-DELEG-AUD-01", move |c| {
        if has_dt {
            return Ok(Some("delegated-tokens advertised; the delegation document governs".into()));
        }
        let Some(tok) = std::env::var("RESTACT_TOKEN_DELEGATED_AUD").ok().filter(|t| !t.is_empty()) else {
            return Ok(Some("no delegated-aud token supplied (RESTACT_TOKEN_DELEGATED_AUD)".into()));
        };
        let bearer = format!("Bearer {tok}");
        for path in ["/.well-known/restact", "/act/conf:wc?input=a%20b"] {
            let r = c.send("GET", path, &[("authorization", bearer.as_str())], None)?;
            if r.status != 401 {
                return Err(format!("{path} with an aud=restact-delegated bearer answered {} (wanted 401)", r.status));
            }
            // Control: the same route as the default client is not refused, so the 401 is the aud's.
            let ok = c.send("GET", path, &[], None)?;
            if ok.status == 401 {
                return Err(format!("control: {path} as the default client answered 401"));
            }
        }
        Ok(None)
    });
    // The bare-path accessor GET is a function path too (#1092 item 4): `GET /act/<obj>` dispatches
    // to `<obj>:get`, and its input comes from the body, else `?input=`. Deployed here (the setup
    // fixtures carry no accessor); skips where a server will not take the deploy.
    r.run("OPT/QINPUT-ACCESSOR-01", Optional("bare-path-accessor-dispatch"), |c| {
        let wc = fixture("RESTACT_FIX_WC")?;
        stored(&c.send("PUT", "/act/confqa", &[("content-type", "application/json")], Some(br#"{"k":"v"}"#))?)?;
        let dep = c.send(
            "POST",
            "/act/modules?verb=confqa:get&kind=function",
            &[("content-type", "application/wasm")],
            Some(&wc),
        )?;
        if deploy_replaced(&dep).is_err() {
            return Err(format!(
                "{UNAVAILABLE}cannot deploy a :get accessor here ({}): {}",
                dep.status,
                truncate(&dep.body)
            ));
        }
        let q = c.send("GET", "/act/confqa?input=alpha%20beta%20gamma", &[], None)?;
        status(&q, 200).and_then(|_| contains(&q.body, "3")).map_err(|e| format!("accessor GET with ?input=: {e}"))?;
        let b = c.send_get_content("/act/confqa?input=alpha%20beta", &[], b"alpha beta gamma delta")?;
        status(&b, 400)
            .and_then(|_| contains(&b.body, "invalid-input"))
            .map_err(|e| format!("accessor GET with both ?input= and a body: {e}"))
    });

    r.run("OPT/ACCESSOR-QUERY-01", Optional("bare-path-accessor-dispatch"), |c| {
        let wc = fixture("RESTACT_FIX_WC")?;
        stored(&c.send("PUT", "/act/confqp", &[("content-type", "application/json")], Some(br#"{"k":"v"}"#))?)?;
        let dep = c.send(
            "POST",
            "/act/modules?verb=confqp:get&kind=function",
            &[("content-type", "application/wasm")],
            Some(&wc),
        )?;
        if deploy_replaced(&dep).is_err() {
            return Err(format!(
                "{UNAVAILABLE}cannot deploy a :get accessor here ({}): {}",
                dep.status,
                truncate(&dep.body)
            ));
        }
        let ok = c.send("GET", "/act/confqp?input=alpha%20beta%20gamma", &[], None)?;
        status(&ok, 200).and_then(|_| contains(&ok.body, "3")).map_err(|e| format!("control, input only: {e}"))?;
        let got = c.send("GET", "/act/confqp?input=alpha%20beta&zz=1", &[], None)?;
        vnd_problem(&got, 400, "invalid-input")?;
        detail_names(&got, "zz")
    });

    // Preconditions on a function's output are a plain requirement (RFC 9110 13, draft Verb
    // invocation), whether or not `conditional-requests` is advertised, so these are `Must`.
    fn fn_preconditions(c: &Client, path: &str) -> Result<(), String> {
        let g = c.send("GET", path, &[], None).and_then(|r| status(&r, 200).map(|_| r))?;
        if let Some(tag) = g.etag.clone() {
            let r = c.send("GET", path, &[("if-none-match", &tag)], None)?;
            status(&r, 304).map_err(|e| format!("If-None-Match with the returned tag {tag}: {e}"))?;
        }
        let r = c.send("GET", path, &[("if-none-match", "*")], None)?;
        status(&r, 304).map_err(|e| format!("If-None-Match: *: {e}"))?;
        let r = c.send("GET", path, &[("if-match", "\"stale-tag\"")], None)?;
        status(&r, 412).map_err(|e| format!("If-Match with a stale tag: {e}"))?;
        // The failed precondition changed nothing observable: the same output is served again.
        let again = c.send("GET", path, &[], None)?;
        status(&again, 200)?;
        if again.body != g.body || again.etag != g.etag {
            return Err("a 412 function GET changed the function's observable output".into());
        }
        Ok(())
    }
    r.run("CORE/FNCOND-01", Must, |c| fn_preconditions(c, "/act/conf:wc?input=alpha%20beta%20gamma"));
    r.run("OPT/FNCOND-ACCESSOR-01", Optional("bare-path-accessor-dispatch"), |c| {
        let wc = fixture("RESTACT_FIX_WC")?;
        stored(&c.send("PUT", "/act/confqc", &[("content-type", "application/json")], Some(br#"{"k":"v"}"#))?)?;
        let dep = c.send(
            "POST",
            "/act/modules?verb=confqc:get&kind=function",
            &[("content-type", "application/wasm")],
            Some(&wc),
        )?;
        if deploy_replaced(&dep).is_err() {
            return Err(format!(
                "{UNAVAILABLE}cannot deploy a :get accessor here ({}): {}",
                dep.status,
                truncate(&dep.body)
            ));
        }
        fn_preconditions(c, "/act/confqc?input=alpha%20beta%20gamma")
    });

    // Hook names (#1092 item 3, draft §grammar): `on` + an ASCII uppercase letter names a hook, and a
    // server accepts a verb under it only as the hook it denotes, an ACTION, so a function is refused.
    // §grammar limits acceptance without requiring it; only a `lifecycle-hooks` server must accept
    // `onCreate`/`onChange`/`onDelete` as actions (events draft). `on`, `online` and `onboardUser` are
    // not hook names and deploy as either kind.
    let has_hooks = r.features.contains("lifecycle-hooks");
    r.run("OPT/HOOKNAME-01", Optional("code-management"), |c| {
        let wc = fixture("RESTACT_FIX_WC")?;
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let ct = [("content-type", "application/wasm")];
        stored(&c.send("PUT", "/act/confhook", &[("content-type", "application/json")], Some(br#"{"k":"v"}"#))?)?;
        let deploy = |verb: &str, kind: &str, wasm: &[u8]| {
            c.send("POST", &format!("/act/modules?verb=confhook:{verb}&kind={kind}"), &ct, Some(wasm))
        };
        // The second kind of each name replaces the first, and a rerun against the same server meets the routes an earlier run left,
        // so every accepted deploy here may be a replacement (core draft, deployment profile).
        for hook in ["onFoo", "onCreate"] {
            let r = deploy(hook, "function", &wc)?;
            status(&r, 400).map_err(|e| format!("{hook} as a function must be refused: {e}"))?;
        }
        if has_hooks {
            for name in ["onCreate", "onChange", "onDelete"] {
                let r = deploy(name, "action", &demo)?;
                deploy_replaced(&r)
                    .map_err(|e| format!("{name} as an action must be accepted under lifecycle-hooks: {e}"))?;
            }
        }
        for name in ["on", "online", "onboardUser"] {
            for (kind, wasm) in [("function", &wc), ("action", &demo)] {
                let r = deploy(name, kind, wasm)?;
                deploy_replaced(&r)
                    .map_err(|e| format!("{name} is not a hook name; as a {kind} it must be accepted: {e}"))?;
            }
        }
        Ok(())
    });

    r.run("OPT/COND-01", Optional("verb-conditional-requests"), |c| {
        let g = c.send("GET", "/act/conf:wc/code", &[], None)?;
        let etag = g.etag.ok_or("no ETag to test If-None-Match")?;
        status(&c.send("GET", "/act/conf:wc/code", &[("if-none-match", &etag)], None)?, 304)
    });
    r.run("OPT/COND-02", Optional("verb-conditional-requests"), |c| {
        let wc = fixture("RESTACT_FIX_WC")?;
        let h = &[("content-type", "application/wasm"), ("if-match", "\"bogus\"")];
        status(&c.send("PUT", "/act/conf:wc/code", h, Some(&wc))?, 412)
    });

    // Create-only object write (RFC 9110 13.1.2): `If-None-Match: *` on a PUT to an
    // absent object creates it; on an existing object it is 412 and changes nothing.
    r.run("OPT/COND-03", Optional("conditional-requests"), |c| {
        let uniq =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let path = format!("/act/conf-co/{}-{uniq}", std::process::id());
        let h: &[(&str, &str)] = &[("content-type", "application/json"), ("if-none-match", "*")];
        stored(&c.send("PUT", &path, h, Some(br#"{"v":"first"}"#))?)?;
        status(&c.send("PUT", &path, h, Some(br#"{"v":"second"}"#))?, 412)?;
        let after = c.send("GET", &path, &[], None)?;
        status(&after, 200)?;
        contains(&after.body, "first")?;
        if after.body.contains("second") {
            return Err("a refused create-only PUT changed the object".into());
        }
        Ok(())
    });

    // The object ETag covers the object's own `$policy` (ADR-0148, restactd#252): a policy write
    // must change the tag, so an `If-Match` taken before it is refused and nothing is written.
    // Each check uses its own path and deletes it.
    fn etag_path(tag: &str) -> String {
        let uniq =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        format!("/act/conf-etag/{tag}-{}-{uniq}", std::process::id())
    }
    const ETAG_POLICY_A: &[u8] = br#"{"$policy":{"read":["public"],"write":["public"],"delete":["public"]}}"#;
    const ETAG_POLICY_B: &[u8] =
        br#"{"$policy":{"read":["public"],"write":["public","role:conf-etag"],"delete":["public"]}}"#;
    fn etag_get(c: &Client, path: &str) -> Result<(String, Resp), String> {
        let got = c.send("GET", path, &[], None)?;
        status(&got, 200)?;
        let tag = got.etag.clone().ok_or("the GET carries no ETag")?;
        Ok((tag, got))
    }
    if gate(r, "OPT/ETAG-POLICY-01", "conditional-requests") && gate(r, "OPT/ETAG-POLICY-01", "object-policy") {
        r.run("OPT/ETAG-POLICY-01", Optional("conditional-requests"), |c| {
            let path = etag_path("m");
            let j = &[("content-type", "application/json")];
            let checked = (|| {
                stored(&c.send("PUT", &path, j, Some(br#"{"a":"1"}"#))?)?;
                let (t0, g0) = etag_get(c, &path)?;
                stored(&c.send("PUT", &path, j, Some(ETAG_POLICY_A))?)?;
                let (t1, g1) = etag_get(c, &path)?;
                if g1.body != g0.body {
                    return Err(format!("control: the policy write changed the body: {}", truncate(&g1.body)));
                }
                if t1 == t0 {
                    return Err("a `$policy` write did not change the ETag".into());
                }
                // A member write conditional on the pre-policy tag is refused and writes nothing.
                let h = &[("content-type", "application/json"), ("if-match", t0.as_str())];
                status(&c.send("PUT", &path, h, Some(br#"{"a":"2"}"#))?, 412)?;
                let after = c.send("GET", &path, &[], None)?;
                status(&after, 200)?;
                contains(&after.body, "\"a\":\"1\"")?;
                // The current tag still writes.
                let h = &[("content-type", "application/json"), ("if-match", t1.as_str())];
                stored(&c.send("PUT", &path, h, Some(br#"{"a":"2"}"#))?)
            })();
            let _ = c.send("DELETE", &path, &[], None);
            checked
        });
    }
    if gate(r, "OPT/ETAG-POLICY-02", "conditional-requests")
        && gate(r, "OPT/ETAG-POLICY-02", "object-policy")
        && gate(r, "OPT/ETAG-POLICY-02", "object-policy-read")
    {
        r.run("OPT/ETAG-POLICY-02", Optional("conditional-requests"), |c| {
            let path = etag_path("p");
            let j = &[("content-type", "application/json")];
            let checked = (|| {
                stored(&c.send("PUT", &path, j, Some(br#"{"a":"1"}"#))?)?;
                let (t0, _) = etag_get(c, &path)?;
                stored(&c.send("PUT", &path, j, Some(ETAG_POLICY_A))?)?;
                let raw_uri = format!("{path}?meta=policy&raw=1");
                let before = c.send("GET", &raw_uri, &[], None)?;
                status(&before, 200)?;
                // A concurrent editor held the pre-policy tag: its `$policy` write is refused.
                let h = &[("content-type", "application/json"), ("if-match", t0.as_str())];
                status(&c.send("PUT", &path, h, Some(ETAG_POLICY_B))?, 412)?;
                let after = c.send("GET", &raw_uri, &[], None)?;
                status(&after, 200)?;
                if after.body != before.body {
                    return Err(format!(
                        "a refused `$policy` write changed the policy: {} -> {}",
                        truncate(&before.body),
                        truncate(&after.body)
                    ));
                }
                // The current tag writes it.
                let (t1, _) = etag_get(c, &path)?;
                let h = &[("content-type", "application/json"), ("if-match", t1.as_str())];
                stored(&c.send("PUT", &path, h, Some(ETAG_POLICY_B))?)?;
                let changed = c.send("GET", &raw_uri, &[], None)?;
                status(&changed, 200)?;
                contains(&changed.body, "role:conf-etag")
            })();
            let _ = c.send("DELETE", &path, &[], None);
            checked
        });
    }
    if gate(r, "OPT/ETAG-POLICY-03", "conditional-requests")
        && gate(r, "OPT/ETAG-POLICY-03", "object-policy")
        && gate(r, "OPT/ETAG-POLICY-03", "put-null-removes")
    {
        r.run("OPT/ETAG-POLICY-03", Optional("conditional-requests"), |c| {
            let path = etag_path("n");
            let j = &[("content-type", "application/json")];
            let checked = (|| {
                stored(&c.send("PUT", &path, j, Some(br#"{"a":"1"}"#))?)?;
                stored(&c.send("PUT", &path, j, Some(ETAG_POLICY_A))?)?;
                let (t0, _) = etag_get(c, &path)?;
                // Another editor changes the policy; a removal conditional on the earlier tag is refused.
                stored(&c.send("PUT", &path, j, Some(ETAG_POLICY_B))?)?;
                let (t1, _) = etag_get(c, &path)?;
                if t1 == t0 {
                    return Err("a `$policy` rewrite did not change the ETag".into());
                }
                let h = &[("content-type", "application/json"), ("if-match", t0.as_str())];
                status(&c.send("PUT", &path, h, Some(br#"{"$policy":null}"#))?, 412)?;
                // The removal with the current tag lands and changes the tag again.
                let h = &[("content-type", "application/json"), ("if-match", t1.as_str())];
                stored(&c.send("PUT", &path, h, Some(br#"{"$policy":null}"#))?)?;
                let (t2, _) = etag_get(c, &path)?;
                if t2 == t1 {
                    return Err("a `$policy` removal did not change the ETag".into());
                }
                Ok(())
            })();
            let _ = c.send("DELETE", &path, &[], None);
            checked
        });
    }
    if gate(r, "OPT/ETAG-POLICY-BIN", "binary-values") && gate(r, "OPT/ETAG-POLICY-BIN", "object-policy") {
        r.run("OPT/ETAG-POLICY-BIN", Optional("conditional-requests"), |c| {
            let path = etag_path("b");
            let checked = (|| {
                bin_put(c, &path, "image/png", BIN_A)?;
                let (t0, _) = etag_get(c, &path)?;
                stored(&c.send("PUT", &path, &[("content-type", "application/json")], Some(ETAG_POLICY_A))?)?;
                let (t1, got) = etag_get(c, &path)?;
                if got.body_bytes != BIN_A {
                    return Err("the policy write on a binary object changed its bytes".into());
                }
                if t1 == t0 {
                    return Err("a `$policy` write on a binary object did not change the tag its GET serves".into());
                }
                Ok(())
            })();
            let _ = c.send("DELETE", &path, &[], None);
            checked
        });
    }

    // Binary object values (feature `binary-values`, registry feature-tokens.md): a non-JSON `PUT
    // /act/<obj>` stores the body, and a `GET` serves the bytes with the stored content type and an
    // entity tag. The payload is deliberately not UTF-8 and not JSON. The tag-changes-on-overwrite
    // checks rest on the registry's "content-addressed" wording (different bytes cannot share a
    // tag); the `If-None-Match` -> 304 checks rest on RFC 9110 13.1.2 / 15.4.5 and are also gated on
    // `conditional-requests`, which owns conditional handling on the data plane.
    const BIN_A: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0xff, 0xfe, 0x80, 0xc0, 0x00];
    const BIN_B: &[u8] = &[0xde, 0xad, 0x00, 0xbe, 0xef, 0xff, 0xfe];
    fn bin_path(tag: &str) -> String {
        let uniq =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        format!("/act/conf-bin/{tag}-{}-{uniq}", std::process::id())
    }
    // RFC 9110 9.3.4: 201 when the PUT creates, 200 or 204 on update.
    fn bin_put(c: &Client, path: &str, ctype: &str, body: &[u8]) -> Result<(), String> {
        let r = c.send("PUT", path, &[("content-type", ctype)], Some(body))?;
        if matches!(r.status, 200 | 201 | 204) {
            Ok(())
        } else {
            Err(format!("binary PUT: status {} (wanted 200, 201 or 204); body={}", r.status, truncate(&r.body)))
        }
    }
    fn bin_get(c: &Client, path: &str, inm: Option<&str>) -> Result<Resp, String> {
        match inm {
            Some(t) => c.send("GET", path, &[("if-none-match", t)], None),
            None => c.send("GET", path, &[], None),
        }
    }
    r.run("OPT/BINARY-01", Optional("binary-values"), |c| {
        let path = bin_path("rt");
        let checked = (|| {
            bin_put(c, &path, "image/png", BIN_A)?;
            let got = bin_get(c, &path, None)?;
            status(&got, 200)?;
            if got.body_bytes != BIN_A {
                return Err(format!("GET did not return the stored bytes: {:?}", got.body_bytes));
            }
            let ct = got.ctype.clone().unwrap_or_default();
            if !ct.to_ascii_lowercase().starts_with("image/png") {
                return Err(format!("GET Content-Type is '{ct}', wanted image/png"));
            }
            Ok(())
        })();
        let _ = c.send("DELETE", &path, &[], None);
        checked
    });
    r.run("OPT/BINARY-02", Optional("binary-values"), |c| {
        let path = bin_path("etag");
        let checked = (|| {
            bin_put(c, &path, "application/octet-stream", BIN_A)?;
            let got = bin_get(c, &path, None)?;
            status(&got, 200)?;
            got.etag.ok_or("a binary GET carries no ETag")?;
            // A tag that does not match must not 304.
            let miss = bin_get(c, &path, Some("\"conf-not-the-tag\""))?;
            status(&miss, 200)?;
            if miss.body_bytes != BIN_A {
                return Err("a non-matching If-None-Match did not return the bytes".into());
            }
            Ok(())
        })();
        let _ = c.send("DELETE", &path, &[], None);
        checked
    });
    if gate(r, "OPT/BINARY-COND-01", "conditional-requests") {
        r.run("OPT/BINARY-COND-01", Optional("binary-values"), |c| {
            let path = bin_path("cond");
            let checked = (|| {
                bin_put(c, &path, "application/octet-stream", BIN_A)?;
                let etag = bin_get(c, &path, None)?.etag.ok_or("a binary GET carries no ETag")?;
                let cond = bin_get(c, &path, Some(&etag))?;
                status(&cond, 304)?;
                // RFC 9110 15.4.5: a 304 MUST repeat the ETag the 200 would have carried.
                if cond.etag.as_deref() != Some(etag.as_str()) {
                    return Err(format!("the 304 carried ETag {:?}, wanted {etag}", cond.etag));
                }
                Ok(())
            })();
            let _ = c.send("DELETE", &path, &[], None);
            checked
        });
    }
    // Same content type, different bytes: the tag must follow the bytes.
    r.run("OPT/BINARY-03", Optional("binary-values"), |c| {
        let path = bin_path("over");
        let checked = (|| {
            bin_put(c, &path, "image/png", BIN_A)?;
            let old_tag = bin_get(c, &path, None)?.etag.ok_or("no ETag before the overwrite")?;
            bin_put(c, &path, "image/png", BIN_B)?;
            let second = bin_get(c, &path, None)?;
            status(&second, 200)?;
            if second.body_bytes != BIN_B {
                return Err(format!("GET after overwrite returned {:?}", second.body_bytes));
            }
            let new_tag = second.etag.ok_or("no ETag after the overwrite")?;
            if new_tag == old_tag {
                return Err("an overwrite with different bytes kept the same ETag".into());
            }
            Ok(())
        })();
        let _ = c.send("DELETE", &path, &[], None);
        checked
    });
    if gate(r, "OPT/BINARY-COND-02", "conditional-requests") {
        r.run("OPT/BINARY-COND-02", Optional("binary-values"), |c| {
            let path = bin_path("stale");
            let checked = (|| {
                bin_put(c, &path, "image/png", BIN_A)?;
                let old_tag = bin_get(c, &path, None)?.etag.ok_or("no ETag before the overwrite")?;
                bin_put(c, &path, "image/png", BIN_B)?;
                // The superseded tag must no longer validate.
                let stale = bin_get(c, &path, Some(&old_tag))?;
                status(&stale, 200)?;
                if stale.body_bytes != BIN_B {
                    return Err("a stale If-None-Match did not return the new bytes".into());
                }
                Ok(())
            })();
            let _ = c.send("DELETE", &path, &[], None);
            checked
        });
    }
    // A different content type with different bytes: the new type and bytes are served. The tag is
    // not asserted here (RFC 9110 8.8.1 says only that it "might" change).
    r.run("OPT/BINARY-04", Optional("binary-values"), |c| {
        let path = bin_path("retype");
        let checked = (|| {
            bin_put(c, &path, "image/png", BIN_A)?;
            bin_put(c, &path, "application/octet-stream", BIN_B)?;
            let got = bin_get(c, &path, None)?;
            status(&got, 200)?;
            if got.body_bytes != BIN_B {
                return Err(format!("GET after overwrite returned {:?}", got.body_bytes));
            }
            let ct = got.ctype.clone().unwrap_or_default();
            if !ct.to_ascii_lowercase().starts_with("application/octet-stream") {
                return Err(format!("Content-Type after overwrite is '{ct}'"));
            }
            Ok(())
        })();
        let _ = c.send("DELETE", &path, &[], None);
        checked
    });

    // Atomic conditional writes (draft §Consistency, ADR-0061): a server advertising
    // `atomic-conditional` guarantees a single-resource `If-Match` check-and-write is
    // one atomic compare-and-swap. Observable single-writer guarantees: a matching
    // ETag commits, a stale one 412s and leaves state untouched, `If-Match: *` on an
    // absent object 412s. -01/-02 assert single-request behaviour; -03 races N writers. (The
    // two-racing-`If-Match`-writers guarantee is in the host's `cas-test.sh` + unit suite.)
    r.run("OPT/ATOMICCOND-01", Optional("atomic-conditional"), |c| {
        let j = &[("content-type", "application/json")];
        stored(&c.send("PUT", "/act/conf-cas/1", j, Some(br#"{"v":"1"}"#))?)?;
        let g = c.send("GET", "/act/conf-cas/1", &[], None)?;
        let etag = g.etag.ok_or("no ETag on object")?;
        // A matching If-Match commits.
        let hm: &[(&str, &str)] = &[("content-type", "application/json"), ("if-match", &etag)];
        stored(&c.send("PUT", "/act/conf-cas/1", hm, Some(br#"{"v":"2"}"#))?)?;
        // The now-stale validator is refused, and the refused write left state.
        status(&c.send("PUT", "/act/conf-cas/1", hm, Some(br#"{"v":"3"}"#))?, 412)?;
        let after = c.send("GET", "/act/conf-cas/1", &[], None)?;
        status(&after, 200).and_then(|_| contains(&after.body, "\"v\":\"2\""))
    });
    r.run("OPT/ATOMICCOND-02", Optional("atomic-conditional"), |c| {
        let h = &[("content-type", "application/json"), ("if-match", "*")];
        status(&c.send("PUT", "/act/conf-cas/absent", h, Some(br#"{"v":"x"}"#))?, 412)
    });
    // The draft's create-only rule: on an `atomic-conditional` server the existence check and
    // the write of an `If-None-Match: *` PUT are one step, so of N concurrent create-only
    // writers to one absent resource at most one succeeds and the rest get 412. Each writer
    // opens its own connection after the barrier; writers sharing one keep-alive connection
    // would be sent one after another and never contend. Several rounds at fresh paths make a
    // lost race likely to show. A multiple-success failure is never a flake: it must not be
    // binned as one, whatever the load.
    r.run("OPT/ATOMICCOND-03", Optional("atomic-conditional"), |c| {
        const WRITERS: usize = 8;
        const ROUNDS: usize = 30;
        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let h: &[(&str, &str)] = &[("content-type", "application/json"), ("if-none-match", "*")];
        let mut busy: Option<String> = None;
        for round in 0..ROUNDS {
            let path = format!("/act/conf-cas/race-{}-{uniq}-{round}", std::process::id());
            let barrier = std::sync::Barrier::new(WRITERS);
            let codes: Vec<Result<u16, String>> = std::thread::scope(|s| {
                let handles: Vec<_> = (0..WRITERS)
                    .map(|i| {
                        let (barrier, path) = (&barrier, &path);
                        s.spawn(move || {
                            let own = c.fresh();
                            let body = format!(r#"{{"w":"w{i}"}}"#);
                            barrier.wait();
                            own.send("PUT", path, h, Some(body.as_bytes())).map(|r| r.status)
                        })
                    })
                    .collect();
                handles.into_iter().map(|j| j.join().unwrap_or_else(|_| Err("writer thread panicked".into()))).collect()
            });
            let mut winners = Vec::new();
            let mut refused = 0;
            let mut other = Vec::new();
            for (i, code) in codes.iter().enumerate() {
                match code {
                    Ok(s) if (200..300).contains(s) => winners.push(i),
                    Ok(412) => refused += 1,
                    Ok(s) => other.push(*s),
                    Err(e) => return Err(format!("round {round}: {e}")),
                }
            }
            // Two successes is the failure this check exists for, whatever else came back.
            if winners.len() > 1 {
                return Err(format!(
                    "round {round}: {WRITERS} racing create-only PUTs gave {} successes (writers {winners:?}), {refused} 412 and {other:?} otherwise; want exactly one success",
                    winners.len()
                ));
            }
            let throttled = other.iter().any(|s| *s == 429 || *s == 503);
            if throttled {
                // A harness that requires the feature must not let throttling hide a regression.
                if require_features().iter().any(|t| t == "atomic-conditional") {
                    return Err(format!("round {round}: the server answered {other:?} under {WRITERS} concurrent writers, and atomic-conditional is required"));
                }
                busy = Some(format!("the server answered {other:?} under {WRITERS} concurrent writers (round {round})"));
            } else if let Some(s) = other.first() {
                return Err(format!("round {round}: a racing create-only PUT answered {s}, want 2xx or 412"));
            }
            let read_back = || -> Result<(), String> {
                let [winner] = winners[..] else {
                    return Err(format!("round {round}: no create-only PUT succeeded on an absent object ({refused} 412)"));
                };
                // The stored value is the winner's, not a loser's overwrite.
                let got = c.send("GET", &path, &[], None)?;
                status(&got, 200)?;
                let v: serde_json::Value = serde_json::from_str(&got.body).map_err(|e| format!("round {round}: the stored object is not JSON ({e}): {}", got.body))?;
                let want = format!("w{winner}");
                if v.get("w").and_then(|w| w.as_str()) != Some(want.as_str()) {
                    return Err(format!("round {round}: writer {winner} won but the stored object is {}", got.body));
                }
                Ok(())
            };
            // A busy round still reads back and cleans up whatever was stored.
            let checked = if throttled && winners.is_empty() { Ok(()) } else { read_back() };
            let _ = c.send("DELETE", &path, &[], None);
            checked?;
        }
        match busy {
            Some(why) => Err(format!("{UNAVAILABLE}{why}")),
            None => Ok(()),
        }
    });

    // The draft lets a server decline async handling for the anonymous principal, so with no
    // token a non-202 answer (or a 202 without a Location) is the server declining, not a failure.
    let anon = r.anonymous;
    const ASYNC_DECLINED: &str =
        "no RESTACT_CONFORMANCE_TOKEN: the server declined Prefer: respond-async for the anonymous principal";
    if gate(r, "OPT/ASYNC-01", "async-operations") {
        r.run_cond("OPT/ASYNC-01", |c| {
            let r = c.send("POST", "/act/conf:run", &[("prefer", "respond-async")], Some(b"echo a"))?;
            if anon && r.status != 202 {
                return Ok(Some(ASYNC_DECLINED.into()));
            }
            status(&r, 202)?;
            if r.location.is_some() {
                Ok(None)
            } else {
                Err("202 without a Location header".into())
            }
        });
    }
    if gate(r, "OPT/ASYNC-02", "async-operations") {
        r.run_cond("OPT/ASYNC-02", |c| {
            let r = c.send("POST", "/act/conf:run", &[("prefer", "respond-async")], Some(b"echo polled"))?;
            if anon && r.location.is_none() {
                return Ok(Some(ASYNC_DECLINED.into()));
            }
            let loc = r.location.ok_or("no Location to poll")?;
            // Generous window: a process-isolation worker loads the store's verbs
            // per request (ADR-0019), so completion can take a few seconds.
            for _ in 0..150 {
                let op = c.send_ref("GET", &loc, "/act/conf:run", &[], None)?;
                if op.body.contains("\"done\":true") {
                    return contains(&op.body, "polled").map(|_| None);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err("operation did not complete within 15s".into())
        });
    }
    if gate(r, "OPT/ASYNC-03", "async-operations") {
        r.run_cond("OPT/ASYNC-03", |c| {
            let r = c.send("POST", "/act/conf:run", &[("prefer", "respond-async")], Some(b"loop"))?;
            if anon && r.location.is_none() {
                return Ok(Some(ASYNC_DECLINED.into()));
            }
            let loc = r.location.ok_or("no Location to cancel")?;
            let del = c.send_ref("DELETE", &loc, "/act/conf:run", &[], None)?;
            status(&del, 200).map(|_| None)
        });
    }

    // Declared data properties (ADR-0020), gated on the feature token AND a
    // JavaScript counter fixture (source) that increments a `count` attribute.
    match fixture_opt("RESTACT_FIX_COUNTER") {
        None => {
            for id in ["OPT/DATAPROP-01", "OPT/DATAPROP-02", "OPT/DATAPROP-03", "OPT/PUTNULL-FINAL"] {
                r.skip(id, "no RESTACT_FIX_COUNTER JavaScript fixture / runtime");
            }
        }
        Some(counter) => {
            // shared: one `count` across all {id} instances.
            r.run("OPT/DATAPROP-01", Optional("data-properties"), |c| {
                // The shared `count` is stored per collection, so each run takes a new one.
                let base = format!("dp-shared-{}", run_uid());
                let route = format!("{base}/%7Bid%7D:bump");
                dp_deploy(c, &route, &counter)?;
                props_exposed(c, &route, &["PUT"])?;
                dp_props(c, &route, r#"[{"name":"count","scope":"shared"}]"#)?;
                let a = c.send("POST", &format!("/act/{base}/1:bump"), &[], None)?;
                status(&a, 200).and_then(|_| contains(&a.body, "\"count\":1"))?;
                let b = c.send("POST", &format!("/act/{base}/2:bump"), &[], None)?;
                status(&b, 200).and_then(|_| contains(&b.body, "\"count\":2"))
            });
            // final: a second write to a write-once property → 409 property-final.
            r.run("OPT/DATAPROP-02", Optional("data-properties"), |c| {
                dp_deploy(c, "dp-final/%7Bid%7D:bump", &counter)?;
                props_exposed(c, "dp-final/%7Bid%7D:bump", &["PUT"])?;
                dp_props(c, "dp-final/%7Bid%7D:bump", r#"[{"name":"count","final":true}]"#)?;
                let bump = format!("/act/dp-final/{}:bump", run_uid());
                status(&c.send("POST", &bump, &[], None)?, 200)?;
                let second = c.send("POST", &bump, &[], None)?;
                status(&second, 409).and_then(|_| contains(&second.body, "property-final"))
            });
            // A null for a set `final` property is refused 409 property-final (ADR-0127 D2), and the
            // property survives. Needs both features.
            if gate(r, "OPT/PUTNULL-FINAL", "data-properties") {
                r.run("OPT/PUTNULL-FINAL", Optional("put-null-removes"), |c| {
                    dp_deploy(c, "dp-nfinal/%7Bid%7D:bump", &counter)?;
                    props_exposed(c, "dp-nfinal/%7Bid%7D:bump", &["PUT"])?;
                    dp_props(c, "dp-nfinal/%7Bid%7D:bump", r#"[{"name":"count","final":true}]"#)?;
                    let obj = format!("/act/dp-nfinal/{}", run_uid());
                    status(&c.send("POST", &format!("{obj}:bump"), &[], None)?, 200)?;
                    let j = &[("content-type", "application/json")];
                    let rm = c.send("PUT", &obj, j, Some(br#"{"count":null}"#))?;
                    status(&rm, 409).and_then(|_| contains(&rm.body, "property-final"))?;
                    let got = c.send("GET", &obj, &[], None)?;
                    status(&got, 200).and_then(|_| contains(&got.body, "\"count\""))
                });
            }
            // acl: a write requiring a role the caller lacks → 403 forbidden, and
            // the refused write does not persist (count stays absent → still 0).
            r.run("OPT/DATAPROP-03", Optional("data-properties"), |c| {
                dp_deploy(c, "dp-acl/%7Bid%7D:bump", &counter)?;
                props_exposed(c, "dp-acl/%7Bid%7D:bump", &["PUT"])?;
                dp_props(c, "dp-acl/%7Bid%7D:bump", r#"[{"name":"count","acl":{"write":["role:editor"]}}]"#)?;
                let denied = c.send("POST", "/act/dp-acl/1:bump", &[], None)?;
                status(&denied, 403).and_then(|_| contains(&denied.body, "forbidden"))
            });
            // Data-plane GET applies per-property read ACL: a property the caller
            // may not read is absent from the representation (ADR-0023).
            r.run("OPT/DATAPLANE-04", Optional("data-properties"), |c| {
                dp_deploy(c, "dp-read/%7Bid%7D:bump", &counter)?;
                props_exposed(c, "dp-read/%7Bid%7D:bump", &["PUT"])?;
                dp_props(
                    c,
                    "dp-read/%7Bid%7D:bump",
                    r#"[{"name":"secret","acl":{"read":["sub:nobody"],"write":["public"]}}]"#,
                )?;
                let put = c.send(
                    "PUT",
                    "/act/dp-read/1",
                    &[("content-type", "application/json")],
                    Some(br#"{"secret":"hidden","shown":"ok"}"#),
                )?;
                stored(&put)?;
                let got = c.send("GET", "/act/dp-read/1", &[], None)?;
                status(&got, 200)?;
                contains(&got.body, "shown")?;
                // The read-denied property and its value must not appear.
                if got.body.contains("secret") || got.body.contains("hidden") {
                    return Err("read-denied property leaked in GET representation".to_string());
                }
                Ok(())
            });
        }
    }

    // The wire shape of a verb's `props`: GET serves an object whose `dataProperties` member is the array, and PUT accepts only that object (draft §Declared Data Properties).
    r.run("OPT/DATAPROP-SHAPE-01", Optional("data-properties"), |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let dep = c.send(
            "POST",
            "/act/modules?verb=dp-shape:op&kind=action",
            &[("content-type", "application/wasm")],
            Some(&demo),
        )?;
        deploy_replaced(&dep)?;
        props_exposed(c, "dp-shape:op", &["GET", "PUT"])?;
        dp_props(c, "dp-shape:op", r#"[{"name":"a"},{"name":"b","scope":"shared"}]"#)?;
        let got = c.send("GET", "/act/dp-shape:op/props", &[], None)?;
        status(&got, 200)?;
        let v: serde_json::Value = serde_json::from_str(&got.body).map_err(|e| e.to_string())?;
        let names: Vec<&str> = v["dataProperties"]
            .as_array()
            .ok_or_else(|| format!("props is not an object with a dataProperties array: {}", truncate(&got.body)))?
            .iter()
            .filter_map(|d| d["name"].as_str())
            .collect();
        if names != ["a", "b"] {
            return Err(format!("declared a and b, read back {names:?}"));
        }
        // The served body is itself an accepted body, and a PUT replaces every declaration.
        let h = &[("content-type", "application/json")];
        status(&c.send("PUT", "/act/dp-shape:op/props", h, Some(got.body.as_bytes()))?, 204)?;
        dp_props(c, "dp-shape:op", r#"[{"name":"c"}]"#)?;
        let after = c.send("GET", "/act/dp-shape:op/props", &[], None)?;
        let v: serde_json::Value = serde_json::from_str(&after.body).map_err(|e| e.to_string())?;
        if v["dataProperties"].as_array().map(|a| a.len()) != Some(1) || v["dataProperties"][0]["name"] != "c" {
            return Err(format!("a PUT did not replace every declaration: {}", truncate(&after.body)));
        }
        Ok(())
    });
    // A body that is not that object (a bare array, any other member at any of the three levels, a
    // missing or non-array `dataProperties`) is refused 400 invalid-input and changes nothing.
    r.run("OPT/DATAPROP-SHAPE-02", Optional("data-properties"), |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let dep = c.send(
            "POST",
            "/act/modules?verb=dp-shape2:op&kind=action",
            &[("content-type", "application/wasm")],
            Some(&demo),
        )?;
        deploy_replaced(&dep)?;
        props_exposed(c, "dp-shape2:op", &["GET", "PUT"])?;
        dp_props(c, "dp-shape2:op", r#"[{"name":"keep","scope":"shared"}]"#)?;
        let before = c.send("GET", "/act/dp-shape2:op/props", &[], None)?;
        status(&before, 200)?;
        let h = &[("content-type", "application/json")];
        // The draft names 400 for a body with another member; for a body that is not the object
        // at all (or lacks a usable `dataProperties`) any client-error refusal is accepted.
        for (body, exactly_400) in [
            (r#"[{"name":"z"}]"#, false),
            (r#"[]"#, false),
            (r#"{}"#, false),
            (r#"{"dataProperties":{"name":"z"}}"#, false),
            (r#"{"dataProperties":[{"name":"z"}],"extra":1}"#, true),
            (r#"{"dataProperties":[{"name":"z","extra":1}]}"#, true),
            (r#"{"dataProperties":[{"name":"z","acl":{"extra":[]}}]}"#, true),
        ] {
            let r = c.send("PUT", "/act/dp-shape2:op/props", h, Some(body.as_bytes()))?;
            let want: &[u16] = if exactly_400 { &[400] } else { &[400, 422] };
            if !want.contains(&r.status) {
                return Err(format!("{body}: expected {want:?}, got {}: {}", r.status, truncate(&r.body)));
            }
            contains(&r.body, "invalid-input").map_err(|e| format!("{body}: {e}"))?;
            let after = c.send("GET", "/act/dp-shape2:op/props", &[], None)?;
            if after.body != before.body {
                return Err(format!("{body}: a refused PUT changed the declarations: {}", truncate(&after.body)));
            }
        }
        Ok(())
    });

    // Property-value inheritance (ADR-0031): an `inherit` property's `default` is
    // read on a CHILD object that has stored no value of its own (inherited from
    // the prototype via the ancestor walk), and a stored value shadows it. Uses a
    // collection carrier (`dp-default:carry`) so `dp-default/<id>` inherits it.
    // Gated on the `property-inheritance` feature.
    r.run("OPT/PROPDEF-01", Optional("property-inheritance"), |c| {
        props_exposed(c, "dp-default:carry", &["PUT"])?;
        dp_props(
            c,
            "dp-default:carry",
            r#"[{"name":"hue","default":"amber","inherit":true,"acl":{"read":["public"],"write":["public"]}},
                {"name":"own","default":"x","inherit":false,"acl":{"read":["public"],"write":["public"]}}]"#,
        )?;
        let h = [("content-type", "application/json")];
        // A child with its OWN unrelated data and no `hue` or `own` stored.
        let child = format!("/act/dp-default/{}", run_uid());
        stored(&c.send("PUT", &child, &h, Some(br#"{"x":"1"}"#))?)?;
        let got = c.send("GET", &child, &[], None)?;
        status(&got, 200)?;
        let v: serde_json::Value = serde_json::from_str(&got.body).map_err(|e| e.to_string())?;
        if v["hue"] != "amber" {
            return Err(format!("expected inherited default hue=amber: {}", got.body));
        }
        if v.get("own").is_some() {
            return Err(format!("a non-inherit property with no stored value must read as absent: {}", got.body));
        }
        // A stored value shadows the default.
        stored(&c.send("PUT", &child, &h, Some(br#"{"hue":"violet"}"#))?)?;
        let got2 = c.send("GET", &child, &[], None)?;
        status(&got2, 200)?;
        let v2: serde_json::Value = serde_json::from_str(&got2.body).map_err(|e| e.to_string())?;
        if v2["hue"] != "violet" {
            return Err(format!("override did not shadow the default: {}", got2.body));
        }
        Ok(())
    });

    // An object that holds none of its own data yields no inherited value and no declared
    // default: the data plane answers 404 and a verb's bound `get` reads absent; the verb's own
    // buffered write makes it exist, so the bound `get` then inherits (read-your-writes).
    if r.features.contains("source-languages") && r.features.contains("object-data-access") {
        r.run("OPT/PROPDEF-03", Optional("property-inheritance"), |c| {
            let props = r#"[{"name":"hue","default":"amber","inherit":true,"acl":{"read":["public"],"write":["public"]}}]"#;
            dp_deploy(c, "dp-absent:carry", br#"function invoke(i){ return "carrier"; }"#)?;
            props_exposed(c, "dp-absent:carry", &["PUT"])?;
            dp_props(c, "dp-absent:carry", props)?;
            dp_deploy(c, "dp-absent/%7Bid%7D:read", br#"function invoke(i){ var v = obj.get("hue"); return v === null || v === undefined ? "none" : "got:" + v; }"#)?;
            dp_props(c, "dp-absent/%7Bid%7D:read", props)?;
            dp_deploy(c, "dp-absent/%7Bid%7D:write", br#"function invoke(i){ obj.set("wnote", "1"); return "got:" + obj.get("hue"); }"#)?;
            dp_props(c, "dp-absent/%7Bid%7D:write", r#"[{"name":"wnote"}]"#)?;
            let h = [("content-type", "application/json")];
            // Control: an object with its own data inherits the default, so the verb below is
            // capable of reading it.
            stored(&c.send("PUT", "/act/dp-absent/1", &h, Some(br#"{"x":"1"}"#))?)?;
            let held = c.send("POST", "/act/dp-absent/1:read", &[], None)?;
            status(&held, 200).and_then(|_| contains(&held.body, "got:amber"))
                .map_err(|e| format!("control (existing object): {e}"))?;
            // Absent object: the data plane 404s and the bound get reads nothing.
            status(&c.send("GET", "/act/dp-absent/2", &[], None)?, 404)?;
            let absent = c.send("POST", "/act/dp-absent/2:read", &[], None)?;
            status(&absent, 200)?;
            contains(&absent.body, "none").map_err(|_| format!("an absent object's bound get must read absent: {}", truncate(&absent.body)))?;
            status(&c.send("GET", "/act/dp-absent/2", &[], None)?, 404)
                .map_err(|e| format!("the read must not create the object: {e}"))?;
            // Read-your-writes: the verb's own set makes the object exist for its bound get.
            let wrote = c.send("POST", &format!("/act/dp-absent/{}:write", run_uid()), &[], None)?;
            status(&wrote, 200)?;
            contains(&wrote.body, "got:amber").map_err(|_| format!("after its own set the bound get must inherit: {}", truncate(&wrote.body)))?;
            Ok(())
        });
    } else {
        r.skip("OPT/PROPDEF-03", "needs a JS source tier and object-data-access to author the probe");
    }

    // JavaScript scripting tier (ADR-0024): a source verb gets the runner's full
    // surface but is contained by the SAME per-verb gates as a wasm verb. Gated on
    // the `source-languages` feature (advertised only when a runtime is registered)
    // so these run on every JS-capable backend and skip cleanly elsewhere. Source
    // is uploaded inline, so no extra fixture is required.
    // Without `composition` a script is granted no `compose` at all, so there is no 403 to check.
    if gate(r, "OPT/JS-COMPOSE-DENY", "composition") {
        r.run("OPT/JS-COMPOSE-DENY", Optional("source-languages"), |c| {
            // compose is gated by allowed_calls: a target not declared via `calls=`
            // is denied (not-declared → 403), exactly as for a wasm verb.
            let src = br#"function invoke(i){ return compose("noexist:verb", i); }"#;
            let h = [("content-type", "text/javascript")];
            let dep = c.send(
                "POST",
                "/act/modules?verb=jsx-nc:go&kind=action&lang=text/javascript&wall_ms=30000",
                &h,
                Some(src),
            )?;
            deploy_replaced(&dep)?;
            let inv = c.send("POST", "/act/jsx-nc:go", &[], Some(b"x"))?;
            status(&inv, 403).and_then(|_| contains(&inv.body, "not-declared"))
        });
    }
    if gate(r, "OPT/JS-OBJECT-DENY", "object-data-access") {
        r.run("OPT/JS-OBJECT-DENY", Optional("source-languages"), |c| {
            // object data withheld at deploy (`object=deny`) → forbidden (403) at invoke.
            let src = br#"function invoke(i){ obj.set("k","v"); return "ok"; }"#;
            let h = [("content-type", "text/javascript")];
            let dep = c.send(
                "POST",
                "/act/modules?verb=jsx-no:go&kind=action&object=deny&lang=text/javascript&wall_ms=30000",
                &h,
                Some(src),
            )?;
            deploy_replaced(&dep)?;
            let inv = c.send("POST", "/act/jsx-no:go", &[], Some(b"x"))?;
            status(&inv, 403).and_then(|_| contains(&inv.body, "forbidden"))
        });
    }

    // The grant flags: `deny` is accepted for all five whether or not the server implements the
    // capability, and `allow` for one it does not implement is refused, so nothing is deployed.
    if disc.body.contains("text/javascript") {
        let f = r.features.clone();
        r.run("OPT/GRANT-FLAGS", Optional("source-languages"), move |c| {
            let src = br#"function invoke(i){ return "ok"; }"#;
            let h = [("content-type", "text/javascript")];
            let base = "kind=action&lang=text/javascript&wall_ms=30000";
            let all = c.send(
                "POST",
                &format!(
                    "/act/modules?verb=conf-gf:deny&{base}&compose=deny&object=deny&event=deny&llm=deny&webhook=deny"
                ),
                &h,
                Some(src),
            )?;
            deploy_replaced(&all).map_err(|e| format!("deny must be accepted for each of the five flags: {e}"))?;
            for (flag, token) in [("llm", "llm-connector"), ("webhook", "webhook-connector")] {
                if f.contains(token) {
                    continue;
                }
                let route = format!("conf-gf:{flag}");
                let refused =
                    c.send("POST", &format!("/act/modules?verb={route}&{base}&{flag}=allow"), &h, Some(src))?;
                status(&refused, 400)
                    .and_then(|_| contains(&refused.body, "invalid-input"))
                    .and_then(|_| contains(&refused.body, flag))
                    .map_err(|e| format!("{flag}=allow without {token} must be refused naming the parameter: {e}"))?;
                let absent = c.send("POST", &format!("/act/{route}"), &[], Some(b""))?;
                if absent.status != 404 {
                    return Err(format!(
                        "the refused deployment left a verb at {route} (invoke answered {})",
                        absent.status
                    ));
                }
            }
            Ok(())
        });
    } else {
        r.skip("OPT/GRANT-FLAGS", "needs a JavaScript source tier to author the probe verb");
    }

    // The read tier of the object capability: the tokens that imply `object-data-read` (reads) or
    // `object-data-access` (writes) are never advertised without it. A server advertising none of them skips.
    if READ_TIER_IMPLICATIONS.iter().any(|(t, _)| r.features.contains(*t)) {
        let f = r.features.clone();
        r.run("OBJ/READ-TIER-IMPLIED", Must, move |_| read_tier_implications(&f));
    } else {
        r.skip("OBJ/READ-TIER-IMPLIED", "the server advertises no object token that implies another");
    }
    // Gated on the read token, not on `object-data-access`: a read-only server runs this too. A server
    // that cannot write the store that holds object data refuses the seed below, which skips the check.
    if js_gate(r, disc.body.contains("text/javascript"), "OBJ/READ-TIER-GET", "object-data-read") {
        r.run("OBJ/READ-TIER-GET", Optional("object-data-read"), |c| {
            let route = "conf-rtier/%7Bid%7D:read";
            dp_deploy(c, route, br#"function invoke(i){ return "got:" + obj.get("hue"); }"#)?;
            props_exposed(c, route, &["PUT"])?;
            let decl = r#"{"dataProperties":[{"name":"hue","acl":{"read":["public"],"write":["public"]}}]}"#;
            let h = &[("content-type", "application/json")];
            let declared = c.send("PUT", &format!("/act/{route}/props"), h, Some(decl.as_bytes()))?;
            if declared.status != 204 {
                return Err(format!(
                    "{UNAVAILABLE}the server did not accept the probe's property declaration (answered {})",
                    declared.status
                ));
            }
            let seed = c.send("PUT", "/act/conf-rtier/1", h, Some(br#"{"hue":"teal"}"#))?;
            if ![200, 201, 204].contains(&seed.status) {
                return Err(format!(
                    "{UNAVAILABLE}the server did not store the probe object (PUT answered {})",
                    seed.status
                ));
            }
            let got = c.send("POST", "/act/conf-rtier/1:read", &[], None)?;
            status(&got, 200).and_then(|_| contains(&got.body, "got:teal"))?;
            // The verb may read, so its descriptor lists the object interface under either token.
            let d = c.send("GET", "/.well-known/restact", &[], None)?;
            let v: serde_json::Value = serde_json::from_str(&d.body).map_err(|e| e.to_string())?;
            let entry = v["verbs"]
                .as_array()
                .and_then(|a| a.iter().find(|e| e["route"].as_str().is_some_and(|r| r.starts_with("conf-rtier/"))))
                .ok_or("the deployed verb is missing from discovery")?;
            let ifaces = &entry["verb"]["capabilities"]["interfaces"];
            if ifaces.as_array().is_some_and(|a| a.iter().any(|i| i == "rest-act:plugin/object")) {
                Ok(())
            } else {
                Err(format!("the descriptor's interfaces lack rest-act:plugin/object: {ifaces}"))
            }
        });
    }
    // Only a server that advertises the read tier without the write tier can show this: a script's write is denied,
    // and a component importing the write functions is refused at upload.
    if !r.features.contains("object-data-read") || r.features.contains("object-data-access") {
        r.skip(
            "OBJ/READ-TIER-WRITE-REFUSED",
            "needs a server that advertises object-data-read without object-data-access",
        );
    } else {
        let script = disc.body.contains("text/javascript");
        let probe = read_tier_probe(&r.features, &disc.body);
        match &probe {
            Err(why) if !script => r.skip(
                "OBJ/READ-TIER-WRITE-REFUSED",
                &format!("needs a JavaScript source tier to attempt a write, and no component can be sent: {why}"),
            ),
            _ => r.run("OBJ/READ-TIER-WRITE-REFUSED", Optional("object-data-read"), |c| {
                let mut unchecked = Vec::new();
                if !script {
                    unchecked.push("the script write, which needs a JavaScript source tier".to_string());
                } else if !read_tier_script_write(c)? {
                    unchecked.push(
                        "the caught-error and unchanged-value probe, because the server refused its seed write"
                            .to_string(),
                    );
                }
                match &probe {
                    Ok(component) => read_tier_upload_refused(c, component)?,
                    Err(why) => unchecked.push(format!("the component upload refusal: {why}")),
                }
                Ok((!unchecked.is_empty()).then(|| Note(format!("not checked: {}", unchecked.join("; ")))))
            }),
        }
    }

    // `query` reads committed state while `get` sees the invocation's buffered write (draft §What a read
    // sees). A write to the bound object is buffered at every consistency level, so no level is gated on; the
    // checks assume a PUT is visible to the next request.
    if gate(r, "OPT/OBJQUERY-COMMITTED-01", "object-data-access")
        && js_gate(r, disc.body.contains("text/javascript"), "OPT/OBJQUERY-COMMITTED-01", "verb-object-query")
    {
        let coupled = advertised_binding(&disc.body) == "strict";
        let self_path = disc.body.contains("\"object-self-path\"");
        r.run("OPT/OBJQUERY-COMMITTED-01", Optional("verb-object-query"), |c| {
            let base = format!("confcommitq{}", run_uid());
            let src = br#"function invoke(i){ var p = JSON.parse(i).prefix; obj.set("k","new");
                var q = function(o){ o.prefix = p; o.limit = 50; return obj.query(o).objects; };
                return JSON.stringify({ all: q({orderBy:"k"}), old: q({predicate:{key:"k",value:"old"}}),
                    fresh: q({predicate:{key:"k",value:"new"}}), get: obj.get("k"),
                    at: typeof obj.path === "function" ? obj.getAt(obj.path(), "k") : null }); }"#;
            dp_deploy(c, &format!("{base}/%7Bid%7D:w"), src)?;
            let input = serde_json::json!({"prefix": format!("{base}/")}).to_string();
            let j = [("content-type", "application/json")];
            stored(&c.send("PUT", &format!("/act/{base}/1"), &j, Some(br#"{"k":"old"}"#))?)?;
            let read = |body: &str| -> Result<serde_json::Value, String> {
                serde_json::from_str(body).map_err(|e| format!("{e}: {}", truncate(body)))
            };
            let row = |page: &serde_json::Value, path: &str| -> Option<serde_json::Value> {
                page.as_array()?.iter().find(|o| o["path"] == path).cloned()
            };
            let committed = |id: &str| -> Result<(), String> {
                let got = c.send("GET", &format!("/act/{base}/{id}"), &[], None)?;
                status(&got, 200)?;
                match read(&got.body)?["k"] == "new" {
                    true => Ok(()),
                    false => Err(format!("control: the write to {id} must commit: {}", truncate(&got.body))),
                }
            };

            let got = c.send("POST", &format!("/act/{base}/1:w"), &[], Some(input.as_bytes()))?;
            status(&got, 200)?;
            let v = read(&got.body)?;
            let own = format!("{base}/1");
            if v["get"] != "new" {
                return Err(format!("obj.get must see the buffered write: {}", truncate(&got.body)));
            }
            if self_path && v["at"] != "new" {
                return Err(format!(
                    "obj.getAt of the bound path must see the buffered write: {}",
                    truncate(&got.body)
                ));
            }
            for page in ["all", "old"] {
                let r = row(&v[page], &own)
                    .ok_or_else(|| format!("`{page}` must hold the committed row: {}", truncate(&got.body)))?;
                if r["properties"]["k"] != "old" {
                    return Err(format!("`{page}` must carry the committed value: {}", truncate(&got.body)));
                }
            }
            if row(&v["all"], &own).is_some_and(|r| r["orderValue"] != "old") {
                return Err(format!("the row must order on the committed value: {}", truncate(&got.body)));
            }
            if row(&v["fresh"], &own).is_some() {
                return Err(format!("a predicate on the buffered value must not match: {}", truncate(&got.body)));
            }
            committed("1")?;

            // A create: the object holds nothing committed, so it has no row.
            let got = c.send("POST", &format!("/act/{base}/2:w"), &[], Some(input.as_bytes()))?;
            if coupled && got.status == 404 {
                return Ok(Note(
                    "create not checked: the coupled server refused a verb on an absent object".to_string(),
                ));
            }
            status(&got, 200)?;
            let v = read(&got.body)?;
            let absent = format!("{base}/2");
            if v["get"] != "new" {
                return Err(format!("obj.get must see the buffered create: {}", truncate(&got.body)));
            }
            // The other object committed `new` above, so `fresh` holds its row and not this one's.
            if row(&v["fresh"], &own).is_none() {
                return Err(format!("control: a committed row must match its predicate: {}", truncate(&got.body)));
            }
            if ["all", "old", "fresh"].iter().any(|p| row(&v[*p], &absent).is_some()) {
                return Err(format!("an object the write would create must have no row: {}", truncate(&got.body)));
            }
            committed("2")?;
            Ok(Note("checked an existing object and a create".to_string()))
        });
    }

    // `shape` and `shapeAt` read committed state (draft §What a read sees). `getBytes` after `setBytes`
    // is not checked here: no scripting tier binds `set-bytes` and no fixture does both in one invocation.
    if js_gate(r, disc.body.contains("text/javascript"), "OPT/OBJSHAPE-COMMITTED-01", "object-data-access") {
        r.run("OPT/OBJSHAPE-COMMITTED-01", Optional("object-data-access"), |c| {
            let base = format!("confcommits{}", run_uid());
            let src = br#"function invoke(i){ var p = JSON.parse(i).path; obj.set("fresh","v");
                return JSON.stringify({ own: obj.shape().properties, at: obj.shapeAt(p).properties, get: obj.get("fresh") }); }"#;
            dp_deploy(c, &format!("{base}/%7Bid%7D:w"), src)?;
            let path = format!("{base}/1");
            let j = [("content-type", "application/json")];
            stored(&c.send("PUT", &format!("/act/{path}"), &j, Some(br#"{"kept":"1"}"#))?)?;
            let input = serde_json::json!({ "path": path }).to_string();
            let got = c.send("POST", &format!("/act/{path}:w"), &[], Some(input.as_bytes()))?;
            status(&got, 200)?;
            let v: serde_json::Value = serde_json::from_str(&got.body).map_err(|e| format!("{e}: {}", truncate(&got.body)))?;
            if v["get"] != "v" {
                return Err(format!("obj.get must see the buffered write: {}", truncate(&got.body)));
            }
            for k in ["own", "at"] {
                let names = v[k].as_array().ok_or_else(|| format!("`{k}` must list properties: {}", truncate(&got.body)))?;
                if !names.iter().any(|n| n == "kept") || names.iter().any(|n| n == "fresh") {
                    return Err(format!("`{k}` must list committed properties only: {}", truncate(&got.body)));
                }
            }
            let after = c.send("GET", &format!("/act/{path}"), &[], None)?;
            status(&after, 200).and_then(|_| contains(&after.body, "fresh"))
        });
    }

    // Verb-tier removal (ADR-0127 D1): a bound `obj.remove` and a cross-object `obj.removeAt`,
    // authored in the JS tier. Gated on object-remove and the JS tier.
    if js_gate(r, disc.body.contains("text/javascript"), "OPT/OBJREMOVE-01", "object-remove") {
        r.run("OPT/OBJREMOVE-01", Optional("object-remove"), |c| {
            let src = br#"function invoke(i){ var w = i.split(" "); if (w[0] === "rm") { obj.remove(w[1]); return "ok"; } obj.removeAt(w[1], w[2]); return "ok"; }"#;
            dp_deploy(c, "confrm/%7Bid%7D:rm", src)?;
            let j = &[("content-type", "application/json")];
            stored(&c.send("PUT", "/act/confrm/1", j, Some(br#"{"a":"1","b":"2"}"#))?)?;
            status(&c.send("POST", "/act/confrm/1:rm", &[], Some(b"rm b"))?, 200)?;
            let got = c.send("GET", "/act/confrm/1", &[], None)?;
            status(&got, 200)?;
            let v: serde_json::Value = serde_json::from_str(&got.body).map_err(|e| e.to_string())?;
            if v.get("b").is_some() || v["a"] != "1" {
                return Err(format!("obj.remove(b) must remove b and keep a: {}", got.body));
            }
            // removeAt on another object.
            stored(&c.send("PUT", "/act/confrm/other", j, Some(br#"{"x":"1","y":"2"}"#))?)?;
            status(&c.send("POST", "/act/confrm/1:rm", &[], Some(b"at confrm/other x"))?, 200)?;
            let o = c.send("GET", "/act/confrm/other", &[], None)?;
            status(&o, 200)?;
            let ov: serde_json::Value = serde_json::from_str(&o.body).map_err(|e| e.to_string())?;
            if ov.get("x").is_some() || ov["y"] != "2" {
                return Err(format!("obj.removeAt(confrm/other, x) must remove x and keep y: {}", o.body));
            }
            // A missing property is a no-op, not an error.
            status(&c.send("POST", "/act/confrm/1:rm", &[], Some(b"rm nothere"))?, 200)?;
            // removeAt on an absent object is not-found.
            let uniq = std::process::id();
            let miss = c.send("POST", "/act/confrm/1:rm", &[], Some(format!("at confrm/absent-{uniq} x").as_bytes()))?;
            status(&miss, 404).and_then(|_| contains(&miss.body, "not-found"))?;
            // Removing the last member leaves an empty object, still readable.
            stored(&c.send("PUT", "/act/confrm/last", j, Some(br#"{"only":"1"}"#))?)?;
            status(&c.send("POST", "/act/confrm/last:rm", &[], Some(b"rm only"))?, 200)?;
            status(&c.send("GET", "/act/confrm/last", &[], None)?, 200)?;
            // A function (read-only kind) cannot remove: 403 forbidden-side-effect, nothing removed.
            let fpath = "/act/modules?verb=confrmfn/%7Bid%7D:rm&kind=function&lang=text/javascript&wall_ms=30000";
            deploy_replaced(&c.send("POST", fpath, &[("content-type", "text/javascript")], Some(src))?)?;
            stored(&c.send("PUT", "/act/confrmfn/1", j, Some(br#"{"a":"1","b":"2"}"#))?)?;
            let f = c.send_get_content("/act/confrmfn/1:rm", &[], b"rm b")?;
            status(&f, 403).and_then(|_| contains(&f.body, "forbidden-side-effect"))?;
            let keep = c.send("GET", "/act/confrmfn/1", &[], None)?;
            status(&keep, 200)?;
            let kv: serde_json::Value = serde_json::from_str(&keep.body).map_err(|e| e.to_string())?;
            if kv["b"] != "2" {
                return Err(format!("a function's refused remove must leave b: {}", keep.body));
            }
            Ok(())
        });
    }

    // Verb-side delete (feature object-delete): a bound obj.delete and a cross-object obj.deleteAt, authored in the JS
    // tier. A bound delete is held until the verb returns, so a verb that deletes and then throws leaves the object.
    // The catching source reports a host refusal as "caught:<code>"; the plain one lets it surface as the HTTP answer.
    let del_catch: &'static [u8] = br#"function hostCode(e){ var m=String((e&&e.message)||""); return m.indexOf("\u0001restact-host-error\u0001")===0 ? m.split("\u0001")[2] : null; } function invoke(i){ var w=i.split(" "); try { if (w[0]==="del") { obj.delete(); return "ok"; } if (w[0]==="delget") { obj.delete(); return obj.get("a") === undefined ? "absent" : "present"; } if (w[0]==="atget") { obj.deleteAt(w[1]); return obj.getAt(w[1],"a") === undefined ? "absent" : "present"; } if (w[0]!=="delfail") { obj.deleteAt(w[1]); return "ok"; } obj.delete(); } catch(e) { return "caught:" + hostCode(e); } throw new Error("after delete"); }"#;
    let del_plain: &'static [u8] = br#"function invoke(i){ var w=i.split(" "); if (w[0]==="del") { obj.delete(); return "ok"; } obj.deleteAt(w[1]); return "ok"; }"#;
    if js_gate(r, disc.body.contains("text/javascript"), "OPT/OBJDELETE-01", "object-delete") {
        r.run("OPT/OBJDELETE-01", Optional("object-delete"), |c| {
            dp_deploy(c, "confdel/%7Bid%7D:del", del_catch)?;
            let j = &[("content-type", "application/json")];
            stored(&c.send("PUT", "/act/confdel/1", j, Some(br#"{"a":"1"}"#))?)?;
            // A verb that deletes and then fails leaves the object.
            let failed = c.send("POST", "/act/confdel/1:del", &[], Some(b"delfail"))?;
            if failed.status < 400 {
                return Err(format!(
                    "a verb that threw after delete must fail: {} {}",
                    failed.status,
                    truncate(&failed.body)
                ));
            }
            status(&c.send("GET", "/act/confdel/1", &[], None)?, 200)
                .map_err(|e| format!("a delete the verb did not survive must not apply: {e}"))?;
            // The bound delete lands when the verb returns.
            status(&c.send("POST", "/act/confdel/1:del", &[], Some(b"del"))?, 200)?;
            status(&c.send("GET", "/act/confdel/1", &[], None)?, 404)
                .map_err(|e| format!("obj.delete() must remove the bound object: {e}"))?;
            // deleteAt on another object leaves the bound one.
            stored(&c.send("PUT", "/act/confdel/1", j, Some(br#"{"a":"1"}"#))?)?;
            stored(&c.send("PUT", "/act/confdel/other", j, Some(br#"{"x":"1"}"#))?)?;
            status(&c.send("POST", "/act/confdel/1:del", &[], Some(b"at confdel/other"))?, 200)?;
            status(&c.send("GET", "/act/confdel/other", &[], None)?, 404)
                .map_err(|e| format!("obj.deleteAt(path) must remove that object: {e}"))?;
            status(&c.send("GET", "/act/confdel/1", &[], None)?, 200)
                .map_err(|e| format!("obj.deleteAt of another object must leave the bound one: {e}"))?;
            // The deleting invocation reads the deleted object back as absent.
            stored(&c.send("PUT", "/act/confdel/readback", j, Some(br#"{"a":"1"}"#))?)?;
            let back = c.send("POST", "/act/confdel/1:del", &[], Some(b"atget confdel/readback"))?;
            status(&back, 200)?;
            if back.body.trim().trim_matches('"') != "absent" {
                return Err(format!(
                    "obj.getAt after obj.deleteAt must read absent in the same invocation, got {}",
                    truncate(&back.body)
                ));
            }
            status(&c.send("GET", "/act/confdel/readback", &[], None)?, 404)
                .map_err(|e| format!("the deleted object must be gone for the data plane too: {e}"))
        });
        // A bound delete reads back as absent in the same invocation, and the data plane agrees once it returns.
        r.run("OPT/OBJDELETE-READ", Optional("object-delete"), |c| {
            dp_deploy(c, "confdelread/%7Bid%7D:del", del_catch)?;
            stored(&c.send(
                "PUT",
                "/act/confdelread/1",
                &[("content-type", "application/json")],
                Some(br#"{"a":"1"}"#),
            )?)?;
            let got = c.send("POST", "/act/confdelread/1:del", &[], Some(b"delget"))?;
            status(&got, 200)?;
            if got.body.trim().trim_matches('"') != "absent" {
                return Err(format!(
                    "obj.get after obj.delete() must read absent in the same invocation, got {}",
                    truncate(&got.body)
                ));
            }
            status(&c.send("GET", "/act/confdelread/1", &[], None)?, 404)
                .map_err(|e| format!("the bound delete must remove the object: {e}"))
        });
        // A caller that may read an object but not delete it is refused as the data plane refuses it, and nothing goes.
        r.run("OPT/OBJDELETE-AUTHORITY", Optional("object-delete"), |c| {
            dp_deploy(c, "confdelauth/%7Bid%7D:del", del_catch)?;
            let j = &[("content-type", "application/json")];
            let pol = br#"{"a":"1","$policy":{"read":["owner"],"write":["owner"],"delete":["role:conf-nobody"]}}"#;
            stored(&c.send("PUT", "/act/confdelauth/locked", j, Some(pol))?)?;
            stored(&c.send("PUT", "/act/confdelauth/host", j, Some(br#"{"h":"1"}"#))?)?;
            let direct = c.send("DELETE", "/act/confdelauth/locked", &[], None)?;
            status(&direct, 403).map_err(|e| format!("control, the data plane must refuse this delete: {e}"))?;
            let got = c.send("POST", "/act/confdelauth/host:del", &[], Some(b"at confdelauth/locked"))?;
            status(&got, 200).and_then(|_| contains(&got.body, "caught:forbidden"))?;
            status(&c.send("GET", "/act/confdelauth/locked", &[], None)?, 200)
                .map_err(|e| format!("a refused obj.deleteAt must leave the object: {e}"))
        });
        // An absent object is not-found, and so is a second delete of one that went.
        r.run("OPT/OBJDELETE-NOTFOUND", Optional("object-delete"), |c| {
            dp_deploy(c, "confdelnf/%7Bid%7D:del", del_catch)?;
            let j = &[("content-type", "application/json")];
            stored(&c.send("PUT", "/act/confdelnf/host", j, Some(br#"{"h":"1"}"#))?)?;
            stored(&c.send("PUT", "/act/confdelnf/gone", j, Some(br#"{"g":"1"}"#))?)?;
            let miss = format!("at confdelnf/absent-{}", run_uid());
            let a = c.send("POST", "/act/confdelnf/host:del", &[], Some(miss.as_bytes()))?;
            status(&a, 200).and_then(|_| contains(&a.body, "caught:not-found"))?;
            status(&c.send("POST", "/act/confdelnf/host:del", &[], Some(b"at confdelnf/gone"))?, 200)?;
            let again = c.send("POST", "/act/confdelnf/host:del", &[], Some(b"at confdelnf/gone"))?;
            status(&again, 200).and_then(|_| contains(&again.body, "caught:not-found"))
        });
        // A function verb cannot delete, bound or not, and nothing goes.
        r.run("OPT/OBJDELETE-FUNCTION", Optional("object-delete"), |c| {
            let fpath = "/act/modules?verb=confdelfn/%7Bid%7D:del&kind=function&lang=text/javascript&wall_ms=30000";
            deploy_replaced(&c.send("POST", fpath, &[("content-type", "text/javascript")], Some(del_plain))?)?;
            let j = &[("content-type", "application/json")];
            stored(&c.send("PUT", "/act/confdelfn/1", j, Some(br#"{"a":"1"}"#))?)?;
            stored(&c.send("PUT", "/act/confdelfn/2", j, Some(br#"{"a":"1"}"#))?)?;
            for body in ["del", "at confdelfn/2"] {
                let f = c.send_get_content("/act/confdelfn/1:del", &[], body.as_bytes())?;
                status(&f, 403).and_then(|_| contains(&f.body, "forbidden-side-effect"))?;
            }
            for o in ["1", "2"] {
                status(&c.send("GET", &format!("/act/confdelfn/{o}"), &[], None)?, 200)
                    .map_err(|e| format!("a function's refused delete must leave confdelfn/{o}: {e}"))?;
            }
            Ok(())
        });
        // Under a coupled binding mode an object that anchors a verb is not deleted by a verb (the data plane's DELETE
        // would cascade to the verb, which a verb must not do), and a record under a pattern is.
        if advertised_binding(&disc.body) == "strict" {
            r.run("OPT/OBJDELETE-STRICT", Optional("object-delete"), |c| {
                dp_deploy(c, "confdelstrict:del", del_catch)?;
                for body in ["del", "at confdelstrict"] {
                    let got = c.send("POST", "/act/confdelstrict:del", &[], Some(body.as_bytes()))?;
                    status(&got, 200).and_then(|_| contains(&got.body, "caught:object-binding"))?;
                    status(&c.send("GET", "/act/confdelstrict", &[], None)?, 200)
                        .map_err(|e| format!("a refused delete must leave the object ({body}): {e}"))?;
                    status(&c.send("GET", "/act/confdelstrict:del/meta", &[], None)?, 200)
                        .map_err(|e| format!("a refused delete must leave the verb ({body}): {e}"))?;
                }
                Ok(())
            });
            r.run("OPT/OBJDELETE-PATTERN", Optional("object-delete"), |c| {
                dp_deploy(c, "confdelpat/%7Bid%7D:del", del_catch)?;
                stored(&c.send(
                    "PUT",
                    "/act/confdelpat/42",
                    &[("content-type", "application/json")],
                    Some(br#"{"a":"1"}"#),
                )?)?;
                status(&c.send("POST", "/act/confdelpat/42:del", &[], Some(b"del"))?, 200)?;
                status(&c.send("GET", "/act/confdelpat/42", &[], None)?, 404)
                    .map_err(|e| format!("a record under a pattern anchor must be deleted: {e}"))?;
                status(&c.send("GET", "/act/confdelpat/%7Bid%7D:del/meta", &[], None)?, 200)
                    .map_err(|e| format!("deleting a record must leave the pattern verb: {e}"))
            });
        } else {
            for id in ["OPT/OBJDELETE-STRICT", "OPT/OBJDELETE-PATTERN"] {
                r.skip(id, "objectBinding is not strict");
            }
        }
    } else {
        // js_gate recorded OPT/OBJDELETE-01 only; the rest of the group is absent or skipped for the same reason.
        let off = skips_for_token(r.profile, "object-delete", &r.features);
        for id in [
            "OPT/OBJDELETE-READ",
            "OPT/OBJDELETE-AUTHORITY",
            "OPT/OBJDELETE-NOTFOUND",
            "OPT/OBJDELETE-FUNCTION",
            "OPT/OBJDELETE-STRICT",
            "OPT/OBJDELETE-PATTERN",
        ] {
            if off {
                r.absent(id, "object-delete");
            } else {
                r.skip(id, "needs a JavaScript source tier to author the probe verb");
            }
        }
    }

    // Verb-side removal of an object's bytes (feature object-binary-write): the properties and owner stay and the
    // object reads as JSON again; with no bytes it changes nothing.
    if gate(r, "OPT/OBJREMOVEBYTES-01", "binary-values")
        && js_gate(r, disc.body.contains("text/javascript"), "OPT/OBJREMOVEBYTES-01", "object-binary-write")
    {
        r.run("OPT/OBJREMOVEBYTES-01", Optional("object-binary-write"), |c| {
            let src = br#"function invoke(i){ var w=i.split(" "); if (w[0]==="set") { obj.set("keep","1"); return "ok"; } if (w[0]==="rmb") { obj.removeBytes(); return "ok"; } obj.removeBytesAt(w[1]); return "ok"; }"#;
            dp_deploy(c, "confrmb/%7Bid%7D:run", src)?;
            let put = c.send("PUT", "/act/confrmb/1", &[("content-type", "image/png")], Some(&[0x89, b'P', b'N', b'G', 0x00, 0xff]))?;
            stored(&put)?;
            status(&c.send("POST", "/act/confrmb/1:run", &[], Some(b"set"))?, 200)?;
            let before = c.send("GET", "/act/confrmb/1", &[], None)?;
            status(&before, 200)?;
            if !before.ctype.as_deref().is_some_and(|t| t.starts_with("image/png")) {
                return Err(format!("control: the object must serve its bytes first, got {:?}", before.ctype));
            }
            status(&c.send("POST", "/act/confrmb/1:run", &[], Some(b"rmb"))?, 200)?;
            let after = c.send("GET", "/act/confrmb/1", &[], None)?;
            status(&after, 200)?;
            if !after.ctype.as_deref().is_some_and(|t| t.starts_with("application/json")) {
                return Err(format!("with its bytes removed the object must read as JSON, got {:?}", after.ctype));
            }
            let v: serde_json::Value = serde_json::from_str(&after.body).map_err(|e| e.to_string())?;
            if v["keep"] != "1" {
                return Err(format!("removing the bytes must keep the properties: {}", after.body));
            }
            // With no bytes left the removal changes nothing: the ETag stays, for the bound and the path form alike.
            status(&c.send("POST", "/act/confrmb/1:run", &[], Some(b"rmb"))?, 200)?;
            status(&c.send("POST", "/act/confrmb/1:run", &[], Some(b"at confrmb/1"))?, 200)?;
            let again = c.send("GET", "/act/confrmb/1", &[], None)?;
            if again.etag != after.etag {
                return Err(format!("a removal with no bytes must not move the ETag: {:?} then {:?}", after.etag, again.etag));
            }
            // An absent object is not-found, since a removal never creates one.
            let miss = format!("at confrmb/absent-{}", run_uid());
            let nf = c.send("POST", "/act/confrmb/1:run", &[], Some(miss.as_bytes()))?;
            status(&nf, 404).and_then(|_| contains(&nf.body, "not-found"))
        });
    }

    // Lifecycle hooks + event subscriptions (ADR-0039). The hook fixtures are JS
    // source, so they need a JS runtime; gate the hook block on that, and each
    // check on the `lifecycle-hooks` feature so it skips cleanly on a host without
    // it. The SSE existence/ACL gate needs no fixture.
    let has_js = r.features.contains("source-languages");
    if has_js {
        // A deployed `onCreate` verb fires on a data-plane create and writes its
        // own object's data (registrant authority) — observable on a later GET.
        r.run("OPT/HOOK-ONCREATE", Optional("lifecycle-hooks"), |c| {
            let hook = br#"function invoke(i){ obj.set("hooked","yes"); return "ok"; }"#;
            dp_deploy(c, "confhook/%7Bid%7D:onCreate", hook)?;
            // `onCreate` needs an object that does not exist yet.
            let obj = format!("/act/confhook/{}", run_uid());
            let put = c.send("PUT", &obj, &[("content-type", "application/json")], Some(br#"{"x":"1"}"#))?;
            stored(&put)?;
            let got = c.send("GET", &obj, &[], None)?;
            status(&got, 200).and_then(|_| contains(&got.body, "hooked"))
        });
        // A hook that traps must NOT fail the triggering write (fire-and-observe):
        // the create still succeeds (201) and the object persists.
        r.run("OPT/HOOK-NO-FAIL-TRIGGER", Optional("lifecycle-hooks"), |c| {
            let hook = br#"function invoke(i){ throw new Error("boom"); }"#;
            dp_deploy(c, "confhookfail/%7Bid%7D:onCreate", hook)?;
            let obj = format!("/act/confhookfail/{}", run_uid());
            let put = c.send("PUT", &obj, &[("content-type", "application/json")], Some(br#"{"x":"1"}"#))?;
            stored(&put)?;
            // The primary write persisted despite the hook trap.
            status(&c.send("GET", &obj, &[], None)?, 200)
        });
        // A binary write fires the hooks as a JSON write does (restactd#1099, ADR-0157): onCreate for
        // the first write, onChange for the next. The hooks record on a log object outside their own
        // pattern, so the firing is observable on a GET.
        if gate(r, "OPT/HOOK-BINARY", "lifecycle-hooks") && gate(r, "OPT/HOOK-BINARY", "binary-values") {
            r.run("OPT/HOOK-BINARY", Optional("lifecycle-hooks"), |c| {
                let uid = run_uid();
                let log = format!("confhookbinlog/{uid}");
                for (hook, prop) in [("onCreate", "created"), ("onChange", "changed")] {
                    let src = format!(r#"function invoke(i){{ obj.setAt("{log}","{prop}",i); return "ok"; }}"#);
                    dp_deploy(c, &format!("confhookbin{uid}/%7Bid%7D:{hook}"), src.as_bytes())?;
                }
                let put = |bytes: &[u8]| -> Result<(), String> {
                    let r = c.send(
                        "PUT",
                        &format!("/act/confhookbin{uid}/1"),
                        &[("content-type", "image/png")],
                        Some(bytes),
                    )?;
                    if matches!(r.status, 200 | 201 | 204) {
                        Ok(())
                    } else {
                        Err(format!("binary PUT answered {}; body={}", r.status, truncate(&r.body)))
                    }
                };
                let saw = |prop: &str, event: &str| -> Result<bool, String> {
                    for _ in 0..50 {
                        let got = c.send("GET", &format!("/act/{log}"), &[], None)?;
                        if got.status == 200 {
                            let v: serde_json::Value = serde_json::from_str(&got.body).map_err(|e| e.to_string())?;
                            if v[prop].as_str().is_some_and(|s| s.contains(event)) {
                                return Ok(true);
                            }
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    Ok(false)
                };
                put(&[0x89, b'P', b'N', b'G', 0x00, 0xff])?;
                if !saw("created", "onCreate")? {
                    return Err("a binary create did not fire the onCreate hook".into());
                }
                put(&[0xde, 0xad, 0x00, 0xbe, 0xef, 0xff])?;
                if !saw("changed", "onChange")? {
                    return Err("a binary overwrite did not fire the onChange hook".into());
                }
                Ok(())
            });
        }
        // Guest event.publish via a source runner: a verb deployed with ?event=allow may
        // publish (200); the same source with ?event=deny, or with no event flag at all, is
        // forbidden at publish (403). Requires a runner that imports `event` (the reference
        // runners do).
        r.run("OPT/EVENT-PUBLISH", Optional("event-subscriptions"), |c| {
            let src = br#"function invoke(i){ publish("confpub/1","ping","{}"); return "ok"; }"#;
            let h = [("content-type", "text/javascript")];
            deploy_replaced(&c.send(
                "POST",
                "/act/modules?verb=confpub:go&kind=action&event=allow&lang=text/javascript&wall_ms=30000",
                &h,
                Some(src),
            )?)?;
            status(&c.send("POST", "/act/confpub:go", &[], Some(b""))?, 200)?;
            deploy_replaced(&c.send(
                "POST",
                "/act/modules?verb=confpubd:go&kind=action&event=deny&lang=text/javascript&wall_ms=30000",
                &h,
                Some(src),
            )?)?;
            let denied = c.send("POST", "/act/confpubd:go", &[], Some(b""))?;
            status(&denied, 403).and_then(|_| contains(&denied.body, "forbidden"))?;
            // An omitted flag withholds `event`, as `deny` does.
            deploy_replaced(&c.send(
                "POST",
                "/act/modules?verb=confpubo:go&kind=action&lang=text/javascript&wall_ms=30000",
                &h,
                Some(src),
            )?)?;
            let omitted = c.send("POST", "/act/confpubo:go", &[], Some(b""))?;
            status(&omitted, 403)
                .and_then(|_| contains(&omitted.body, "forbidden"))
                .map_err(|e| format!("a verb deployed with no event flag must be refused at publish: {e}"))
        });
    } else {
        // MOD-T10: the hook/publish fixtures are JS source. On a host without a
        // source runtime, RECORD a SKIP for each so they appear in the report rather
        // than silently vanishing (consistent with every other gated check).
        for id in ["OPT/HOOK-ONCREATE", "OPT/HOOK-NO-FAIL-TRIGGER", "OPT/HOOK-BINARY"] {
            r.skip(id, "no source runtime for the JS hook fixture");
        }
        r.skip("OPT/EVENT-PUBLISH", "no source runtime for the JS publish fixture");
    }
    // SSE subscription endpoint (ADR-0039): a GET with `Accept: text/event-stream`
    // on a topic the caller cannot read (here, an absent object) is 404 — the same
    // read-ACL/existence gate as the data-plane GET, returned before any stream
    // (so this is safe to assert with a non-streaming client). Live delivery +
    // Last-Event-ID replay are covered by the host test
    // `sse_delivers_replay_and_honors_last_event_id`, a case of `coupled_binding_ownership_cases` in `host/src/tests/http_tests.rs` (M18.4).
    r.run("OPT/EVENT-SSE-GATE", Optional("event-subscriptions"), |c| {
        let r = c.send("GET", "/act/conf-absent-topic/zzz", &[("accept", "text/event-stream")], None)?;
        status(&r, 404)
    });
    // Event integrity: reserved names, the name and payload rules, the `$publisher` stamp on the
    // stream and in subscription deliveries. Most probes are JS source, so they need that tier.
    event_integrity_checks(r, disc.body.contains("text/javascript"));
    leading_slash_checks(r, disc.body.contains("text/javascript"));
    mcp_tool_checks(r, disc.body.contains("text/javascript"));

    // Python scripting tier (ADR-0025): the same per-verb gates apply, identical
    // to JS. Gated on the finer `text/x-python` signal so they skip on a host with
    // only the JS runtime registered (where `source-languages` is still advertised).
    if has_py {
        if gate(r, "OPT/PY-COMPOSE-DENY", "composition") {
            r.run("OPT/PY-COMPOSE-DENY", Optional("source-languages"), |c| {
                let src = b"def invoke(i): return compose(\"noexist:verb\", i)";
                let h = [("content-type", "text/x-python")];
                let dep = c.send(
                    "POST",
                    "/act/modules?verb=pyx-nc:go&kind=action&lang=text/x-python&wall_ms=30000",
                    &h,
                    Some(src),
                )?;
                deploy_replaced(&dep)?;
                let inv = c.send("POST", "/act/pyx-nc:go", &[], Some(b"x"))?;
                status(&inv, 403).and_then(|_| contains(&inv.body, "not-declared"))
            });
        }
        if gate(r, "OPT/PY-OBJECT-DENY", "object-data-access") {
            r.run("OPT/PY-OBJECT-DENY", Optional("source-languages"), |c| {
                let src = b"def invoke(i):\n    obj.set(\"k\", \"v\")\n    return \"ok\"";
                let h = [("content-type", "text/x-python")];
                let dep = c.send(
                    "POST",
                    "/act/modules?verb=pyx-no:go&kind=action&object=deny&lang=text/x-python&wall_ms=30000",
                    &h,
                    Some(src),
                )?;
                deploy_replaced(&dep)?;
                let inv = c.send("POST", "/act/pyx-no:go", &[], Some(b"x"))?;
                status(&inv, 403).and_then(|_| contains(&inv.body, "forbidden"))
            });
        }
    } else {
        r.skip("OPT/PY-COMPOSE-DENY", "text/x-python not advertised");
        r.skip("OPT/PY-OBJECT-DENY", "text/x-python not advertised");
    }

    // Discovery shape + consistency level. Draft §Discovery, §Consistency.
    r.run("CORE/DISC-03", Must, |_c| {
        let v: serde_json::Value = serde_json::from_str(&disc.body).map_err(|e| e.to_string())?;
        let svc = v.get("service").ok_or("no service block")?;
        svc.get("version").ok_or("service.version missing")?;
        svc.get("defaultCapabilities").ok_or("service.defaultCapabilities missing")?;
        let verbs = v.get("verbs").and_then(|x| x.as_array()).ok_or("verbs[] missing")?;
        // An empty `verbs[]` is compliant (nothing deployed yet); every entry that exists is checked.
        for entry in verbs {
            entry.get("route").ok_or("verb entry without route")?;
            let desc = entry.get("verb");
            desc.and_then(|d| d.get("kind")).ok_or("verb descriptor without kind")?;
            desc.and_then(|d| d.get("name")).ok_or("verb descriptor without name")?;
        }
        Ok(())
    });
    r.run("CORE/CONS-01", Must, |_c| {
        let v: serde_json::Value = serde_json::from_str(&disc.body).map_err(|e| e.to_string())?;
        let level = v.get("service").and_then(|s| s.get("consistency")).and_then(|c| c.as_str()).unwrap_or("");
        match level {
            "eventual" | "conditional" | "atomic-invocation" | "transactional" => Ok(()),
            other => Err(format!("invalid consistency level '{other}'")),
        }
    });
    // Atomic-invocation observable contract (ADR-0013 / draft §Consistency):
    // when a server ADVERTISES `atomic-invocation` (or stronger), a trapping
    // invocation's multi-key write set must be discarded in full — no torn
    // partial commit. Keyed on the advertised LEVEL (a service property, not a
    // feature token); skipped on a `conditional`/`eventual` server. Needs a JS
    // tier to author the probe inline.
    {
        let level = serde_json::from_str::<serde_json::Value>(&disc.body)
            .ok()
            .and_then(|v| {
                v.get("service").and_then(|s| s.get("consistency")).and_then(|c| c.as_str()).map(String::from)
            })
            .unwrap_or_default();
        let atomic = matches!(level.as_str(), "atomic-invocation" | "transactional");
        let has_js_atomic = r.features.contains("source-languages");
        if atomic && has_js_atomic {
            r.run("CONS/ATOMIC-DISCARD", Must, |c| {
                // Objects from an earlier run would already hold the written values.
                let base = format!("constore-{}", run_uid());
                let js = r#"function invoke(i){ obj.set("a","1"); obj.setAt("BASE/2","b","2"); if(String(i)==="boom") throw new Error("x"); return "ok"; }"#
                    .replace("BASE", &base);
                let h = [("content-type", "text/javascript")];
                let deploy = format!("/act/modules?verb={base}:tx&kind=action&lang=text/javascript&wall_ms=30000");
                status(&c.send("POST", &deploy, &h, Some(js.as_bytes()))?, 201)?;
                let (own, other, tx) = (format!("/act/{base}"), format!("/act/{base}/2"), format!("/act/{base}:tx"));
                // The object may already exist (a coupled mode's anchor); the trap must leave it as it was.
                let before = c.send("GET", &own, &[], None)?;
                // A trap discards BOTH writes: neither object may change after.
                let r1 = c.send("POST", &tx, &[], Some(b"boom"))?;
                if r1.status == 200 {
                    return Err("a trapping invocation must not return 200".into());
                }
                let g0 = c.send("GET", &own, &[], None)?;
                // Bodies are compared only for a stored object: a problem body may carry a per-request id.
                let changed = g0.status != before.status || (g0.status == 200 && g0.body != before.body);
                if changed {
                    return Err(format!(
                        "the trap must discard the bound write; GET {base} answered {} {} before and {} {} after",
                        before.status, truncate(&before.body), g0.status, truncate(&g0.body)
                    ));
                }
                status(&c.send("GET", &other, &[], None)?, 404)?;
                // Success commits both.
                status(&c.send("POST", &tx, &[], Some(b"go"))?, 200)?;
                let g1 = c.send("GET", &own, &[], None)?;
                status(&g1, 200).and_then(|_| contains(&g1.body, "\"a\":\"1\""))?;
                let g2 = c.send("GET", &other, &[], None)?;
                status(&g2, 200).and_then(|_| contains(&g2.body, "\"b\":\"2\""))
            });
        } else if atomic {
            r.skip("CONS/ATOMIC-DISCARD", "needs a JS source tier to author the probe");
        } else {
            r.skip("CONS/ATOMIC-DISCARD", "server advertises a weaker level");
        }
    }
    // Object-binding mode advert. Draft §Object binding. The `object-binding` token names a
    // COUPLED mode (`strict`): a server in the coupled mode MUST advertise it, an
    // `implicit` server MUST NOT, and the advertised mode MUST be `implicit` or `strict`.
    // An absent `objectBinding` means `implicit` (the draft's default), so such a server runs the implicit checks.
    let binding_mode = advertised_binding(&disc.body);
    let binding_token = r.features.contains("object-binding");
    {
        let mode = binding_mode.clone();
        r.run("OPT/OBJBIND-01", Optional("object-binding"), move |_c| match mode.as_str() {
            "strict" => Ok(()),
            other => Err(format!("object-binding is advertised but objectBinding is '{other}', not the coupled mode")),
        });
    }
    {
        let mode = binding_mode.clone();
        r.run("OPT/OBJBIND-TOKEN", Must, move |_c| match (mode.as_str(), binding_token) {
            ("strict", true) | ("implicit", false) => Ok(()),
            ("strict", false) => {
                Err("objectBinding 'strict' is coupled but the object-binding token is not advertised".to_string())
            }
            ("implicit", true) => {
                Err("the object-binding token is advertised under objectBinding 'implicit'".to_string())
            }
            (other, _) => Err(format!("objectBinding '{other}' is not a binding mode (implicit or strict)")),
        });
    }
    // The deploy gate: under `strict` a verb on an absent object is refused 409 and creates nothing.
    {
        let mode = binding_mode.clone();
        r.run("OPT/OBJBIND-GATE", Optional("object-binding"), move |c| {
            let wc = fixture("RESTACT_FIX_WC")?;
            let ct = [("content-type", "application/wasm")];
            let dep = c.send("POST", "/act/modules?verb=objgate-absent:v&kind=function", &ct, Some(&wc))?;
            let obj = c.send("GET", "/act/objgate-absent", &[], None)?;
            match mode.as_str() {
                "strict" => status(&dep, 409).and_then(|_| status(&obj, 404)),
                other => Err(format!("unexpected coupled mode '{other}'")),
            }
        });
    }
    // A verb whose binding path BEGINS with a wildcard has no concrete ancestor: a coupled server
    // refuses it rather than treating it as exempt.
    r.run("OPT/OBJBIND-LEADING-WILDCARD", Optional("object-binding"), |c| {
        let wc = fixture("RESTACT_FIX_WC")?;
        let ct = [("content-type", "application/wasm")];
        let dep = c.send("POST", "/act/modules?verb=%7Bid%7D:objlead&kind=function", &ct, Some(&wc))?;
        if (400..500).contains(&dep.status) {
            Ok(())
        } else {
            Err(format!(
                "a leading-wildcard verb must be refused under a coupled mode, got {}; body={}",
                dep.status,
                truncate(&dep.body)
            ))
        }
    });
    // DELETE of an object removes the verbs bound to it and every definition whose binding path's
    // deepest concrete ancestor is that object (`objcas/{id}`), and leaves every other object's verbs alone.
    r.run("OPT/OBJBIND-CASCADE", Optional("object-binding"), |c| {
        let wc = fixture("RESTACT_FIX_WC")?;
        let ct = [("content-type", "application/wasm")];
        let j = [("content-type", "application/json")];
        for obj in ["objcas", "objcas2"] {
            stored(&c.send("PUT", &format!("/act/{obj}"), &j, Some(br#"{"k":"v"}"#))?)?;
        }
        deploy_replaced(&c.send("POST", "/act/modules?verb=objcas:v&kind=function", &ct, Some(&wc))?)?;
        deploy_replaced(&c.send("POST", "/act/modules?verb=objcas/%7Bid%7D:w&kind=function", &ct, Some(&wc))?)?;
        deploy_replaced(&c.send("POST", "/act/modules?verb=objcas2:v&kind=function", &ct, Some(&wc))?)?;
        let del = c.send("DELETE", "/act/objcas", &[], None)?;
        if !(200..300).contains(&del.status) {
            return Err(format!(
                "DELETE of an object the caller owns, with verbs the caller owns: {} {}",
                del.status,
                truncate(&del.body)
            ));
        }
        status(&c.send("GET", "/act/objcas", &[], None)?, 404)?;
        status(&c.send("GET", "/act/objcas:v/meta", &[], None)?, 404)
            .map_err(|e| format!("the verb bound exactly to the deleted object must be gone: {e}"))?;
        status(&c.send("GET", "/act/objcas/%7Bid%7D:w/meta", &[], None)?, 404)
            .map_err(|e| format!("a definition anchored at the deleted object must be gone: {e}"))?;
        status(&c.send("GET", "/act/objcas2:v/meta", &[], None)?, 200)
            .map_err(|e| format!("another object's verb is untouched: {e}"))
    });
    // A cascade never takes a verb that runs as its owner or has the invoker grant: the DELETE is refused
    // `409` listing those verbs, and removing each one first lets it through.
    if r.features.contains("runs-as-owner") && r.features.contains("code-management") {
        let invoker = r.features.contains("identity-invoker");
        r.run("OPT/OBJBIND-ELEVATED-DELETE", Optional("object-binding"), move |c| {
            let wc = fixture("RESTACT_FIX_WC")?;
            let ct = [("content-type", "application/wasm")];
            let j = [("content-type", "application/json")];
            stored(&c.send("PUT", "/act/objelev", &j, Some(br#"{"k":"v"}"#))?)?;
            let deploy = |query: &str| {
                deploy_replaced(&c.send("POST", &format!("/act/modules?kind=action&verb={query}"), &ct, Some(&wc))?)
            };
            deploy("objelev:plain")?;
            deploy("objelev:owned&runs_as=owner")?;
            let mut elevated = vec!["objelev:owned"];
            if invoker {
                deploy("objelev/%7Bid%7D:seen&invoker=1")?;
                elevated.insert(0, "objelev/{id}:seen");
            }
            let del = c.send("DELETE", "/act/objelev", &[], None)?;
            status(&del, 409)?;
            let problem: serde_json::Value =
                serde_json::from_str(&del.body).map_err(|e| format!("not a problem document: {e}"))?;
            if problem["restact_code"] != "object-binding" {
                return Err(format!("restact_code must be object-binding: {}", truncate(&del.body)));
            }
            // The draft fixes no order and lets a server bound the list, so any part of the set answers it.
            let listed = problem["restact_blocking_verbs"].as_array().filter(|a| !a.is_empty()).is_some_and(|a| {
                let mut left = elevated.clone();
                a.iter().all(|v| {
                    let at = v.as_str().and_then(|v| left.iter().position(|e| *e == v));
                    at.map(|i| left.swap_remove(i)).is_some()
                })
            });
            if !listed {
                return Err(format!("restact_blocking_verbs must list some of {elevated:?}: {}", truncate(&del.body)));
            }
            status(&c.send("GET", "/act/objelev", &[], None)?, 200)
                .map_err(|e| format!("the object survives the refusal: {e}"))?;
            let routes: Vec<String> = elevated.iter().map(|v| v.replace('{', "%7B").replace('}', "%7D")).collect();
            for v in routes.iter().map(String::as_str).chain(["objelev:plain"]) {
                status(&c.send("GET", &format!("/act/{v}/meta"), &[], None)?, 200)
                    .map_err(|e| format!("{v} survives the refusal: {e}"))?;
            }
            for v in &routes {
                status(&c.send("DELETE", &format!("/act/{v}/code"), &[], None)?, 204)?;
            }
            let del = c.send("DELETE", "/act/objelev", &[], None)?;
            status(&del, 204).map_err(|e| format!("with the listed verbs gone the object deletes: {e}"))?;
            status(&c.send("GET", "/act/objelev:plain/meta", &[], None)?, 404)
                .map_err(|e| format!("the ordinary verb goes with its object: {e}"))
        });
    } else {
        r.skip("OPT/OBJBIND-ELEVATED-DELETE", "runs-as-owner or code-management is not advertised");
    }
    refuse_cascade_check(r, &binding_mode);
    // Under `implicit` the object DELETE removes stored data only; a verb on it survives.
    {
        let mode = binding_mode.clone();
        if mode == "implicit" && r.features.contains("code-management") {
            r.run("OPT/OBJBIND-IMPLICIT-DELETE", Must, |c| {
                let wc = fixture("RESTACT_FIX_WC")?;
                let ct = [("content-type", "application/wasm")];
                stored(&c.send(
                    "PUT",
                    "/act/objimp",
                    &[("content-type", "application/json")],
                    Some(br#"{"k":"v"}"#),
                )?)?;
                deploy_replaced(&c.send("POST", "/act/modules?verb=objimp:v&kind=function", &ct, Some(&wc))?)?;
                let del = c.send("DELETE", "/act/objimp", &[], None)?;
                if !(200..300).contains(&del.status) {
                    return Err(format!("DELETE objimp: {}", del.status));
                }
                status(&c.send("GET", "/act/objimp", &[], None)?, 404)?;
                status(&c.send("GET", "/act/objimp:v/meta", &[], None)?, 200)
                    .map_err(|e| format!("under implicit the verb survives the object DELETE: {e}"))
            });
        } else {
            r.skip(
                "OPT/OBJBIND-IMPLICIT-DELETE",
                "objectBinding is not implicit, or code-management is not advertised",
            );
        }
    }

    // Accessor-verb dispatch (draft §Active Properties). Gated on the dispatch feature AND the
    // advertised `accessorDispatch` flag: a server that keeps stored representations by default
    // is exempt from the dispatch checks.
    let dispatches = serde_json::from_str::<serde_json::Value>(&disc.body)
        .ok()
        .and_then(|v| v.get("service").and_then(|s| s.get("accessorDispatch")).and_then(|f| f.as_bool()))
        .unwrap_or(false);
    let ct_wasm = [("content-type", "application/wasm")];
    if dispatches {
        r.run("OPT/ACCESSOR-GET", Optional("bare-path-accessor-dispatch"), |c| {
            let wc = fixture("RESTACT_FIX_WC")?;
            deploy_replaced(&c.send(
                "POST",
                "/act/modules?verb=cacc/%7Bid%7D:get&kind=function",
                &ct_wasm,
                Some(&wc),
            )?)?;
            let r = c.send("GET", "/act/cacc/1?input=alpha%20beta%20gamma", &[], None)?;
            status(&r, 200).and_then(|_| contains(&r.body, "3"))
        });
        r.run("OPT/ACCESSOR-CREATE", Optional("bare-path-accessor-dispatch"), |c| {
            let demo = fixture("RESTACT_FIX_DEMO")?;
            deploy_replaced(&c.send(
                "POST",
                "/act/modules?verb=cacc/%7Bid%7D:create&kind=action",
                &ct_wasm,
                Some(&demo),
            )?)?;
            let r = c.send("POST", "/act/cacc/1", &[], Some(b"echo created"))?;
            status(&r, 200).and_then(|_| contains(&r.body, "created"))
        });
        // No accessor for the method: the stored representation is served unchanged.
        r.run("OPT/ACCESSOR-FALLBACK", Optional("bare-path-accessor-dispatch"), |c| {
            let demo = fixture("RESTACT_FIX_DEMO")?;
            let j = [("content-type", "application/json")];
            stored(&c.send("PUT", "/act/cfb/1", &j, Some(br#"{"stored":"yes"}"#))?)?;
            deploy_replaced(&c.send(
                "POST",
                "/act/modules?verb=cfb/%7Bid%7D:create&kind=action",
                &ct_wasm,
                Some(&demo),
            )?)?;
            let r = c.send("GET", "/act/cfb/1", &[], None)?;
            status(&r, 200).and_then(|_| contains(&r.body, "\"stored\":\"yes\""))
        });
        r.run("OPT/ACCESSOR-LIST", Optional("set-list-accessors"), |c| {
            let wc = fixture("RESTACT_FIX_WC")?;
            deploy_replaced(&c.send(
                "POST",
                "/act/modules?verb=clst/%7Bid%7D:list&kind=function",
                &ct_wasm,
                Some(&wc),
            )?)?;
            let r = c.send("GET", "/act/clst/1?input=alpha%20beta%20gamma", &[], None)?;
            status(&r, 200).and_then(|_| contains(&r.body, "3"))
        });
        // PATCH falls back from `set` to `update`.
        r.run("OPT/ACCESSOR-PATCH-FALLTHROUGH", Optional("set-list-accessors"), |c| {
            let demo = fixture("RESTACT_FIX_DEMO")?;
            deploy_replaced(&c.send(
                "POST",
                "/act/modules?verb=cpat/%7Bid%7D:update&kind=action",
                &ct_wasm,
                Some(&demo),
            )?)?;
            let r = c.send("PATCH", "/act/cpat/1", &[], Some(b"echo patched"))?;
            status(&r, 200).and_then(|_| contains(&r.body, "patched"))
        });
    } else {
        for id in [
            "OPT/ACCESSOR-GET",
            "OPT/ACCESSOR-CREATE",
            "OPT/ACCESSOR-FALLBACK",
            "OPT/ACCESSOR-LIST",
            "OPT/ACCESSOR-PATCH-FALLTHROUGH",
        ] {
            r.skip(id, "the server does not advertise accessorDispatch");
        }
    }
    // A server that implements accessors MUST reject one deployed with an inconsistent kind.
    r.run("OPT/ACCESSOR-KIND", Optional("active-properties"), |c| {
        let wc = fixture("RESTACT_FIX_WC")?;
        let demo = fixture("RESTACT_FIX_DEMO")?;
        // Binding-aware: the object exists first, so a coupled server's 409 cannot stand in for the kind refusal.
        stored(&c.send("PUT", "/act/cacck", &[("content-type", "application/json")], Some(br#"{"k":"v"}"#))?)?;
        for (route, kind, bytes) in [
            ("cacck:get", "action", &demo),
            ("cacck:list", "action", &demo),
            ("cacck:create", "function", &wc),
            ("cacck:update", "function", &wc),
            ("cacck:set", "function", &wc),
            ("cacck:delete", "function", &wc),
        ] {
            let dep = c.send("POST", &format!("/act/modules?verb={route}&kind={kind}"), &ct_wasm, Some(bytes))?;
            if !(400..500).contains(&dep.status) {
                return Err(format!("accessor {route} deployed as {kind} must be rejected, got {}", dep.status));
            }
        }
        Ok(())
    });

    // Verb description (ADR-0102): a server MAY accept one; when its own discovery entry then carries
    // a description, it MUST be reflected verbatim and survive a code-only replacement. A server that
    // omits the key is exempt, never failed.
    r.run_cond("OPT/VERB-DESCRIPTION", |c| {
        let wc = fixture("RESTACT_FIX_WC")?;
        let ct = [("content-type", "application/wasm")];
        // Multibyte UTF-8, a literal `+`, an embedded newline, angle brackets and an ampersand.
        let sent = "Zählt Wörter \u{2014} 日本語\nsecond line: a+b <b>bold</b> & \"q\"";
        let path = format!("/act/modules?verb=confdesc:v&kind=function&description={}", form_enc(sent));
        deploy_replaced(&c.send("POST", &path, &ct, Some(&wc))?)?;
        let described = |c: &Client| -> Result<Option<String>, String> {
            let d = c.send("GET", "/.well-known/restact", &[], None)?;
            let v: serde_json::Value = serde_json::from_str(&d.body).map_err(|e| e.to_string())?;
            let entry = v
                .get("verbs")
                .and_then(|x| x.as_array())
                .and_then(|a| a.iter().find(|e| e.get("route").and_then(|r| r.as_str()) == Some("confdesc:v")))
                .ok_or("the deployed verb is missing from discovery")?;
            Ok(entry.get("verb").and_then(|d| d.get("description")).and_then(|d| d.as_str()).map(String::from))
        };
        match described(c)? {
            None => Ok(Some("the server omits verb descriptions".to_string())),
            Some(got) if got != sent => Err(format!("description not reflected verbatim: sent {sent:?}, got {got:?}")),
            Some(_) => {
                let put = c.send("PUT", "/act/confdesc:v/code", &ct, Some(&wc))?;
                if !(200..300).contains(&put.status) {
                    return Err(format!("PUT :code returned {}", put.status));
                }
                match described(c)? {
                    Some(after) if after == sent => Ok(None),
                    other => Err(format!("a code-only replacement must preserve the description, got {other:?}")),
                }
            }
        }
    });

    // Required features (draft, Deployment profile): `requires` names the feature tokens a verb
    // needs, reflected as `requiresFeatures` and omitted when none. An unadvertised token is 501
    // naming it, a malformed list is 400, and either deploys nothing. The advertised token used is
    // `verb-reference-deployment`, which this check's own gate guarantees.
    r.run("OPT/REQUIRES-01", Optional("verb-reference-deployment"), |c| {
        let wc = fixture("RESTACT_FIX_WC")?;
        let ct = [("content-type", "application/wasm")];
        let tok = "verb-reference-deployment";
        let declared = |c: &Client, route: &str| -> Result<Option<Vec<String>>, String> {
            let d = c.send("GET", "/.well-known/restact", &[], None)?;
            let v: serde_json::Value = serde_json::from_str(&d.body).map_err(|e| e.to_string())?;
            let entry = v
                .get("verbs")
                .and_then(|x| x.as_array())
                .and_then(|a| a.iter().find(|e| e.get("route").and_then(|r| r.as_str()) == Some(route)))
                .ok_or_else(|| format!("{route} is missing from discovery"))?;
            Ok(entry
                .get("verb")
                .and_then(|d| d.get("requiresFeatures"))
                .and_then(|a| a.as_array())
                .map(|a| a.iter().filter_map(|t| t.as_str().map(String::from)).collect()))
        };
        deploy_replaced(&c.send(
            "POST",
            &format!("/act/modules?verb=confreq:v&kind=function&requires={tok}"),
            &ct,
            Some(&wc),
        )?)
        .map_err(|e| format!("`requires` with an advertised token: {e}"))?;
        // A verb whose required features are all advertised must run, not be refused for them.
        let ran = c.send("GET", "/act/confreq:v", &[], None)?;
        if ran.status == 501 && ran.body.contains("unsupported-feature") {
            return Err(format!("a verb requiring only advertised features must run, got {}", ran.body));
        }
        if declared(c, "confreq:v")? != Some(vec![tok.to_string()]) {
            return Err(format!(
                "discovery must reflect requiresFeatures [{tok}], got {:?}",
                declared(c, "confreq:v")?
            ));
        }
        // `:meta` carries the same descriptor member where the server serves it.
        let meta = c.send("GET", "/act/confreq:v/meta", &[], None)?;
        if meta.status == 200 {
            let v: serde_json::Value = serde_json::from_str(&meta.body).map_err(|e| e.to_string())?;
            if v["verb"]["requiresFeatures"] != serde_json::json!([tok]) {
                return Err(format!(":meta must reflect requiresFeatures [{tok}], got {}", meta.body));
            }
        }
        let put = c.send("PUT", "/act/confreq:v/code", &ct, Some(&wc))?;
        if !(200..300).contains(&put.status) {
            return Err(format!("PUT :code returned {}", put.status));
        }
        if declared(c, "confreq:v")? != Some(vec![tok.to_string()]) {
            return Err("a code-only replacement must preserve requiresFeatures".into());
        }
        deploy_replaced(&c.send("POST", "/act/modules?verb=confreq:v&kind=function&requires=", &ct, Some(&wc))?)
            .map_err(|e| format!("an empty `requires` declares none: {e}"))?;
        if let Some(got) = declared(c, "confreq:v")? {
            return Err(format!("requiresFeatures must be omitted when none is declared, got {got:?}"));
        }
        let nope = "x-conformance-no-such-feature";
        let r501 = c.send(
            "POST",
            &format!("/act/modules?verb=confreq:no&kind=function&requires={tok},{nope}"),
            &ct,
            Some(&wc),
        )?;
        status(&r501, 501)
            .and_then(|_| contains(&r501.body, nope))
            .map_err(|e| format!("an unadvertised token: {e}"))?;
        status(&c.send("GET", "/act/confreq:no/meta", &[], None)?, 404)
            .map_err(|e| format!("a refused deploy must deploy nothing: {e}"))?;
        for bad in [format!("{tok},,{tok}"), format!(",{tok}"), "not%20a%20token".to_string()] {
            let r =
                c.send("POST", &format!("/act/modules?verb=confreq:bad&kind=function&requires={bad}"), &ct, Some(&wc))?;
            status(&r, 400)
                .and_then(|_| contains(&r.body, "invalid-input"))
                .map_err(|e| format!("requires={bad}: {e}"))?;
        }
        Ok(())
    });

    // Verb schemas (ADR-0137): declared `input_schema`/`output_schema` are reflected unchanged in
    // discovery, cleared (absent) by a deployment declaring none, and refused declarations change
    // nothing. `:meta`, `PUT :code` and rollback legs run only where those features are advertised.
    let code_mgmt = r.features.contains("code-management");
    let history = r.features.contains("verb-history");
    r.run("OPT/VERB-SCHEMAS-01", Optional("verb-schemas"), move |c| {
        let wc = fixture("RESTACT_FIX_WC")?;
        let ct = [("content-type", "application/wasm")];
        let ok2xx = |r: &Resp, what: &str| -> Result<(), String> {
            if (200..300).contains(&r.status) { Ok(()) } else { Err(format!("{what} returned {}", r.status)) }
        };
        let input: serde_json::Value = serde_json::json!({
            "type": "object",
            "properties": {"q": {"$ref": "#/$defs/S"}},
            "$defs": {"S": {"type": "string", "description": "Zählt Wörter \u{2014} a+b & c"}},
            "required": ["q"]
        });
        let output = serde_json::json!({"type": "string"});
        let path = format!(
            "/act/modules?verb=confschema:v&kind=function&input_schema={}&output_schema={}",
            form_enc(&input.to_string()),
            form_enc(&output.to_string())
        );
        deploy_replaced(&c.send("POST", &path, &ct, Some(&wc))?)?;
        let want = (Some(input.clone()), Some(output.clone()));
        let got = schema_decl(c, "confschema:v")?;
        if got != want {
            return Err(format!("discovery must reflect both schemas unchanged, got {got:?}"));
        }
        let mut not_run = None;
        if code_mgmt {
            let m = c.send("GET", "/act/confschema:v/meta", &[], None)?;
            status(&m, 200)?;
            let mv: serde_json::Value = serde_json::from_str(&m.body).map_err(|e| e.to_string())?;
            let d = mv.get("verb").unwrap_or(&mv);
            if d.get("inputSchema") != Some(&input) || d.get("outputSchema") != Some(&output) {
                return Err(format!(":meta must carry both schemas unchanged, got '{}'", truncate(&m.body)));
            }
            ok2xx(&c.send("PUT", "/act/confschema:v/code", &ct, Some(&wc))?, "PUT :code")?;
            let got = schema_decl(c, "confschema:v")?;
            if got != want {
                return Err(format!("a code-only replacement must preserve both schemas, got {got:?}"));
            }
            // Rollback restores code only (draft: a rollback preserves the declaration).
            if let Some(demo) = fixture_opt("RESTACT_FIX_DEMO") {
                not_run = rollback_missing(c, &[], "confschema:v", history)?;
                if not_run.is_none() {
                    ok2xx(&c.send("PUT", "/act/confschema:v/code", &ct, Some(&demo))?, "PUT :code (demo)")?;
                    let body = earlier_version(c, &[], "confschema:v")?.to_string();
                    // Only `verb-conditional-requests` promises a tag, and this leg does not judge it.
                    let head = c.send("GET", "/act/confschema:v/code", &[], None)?.etag;
                    let mut hr = vec![("content-type", "application/json")];
                    hr.extend(head.as_deref().map(|tag| ("if-match", tag)));
                    ok2xx(&c.send("POST", "/act/confschema:v/rollback", &hr, Some(body.as_bytes()))?, "rollback")?;
                    let got = schema_decl(c, "confschema:v")?;
                    if got != want {
                        return Err(format!("a rollback must preserve both schemas, got {got:?}"));
                    }
                }
            }
        }
        // A refused replacement deploys nothing: the existing declaration stays.
        let bad = format!(
            "/act/modules?verb=confschema:v&kind=function&input_schema={}&output_schema=5",
            form_enc(&input.to_string())
        );
        let resp = c.send("POST", &bad, &ct, Some(&wc))?;
        status(&resp, 400)?;
        let got = schema_decl(c, "confschema:v")?;
        if got != want {
            return Err(format!("a refused replacement must leave the schemas unchanged, got {got:?}"));
        }
        // Accept side: a boolean schema is a schema; an empty value declares none; a 2020-12 root
        // `$schema` with a `$ref` to the root is valid.
        let decl = |route: &str, v: &str| -> Result<Resp, String> {
            let p = format!("/act/modules?verb={route}&kind=function&input_schema={}", form_enc(v));
            c.send("POST", &p, &ct, Some(&wc))
        };
        ok2xx(&decl("confschema:b", "true")?, "input_schema=true")?;
        let got = schema_decl(c, "confschema:b")?;
        if got.0 != Some(serde_json::Value::Bool(true)) {
            return Err(format!("input_schema=true must be reflected as true, got {got:?}"));
        }
        ok2xx(&decl("confschema:e", "")?, "input_schema= (empty)")?;
        let got = schema_decl(c, "confschema:e")?;
        if got.0.is_some() {
            return Err(format!("an empty input_schema declares none, got {got:?}"));
        }
        let root = r##"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","properties":{"c":{"$ref":"#"}}}"##;
        ok2xx(&decl("confschema:r", root)?, "a 2020-12 root $schema with $ref #")?;
        // Accept-and-reflect: spellings the rules leave alone are deployed and reflected value-equal.
        let accepted = [
            r#"{"properties":{"$id":{"type":"string"}}}"#,
            r#"{"default":{"$ref":"https://example.com/x","$id":"urn:x"},"x-k":{"$ref":"https://example.com/y"}}"#,
            r#"{"default":{"$id":"urn:x"},"x-k":{"$ref":"https://example.com/y","$schema":"q"}}"#,
            r##"{"contentSchema":{"type":"string"},"properties":{"a":{"$ref":"#/contentSchema"}}}"##,
            // %7E1 decodes to ~1, which names "a/b"; unescaping first would look for "a~1b".
            r##"{"$defs":{"a/b":{}},"items":{"$ref":"#/$defs/a%7E1b"}}"##,
            r#"{"properties":{"definitions":{"type":"object"}}}"#,
            r#"{"properties":{"id":{"type":"string"}},"required":["id"]}"#,
            // dependentRequired's member names are property names, so one spelled like an identifier is data.
            r#"{"type":"object","properties":{"$id":{"type":"string"},"a":{}},"dependentRequired":{"$id":["a"]}}"#,
        ];
        for (i, v) in accepted.iter().enumerate() {
            let route = format!("confschemaok:v{i}");
            ok2xx(&decl(&route, v)?, &format!("accepted schema {v}"))?;
            let want_v: serde_json::Value = serde_json::from_str(v).map_err(|e| e.to_string())?;
            let got = schema_decl(c, &route)?;
            if got.0.as_ref() != Some(&want_v) {
                return Err(format!("{v}: discovery must reflect the schema unchanged, got {got:?}"));
            }
        }
        // A "+" the client leaves unencoded is a space, and a "%" that starts no escape stands for itself.
        let plus = format!("{}+{}", form_enc(r#"{"description":"a"#), form_enc(r#"b"}"#));
        let resp = c.send("POST", &format!("/act/modules?verb=confschemaok:plus&kind=function&input_schema={plus}"), &ct, Some(&wc))?;
        ok2xx(&resp, "an unencoded + in input_schema")?;
        let got = schema_decl(c, "confschemaok:plus")?;
        if got.0 != Some(serde_json::json!({"description": "a b"})) {
            return Err(format!("an unencoded + must be read as a space, got {got:?}"));
        }
        let pct = format!("{}%zz{}", form_enc(r#"{"description":"a"#), form_enc(r#"b"}"#));
        let resp = c.send("POST", &format!("/act/modules?verb=confschemaok:pct&kind=function&input_schema={pct}"), &ct, Some(&wc))?;
        ok2xx(&resp, "a malformed % escape in input_schema")?;
        let got = schema_decl(c, "confschemaok:pct")?;
        if got.0 != Some(serde_json::json!({"description": "a%zzb"})) {
            return Err(format!("a % that starts no escape must stand for itself, got {got:?}"));
        }
        // Re-declaring with nothing clears both: absent, not null and not {}.
        let resp = c.send("POST", "/act/modules?verb=confschema:v&kind=function", &ct, Some(&wc))?;
        ok2xx(&resp, "the clearing replacement")?;
        let got = schema_decl(c, "confschema:v")?;
        if got != (None, None) {
            return Err(format!("a deployment declaring none must clear both (absent, not null), got {got:?}"));
        }
        Ok(not_run.map(|why| Note(format!("rollback leg not run: {why}"))))
    });

    // The MUST refusals: a declaration that is not a JSON Schema object/boolean document, that
    // carries `$id` in a schema position, `$schema` below the root, an anchor/dynamic/vocabulary keyword, or
    // whose `$ref` is remote, a plain-name fragment, or does not resolve to a subschema is `400
    // invalid-input` and nothing is deployed.
    r.run("OPT/VERB-SCHEMAS-02", Optional("verb-schemas"), |c| {
        let wc = fixture("RESTACT_FIX_WC")?;
        let ct = [("content-type", "application/wasm")];
        let cases = [
            ("input_schema", "5"),
            ("input_schema", "null"),
            ("input_schema", "{"),
            ("input_schema", r##"{"$ref":"https://example.com/s.json"}"##),
            ("input_schema", r#"{"$id":"urn:x"}"#),
            ("input_schema", r#"{"properties":{"a":{"$id":"urn:x"}}}"#),
            ("input_schema", r##"{"$ref":"#/$defs/missing"}"##),
            ("input_schema", r##"{"properties":{"x":{"const":{"type":"string"}}},"$ref":"#/properties/x/const"}"##),
            ("input_schema", r##"{"x-k":{"type":"string"},"$ref":"#/x-k"}"##),
            ("input_schema", r##"{"$ref":"#a"}"##),
            ("input_schema", r#"{"$schema":"http://json-schema.org/draft-07/schema#"}"#),
            ("input_schema", r#"{"properties":{"a":{"$schema":"https://json-schema.org/draft/2020-12/schema"}}}"#),
            ("input_schema", r##"{"$anchor":"a"}"##),
            ("input_schema", r##"{"$dynamicAnchor":"a"}"##),
            ("input_schema", r##"{"$dynamicRef":"#a"}"##),
            ("input_schema", r#"{"$vocabulary":{}}"#),
            ("output_schema", "5"),
            // I-JSON: a repeated member name, an unpaired surrogate, a number outside binary64.
            ("input_schema", r#"{"type":"string","type":"number"}"#),
            ("input_schema", r#"{"description":"\ud800"}"#),
            ("input_schema", r#"{"maximum":1e400}"#),
            // An identifier inside the value of a member that is neither a schema keyword nor a
            // data keyword, at any depth, through objects and arrays.
            ("input_schema", r#"{"x-k":{"$id":"urn:x"}}"#),
            ("input_schema", r##"{"x-k":[{"a":{"$anchor":"a"}}]}"##),
            ("input_schema", r#"{"title":"t","x-k":{"b":{"$dynamicAnchor":"d"}}}"#),
            ("output_schema", r#"{"x-k":{"$id":"urn:x"}}"#),
            // contentSchema is a schema position; a non-schema value is refused wherever a $ref could reach it.
            ("input_schema", r#"{"contentSchema":{"$id":"urn:x"}}"#),
            ("input_schema", r##"{"items":5,"not":{"$ref":"#/items"}}"##),
            ("input_schema", r#"{"properties":5}"#),
            ("input_schema", r#"{"allOf":[]}"#),
            // A raw character the URI fragment grammar does not allow (written %20 or %C3%A9 instead).
            ("input_schema", r##"{"$defs":{"a b":{}},"items":{"$ref":"#/$defs/a b"}}"##),
            ("input_schema", r##"{"$defs":{"aé":{}},"items":{"$ref":"#/$defs/aé"}}"##),
            ("input_schema", r##"{"$defs":{"a\"b":{}},"items":{"$ref":"#/$defs/a\"b"}}"##),
            // An encoded slash is never a separator: refused anywhere in a $ref, in either case.
            ("input_schema", r##"{"$defs":{"a":{}},"$ref":"#%2F%24defs%2Fa"}"##),
            ("input_schema", r##"{"$defs":{"a":{"not":{}}},"items":{"$ref":"#/$defs/a%2Fnot"}}"##),
            ("input_schema", r##"{"$defs":{"a":{"not":{}}},"items":{"$ref":"#/$defs/a%2fnot"}}"##),
            // Keywords older drafts read as schemas or identifiers, and legacy definitions.
            ("input_schema", r##"{"definitions":{"X":{}},"items":{"$ref":"#/definitions/X"}}"##),
            ("input_schema", r#"{"definitions":{"X":{}}}"#),
            ("input_schema", r#"{"dependencies":{"a":["b"]}}"#),
            ("input_schema", r##"{"$recursiveRef":"#"}"##),
            ("input_schema", r#"{"$recursiveAnchor":true}"#),
            ("input_schema", r#"{"additionalItems":{}}"#),
            ("input_schema", r#"{"id":"urn:x"}"#),
            ("input_schema", r#"{"properties":{"a":{"definitions":{"X":{}}}}}"#),
            // dependentRequired holds an object whose member values are arrays of strings.
            ("input_schema", r#"{"dependentRequired":{"a":"b"}}"#),
            ("input_schema", r#"{"dependentRequired":{"$id":[1]}}"#),
            ("input_schema", r#"{"dependentRequired":{"a":[{"$id":"urn:x"}]}}"#),
            ("input_schema", r#"{"dependentRequired":["a"]}"#),
        ];
        // Every cell runs, so one red cell does not hide the others.
        let mut failures: Vec<String> = Vec::new();
        for (i, (k, v)) in cases.iter().enumerate() {
            let case = format!("{k}={v}");
            let route = format!("confschemabad:v{i}");
            let path = format!("/act/modules?verb={route}&kind=function&{k}={}", form_enc(v));
            let resp = c.send("POST", &path, &ct, Some(&wc))?;
            if let Err(e) = status(&resp, 400) {
                failures.push(format!("{case}: {}", e.split("; body=").next().unwrap_or(&e)));
                continue;
            }
            if problem_code(&resp) != "invalid-input" {
                failures.push(format!("{case}: expected restact_code invalid-input, got '{}'", truncate(&resp.body)));
            }
            if route_listed(c, &route)? {
                failures.push(format!("{case}: the refused route {route} must not be deployed"));
            }
        }
        // A repeated parameter is refused, names compared after decoding, so one hidden behind an
        // escape is the same parameter. No intermediary may read a different schema from the one deployed.
        let a = form_enc(r#"{"type":"string"}"#);
        let b = form_enc(r#"{"type":"number"}"#);
        let repeats = [
            format!("input_schema={a}&input_schema={b}"),
            format!("input_schema={a}&input_schema={a}"),
            format!("input_schema={a}&input%5Fschema={a}"),
            format!("input%5Fschema={a}&input_schema="),
            format!("output_schema={a}&output_schema={b}"),
            format!("output_schema={a}&%6Futput_schema={b}"),
        ];
        for (i, q) in repeats.iter().enumerate() {
            let route = format!("confschemarep:v{i}");
            let resp = c.send("POST", &format!("/act/modules?verb={route}&kind=function&{q}"), &ct, Some(&wc))?;
            if let Err(e) = status(&resp, 400) {
                failures.push(format!("repeat '{q}': {}", e.split("; body=").next().unwrap_or(&e)));
                continue;
            }
            if problem_code(&resp) != "invalid-input" {
                failures.push(format!("repeat '{q}': expected invalid-input, got '{}'", truncate(&resp.body)));
            }
            if route_listed(c, &route)? {
                failures.push(format!("repeat '{q}': the refused route {route} must not be deployed"));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(format!("{} cell(s) failed:\n  {}", failures.len(), failures.join("\n  ")))
        }
    });

    // The portable floor: a request target of 8000 bytes, a schema value of 4096 bytes as sent,
    // 32 levels, and numbers read as binary64 (reflected rounded, never refused).
    r.run("OPT/VERB-SCHEMAS-03", Optional("verb-schemas"), |c| {
        let wc = fixture("RESTACT_FIX_WC")?;
        let ct = [("content-type", "application/wasm")];
        // 31 nested objects plus the array in the innermost one make 32 levels.
        let nums = "[9007199254740993,-9223372036854775808,3.4028234663852886e38,1e300]";
        let build = |pad: usize| -> String {
            let mut s = format!(r#"{{"enum":{nums}}}"#);
            for _ in 1..31 {
                s = format!(r#"{{"not":{s}}}"#);
            }
            s.insert_str(1, &format!(r#""title":"{}","#, "a".repeat(pad)));
            s
        };
        let base_len = form_enc(&build(0)).len();
        if base_len > 4096 {
            return Err(format!("fixture error: the base schema encodes to {base_len} bytes"));
        }
        let input = build(4096 - base_len);
        if form_enc(&input).len() != 4096 {
            return Err(format!("fixture error: input_schema encodes to {} bytes, not 4096", form_enc(&input).len()));
        }
        let head = format!(
            "/act/modules?verb=confschemafloor:v&kind=function&input_schema={}&output_schema=",
            form_enc(&input)
        );
        let wrap = |pad: usize| format!(r#"{{"type":"string","title":"{}"}}"#, "a".repeat(pad));
        let fixed = head.len() + form_enc(&wrap(0)).len();
        if fixed > 8000 {
            return Err(format!("fixture error: the target is already {fixed} bytes"));
        }
        let output = wrap(8000 - fixed);
        let path = format!("{head}{}", form_enc(&output));
        if path.len() != 8000 {
            return Err(format!("fixture error: the request target is {} bytes, not 8000", path.len()));
        }
        let resp = c.send("POST", &path, &ct, Some(&wc))?;
        deploy_replaced(&resp).map_err(|e| format!("a deployment inside the floor must be accepted: {e}"))?;
        let got = schema_decl(c, "confschemafloor:v")?;
        let want_in: serde_json::Value = serde_json::from_str(&input).map_err(|e| e.to_string())?;
        let want_out: serde_json::Value = serde_json::from_str(&output).map_err(|e| e.to_string())?;
        // Equal when both are read as I-JSON does, every number a binary64.
        fn same(a: &serde_json::Value, b: &serde_json::Value) -> bool {
            use serde_json::Value::*;
            match (a, b) {
                (Number(x), Number(y)) => x.as_f64() == y.as_f64(),
                (Array(x), Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| same(p, q)),
                (Object(x), Object(y)) => {
                    x.len() == y.len() && x.iter().all(|(k, p)| y.get(k).is_some_and(|q| same(p, q)))
                }
                _ => a == b,
            }
        }
        let (Some(i), Some(o)) = (&got.0, &got.1) else {
            return Err(format!(
                "discovery must reflect both schemas, got input {} and output {}",
                got.0.is_some(),
                got.1.is_some()
            ));
        };
        if !same(i, &want_in) {
            return Err(format!(
                "input_schema must be reflected equal as binary64; reflected tail '{}'",
                truncate(&i.to_string().chars().rev().take(300).collect::<String>().chars().rev().collect::<String>())
            ));
        }
        if !same(o, &want_out) {
            return Err(format!(
                "output_schema must be reflected equal as binary64, got '{}'",
                truncate(&o.to_string())
            ));
        }
        Ok(())
    });

    // Per-property OPTIONS Allow sets. Draft §Discovery (OPTIONS) + §Verb properties.
    r.run("OPT/OPTS-01", Optional("code-management"), |c| {
        let r = c.send("OPTIONS", "/act/conf:wc/code", &[], None)?;
        let allow = r.allow.clone().unwrap_or_default();
        status(&r, 204).and_then(|_| contains(&allow, "PUT")).and_then(|_| contains(&allow, "DELETE"))
    });
    r.run("OPT/OPTS-02", Optional("code-management"), |c| {
        let r = c.send("OPTIONS", "/act/conf:wc/meta", &[], None)?;
        let allow = r.allow.clone().unwrap_or_default();
        status(&r, 204).and_then(|_| contains(&allow, "GET")).and_then(|_| {
            if allow.contains("PUT") {
                Err("meta is read-only but Allow lists PUT".into())
            } else {
                Ok(())
            }
        })
    });

    // Oversized upload is rejected (413). Draft §Limits / management plane.
    r.run("OPT/LIM-03", Optional("code-management"), |c| {
        let big = vec![0u8; 11 * 1024 * 1024];
        status(
            &c.send(
                "POST",
                "/act/modules?verb=conf:big&kind=action",
                &[("content-type", "application/wasm")],
                Some(&big),
            )?,
            413,
        )
    });

    // Code DELETE round-trip. Draft §Verb properties.
    r.run("OPT/CODE-04", Optional("code-management"), |c| {
        status(&c.send("DELETE", "/act/conf:tmp/code", &[], None)?, 204)?;
        status(&c.send("GET", "/act/conf:tmp/code", &[], None)?, 404)
    });

    // Verb resolution walks up the path hierarchy; bound-verb {id} patterns;
    // unbound /:verb at the root. Draft §Verb Resolution.
    r.run("CORE/RES-01", Must, |c| {
        // `greet` is defined on `conf`; invoking it on a child resolves up.
        let r = c.send("POST", "/act/conf/child:greet", &[], Some(b"echo up"))?;
        status(&r, 200).and_then(|_| contains(&r.body, "up"))
    });
    r.run("CORE/RES-02", Must, |c| {
        // `conf/{id}:item` matches any concrete entity id.
        let r = c.send("GET", &qin("/act/conf/42:item", "one two"), &[], None)?;
        status(&r, 200).and_then(|_| contains(&r.body, "2"))
    });
    if ROOT_DEPLOY_REFUSED.load(std::sync::atomic::Ordering::Relaxed) {
        r.skip(
            "CORE/RES-03",
            "the server reserves service-root deploys to its operator and refused this credential's fixture deploy",
        );
    } else {
        r.run("CORE/RES-03", Must, |c| {
            // Unbound verb at the service root.
            let r = c.send("POST", "/act/:rootping", &[], Some(b"echo root"))?;
            status(&r, 200).and_then(|_| contains(&r.body, "root"))
        });
    }
    // Same-level precedence compares the patterns from the left: where one has a literal and the
    // other a wildcard, the literal wins, whichever was deployed first.
    r.run("CORE/RES-05", Must, |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let wc = fixture("RESTACT_FIX_WC")?;
        let wasm = &[("content-type", "application/wasm")];
        let left_wins = |c: &Client, name: &str, when: &str| -> Result<(), String> {
            for i in 0..3 {
                let body = format!("echo LEFT{i}");
                let r = c.send("GET", &qin(&format!("/act/conf/1/p:{name}"), &body), &[], None)?;
                status(&r, 200).map_err(|e| format!("{name} {when}: {e}"))?;
                contains(&r.body, &format!("LEFT{i}"))
                    .map_err(|e| format!("{name} {when}: the crossed pattern answered: {e}"))?;
            }
            Ok(())
        };
        // Both deploy orders resolve to the leftmost-literal definition.
        left_wins(c, "crossa", "(leftmost deployed first)")?;
        left_wins(c, "crossb", "(leftmost deployed second)")?;
        // And a redeploy of either side does not change the winner.
        for (name, route_q, bytes) in [
            ("crossa", "conf/%7Bid%7D/p:crossa", &wc),
            ("crossa", "conf/1/%7Bid%7D:crossa", &demo),
            ("crossb", "conf/1/%7Bid%7D:crossb", &demo),
            ("crossb", "conf/%7Bid%7D/p:crossb", &wc),
        ] {
            let q = format!("/act/modules?verb={route_q}&kind=function");
            deploy_replaced(&c.send("POST", &q, wasm, Some(bytes))?)?;
            left_wins(c, name, &format!("(after redeploying {route_q})"))?;
        }
        // Each pattern still answers where only it matches.
        let r = c.send("GET", &qin("/act/conf/2/p:crossa", "one two three"), &[], None)?;
        status(&r, 200).and_then(|_| contains(&r.body, "3"))
    });
    r.run("CORE/RES-04", Must, |c| {
        // Most-specific match: a literal entity definition (`conf/7:item`, demo
        // `echo`) overrides the same-depth `{id}` wildcard (`conf/{id}:item`,
        // word-count) for that one concrete id — on EVERY call and independent of
        // deploy/storage order (ADR-0029). Before the fix this resolved
        // order-dependently in-process and FLAPPED between the two definitions
        // under process isolation. Vary the input each call so a response cache
        // can't mask a wrong resolution; the literal must echo the token back
        // (word-count would instead return a digit count).
        for i in 0..6 {
            let body = format!("echo OVR{i}");
            let r = c.send("GET", &qin("/act/conf/7:item", &body), &[], None)?;
            status(&r, 200)?;
            contains(&r.body, &format!("OVR{i}"))?;
        }
        // A non-overridden id still resolves the wildcard (word-count of 3 → "3").
        let w = c.send("GET", &qin("/act/conf/8:item", "one two three"), &[], None)?;
        status(&w, 200).and_then(|_| contains(&w.body, "3"))
    });

    // Wall-clock timeout → 504 (completing the limit triad with 429/507).
    // Draft §Limits.
    r.run("CORE/LIM-04", Must, |c| {
        let r = c.send("POST", "/act/conf:slow", &[], Some(b"loop"))?;
        status(&r, 504).and_then(|_| contains(&r.body, "timeout"))
    });

    // A script engine that runs out of heap is the verb exceeding its memory limit: 507, not a script
    // error. The draft names the memory limit but not a script heap, so this is a SHOULD. The
    // verb's `mem_mb` bounds a server that has no separate script heap, so the probe cannot hang.
    if disc.body.contains("text/javascript") {
        r.run("CORE/LIM-05", Should, |c| {
            // Typed arrays reach the heap limit in few instructions, so the CPU budget can't trip first.
            let src = br#"function invoke(i){ var keep = []; for (var k = 0; k < 512; k++) { keep.push(new Uint8Array(1048576).fill(1)); } return String(keep.length); }"#;
            let hs = [("content-type", "text/javascript")];
            deploy_replaced(
                &c.send("POST", "/act/modules?verb=conflim5:heap&kind=action&lang=text/javascript&wall_ms=30000&mem_mb=16", &hs, Some(src))?,
            )?;
            let r = c.send("POST", "/act/conflim5:heap", &[], Some(b"x"))?;
            status(&r, 507).and_then(|_| contains(&r.body, "memory-limit"))
        });
    } else {
        r.skip("CORE/LIM-05", "needs a JS source tier to author the probe verb");
    }

    // Composition depth bound → 508 (distinct from the cycle path). Draft
    // §Composition rule 4.
    r.run("OPT/COMP-05", Optional("composition"), |c| {
        let mut cmd = String::from("echo deep");
        for i in (1..=8).rev() {
            cmd = format!("call conf:c{i} {cmd}");
        }
        let r = c.send("POST", "/act/conf:c0", &[], Some(cmd.as_bytes()))?;
        status(&r, 508).and_then(|_| contains(&r.body, "composition-cycle"))
    });
    r.run("OPT/COMP-06", Optional("composition"), |c| {
        // Exceed the per-invocation fan-out bound (rule 4).
        let r = c.send("POST", "/act/conf:fan", &[], Some(b"fanout conf:other 40"))?;
        status(&r, 508).and_then(|_| contains(&r.body, "composition-cycle"))
    });

    // Verb policy property: read the MOO profile, replace it, observe the change.
    // Draft §Verb properties, §Authorization.
    r.run("OPT/POL-01", Optional("code-management"), |c| {
        let r = c.send("GET", "/act/conf:wc/policy", &[], None)?;
        status(&r, 200).and_then(|_| contains(&r.body, "\"execute\""))
    });
    r.run("OPT/POL-02", Optional("code-management"), |c| {
        let body = br#"{"execute":"owner"}"#;
        policy_written(&c.send("PUT", "/act/conf:wc/policy", &[("content-type", "application/json")], Some(body))?)?;
        let r = c.send("GET", "/act/conf:wc/policy", &[], None)?;
        contains(&r.body, "\"execute\":\"owner\"")
    });

    // Discovery descriptors use the defined kind/binding vocabulary. Draft §Discovery.
    r.run("CORE/DISC-04", Must, |_c| {
        let v: serde_json::Value = serde_json::from_str(&disc.body).map_err(|e| e.to_string())?;
        let verbs = v.get("verbs").and_then(|x| x.as_array()).ok_or("verbs[] missing")?;
        for entry in verbs {
            let d = entry.get("verb").ok_or("entry without verb descriptor")?;
            let kind = d.get("kind").and_then(|k| k.as_str()).unwrap_or("");
            if kind != "function" && kind != "action" {
                return Err(format!("invalid kind '{kind}'"));
            }
            if let Some(b) = d.get("binding").and_then(|b| b.as_str()) {
                if !matches!(b, "entity" | "collection" | "unbound") {
                    return Err(format!("invalid binding '{b}'"));
                }
            }
        }
        Ok(())
    });

    // Schedules + verb subscriptions as registered resources (ADR-0045). The
    // registration CRUD + validation surface is asserted here; live timer firing
    // is interval-floor-bound (too slow for conformance) and covered by the
    // host's own schedule-test.sh — but a SUBSCRIPTION firing has no floor, so
    // it is observed end-to-end via a data-plane auto-published event.
    // Both items author their target verb inline, so a server with no source
    // tier cannot be probed at all. An unbuildable fixture says nothing about the
    // server's registration conformance, so it is a SKIP, not a failure (the same
    // idiom as COMPOSE/PATTERN-RAO and CONS/ATOMIC-DISCARD).
    // `source-languages` is advertised for either script tier; the targets here are JavaScript.
    let has_js_for_regs = r.features.contains("source-languages") && disc.body.contains("text/javascript");
    if has_js_for_regs {
        r.run("REG/SCHEDULE-CRUD", Level::Optional("schedules"), |c| {
            let js = br#"function invoke(i){ return "tick"; }"#;
            let h = [("content-type", "text/javascript")];
            deploy_replaced(&c.send(
                "POST",
                "/act/modules?verb=conftick:run&kind=action&lang=text/javascript&wall_ms=30000",
                &h,
                Some(js),
            )?)?;
            let f = br#"function invoke(i){ return "f"; }"#;
            deploy_replaced(&c.send(
                "POST",
                "/act/modules?verb=conftick:ro&kind=function&lang=text/javascript&wall_ms=30000",
                &h,
                Some(f),
            )?)?;
            let hj = [("content-type", "application/json")];
            reaped(c, |reap| {
                // A create that should be refused is removed too if the server accepts it.
                let create = |body: &[u8]| -> Result<Resp, String> {
                    let r = c.send("POST", "/act/schedules", &hj, Some(body))?;
                    reap.add_own_registration("schedules", &r);
                    Ok(r)
                };
                // Validation: unresolvable + function targets are refused.
                status(&create(br#"{"target":"no:such","intervalSeconds":3600}"#)?, 400)?;
                status(&create(br#"{"target":"conftick:ro","intervalSeconds":3600}"#)?, 400)?;
                // Register / read / list / delete.
                let reg = create(br#"{"target":"conftick:run","intervalSeconds":3600}"#)?;
                status(&reg, 201)?;
                let v: serde_json::Value = serde_json::from_str(&reg.body).map_err(|e| format!("JSON: {e}"))?;
                let id = v["id"].as_str().ok_or("registration must return an id")?.to_string();
                let item = c.send("GET", &format!("/act/schedules/{id}"), &[], None)?;
                status(&item, 200).and_then(|_| contains(&item.body, "conftick:run"))?;
                let list = c.send("GET", "/act/schedules", &[], None)?;
                status(&list, 200).and_then(|_| contains(&list.body, &id))?;
                status(&c.send("DELETE", &format!("/act/schedules/{id}"), &[], None)?, 204)?;
                status(&c.send("GET", &format!("/act/schedules/{id}"), &[], None)?, 404)
            })
        });
        r.run("REG/SUBSCRIPTION-FIRES", Level::Optional("verb-subscriptions"), |c| {
            // A target from an earlier run already holds `fired`.
            let uid = run_uid();
            let (base, topic) = (format!("confsub-{uid}"), format!("confsubobj-{uid}/1"));
            // Target: records the firing observably in its bound object's data.
            let js = br#"function invoke(i){ obj.set("fired", "yes"); return "ok"; }"#;
            let h = [("content-type", "text/javascript")];
            let deploy = format!("/act/modules?verb={base}:onev&kind=action&lang=text/javascript&wall_ms=30000");
            status(&c.send("POST", &deploy, &h, Some(js))?, 201)?;
            let hj = [("content-type", "application/json")];
            // ADR-0110: a subscription binds an EXISTING, readable topic, so
            // the topic object is created first and the firing is its next
            // write (an `onChange`), not its creation.
            let obj = format!("/act/{topic}");
            stored(&c.send("PUT", &obj, &hj, Some(br#"{"x":"0"}"#))?)?;
            let body = format!(r#"{{"topic":"{topic}","target":"{base}:onev"}}"#);
            let reg = c.send("POST", "/act/subscriptions", &hj, Some(body.as_bytes()))?;
            let reap = Reap::new();
            reap.add_own_registration("subscriptions", &reg);
            let res = (|| -> Result<(), String> {
                status(&reg, 201)?;
                // A data-plane write auto-publishes onChange on its topic → the
                // subscription fires → the target's write becomes visible. Delivery
                // is asynchronous (a worker spawn under process isolation), so poll
                // up to 30 s and exit on the first sighting; a delivery that never
                // arrives still fails.
                stored(&c.send("PUT", &obj, &hj, Some(br#"{"x":"1"}"#))?)?;
                for _ in 0..300 {
                    let g = c.send("GET", &format!("/act/{base}"), &[], None)?;
                    if g.body.contains("\"fired\":\"yes\"") {
                        return Ok(());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                Err("the subscription did not fire within 30s of the published event".into())
            })();
            reap.reap(c);
            res
        });
    } else {
        let why = "needs a JS source tier to author the target";
        r.skip("REG/SCHEDULE-CRUD", why);
        r.skip("REG/SUBSCRIPTION-FIRES", why);
    }

    // Strict registration bodies, immutable registrations and firing outcomes
    // (draft §Registration resources, §Firing outcomes). Each check is gated
    // on the token whose contract it exercises, so it skips on a server without it. All of them
    // author their target inline, so a server with no source tier skips (as above).
    let has_object_access = r.features.contains("object-data-access");
    let has_schedules = r.features.contains("schedules");
    if has_js_for_regs {
        r.run("REG/SCHEDULE-STRICT", Level::Optional("schedules"), |c| {
            let js = br#"function invoke(i){ return "tick"; }"#;
            let h = [("content-type", "text/javascript")];
            deploy_replaced(&c.send(
                "POST",
                "/act/modules?verb=confstrict:run&kind=action&lang=text/javascript&wall_ms=30000",
                &h,
                Some(js),
            )?)?;
            let hj = [("content-type", "application/json")];
            reaped(c, |reap| {
                let create = |body: &[u8]| -> Result<Resp, String> {
                    let r = c.send("POST", "/act/schedules", &hj, Some(body))?;
                    reap.add_own_registration("schedules", &r);
                    Ok(r)
                };
                for bad in [
                    &br#"{"target":"confstrict:run","intervalSeconds":3600,"bogus":1}"#[..],
                    br#"{"target":"confstrict:run","intervalSeconds":3600,"createdAt":1}"#,
                    br#"{"target":"confstrict:run","intervalSeconds":"3600"}"#,
                    br#"{"target":"confstrict:run","intervalSeconds":null}"#,
                    br#"{"target":"confstrict:run"}"#,
                    br#"{"target":"confstrict:run","intervalSeconds":3600.0}"#,
                    br#"[1]"#,
                ] {
                    let r = create(bad)?;
                    status(&r, 400)?;
                    contains(&r.body, "invalid-input")?;
                }
                let reg = create(br#"{"target":"confstrict:run","intervalSeconds":3600}"#)?;
                status(&reg, 201)?;
                let v: serde_json::Value = serde_json::from_str(&reg.body).map_err(|e| format!("JSON: {e}"))?;
                let id = v["id"].as_str().ok_or("registration must return an id")?.to_string();
                if v.get("lastFiredAt").is_some() {
                    return Err("a schedule that has not fired must not carry lastFiredAt".into());
                }
                for m in ["PUT", "PATCH"] {
                    let r = c.send(m, &format!("/act/schedules/{id}"), &hj, Some(br#"{"intervalSeconds":10}"#))?;
                    status(&r, 405)?;
                    contains(&r.body, "method-not-allowed")?;
                    if !allow_names_get_delete_only(r.allow.as_deref()) {
                        return Err(format!(
                            "{m} on an item must answer an Allow naming GET and DELETE and not PUT or PATCH, got {:?}",
                            r.allow
                        ));
                    }
                }
                status(&c.send("DELETE", &format!("/act/schedules/{id}"), &[], None)?, 204)
            })
        });
        r.run("REG/OUTCOMES", Level::Optional("registration-outcomes"), move |c| {
            // The token is also advertised with subscriptions alone; observing a firing needs a schedule.
            if !has_schedules {
                return Err(format!("{UNAVAILABLE}observing a firing here needs schedules"));
            }
            // A target that fails: the registration records `lastOutcome: error` with a closed code.
            let js = br#"function invoke(i){ throw new Error("conf-secret-text"); }"#;
            let h = [("content-type", "text/javascript")];
            deploy_replaced(&c.send(
                "POST",
                "/act/modules?verb=confoutc:run&kind=action&lang=text/javascript&wall_ms=30000",
                &h,
                Some(js),
            )?)?;
            reaped(c, |reap| {
                let (_, reg) = shortest_schedule(c, reap, "confoutc:run")?;
                let v: serde_json::Value = serde_json::from_str(&reg.body).map_err(|e| format!("JSON: {e}"))?;
                if v.get("lastOutcome").is_some() || v.get("lastError").is_some() {
                    return Err("nothing is recorded before the first firing".into());
                }
                let id = v["id"].as_str().ok_or("registration must return an id")?.to_string();
                let mut got = None;
                for _ in 0..600 {
                    let item = c.send("GET", &format!("/act/schedules/{id}"), &[], None)?;
                    if item.status == 200 {
                        let v: serde_json::Value =
                            serde_json::from_str(&item.body).map_err(|e| format!("JSON: {e}"))?;
                        if v.get("lastOutcome").is_some() {
                            got = Some((v, item.body));
                            break;
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                let (v, raw) = got.ok_or("no lastOutcome within 60s of a firing")?;
                if v["lastOutcome"] != "error" || !v["lastError"]["code"].is_string() || !v["lastError"]["at"].is_u64()
                {
                    return Err(format!("a failed firing records lastOutcome error and lastError {{code, at}}: {raw}"));
                }
                if raw.contains("conf-secret-text") {
                    return Err("the target's error text must never be returned".into());
                }
                Ok(())
            })
        });
    } else {
        let why = "needs a JS source tier to author the target";
        r.skip("REG/SCHEDULE-STRICT", why);
        r.skip("REG/OUTCOMES", why);
    }
    if has_js_for_regs && has_data_plane {
        r.run("REG/SUBSCRIPTION-STRICT", Level::Optional("verb-subscriptions"), subscription_strict);
    } else {
        r.skip("REG/SUBSCRIPTION-STRICT", "needs a JS source tier for the target and a data plane for the topic");
    }
    if has_js_for_regs && has_data_plane && has_object_access {
        let outcomes = r.features.contains("registration-outcomes");
        r.run("REG/SCHEDULE-DUE-AT", Level::Optional("schedules"), move |c| schedule_due_at(c, outcomes));
    } else {
        let why = "needs a JS source tier, a data plane and object-data-access for the target to record its input";
        r.skip("REG/SCHEDULE-DUE-AT", why);
    }

    // The draft's discovery MUSTs on identity (ADR-0173 D1, D7); discovery only, so it needs no tokens.
    {
        let f = r.features.clone();
        r.run("DISC/IDENTITY-CONSISTENCY", Level::Must, move |_| identity_consistency(&f));
    }

    // ADR-0110 / draft §Verb subscriptions: a server that advertises
    // `verb-subscriptions` MUST implement the read gate and MUST advertise
    // `verb-subscriptions-read-gate` alongside it.
    let advertises_read_gate = r.features.contains("verb-subscriptions-read-gate");
    r.run("DISC/VERB-SUB-READ-GATE", Level::Optional("verb-subscriptions"), move |_c| {
        if advertises_read_gate {
            Ok(())
        } else {
            Err("`verb-subscriptions` is advertised without `verb-subscriptions-read-gate`".into())
        }
    });

    // Operator clean-reset (ADR-0047). Potentially DESTRUCTIVE when the host
    // admits the anonymous caller (an open demo host with `public` configured),
    // so it runs after the fixture-dependent feature checks; the authorization
    // checks below deploy their own fixtures and survive a wipe. A gated host
    // answers 401/403 — also a pass: the endpoint exists, is advertised
    // honestly, and refuses correctly.
    r.run("OPT/ADMIN-RESET-01", Level::Optional("admin-reset"), |c| {
        let resp = c.send("POST", "/admin/reset", &[], None)?;
        if !matches!(resp.status, 200 | 401 | 403) {
            return Err(format!("expected 200/401/403, got {}", resp.status));
        }
        if resp.status == 200 {
            contains(&resp.body, "\"reset\":true")?;
        }
        // The host is alive afterwards and STILL advertises the feature — the
        // post-bootstrap invariant: a reset never un-configures features.
        let d = c.send("GET", "/.well-known/restact", &[], None)?;
        status(&d, 200).and_then(|_| contains(&d.body, "admin-reset"))
    });

    // Durable checkpoints (ADR-0048). Non-destructive (a snapshot only adds
    // files), but gated identically to reset: 200 with a snapshot name when the
    // caller matches, 401/403 when the gate refuses — all honest outcomes.
    r.run("OPT/ADMIN-CKPT-01", Level::Optional("admin-checkpoint"), |c| {
        let resp = c.send("POST", "/admin/checkpoint", &[], None)?;
        if !matches!(resp.status, 200 | 401 | 403) {
            return Err(format!("expected 200/401/403, got {}", resp.status));
        }
        if resp.status == 200 {
            contains(&resp.body, "\"checkpoint\":true")?;
            contains(&resp.body, "\"snapshot\":\"checkpoint-")?;
        }
        // Advertised honestly after the call, like reset.
        let d = c.send("GET", "/.well-known/restact", &[], None)?;
        status(&d, 200).and_then(|_| contains(&d.body, "admin-checkpoint"))
    });

    // Operations listing (ADR-0049): GET /operations returns the caller's own
    // operations envelope. With no async op started by this client the list may
    // be empty — the contract checked here is the route + envelope shape.
    r.run("OPT/OPS-LIST-01", Level::Optional("operations-listing"), |c| {
        let resp = c.send("GET", "/operations", &[], None)?;
        status(&resp, 200)?;
        contains(&resp.body, "\"operations\"")
    });

    // Discovery-advertised OpenAPI (ADR-0054): the server advertises `service.openapi`,
    // and the referenced document describes the live surface. Resolve the reference
    // against the base URL (a relative reference is sent as a path), fetch it, and
    // assert it parses with an `openapi` member + `info.x-restact`, and that every
    // verb route in discovery appears under `paths` (one path per deployed verb).
    let disc_body = disc.body.clone();
    r.run("OPT/OPENAPI-01", Level::Optional("openapi-document"), move |c| {
        let dv: serde_json::Value = serde_json::from_str(&disc_body).map_err(|e| format!("discovery JSON: {e}"))?;
        let loc = dv["service"]["openapi"].as_str().ok_or("service.openapi missing from discovery")?;
        let resp = c.send_ref("GET", loc, "/.well-known/restact", &[], None)?;
        status(&resp, 200)?;
        let doc: serde_json::Value = serde_json::from_str(&resp.body).map_err(|e| format!("openapi JSON: {e}"))?;
        if doc.get("openapi").and_then(|v| v.as_str()).is_none() {
            return Err("document has no `openapi` member".into());
        }
        if doc["info"].get("x-restact").is_none() {
            return Err("document has no `info.x-restact`".into());
        }
        let paths = doc.get("paths").and_then(|p| p.as_object()).ok_or("no `paths` object")?;
        if let Some(verbs) = dv["verbs"].as_array() {
            for entry in verbs {
                if let Some(route) = entry["route"].as_str() {
                    let key = openapi_path_key(route);
                    if !paths.contains_key(&key) {
                        return Err(format!("verb route {key} missing from openapi paths"));
                    }
                }
            }
        }
        Ok(())
    });

    owned_by_caller_checks(r, anon);

    vnd_checks(r, has_py, r.features.contains("source-languages"));
    guest_contract::checks(r, disc);
    draft_rule_checks(r);
    http_verb_checks(r, disc);

    // Authorization (runs-as-caller). Requires a server with auth + test tokens.
    // MOD-T9: filter EMPTY tokens (the harness exports `RESTACT_TOKEN_ALICE=""` when
    // openssl is unavailable to mint them) so the AUTHZ checks SKIP cleanly rather
    // than running with a `Bearer ` empty token and FAILing.
    let alice = std::env::var("RESTACT_TOKEN_ALICE").ok().filter(|s| !s.is_empty());
    let bob = std::env::var("RESTACT_TOKEN_BOB").ok().filter(|s| !s.is_empty());
    write_scope::checks(r, alice.clone(), bob.clone(), disc.body.contains("text/javascript"));
    failure_detail::checks(r, disc, alice.clone(), bob.clone());
    object_access_checks(r, alice.clone(), bob.clone());
    code_override_checks(r, alice.clone(), bob.clone());
    match (alice, bob) {
        (Some(a), Some(b)) => {
            authz_checks(r, &a, &b, has_py, disc.body.contains("text/javascript"), revocation_latency_secs(disc))
        }
        _ => {
            for id in [
                "AUTHZ/OWNER-01",
                "AUTHZ/ANON-401",
                "AUTHZ/OTHER-403",
                "AUTHZ/BADTOKEN-401",
                "AUTHZ/DATAPLANE-QUERY",
                "OPT/SECRETS-LISTS-CONNECTORS",
                "OPT/SECRETS-LISTS-VERIFIERS",
                "AUTHZ/MCP-BADTOKEN-401",
                "AUTHZ/MCP-ANON-TOOL-ERROR",
                "AUTHZ/OWNER-FIXED-OBJ",
                "AUTHZ/OWNER-FIXED-VERB",
                "AUTHZ/OWNER-CLIENT-SUBJECT",
                "AUTHZ/REDEPLOY-NONGRANTEE-403",
                "AUTHZ/REDEPLOY-GRANTEE",
                "OPT/VERB-OWNED-04",
                "AUTHZ/REDEPLOY-MANAGE-403",
                "AUTHZ/ROOT-SCOPE-DEFINE-403",
                "AUTHZ/ROOT-SCOPE-REPLACE-403",
                "AUTHZ/FRESHKEY-OTHER-403",
                "AUTHZ/FRESHKEY-WILDCARD-403",
                "AUTHZ/WRITE-AUTHORITY-OWNER-403",
                "AUTHZ/CASCADE-FAILCLOSED",
                "AUTHZ/CASCADE-PARITY",
                "AUTHZ/CASCADE-REFUSE-PARITY",
                "AUTHZ/ANCESTOR-CLAIM",
                "AUTHZ/ANCESTOR-CLAIM-VERB-FRAME",
                "AUTHZ/ANCHOR-DELETE",
                "OPT/PROPDEF-02",
                "OPT/ADMIN-REOWN-01",
                "OPT/ADMIN-REOWN-02",
                "OPT/HOOK-READ-GATE",
                "AUTHZ/VND-HIDDEN",
                "AUTHZ/VND-EXEC",
                "AUTHZ/VND-EXEC-COMPOSE",
                "DISCOVERY/FILTERED",
                "DISCOVERY/EXEC-ONLY",
                "DISCOVERY/BADTOKEN-401",
                "DISCOVERY/VARY",
                "DISCOVERY/HIDDEN-INVOKE-403",
                "OPENAPI/FILTERED",
                "DISCOVERY/READERS",
                "DISCOVERY/SUBTOKEN-EMPTY",
            ] {
                r.skip(id, "no auth tokens (set RESTACT_TOKEN_ALICE/BOB)");
            }
        }
    }
}

/// `hostCode`, as the authoring guide documents it, and a composer: composes the route in its input and
/// reports what happened, as `ok:<output>` or `caught:<hostCode>:<message text>`.
const VND_JS_COMPOSER: &str = r#"function hostCode(e){ var m=String((e&&e.message)||""); return m.indexOf("\u0001restact-host-error\u0001")===0 ? m.split("\u0001")[2] : null; } function invoke(i){ try { return "ok:" + compose(String(i), "p"); } catch(e) { return "caught:" + hostCode(e) + ":" + String(e.message).split("\u0001").pop(); } }"#;

const VND_PY_COMPOSER: &str = "def host_code(e):\n    m = str(e)\n    return m.split(\"\\u0001\")[2] if m.startswith(\"\\u0001restact-host-error\\u0001\") else None\n\ndef invoke(i):\n    try:\n        return \"ok:\" + str(compose(str(i), \"p\"))\n    except Exception as e:\n        return \"caught:\" + str(host_code(e)) + \":\" + str(e).split(\"\\u0001\")[-1]\n";

/// A JavaScript verb that throws the tagged error for `code`.
fn vnd_js_throw(code: &str, msg: &str) -> String {
    format!(r#"function invoke(i){{ throw new Error("\u0001restact-host-error\u0001{code}\u0001{msg}"); }}"#)
}

fn vnd_deploy(c: &Client, verb_q: &str, lang: &str, src: &[u8]) -> Result<(), String> {
    let h = [("content-type", lang)];
    deployed(
        verb_q,
        &c.send("POST", &format!("/act/modules?verb={verb_q}&exec=public&lang={lang}&wall_ms=30000"), &h, Some(src))?,
    )
}

/// Dot-segment targets. By default each is refused `400 invalid-input`. With `normalized`, the `served`
/// targets (over the deployed `conf:wc`) must answer what the clean path answers, or be refused the same way;
/// a server with no deployed probe SKIPs, since 404 against 404 proves nothing.
fn dot_segments(c: &Client, normalized: bool, raw: &[&str], served: &[&str]) -> Result<(), String> {
    if !normalized {
        for path in raw {
            let r = c.send("GET", path, &[], None)?;
            vnd_problem(&r, 400, "invalid-input").map_err(|e| format!("GET {path}: {e}"))?;
        }
        return Ok(());
    }
    let clean = c.send("GET", &qin("/act/conf:wc", "alpha beta gamma"), &[], None)?;
    if !(200..300).contains(&clean.status) {
        return Err(format!(
            "{UNAVAILABLE}the deployed probe /act/conf:wc answered {}, so a normalized path cannot be compared",
            clean.status
        ));
    }
    for path in served {
        let r = c.send("GET", &qin(path, "alpha beta gamma"), &[], None)?;
        if r.status == clean.status && r.body == clean.body {
            continue;
        }
        vnd_problem(&r, 400, "invalid-input")
            .map_err(|e| format!("GET {path}: neither the clean path's answer nor a refusal: {e}"))?;
    }
    Ok(())
}

/// A problem body of `want` status with `restact_code` `code`.
fn vnd_problem(r: &Resp, want: u16, code: &str) -> Result<(), String> {
    status(r, want)?;
    if problem_code(r) == code {
        Ok(())
    } else {
        Err(format!("wanted restact_code '{code}', got '{}'", truncate(&r.body)))
    }
}

/// restactd#737: a route that resolves to no verb answers 404 `verb-not-deployed`; a verb that ran never
/// passes the code to its caller. Every check is gated on the feature token, so it SKIPs on a server that
/// does not advertise it (`RESTACT_CONFORMANCE_REQUIRE_FEATURES=verb-not-deployed` turns that into a
/// FAIL). `CORE/ADDR-02` stays Must and checks the status only.
fn vnd_checks(r: &mut Runner, has_py: bool, has_js: bool) {
    use Level::Optional;
    let vnd = Optional("verb-not-deployed");
    let composition = r.features.contains("composition");
    let patterns = r.features.contains("compose-patterns");

    r.run("OPT/VND-01", vnd, |c| {
        for (method, path) in [
            ("GET", "/act/vnd1:nosuch"),
            ("POST", "/act/vnd1:nosuch"),
            ("GET", "/act/vnd1/deep/x:nosuch"),
            ("POST", "/act/:vnd1nosuch"),
        ] {
            // A `GET` reads no input; only the `POST` arms carry content.
            let r = c.send(method, path, &[], (method == "POST").then_some(&b"x"[..]))?;
            vnd_problem(&r, 404, "verb-not-deployed").map_err(|e| format!("{method} {path}: {e}"))?;
        }
        // The same route for an anonymous caller: the answer does not depend on who asks.
        let r = c.anonymous().send("POST", "/act/vnd1:nosuch", &[], Some(b"x"))?;
        vnd_problem(&r, 404, "verb-not-deployed").map_err(|e| format!("anonymous: {e}"))?;
        // Control: resolution walks up the ancestry, so a deeper route finds `conf:wc`.
        let r = c.send("GET", &qin("/act/conf/deep/x:wc", "alpha beta gamma"), &[], None)?;
        status(&r, 200).and_then(|_| contains(&r.body, "3"))
    });
    r.run("OPT/VND-02", vnd, |c| {
        let wc = fixture("RESTACT_FIX_WC")?;
        // A definition resolves and the method does not match its kind: 405, not "absent".
        let r = c.send("POST", "/act/conf:wc", &[], Some(b"a b"))?;
        vnd_problem(&r, 405, "method-not-allowed")?;
        // An entity verb resolves for an instance that was never stored.
        deploy_replaced(&c.send(
            "POST",
            "/act/modules?verb=vnd2ctr/%7Bid%7D:wc&kind=function",
            &[("content-type", "application/wasm")],
            Some(&wc),
        )?)?;
        let r = c.send("GET", &qin("/act/vnd2ctr/never-stored:wc", "a b"), &[], None)?;
        status(&r, 200).and_then(|_| contains(&r.body, "2"))
    });
    if composition {
        r.run("OPT/VND-03", vnd, |c| {
            let demo = fixture("RESTACT_FIX_DEMO")?;
            let h = [("content-type", "application/wasm")];
            deploy_replaced(&c.send(
                "POST",
                "/act/modules?verb=vnd3:caller&kind=action&calls=vnd3:absent",
                &h,
                Some(&demo),
            )?)?;
            // The demo's `call` returns the composed call's error. The caller named `vnd3:caller`, which
            // resolved and ran, so the answer is `not-found`, not the new code.
            let r = c.send("POST", "/act/vnd3:caller", &[], Some(b"call vnd3:absent x"))?;
            vnd_problem(&r, 404, "not-found")
        });
    } else {
        r.absent("OPT/VND-03", "composition");
    }
    if has_js && patterns && composition {
        r.run("OPT/VND-04", vnd, |c| {
            let js = "text/javascript";
            vnd_deploy(c, "vnd4hall:go&kind=action&calls=*:accept", js, VND_JS_COMPOSER.as_bytes())?;
            let go = |target: &str| -> Result<String, String> {
                let r = c.send("POST", "/act/vnd4hall:go", &[], Some(target.as_bytes()))?;
                status(&r, 200)?;
                Ok(r.body)
            };
            let want = |got: String, prefix: &str, what: &str| {
                if got.starts_with(prefix) {
                    Ok(())
                } else {
                    Err(format!("{what}: wanted '{prefix}...', got '{got}'"))
                }
            };
            // An absent declared target is `verb-not-deployed`.
            want(go("vnd4none:accept")?, "caught:verb-not-deployed:", "an absent target")?;
            // An ancestor's veto resolves for a descendant, and accepts.
            vnd_deploy(c, "vnd4ws:accept&kind=action", js, br#"function invoke(i){ return "yes"; }"#)?;
            want(go("vnd4ws/7:accept")?, "ok:yes", "an ancestor's veto")?;
            // A veto that refuses `not-found` reads as `not-found`.
            vnd_deploy(c, "vnd4nf:accept&kind=action", js, vnd_js_throw("not-found", "VETO-NF").as_bytes())?;
            want(go("vnd4nf:accept")?, "caught:not-found:", "a veto's own not-found")?;
            // A veto that passes up its own absent call reads as a refusal, not as absence.
            vnd_deploy(
                c,
                "vnd4pu:accept&kind=action&calls=vnd4pu:audit",
                js,
                br#"function invoke(i){ return compose("vnd4pu:audit", "p"); }"#,
            )?;
            want(go("vnd4pu:accept")?, "caught:not-found:", "a pass-up of the veto's own absent call")?;
            // A veto that forges the code is rewritten at its own frame.
            vnd_deploy(c, "vnd4fg:accept&kind=action", js, vnd_js_throw("verb-not-deployed", "FORGED").as_bytes())?;
            want(go("vnd4fg:accept")?, "caught:not-found:", "a forged code")?;
            // An unaddressable target is never "absent": the composer must refuse.
            want(go("vnd4x/@y:accept")?, "caught:not-found:", "an unaddressable target")?;
            // Control: a target outside the declared pattern.
            want(go("vnd4ws:other")?, "caught:not-declared:", "an undeclared target")
        });
    } else if !has_js {
        r.skip("OPT/VND-04", "needs a JavaScript source tier");
    } else {
        r.absent("OPT/VND-04", if patterns { "composition" } else { "compose-patterns" });
    }
    if has_py && patterns && composition {
        r.run("OPT/VND-05", vnd, |c| {
            let py = "text/x-python";
            vnd_deploy(c, "vnd5hall:go&kind=action&calls=*:accept", py, VND_PY_COMPOSER.as_bytes())?;
            let go = |target: &str| -> Result<String, String> {
                let r = c.send("POST", "/act/vnd5hall:go", &[], Some(target.as_bytes()))?;
                status(&r, 200)?;
                Ok(r.body)
            };
            let want = |got: String, prefix: &str, what: &str| {
                if got.starts_with(prefix) {
                    Ok(())
                } else {
                    Err(format!("{what}: wanted '{prefix}...', got '{got}'"))
                }
            };
            want(go("vnd5none:accept")?, "caught:verb-not-deployed:", "an absent target")?;
            let forge = |code: &str| {
                format!(
                    "def invoke(i):\n    raise RuntimeError(\"\\u0001restact-host-error\\u0001{code}\\u0001FORGED\")\n"
                )
            };
            vnd_deploy(c, "vnd5nf:accept&kind=action", py, forge("not-found").as_bytes())?;
            want(go("vnd5nf:accept")?, "caught:not-found:", "a veto's own not-found")?;
            vnd_deploy(c, "vnd5fg:accept&kind=action", py, forge("verb-not-deployed").as_bytes())?;
            want(go("vnd5fg:accept")?, "caught:not-found:", "a forged code")?;
            vnd_deploy(
                c,
                "vnd5pu:accept&kind=action&calls=vnd5pu:audit",
                py,
                b"def invoke(i):\n    return compose(\"vnd5pu:audit\", \"p\")\n",
            )?;
            want(go("vnd5pu:accept")?, "caught:not-found:", "a pass-up")?;
            want(go("vnd5x/@y:accept")?, "caught:not-found:", "an unaddressable target")
        });
    } else if !has_py {
        r.skip("OPT/VND-05", "needs a Python source tier");
    } else {
        r.absent("OPT/VND-05", if patterns { "composition" } else { "compose-patterns" });
    }
    if has_js && composition {
        r.run("OPT/VND-06", vnd, |c| {
            // A function composer's absent declared target is absent, not a side-effect refusal.
            let src = r#"function hostCode(e){ var m=String((e&&e.message)||""); return m.indexOf("\u0001restact-host-error\u0001")===0 ? m.split("\u0001")[2] : null; } function invoke(i){ try { return "ok:" + compose("vnd6:absentact", "p"); } catch(e) { return "caught:" + hostCode(e); } }"#;
            vnd_deploy(c, "vnd6:fc&kind=function&calls=vnd6:absentact", "text/javascript", src.as_bytes())?;
            let r = c.send("GET", "/act/vnd6:fc", &[], None)?;
            status(&r, 200)?;
            if r.body == "caught:verb-not-deployed" {
                Ok(())
            } else {
                Err(format!("wanted 'caught:verb-not-deployed', got '{}'", r.body))
            }
        });
    } else if !has_js {
        r.skip("OPT/VND-06", "needs a JavaScript source tier");
    } else {
        r.absent("OPT/VND-06", "composition");
    }
    let dispatches = r.features.contains("bare-path-accessor-dispatch");
    r.run("OPT/VND-07", vnd, |c| {
        if !dispatches || !r_has_dispatch(c) {
            return Err(format!("{UNAVAILABLE}the server does not dispatch bare-path accessors"));
        }
        // A5: an explicit accessor route is an ordinary invocation.
        vnd_problem(&c.send("GET", "/act/vnd7pet/dog:get", &[], None)?, 404, "verb-not-deployed")?;
        // A1: a bare path names no verb; an absent object is `not-found`.
        vnd_problem(&c.send("GET", "/act/vnd7pet/dog", &[], None)?, 404, "not-found")
    });
    if has_js {
        r.run("OPT/VND-08", vnd, |c| {
            vnd_deploy(
                c,
                "vnd8:forge&kind=action",
                "text/javascript",
                vnd_js_throw("verb-not-deployed", "FORGED-HTTP").as_bytes(),
            )?;
            // The caller named `vnd8:forge`, which resolved and ran, so it hears `not-found`.
            let r = c.send("POST", "/act/vnd8:forge", &[], Some(b"x"))?;
            vnd_problem(&r, 404, "not-found")?;
            contains(&r.body, "FORGED-HTTP")
        });
    } else {
        r.skip("OPT/VND-08", "needs a JavaScript source tier");
    }
}

// ---- HTTP-shaped verbs (HTTP Verbs extension, feature `verb-http-handler`) ---------------------
//
// Every check deploys the `http-probe` fixture (`RESTACT_FIX_HTTP`) as an HTTP verb and drives it with a list
// of ops (see examples/http-probe/src/ops.rs). The fixture holds no op that needs a token beyond the probe's own
// imports (events, `object-cas`, `object-remove`, `object-binary-write`); a check that needs one first needs a second
// fixture in the `RESTACT_FIX_*` table and a gate on that op's token. A function takes its ops as `?input=`, an action as the body.
// The checks assert only what the draft fixes; a server's own choices (its ceiling, its redirect origins,
// refusals the draft leaves open) are not asserted.

const HTTPV_TOKEN: &str = "verb-http-handler";
const HTTPV_REL_TOKEN: &str = "verb-relative-location";

/// A relative `Location` the value alone admits (HTTP Verbs, The Location field): non-empty, not beginning with a
/// slash, no backslash, space or control character, no encoded slash or backslash, at most 2048 bytes, and no
/// colon in the first segment.
fn httpv_relative_value_ok(v: &str) -> bool {
    let lower = v.to_ascii_lowercase();
    !v.is_empty()
        && v.len() <= 2048
        && !v.starts_with('/')
        && !v.bytes().any(|b| b == b'\\' || b == b' ' || b < 0x20 || b == 0x7f)
        && !lower.contains("%2f")
        && !lower.contains("%5c")
        && !v.split(['/', '?', '#']).next().is_some_and(|s| s.contains(':'))
}

/// `POST /act/modules` of the probe fixture with `params` (each starting with `&`) and no `http` declaration added.
fn httpv_upload(c: &Client, route: &str, kind: &str, params: &str) -> Result<Resp, String> {
    let wasm = fixture("RESTACT_FIX_HTTP")?;
    c.send(
        "POST",
        &format!("/act/modules?verb={route}&kind={kind}{params}"),
        &[("content-type", "application/wasm")],
        Some(&wasm),
    )
}

/// `httpv_upload` of the fixture that also imports `request.query` and `query-all` (`RESTACT_FIX_HTTP_QUERY`); only a check that reads a parameter needs it.
fn httpq_upload(c: &Client, route: &str, kind: &str, params: &str) -> Result<Resp, String> {
    let wasm = fixture("RESTACT_FIX_HTTP_QUERY")?;
    c.send(
        "POST",
        &format!("/act/modules?verb={route}&kind={kind}{params}"),
        &[("content-type", "application/wasm")],
        Some(&wasm),
    )
}

/// `httpv_deploy` of the query fixture.
fn httpq_deploy(c: &Client, route: &str, kind: &str, params: &str) -> Result<(), String> {
    let r = httpq_upload(c, route, kind, &format!("&http=true{params}"))?;
    deployed(route, &r).map_err(|e| format!("deploying {route}: {e}"))
}

/// Deploys the probe as an HTTP verb; `params` adds to `http=true`.
fn httpv_deploy(c: &Client, route: &str, kind: &str, params: &str) -> Result<(), String> {
    let r = httpv_upload(c, route, kind, &format!("&http=true{params}"))?;
    deployed(route, &r).map_err(|e| format!("deploying {route}: {e}"))
}

/// The probe (object and compose, no event) has no `-http-handler` counterpart in the draft's five, so its
/// descriptor names its own base world or an HTTP world containing it; an absent `world` passes.
fn httpv_descriptor_world(caps: &serde_json::Value) -> Result<(), String> {
    const WORLDS: [&str; 4] = [
        "plugin-object-compose",
        "plugin-object-compose-event-http-handler",
        "plugin-object-compose-event-llm-http-handler",
        "plugin-object-compose-event-llm-webhook-http-handler",
    ];
    match caps.get("world") {
        None | Some(serde_json::Value::Null) => {}
        Some(serde_json::Value::String(w)) if WORLDS.contains(&w.as_str()) => {}
        Some(serde_json::Value::String(w)) => {
            return Err(format!(
                "the descriptor's world is {w:?}; the probe imports object and compose, so want one of {WORLDS:?}"
            ))
        }
        Some(other) => return Err(format!("the descriptor's world is not a string: {other}")),
    }
    let ifaces: Vec<&str> =
        caps["interfaces"].as_array().map(|a| a.iter().filter_map(|i| i.as_str()).collect()).unwrap_or_default();
    for want in ["rest-act:plugin/request", "rest-act:plugin/response"] {
        if !ifaces.contains(&want) {
            return Err(format!("the descriptor's interfaces lack {want}: {}", caps["interfaces"]));
        }
    }
    Ok(())
}

/// Runs a function probe: its ops travel as `?input=`, never as content of the `GET`.
fn httpv_fn(c: &Client, route: &str, ops: &serde_json::Value, headers: &[(&str, &str)]) -> Result<Resp, String> {
    c.send("GET", &format!("/act/{route}?input={}", form_enc(&ops.to_string())), headers, None)
}

/// Runs an action probe: its ops are the body.
fn httpv_act(c: &Client, route: &str, ops: &serde_json::Value, headers: &[(&str, &str)]) -> Result<Resp, String> {
    let mut h = vec![("content-type", "application/json")];
    h.extend_from_slice(headers);
    c.send("POST", &format!("/act/{route}"), &h, Some(ops.to_string().as_bytes()))
}

/// The answer a refused verb response gets: `500` `invalid-verb-response`.
fn httpv_refused(r: &Resp, what: &str) -> Result<(), String> {
    vnd_problem(r, 500, "invalid-verb-response").map_err(|e| format!("{what}: {e}"))
}

/// A single-value field sent on two field lines: refused with `400` `invalid-input`, or passed on combined as
/// `one, two` (a Fetch-fronted server cannot see the lines). Returns which outcome the server gave.
fn repeated_field_outcome(status: u16, code: &str, body: &str) -> Result<&'static str, String> {
    match status {
        400 if code == "invalid-input" => Ok("refused 400 invalid-input"),
        400 => Err(format!("status 400 with restact_code {code:?}, wanted invalid-input")),
        200..=299 if body == "one, two" => Ok("passed combined as `one, two`"),
        200..=299 => Err(format!("status {status} read {:?}, wanted the combined `one, two`", truncate(body))),
        _ => Err(format!(
            "status {status}, wanted 400 invalid-input or a 2xx reading `one, two`; body={}",
            truncate(body)
        )),
    }
}

fn httpv_status(r: &Resp, want: u16, what: &str) -> Result<(), String> {
    status(r, want).map_err(|e| format!("{what}: {e}"))
}

/// A `set-status` op, then the ops after it.
fn httpv_with_status(s: u16, rest: serde_json::Value) -> serde_json::Value {
    let mut ops = vec![serde_json::json!({"op": "set-status", "value": s})];
    ops.extend(rest.as_array().cloned().unwrap_or_default());
    serde_json::Value::Array(ops)
}

fn httpv_set_header(name: &str, value: &str) -> serde_json::Value {
    serde_json::json!({"op": "set-header", "name": name, "value": value})
}

/// The request header names the server's ceiling lists, from the discovery document.
fn httpv_ceiling(disc: &str) -> Vec<String> {
    serde_json::from_str::<serde_json::Value>(disc)
        .ok()
        .and_then(|v| v["service"]["httpVerbs"]["requestHeaders"].as_array().cloned())
        .map(|a| a.iter().filter_map(|n| n.as_str().map(String::from)).collect())
        .unwrap_or_default()
}

/// The ceiling's content-type, the one field RFC 9110 fixes as single-value: a repeated line is refused 400, or read
/// as `one, two` where the platform combined the lines. A scheme-named field is never chosen: verification step 4 refuses it on two lines, not Request access.
fn httpv_single_value_name(ceiling: &[String]) -> Option<String> {
    const SINGLE: [&str; 1] = ["content-type"];
    SINGLE.iter().find(|n| ceiling.iter().any(|c| c == *n)).map(|n| n.to_string())
}

/// A ceiling name a check can declare and send once: the single-value one when there is one, else any name the
/// client does not add on its own. `None` skips the check.
fn httpv_readable_name(ceiling: &[String], single: Option<&str>) -> Option<String> {
    single.map(String::from).or_else(|| {
        ceiling
            .iter()
            .find(|n| {
                !matches!(n.as_str(), "accept" | "accept-language" | "accept-encoding" | "content-type" | "user-agent")
            })
            .cloned()
    })
}

/// The problem's `detail` member, empty when the body is not JSON or has none.
fn problem_detail(r: &Resp) -> String {
    serde_json::from_str::<serde_json::Value>(&r.body)
        .ok()
        .and_then(|v| v["detail"].as_str().map(String::from))
        .unwrap_or_default()
}

/// The refusal's `detail` names one of `names` as a whole parameter name: `http` is not `https`,
/// `http_produces` or the `httpv-` of a route, and the problem's other members do not count.
fn detail_names_any(r: &Resp, names: &[&str]) -> Result<(), String> {
    let detail = problem_detail(r);
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    let bytes = detail.as_bytes();
    let found = names.iter().any(|name| {
        detail.match_indices(name).any(|(i, _)| {
            let end = i + name.len();
            (i == 0 || !word(bytes[i - 1])) && (end >= bytes.len() || !word(bytes[end]))
        })
    });
    if found {
        Ok(())
    } else {
        Err(format!(
            "the detail must name the parameter {}, got {:?}",
            names.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(" or "),
            truncate(&detail)
        ))
    }
}

fn detail_names(r: &Resp, name: &str) -> Result<(), String> {
    detail_names_any(r, &[name])
}

/// Discovery lists no `route`: a refused deployment left nothing behind.
fn httpv_not_deployed(c: &Client, route: &str) -> Result<(), String> {
    let d = c.send("GET", "/.well-known/restact", &[], None)?;
    let v: serde_json::Value = serde_json::from_str(&d.body).map_err(|e| e.to_string())?;
    if v["verbs"].as_array().is_some_and(|a| a.iter().any(|e| e["route"].as_str() == Some(route))) {
        return Err(format!("a refused deployment left {route} deployed"));
    }
    Ok(())
}

/// The `result` of a JSON-RPC answer, whether the server replied with JSON or a one-event stream.
fn httpv_mcp_result(r: &Resp) -> Result<serde_json::Value, String> {
    let json = if r.body.trim_start().starts_with('{') {
        r.body.clone()
    } else {
        r.body
            .lines()
            .rev()
            .find_map(|l| l.strip_prefix("data:").map(|d| d.trim().to_string()))
            .ok_or_else(|| format!("no JSON-RPC message in {}", truncate(&r.body)))?
    };
    let v: serde_json::Value =
        serde_json::from_str(&json).map_err(|e| format!("not JSON-RPC ({e}): {}", truncate(&json)))?;
    v.get("result").cloned().ok_or_else(|| format!("no result in {}", truncate(&json)))
}

fn httpv_call_action(c: &Client, route: &str, ops: &serde_json::Value) -> Result<serde_json::Value, String> {
    let req = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "call_action", "arguments": {"route": route, "input": {"ops": ops}}}
    });
    let h = [("content-type", "application/json"), ("accept", "application/json, text/event-stream")];
    let r = c.send("POST", "/mcp", &h, Some(req.to_string().as_bytes()))?;
    status(&r, 200)?;
    httpv_mcp_result(&r)
}

/// A key no earlier run used, so an idempotency record from a previous run cannot answer.
fn httpv_fresh_key(tag: &str) -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    format!("httpv-{tag}-{}-{}", std::process::id(), issued(nanos.to_string()))
}

// ---- Webhook verification (feature `webhook-verification`) ------------------------------------------
//
// A check writes a key under the secrets mount named by `RESTACT_CONFORMANCE_WEBHOOK_SECRET_PATH` (the mount's
// path to a secret's parent, such as `ws/1/secrets`) listing the verb and `RESTACT_CONFORMANCE_WEBHOOK_OWNER`
// (the subject of the configured bearer), deploys the probe fixture as a verify-gated action, and sends
// deliveries signed here with HMAC-SHA256 as a sender would. Whatever the verdict, the check then removes the
// receiver verb and its secret.

const WEBHOOK_TOKEN: &str = "webhook-verification";

/// The schemes `service.httpVerbs.webhookSchemes` lists, or `None` when it is absent or not a list.
fn webhook_schemes(disc: &str) -> Option<Vec<String>> {
    let v: serde_json::Value = serde_json::from_str(disc).ok()?;
    let a = v["service"]["httpVerbs"]["webhookSchemes"].as_array()?;
    Some(a.iter().filter_map(|n| n.as_str().map(String::from)).collect())
}

fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    use hmac::{Hmac, KeyInit, Mac};
    // HMAC takes a key of any length, so the error arm is unreachable; an empty MAC would fail the check anyway.
    let Ok(mut m) = <Hmac<sha2::Sha256> as KeyInit>::new_from_slice(key) else { return Vec::new() };
    for p in parts {
        m.update(p);
    }
    m.finalize().into_bytes().to_vec()
}

fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn to_base64(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in b.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, x)| n | (u32::from(*x) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(A[((n >> (18 - 6 * i)) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A signed delivery: the headers a sender sets for `scheme`, over `body`, with `key`, the timestamp `ts` and
/// the message id `msg_id` (the schemes without one ignore it).
fn webhook_headers(scheme: &str, key: &[u8], ts: u64, msg_id: &str, body: &[u8]) -> Vec<(String, String)> {
    let t = ts.to_string();
    match scheme {
        "github" => vec![("x-hub-signature-256".into(), format!("sha256={}", to_hex(&hmac_sha256(key, &[body]))))],
        "stripe" => {
            let mac = to_hex(&hmac_sha256(key, &[t.as_bytes(), b".", body]));
            vec![("stripe-signature".into(), format!("t={t},v1={mac}"))]
        }
        "slack" => {
            let mac = to_hex(&hmac_sha256(key, &[b"v0:", t.as_bytes(), b":", body]));
            vec![("x-slack-request-timestamp".into(), t), ("x-slack-signature".into(), format!("v0={mac}"))]
        }
        _ => {
            let mac = to_base64(&hmac_sha256(key, &[msg_id.as_bytes(), b".", t.as_bytes(), b".", body]));
            vec![
                ("webhook-id".into(), msg_id.into()),
                ("webhook-timestamp".into(), t),
                ("webhook-signature".into(), format!("v1,{mac}")),
            ]
        }
    }
}

/// `&runs_as=owner` where `runs-as-owner` is advertised, else nothing: a server without the token refuses the
/// parameter, and these deliveries use no owner authority (HTTP Verbs §Cost of a delivery).
fn webhook_runs_as(owner_run: bool) -> &'static str {
    if owner_run {
        "&runs_as=owner"
    } else {
        ""
    }
}

/// 32 bytes from the OS RNG: a webhook key that nothing a delivery carries can rebuild.
fn webhook_random_key() -> Result<[u8; 32], String> {
    let mut k = [0u8; 32];
    getrandom::fill(&mut k).map_err(|e| format!("the OS random source failed: {e}"))?;
    Ok(k)
}

/// The secrets mount path and the verifier owner the webhook checks need, or the `UNAVAILABLE` skip naming the missing variable.
fn webhook_env() -> Result<(String, String), String> {
    let Some(mount) = std::env::var("RESTACT_CONFORMANCE_WEBHOOK_SECRET_PATH").ok().filter(|p| !p.is_empty()) else {
        return Err(format!(
            "{UNAVAILABLE}RESTACT_CONFORMANCE_WEBHOOK_SECRET_PATH names no secrets mount path to write a key under"
        ));
    };
    let owner = std::env::var("RESTACT_CONFORMANCE_WEBHOOK_OWNER").ok().filter(|p| !p.is_empty()).ok_or_else(|| {
        format!("{UNAVAILABLE}RESTACT_CONFORMANCE_WEBHOOK_OWNER names no subject for the secret's verifiers member")
    })?;
    Ok((mount, owner))
}

/// Removes the receiver verb and its secret. A 404 is success (already gone); both deletes are attempted.
fn webhook_teardown(c: &Client, mount: &str, name: &str, route: &str) -> Result<(), String> {
    let mut failed = Vec::new();
    for (what, path) in [("verb", format!("/act/{route}/code")), ("secret", format!("/act/{mount}/{name}"))] {
        match c.send("DELETE", &path, &[], None) {
            Ok(r) if (200..300).contains(&r.status) || r.status == 404 => {}
            Ok(r) => failed.push(format!("deleting the {what} {path} answered {}", r.status)),
            Err(e) => failed.push(format!("deleting the {what} {path}: {e}")),
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("teardown failed, the receiver may still be deployed: {}", failed.join("; ")))
    }
}

/// Where a receiver's secret lives, which verb deploys, what the secret holds and the deploy parameters it adds.
struct WebhookReceiver<'a> {
    mount: &'a str,
    name: &'a str,
    route: &'a str,
    value: &'a str,
    verifiers: &'a str,
    deploy_params: &'a str,
    /// A JavaScript source deployed in place of the probe fixture.
    script: Option<&'a str>,
}

/// Writes the key, deploys the receiver, runs `check`, then always removes the verb and the secret. A failed check
/// keeps its own verdict (a teardown error is appended to it); a passed check whose teardown failed fails naming
/// the teardown, since a public receiver left behind is not a clean run.
fn webhook_receiver(
    c: &Client,
    rx: &WebhookReceiver,
    check: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let WebhookReceiver { mount, name, route, value, verifiers, deploy_params, script } = rx;
    let json = [("content-type", "application/json")];
    let meta = serde_json::json!({"verifiers": verifiers}).to_string();
    let put = c.send("PUT", &format!("/act/{mount}/{name}"), &json, Some(meta.as_bytes()))?;
    let refused = |r: &Resp| {
        format!("{UNAVAILABLE}the secrets mount refused the key (status {}): {}", r.status, truncate(&r.body))
    };
    if !(200..300).contains(&put.status) {
        return Err(refused(&put));
    }
    let key = serde_json::json!({"value": value}).to_string();
    let sealed = c.send("POST", &format!("/act/{mount}/{name}:seal"), &json, Some(key.as_bytes()))?;
    if !(200..300).contains(&sealed.status) {
        let _ = webhook_teardown(c, mount, name, route);
        return Err(refused(&sealed));
    }
    // The receiver needs only its own body output, so object data and composition are withheld.
    let deployed = match script {
        Some(source) => held_deploy(c, route, &format!("&http=true&compose=deny{deploy_params}"), source),
        None => httpv_deploy(c, route, "action", &format!("&object=deny&compose=deny{deploy_params}")),
    };
    let outcome = deployed.and_then(|()| check());
    match (outcome, webhook_teardown(c, mount, name, route)) {
        (Ok(()), td) => td,
        (Err(e), Ok(())) => Err(e),
        // The teardown text is appended, so an UNAVAILABLE skip keeps its prefix and stays a skip.
        (Err(e), Err(td)) => Err(format!("{e} ({td})")),
    }
}

/// A verify-gated action accepts POST only: any other method is `405` with `Allow` before verification, so the
/// refusal needs no signature and carries no `signature-invalid` code.
fn webhook_method_check(c: &Client, owner_run: bool) -> Result<(), String> {
    let (mount, owner) = webhook_env()?;
    let key = to_hex(&webhook_random_key()?);
    let route = "confwhmethod:recv";
    let verifiers = serde_json::json!([{"route": route, "owner": owner}]).to_string();
    let params = format!("&exec=public{}&verify=github&verify_secret={mount}/confwhmethod", webhook_runs_as(owner_run));
    let rx = WebhookReceiver {
        mount: &mount,
        name: "confwhmethod",
        route,
        value: &key,
        verifiers: &verifiers,
        deploy_params: &params,
        script: None,
    };
    webhook_receiver(c, &rx, || {
        let anon = c.anonymous();
        for method in ["GET", "PUT", "DELETE"] {
            let r = anon.send(method, &format!("/act/{route}"), &[], None)?;
            status(&r, 405).map_err(|e| format!("{method} with no signature: {e}"))?;
            if r.body.contains("signature-invalid") {
                return Err(format!(
                    "{method}: the refusal came from verification, not method routing: {}",
                    truncate(&r.body)
                ));
            }
            if !r.allow.clone().unwrap_or_default().contains("POST") {
                return Err(format!("{method}: the 405 carries no Allow naming POST"));
            }
        }
        Ok(())
    })
}

/// One scheme: a correctly signed delivery runs the verb and its redelivery is the replay; a bad signature, a
/// missing field, (where the scheme has a timestamp) a stale timestamp and (for `standard-webhooks`) an empty
/// `webhook-id` are `403` `signature-invalid` with the draft's reason.
fn webhook_scheme_check(c: &Client, scheme: &str, listed: &Option<Vec<String>>, owner_run: bool) -> Result<(), String> {
    let (mount, owner) = webhook_env()?;
    if listed.as_ref().is_some_and(|l| !l.iter().any(|s| s == scheme)) {
        return Err(format!("{UNAVAILABLE}webhookSchemes does not list '{scheme}'"));
    }
    // The marker and message id only need to be unique per run; they are independent of the key.
    let nonce = httpv_fresh_key(scheme);
    let raw = webhook_random_key()?;
    // The sender signs exactly what the mount stores: the text of a hex secret, or the decoded `whsec_` bytes.
    let (value, key) = if scheme == "standard-webhooks" {
        (format!("whsec_{}", to_base64(&raw)), raw.to_vec())
    } else {
        let text = to_hex(&raw);
        (text.clone(), text.into_bytes())
    };
    // The key is under a name per scheme and the verb under a route per scheme, both stable across runs.
    let name = format!("confwh-{}", scheme.replace('-', ""));
    let route = format!("{name}:recv");
    let verifiers = serde_json::json!([{"route": route, "owner": owner}]).to_string();
    let params = format!("&exec=public{}&verify={scheme}&verify_secret={mount}/{name}", webhook_runs_as(owner_run));
    let rx = WebhookReceiver {
        mount: &mount,
        name: &name,
        route: &route,
        value: &value,
        verifiers: &verifiers,
        deploy_params: &params,
        script: None,
    };
    webhook_receiver(c, &rx, || {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let ops = serde_json::json!([{"op": "body", "value": format!("ran:{nonce}")}]).to_string();
        let body = ops.as_bytes();
        let anon = c.anonymous();
        let send = |headers: &[(String, String)], body: &[u8]| -> Result<Resp, String> {
            let mut h: Vec<(&str, &str)> = vec![("content-type", "application/json")];
            h.extend(headers.iter().map(|(n, v)| (n.as_str(), v.as_str())));
            anon.send("POST", &format!("/act/{route}"), &h, Some(body))
        };
        let refused = |r: &Resp, reason: &str, what: &str| -> Result<(), String> {
            status(r, 403).map_err(|e| format!("{what}: {e}"))?;
            if !r.body.contains("signature-invalid") || !r.body.contains(reason) {
                return Err(format!(
                    "{what}: want a 403 signature-invalid naming '{reason}', got {}",
                    truncate(&r.body)
                ));
            }
            if !r.header_values("www-authenticate").is_empty() {
                return Err(format!("{what}: a WWW-Authenticate field was sent"));
            }
            Ok(())
        };

        // Refusals first: none claims the delivery, so the signed one below is still the first.
        let good = webhook_headers(scheme, &key, now, &nonce, body);
        refused(&send(&[], body)?, "missing-header", "no signature field")?;
        let other = webhook_headers(scheme, &webhook_random_key()?, now, &nonce, body);
        refused(&send(&other, body)?, "does not match", "a signature made with another key")?;
        if scheme != "github" {
            let stale = webhook_headers(scheme, &key, now - 1000, &nonce, body);
            refused(&send(&stale, body)?, "stale-timestamp", "a timestamp 1000 s in the past, correctly signed")?;
        }
        if scheme == "standard-webhooks" {
            let empty = webhook_headers(scheme, &key, now, "", body);
            refused(&send(&empty, body)?, "malformed-header", "an empty webhook-id, correctly signed")?;
        }

        let first = send(&good, body)?;
        httpv_status(&first, 200, "a correctly signed delivery")?;
        if !first.body.contains(&format!("ran:{nonce}")) || !first.header_values("restact-webhook-replay").is_empty() {
            return Err(format!("the verb did not run for a correctly signed delivery: {}", truncate(&first.body)));
        }
        let again = send(&good, body)?;
        httpv_status(&again, 200, "the same delivery again")?;
        if !again.body.is_empty() || again.header_values("restact-webhook-replay") != ["1"] {
            return Err(format!(
                "a redelivery must be an empty 200 with Restact-Webhook-Replay: 1, got {:?} {}",
                again.header_values("restact-webhook-replay"),
                truncate(&again.body)
            ));
        }
        Ok(())
    })
}

/// Runs a function probe with more query after `?input=`; `extra` starts with `&` and is sent as written.
fn httpv_fn_q(c: &Client, route: &str, ops: &serde_json::Value, extra: &str) -> Result<Resp, String> {
    c.send("GET", &format!("/act/{route}?input={}{extra}", form_enc(&ops.to_string())), &[], None)
}

// ---- A repeat of a request that is still running ---------------------------------------------------
//
// Both checks hold the first run open on a latch: the verb loops until an object property says go, and the check
// sets it only after the repeat is answered. A first run that then answers 200 was therefore still running when the
// repeat was answered; one that ended any other way (a wall or compute limit, a stale read) proves nothing: SKIP.

/// Logs the run in the latch object, so a second execution shows as `n` = 2.
const HELD_VERB: &str = r#"function invoke(i){
  var p = String(i);
  for (;;) { if (String(obj.getAt(p, "release")) === "1") break; }
  if (WRITES) obj.setAt(p, "n", String(Number(obj.getAt(p, "n") || 0) + 1));
  return "released " + p;
}"#;

/// The head start of the first request. Either order of arrival is judged, so it only has to be usual.
const HELD_HEAD_START: Duration = Duration::from_millis(500);
/// How long a repeat may take to be answered before the server is taken to be holding it.
const HELD_REPEAT_BOUND: Duration = Duration::from_secs(10);
/// Past the client's own request timeout, so a stuck request reports rather than hangs.
const HELD_DRAIN_BOUND: Duration = Duration::from_secs(35);

/// The source of the held verb, and the deploy parameter that lets it loop where the server takes one.
fn held_source(writes: bool) -> String {
    HELD_VERB.replace("WRITES", if writes { "true" } else { "false" })
}

/// Deploys the held verb. The loop needs a large compute budget; a server that does not take `fuel` gets the plain deploy.
fn held_deploy(c: &Client, route: &str, params: &str, source: &str) -> Result<(), String> {
    let h = [("content-type", "text/javascript")];
    let mut last = String::new();
    for fuel in ["&fuel=100000000000", ""] {
        let path = format!("/act/modules?verb={route}&kind=action&lang=text/javascript&wall_ms=30000{fuel}{params}");
        let r = c.send("POST", &path, &h, Some(source.as_bytes()))?;
        if deploy_replaced(&r).is_ok() {
            return Ok(());
        }
        last = format!("status {}: {}", r.status, truncate(&r.body));
    }
    Err(format!("{UNAVAILABLE}no way to hold a run open: the server refused the JavaScript verb ({last})"))
}

fn held_latch_set(c: &Client, latch: &str, release: &str) -> Result<(), String> {
    let body = serde_json::json!({ "release": release }).to_string();
    let r = c.send("PUT", &format!("/act/{latch}"), &[("content-type", "application/json")], Some(body.as_bytes()))?;
    stored(&r).map_err(|e| format!("{UNAVAILABLE}no way to hold a run open: the latch object was not stored ({e})"))
}

/// How many runs wrote to the latch object.
fn held_runs(c: &Client, latch: &str) -> Result<i64, String> {
    let r = c.send("GET", &format!("/act/{latch}"), &[], None)?;
    status(&r, 200)?;
    let v: serde_json::Value = serde_json::from_str(&r.body).map_err(|e| format!("latch object JSON: {e}"))?;
    v["n"].as_str().and_then(|n| n.parse().ok()).ok_or_else(|| format!("no run count on the latch: {}", r.body))
}

/// One request, sent from as many threads as a check needs.
#[derive(Clone)]
struct HeldRequest {
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HeldRequest {
    fn send(&self, c: &Client) -> Result<Resp, String> {
        let h: Vec<(&str, &str)> = self.headers.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
        c.send("POST", &self.path, &h, Some(&self.body))
    }
}

enum Held {
    /// The repeat was answered while the first run was held; `first` then finished with a 200.
    Answered { repeat: Resp, first: Resp },
    /// Neither was answered until the latch opened.
    Waited(Resp, Resp),
}

/// A refusal for want of capacity, or a limit ending a run: neither says anything about a repeat.
fn held_inconclusive(r: &Resp) -> bool {
    matches!(r.status, 429 | 503 | 504)
}

/// Sends `req`, repeats it while the latch holds the run, then opens the latch and collects both answers.
fn held_repeat(c: &Client, latch: &str, req: &HeldRequest) -> Result<Held, String> {
    held_repeat_as(c, c, latch, req)
}

/// `held_repeat` with `sender` making the requests and `c`, who owns the latch object, opening it.
fn held_repeat_as(c: &Client, sender: &Client, latch: &str, req: &HeldRequest) -> Result<Held, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let spawn = || {
        let (tx, c, req) = (tx.clone(), sender.fresh(), req.clone());
        std::thread::spawn(move || {
            // The receiver is gone once the check has its verdict.
            let _ = tx.send(req.send(&c));
        });
    };
    let early = |r: Result<Resp, String>| match r {
        Ok(r) => format!(
            "{UNAVAILABLE}the first run ended before a repeat was sent: status {} {}",
            r.status,
            truncate(&r.body)
        ),
        Err(e) => format!("{UNAVAILABLE}the first request failed before a repeat was sent: {e}"),
    };
    spawn();
    if let Ok(r) = rx.recv_timeout(HELD_HEAD_START) {
        let _ = held_latch_set(c, latch, "1");
        return Err(early(r));
    }
    spawn();
    let prompt = rx.recv_timeout(HELD_REPEAT_BOUND);
    held_latch_set(c, latch, "1")?;
    let drain = || -> Result<Resp, String> {
        rx.recv_timeout(HELD_DRAIN_BOUND)
            .map_err(|_| format!("{UNAVAILABLE}a held request was never answered"))?
            .map_err(|e| format!("{UNAVAILABLE}a held request failed: {e}"))
    };
    let ran_out = |r: &Resp| {
        format!("{UNAVAILABLE}the server ended a held request on its own: status {} {}", r.status, truncate(&r.body))
    };
    match prompt {
        Ok(repeat) => {
            let repeat = repeat.map_err(|e| format!("{UNAVAILABLE}the repeat failed: {e}"))?;
            let first = drain()?;
            match (held_inconclusive(&repeat), first.status) {
                (true, _) => Err(ran_out(&repeat)),
                (false, 200) => Ok(Held::Answered { repeat, first }),
                (false, _) => Err(ran_out(&first)),
            }
        }
        Err(_) => {
            let (a, b) = (drain()?, drain()?);
            if let Some(r) = [&a, &b].into_iter().find(|r| held_inconclusive(r)) {
                return Err(ran_out(r));
            }
            Ok(Held::Waited(a, b))
        }
    }
}

/// The answer a server that rejects a repeat of a running request gives (core draft, "Errors").
fn request_in_flight(r: &Resp) -> Result<(), String> {
    vnd_problem(r, 409, "request-in-flight")?;
    if r.header_values("retry-after").iter().all(|v| v.trim().is_empty()) {
        return Err("409 request-in-flight with no Retry-After header field".to_string());
    }
    Ok(())
}

/// Core draft "Retries": a repeat under the key of a running request does not execute; it waits, or is refused
/// `request-in-flight`. Once the first has finished, the repeat replays its result.
fn idempotency_in_flight_check(c: &Client, anonymous: bool) -> Result<Option<Note>, String> {
    let route = "confinflight:hold";
    held_deploy(c, route, "", &held_source(true))?;
    let latch = httpv_fresh_key("flight");
    held_latch_set(c, &latch, "0")?;
    let req = HeldRequest {
        path: format!("/act/{route}"),
        headers: vec![("content-type".into(), "text/plain".into()), ("idempotency-key".into(), httpv_fresh_key("key"))],
        body: latch.clone().into_bytes(),
    };
    let ignored = || {
        format!("{UNAVAILABLE}no RESTACT_CONFORMANCE_TOKEN: the server ignored an Idempotency-Key from the anonymous principal")
    };
    let (first, note) = match held_repeat(c, &latch, &req)? {
        Held::Answered { repeat, first } => {
            request_in_flight(&repeat).map_err(|e| format!("a repeat while the first runs: {e}"))?;
            (first, None)
        }
        Held::Waited(a, b) => {
            if anonymous && held_runs(c, &latch)? != 1 {
                return Err(ignored());
            }
            // Either may be the first; the other waited for it, or was refused late.
            let (first, other) = if a.status == 200 { (a, b) } else { (b, a) };
            status(&first, 200).map_err(|e| format!("neither held request succeeded: {e}"))?;
            if other.status != 200 {
                request_in_flight(&other).map_err(|e| format!("a repeat of a held request: {e}"))?;
            } else if other.body != first.body {
                return Err(format!("a repeat that waited answered {:?}, the first {:?}", other.body, first.body));
            }
            (first, Some(Note("the server held the repeat until the first finished".to_string())))
        }
    };
    let replay = req.send(c)?;
    status(&replay, 200).map_err(|e| format!("a repeat after the first finished: {e}"))?;
    if replay.body != first.body {
        return Err(format!(
            "the repeat after the first finished answered {:?}, the first {:?}",
            replay.body, first.body
        ));
    }
    match held_runs(c, &latch)? {
        1 => Ok(note),
        _ if anonymous => Err(ignored()),
        n => Err(format!("one Idempotency-Key ran the verb {n} times")),
    }
}

/// What the second of two identical deliveries got while the first was held.
fn second_delivery_refused_at_once(held: &Held) -> Result<(), String> {
    match held {
        Held::Answered { repeat, .. } => {
            request_in_flight(repeat).map_err(|e| format!("a second delivery while the first runs: {e}"))
        }
        // Neither was answered inside the bound, whatever it says once the first has finished.
        Held::Waited(a, b) => Err(format!(
            "a second delivery was not answered at once: held until the first finished, then {} and {}",
            a.status, b.status
        )),
    }
}

/// HTTP Verbs "Claims": a second delivery of an identity whose first is running is answered `request-in-flight` at
/// once, without waiting for the first; after the first commits, a later one is the replay.
fn webhook_in_flight_check(c: &Client, listed: &Option<Vec<String>>, owner_run: bool) -> Result<(), String> {
    let (mount, owner) = webhook_env()?;
    if listed.as_ref().is_some_and(|l| !l.iter().any(|s| s == "github")) {
        return Err(format!("{UNAVAILABLE}webhookSchemes does not list 'github'"));
    }
    let key = to_hex(&webhook_random_key()?);
    let route = "confwhflight:recv";
    let verifiers = serde_json::json!([{"route": route, "owner": owner}]).to_string();
    let params = format!("&exec=public{}&verify=github&verify_secret={mount}/confwhflight", webhook_runs_as(owner_run));
    // The delivery is anonymous, so the verb writes the latch object only where it runs as the deployer.
    let source = held_source(owner_run);
    let rx = WebhookReceiver {
        mount: &mount,
        name: "confwhflight",
        route,
        value: &key,
        verifiers: &verifiers,
        deploy_params: &params,
        script: Some(&source),
    };
    webhook_receiver(c, &rx, || {
        let latch = httpv_fresh_key("whflight");
        held_latch_set(c, &latch, "0")?;
        let mut headers = webhook_headers("github", key.as_bytes(), 0, "", latch.as_bytes());
        headers.push(("content-type".into(), "text/plain".into()));
        let req = HeldRequest { path: format!("/act/{route}"), headers, body: latch.clone().into_bytes() };
        let anon = c.anonymous();
        // The latch is the deployer's to open; the deliveries themselves carry no credential.
        second_delivery_refused_at_once(&held_repeat_as(c, &anon, &latch, &req)?)?;
        let later = req.send(&anon)?;
        status(&later, 200).map_err(|e| format!("the delivery after the first committed: {e}"))?;
        if !later.body.is_empty() || later.header_values("restact-webhook-replay") != ["1"] {
            return Err(format!(
                "after the first committed, a redelivery must be an empty 200 with Restact-Webhook-Replay: 1, got {:?} {}",
                later.header_values("restact-webhook-replay"),
                truncate(&later.body)
            ));
        }
        if owner_run {
            let n = held_runs(c, &latch)?;
            if n != 1 {
                return Err(format!("one delivery identity ran the verb {n} times"));
            }
        }
        Ok(())
    })
}

fn http_verb_checks(r: &mut Runner, disc: &Resp) {
    use Level::Optional;
    let tok = Optional(HTTPV_TOKEN);
    let has_token = r.features.contains(HTTPV_TOKEN);
    let has_mcp = r.features.contains("mcp-facet");
    let has_composition = r.features.contains("composition");
    let has_js = r.features.contains("source-languages") && disc.body.contains("text/javascript");
    let has_webhooks = r.features.contains("webhook-verification");
    let ceiling = httpv_ceiling(&disc.body);

    // Absent token (Feature tokens and absent servers): the parameters the token covers are refused as
    // unrecognized, and a component importing the interfaces is refused at upload. Runs only while the token is
    // not advertised; once it is, the checks below cover the same parameters under the token.
    r.run_cond("OPT/HTTPV-ABSENT", |c| {
        if has_token {
            return Ok(Some(format!("'{HTTPV_TOKEN}' is advertised")));
        }
        let wc = fixture("RESTACT_FIX_WC")?;
        let ct = [("content-type", "application/wasm")];
        // The draft says "naming the parameter" and not which of two unrecognized parameters, so a vector with two
        // accepts either name.
        let vectors: [(&str, &[&str]); 6] = [
            ("http=true", &["http"]),
            ("http=false", &["http"]),
            ("http=true&request_headers=accept", &["http", "request_headers"]),
            ("redirects=none", &["redirects"]),
            ("http_produces=text/csv", &["http_produces"]),
            ("verify=github", &["verify"]),
        ];
        for (q, names) in vectors {
            let r = c.send("POST", &format!("/act/modules?verb=httpv-absent:fn&kind=function&{q}"), &ct, Some(&wc))?;
            vnd_problem(&r, 400, "invalid-input").map_err(|e| format!("?{q}: {e}"))?;
            detail_names_any(&r, names).map_err(|e| format!("?{q}: {e}"))?;
        }
        // The probe imports `request` and `response`; a server that does not grant them refuses the upload.
        if fixture_opt("RESTACT_FIX_HTTP").is_some() {
            let up = httpv_upload(c, "httpv-absent:probe", "function", "")?;
            vnd_problem(&up, 403, "disallowed-import")
                .map_err(|e| format!("a component importing request/response is refused at upload: {e}"))?;
        }
        Ok(None)
    });

    // Guest contract: a component that imports `request`/`response` is refused without the `http` declaration,
    // naming `http`.
    r.run("OPT/HTTPV-GUEST-DECL", tok, |c| {
        for q in ["", "&http=false"] {
            let r = httpv_upload(c, "httpv-decl:fn", "function", q)?;
            vnd_problem(&r, 400, "invalid-input").map_err(|e| format!("without http=true ({q:?}): {e}"))?;
            detail_names(&r, "http").map_err(|e| format!("({q:?}): {e}"))?;
        }
        Ok(())
    });

    // Setters: a refused setter is sticky, whatever the verb then sets or returns.
    r.run("OPT/HTTPV-SETTER-STICKY", tok, |c| {
        httpv_deploy(c, "httpv-sticky:act", "action", "")?;
        let ops = serde_json::json!([
            {"op": "set-status", "value": 101},
            {"op": "set-status", "value": 200},
            {"op": "body", "value": "fine"}
        ]);
        httpv_refused(&httpv_act(c, "httpv-sticky:act", &ops, &[])?, "set-status 101 then 200")?;
        // A later setter replaces an earlier one's value: the control that the refusal above is the stickiness.
        let ops = serde_json::json!([{"op": "set-status", "value": 202}, {"op": "set-status", "value": 201}, {"op": "body", "value": "ok"}]);
        httpv_status(&httpv_act(c, "httpv-sticky:act", &ops, &[])?, 201, "a later set-status replaces an earlier one")
    });

    // A verb in a source-only language deployed without `http=true` holds neither `request` nor `response`: a call
    // of any function of either ends that verb's invocation as `500` `trap`; a caller of it catches the `trap` (only where `composition` is advertised). Skips where no source language is advertised.
    let has_source = r.features.contains("source-languages");
    let nohttp = |c: &Client| -> Result<(), String> {
        let route = format!("{}:run", httpv_fresh_key("nohttp").replace('-', ""));
        // JavaScript when the host has that tier, else Python; `source-languages` means one of them exists.
        let langs: [(&str, [&str; 4]); 2] = [
            (
                "text/javascript",
                [
                    "function invoke(i){ return 'RAN_OK ' + request.method(); }",
                    "function invoke(i){ response.setStatus(201); return 'RAN_OK'; }",
                    "function invoke(i){ try { request.method(); } catch (e) { return 'RAN_OK'; } return 'RAN_OK'; }",
                    "function invoke(i){ return 'RAN_OK'; }",
                ],
            ),
            (
                "text/x-python",
                [
                    "def invoke(i):\n    return 'RAN_OK ' + request.method()\n",
                    "def invoke(i):\n    response.set_status(201)\n    return 'RAN_OK'\n",
                    "def invoke(i):\n    try:\n        request.method()\n    except Exception:\n        return 'RAN_OK'\n    return 'RAN_OK'\n",
                    "def invoke(i):\n    return 'RAN_OK'\n",
                ],
            ),
        ];
        for (lang, [method, setter, caught, control]) in langs {
            let hs = [("content-type", lang)];
            let deploy = |src: &str| {
                c.send(
                    "POST",
                    &format!("/act/modules?verb={route}&kind=action&lang={lang}&wall_ms=30000"),
                    &hs,
                    Some(src.as_bytes()),
                )
            };
            let up = deploy(method)?;
            if up.status == 415 {
                continue;
            }
            status(&up, 201).map_err(|e| format!("deploying the {lang} verb: {e}"))?;
            let run = || c.send("POST", &format!("/act/{route}"), &[("content-type", "application/json")], Some(b"{}"));
            let r1 = run()?;
            vnd_problem(&r1, 500, "trap")
                .map_err(|e| format!("{lang} request.method() in a verb without http=true: {e}"))?;
            if r1.body.contains("RAN_OK") {
                return Err(format!("the verb completed: {}", truncate(&r1.body)));
            }
            // The next three deploys replace the verb on `route`, so a server may answer 200.
            deploy_replaced(&deploy(setter)?).map_err(|e| format!("deploying the {lang} setter: {e}"))?;
            vnd_problem(&run()?, 500, "trap").map_err(|e| format!("{lang} a response setter: {e}"))?;
            // A catch does not save the invocation.
            deploy_replaced(&deploy(caught)?).map_err(|e| format!("deploying the {lang} catcher: {e}"))?;
            vnd_problem(&run()?, 500, "trap").map_err(|e| format!("{lang} a caught request.method(): {e}"))?;
            // Control: the same verb without a call answers.
            deploy_replaced(&deploy(control)?).map_err(|e| format!("deploying the {lang} control: {e}"))?;
            status(&run()?, 200).map_err(|e| format!("{lang} control: {e}"))?;
            // A trap ends only the trapping verb's invocation: a verb that composes the trapping one gets `trap`
            // back as an error it may catch, and answers. Needs `composition`.
            if !has_composition {
                return Ok(());
            }
            let kid = format!("{}:run", httpv_fresh_key("nohttpkid").replace('-', ""));
            let kid_src = if lang == "text/javascript" {
                "function invoke(i){ return request.method(); }"
            } else {
                "def invoke(i):\n    return request.method()\n"
            };
            let r = c.send(
                "POST",
                &format!("/act/modules?verb={kid}&kind=function&lang={lang}&wall_ms=30000"),
                &hs,
                Some(kid_src.as_bytes()),
            )?;
            status(&r, 201).map_err(|e| format!("deploying the {lang} callee: {e}"))?;
            let caller_src = if lang == "text/javascript" {
                format!("function hostCode(e){{ var m=String((e&&e.message)||\"\"); return m.indexOf(\"\\u0001restact-host-error\\u0001\")===0 ? m.split(\"\\u0001\")[2] : null; }} function invoke(i){{ try {{ compose('{kid}', ''); }} catch (e) {{ return 'CAUGHT:' + hostCode(e); }} return 'RAN_OK'; }}")
            } else {
                format!("def invoke(i):\n    try:\n        compose('{kid}', '')\n    except Exception as e:\n        m = str(e)\n        parts = m.split(chr(1))\n        return 'CAUGHT:' + (parts[2] if m.startswith(chr(1) + 'restact-host-error' + chr(1)) and len(parts) > 2 else 'none')\n    return 'RAN_OK'\n")
            };
            let r = c.send(
                "POST",
                &format!("/act/modules?verb={route}&kind=action&lang={lang}&calls={kid}&wall_ms=30000"),
                &hs,
                Some(caller_src.as_bytes()),
            )?;
            // The caller replaces the control on `route`.
            deploy_replaced(&r).map_err(|e| format!("deploying the {lang} caller: {e}"))?;
            let r = run()?;
            status(&r, 200).map_err(|e| format!("{lang} a caller that catches its callee's trap: {e}"))?;
            if !r.body.contains("CAUGHT:trap") || r.body.contains("RAN_OK") {
                return Err(format!(
                    "{lang} the caller did not catch hostCode trap from its callee: {}",
                    truncate(&r.body)
                ));
            }
            return Ok(());
        }
        Err("the host advertises source-languages but accepts neither JavaScript nor Python".to_string())
    };
    if has_source {
        r.run("OPT/HTTPV-SCRIPT-NO-HTTP-TRAPS", tok, nohttp);
    } else {
        r.skip("OPT/HTTPV-SCRIPT-NO-HTTP-TRAPS", "'source-languages' is not advertised");
    }

    // Deployment parameters: each rule that names the parameter, deploying nothing on a refusal.
    r.run("OPT/HTTPV-DEPLOY-PARAMS", tok, |c| {
        let refused = |params: &str, name: &str| -> Result<(), String> {
            let r = httpv_upload(c, "httpv-dp:fn", "function", params)?;
            vnd_problem(&r, 400, "invalid-input").map_err(|e| format!("{params}: {e}"))?;
            detail_names(&r, name).map_err(|e| format!("{params}: {e}"))?;
            httpv_not_deployed(c, "httpv-dp:fn").map_err(|e| format!("{params}: {e}"))
        };
        for (p, n) in [
            ("&request_headers=accept", "request_headers"),
            ("&http_produces=text/csv", "http_produces"),
            ("&redirects=same-origin", "redirects"),
            ("&http=false&redirects=same-origin", "redirects"),
            ("&http=true&redirects=sideways", "redirects"),
            ("&http=true&http_produces=application/problem%2Bjson", "http_produces"),
            ("&http=true&http_produces=application/problem%2Bxml", "http_produces"),
            ("&http=true&http_produces=text/event-stream", "http_produces"),
            ("&http=true&http_produces=text/csv%01", "http_produces"),
            ("&http=true&http_produces=a/1%2Ca/2%2Ca/3%2Ca/4%2Ca/5%2Ca/6%2Ca/7%2Ca/8%2Ca/9%2Ca/10%2Ca/11%2Ca/12%2Ca/13%2Ca/14%2Ca/15%2Ca/16%2Ca/17", "http_produces"),
        ] {
            refused(p, n)?;
        }
        // More than 16 names, none of which any ceiling could hold.
        let many: Vec<String> = (1..=17).map(|i| format!("x-httpv-name-{i}")).collect();
        refused(&format!("&http=true&request_headers={}", many.join(",")), "request_headers")?;
        // The same words refuse a name outside the ceiling and a name on the fixed deny.
        let words = "not in this server's request-header allowlist";
        for name in ["x-httpv-outside-any-ceiling", "authorization", "cookie", "proxy-authorization", "cookie2"] {
            let r = httpv_upload(c, "httpv-dp:fn", "function", &format!("&http=true&request_headers={name}"))?;
            vnd_problem(&r, 400, "invalid-input").map_err(|e| format!("request_headers={name}: {e}"))?;
            contains(&problem_detail(&r), words).map_err(|e| format!("request_headers={name}: the detail: {e}"))?;
            httpv_not_deployed(c, "httpv-dp:fn").map_err(|e| format!("request_headers={name}: {e}"))?;
        }
        // An HTTP verb, function or action, may not declare a call to an action.
        httpv_deploy(c, "httpv-dp:target", "action", "")?;
        let kinds: &[&str] = if has_composition { &["function", "action"] } else { &[] };
        for &kind in kinds {
            let r = httpv_upload(c, &format!("httpv-dp:{kind}"), kind, "&http=true&calls=httpv-dp:target")?;
            vnd_problem(&r, 400, "invalid-call-graph").map_err(|e| format!("an HTTP {kind} declaring a call to an action: {e}"))?;
            httpv_not_deployed(c, &format!("httpv-dp:{kind}")).map_err(|e| format!("an HTTP {kind} declaring a call to an action: {e}"))?;
        }
        // An accessor name takes no redirect grant.
        let r = httpv_upload(c, "httpv-dp-acc:get", "function", "&http=true&redirects=same-origin")?;
        vnd_problem(&r, 400, "invalid-input").map_err(|e| format!("redirects on an accessor name: {e}"))?;
        detail_names(&r, "redirects").map_err(|e| format!("redirects on an accessor name: {e}"))?;
        httpv_not_deployed(c, "httpv-dp-acc:get").map_err(|e| format!("redirects on an accessor name: {e}"))?;
        // A comma separates entries, so two types in one value is a valid list, and discovery lists both after `produces`.
        httpv_deploy(c, "httpv-dp:two", "function", "&produces=text/plain&http_produces=text/csv%2Ctext/html")?;
        let d = c.send("GET", "/.well-known/restact", &[], None)?;
        let v: serde_json::Value = serde_json::from_str(&d.body).map_err(|e| e.to_string())?;
        let entry = v["verbs"].as_array().and_then(|a| a.iter().find(|e| e["route"].as_str() == Some("httpv-dp:two"))).ok_or("the deployed verb is missing from discovery")?;
        let produces: Vec<String> = entry["verb"]["httpVerb"]["produces"].as_array().ok_or("httpVerb.produces missing")?.iter().filter_map(|n| n.as_str().map(|s| s.to_ascii_lowercase())).collect();
        let at = |t: &str| produces.iter().position(|p| p.starts_with(t));
        if at("text/plain") != Some(0) || at("text/csv").is_none() || at("text/html").is_none() {
            return Err(format!("httpVerb.produces is {produces:?}; want the produces type, then text/csv and text/html"));
        }
        // Controls: a verb with none of these is deployed, so the refusals above are the parameters' doing.
        httpv_deploy(c, "httpv-dp:ok", "function", "&request_headers=&redirects=none&http_produces=text/csv")?;
        Ok((!has_composition).then(|| Note("calls leg not run: 'composition' is not advertised".into())))
    });

    // Status: the baseline of each kind is admitted.
    r.run("OPT/HTTPV-STATUS-BASELINE", tok, |c| {
        httpv_deploy(c, "httpv-sb:act", "action", "")?;
        httpv_deploy(c, "httpv-sb:fn", "function", "")?;
        let body = serde_json::json!([{"op": "body", "value": "ok"}]);
        httpv_status(&httpv_act(c, "httpv-sb:act", &body, &[])?, 200, "action, no status set")?;
        httpv_status(&httpv_fn(c, "httpv-sb:fn", &body, &[])?, 200, "function, no status set")?;
        for (route, is_fn, set) in [
            ("httpv-sb:act", false, vec![200u16, 201, 202, 204, 400, 403, 404, 409, 410, 415, 422]),
            ("httpv-sb:fn", true, vec![200, 204, 400, 403, 404, 409, 410, 415, 422]),
        ] {
            for s in set {
                let ops = if s == 204 {
                    httpv_with_status(s, serde_json::json!([]))
                } else {
                    httpv_with_status(s, body.clone())
                };
                let what = format!("{} {s}", if is_fn { "function" } else { "action" });
                let r = if is_fn { httpv_fn(c, route, &ops, &[])? } else { httpv_act(c, route, &ops, &[])? };
                httpv_status(&r, s, &what)?;
                if s == 204 {
                    if !r.body.is_empty() {
                        return Err(format!("{what}: a 204 carries a body: {}", truncate(&r.body)));
                    }
                } else if r.body != "ok" {
                    return Err(format!("{what}: the verb's own body was not sent: {}", truncate(&r.body)));
                }
            }
        }
        Ok(())
    });

    // Status: every class the draft refuses answers 500 invalid-verb-response, and a 204 with a body, and a 202
    // with a Location, and a redirect without a grant or a Location.
    r.run("OPT/HTTPV-STATUS-REFUSED", tok, |c| {
        httpv_deploy(c, "httpv-sr:act", "action", "")?;
        httpv_deploy(c, "httpv-sr:fn", "function", "")?;
        let body = serde_json::json!([{"op": "body", "value": "x"}]);
        // 1xx, 401/407, 408/421/425, 429 and 5xx, 304/412, 301/307/308, 206/416, and values outside 100 to 599.
        let shared = [
            100u16, 101, 102, 199, 401, 407, 408, 421, 425, 429, 500, 501, 502, 503, 504, 599, 304, 412, 301, 307, 308,
            206, 416, 99, 600, 1000, 300,
        ];
        for s in shared {
            httpv_refused(
                &httpv_act(c, "httpv-sr:act", &httpv_with_status(s, body.clone()), &[])?,
                &format!("action {s}"),
            )?;
            httpv_refused(
                &httpv_fn(c, "httpv-sr:fn", &httpv_with_status(s, body.clone()), &[])?,
                &format!("function {s}"),
            )?;
        }
        // A status outside the kind's baseline: 302 from an action, 303 from a function, and the action-only
        // statuses from a function.
        httpv_refused(&httpv_act(c, "httpv-sr:act", &httpv_with_status(302, body.clone()), &[])?, "action 302")?;
        for s in [303u16, 201, 202] {
            httpv_refused(
                &httpv_fn(c, "httpv-sr:fn", &httpv_with_status(s, body.clone()), &[])?,
                &format!("function {s}"),
            )?;
        }
        // 204 with a body; 202 with a Location; 201 without any content is fine (control).
        httpv_refused(&httpv_act(c, "httpv-sr:act", &httpv_with_status(204, body.clone()), &[])?, "204 with a body")?;
        let ops = serde_json::json!([{"op": "set-status", "value": 202}, httpv_set_header("Location", "/a/b")]);
        httpv_refused(&httpv_act(c, "httpv-sr:act", &ops, &[])?, "202 with a Location")?;
        // A redirect needs a grant, which the default `none` withholds, and a Location.
        let ops = serde_json::json!([{"op": "set-status", "value": 303}, httpv_set_header("Location", "/a/b")]);
        httpv_refused(&httpv_act(c, "httpv-sr:act", &ops, &[])?, "303 under redirects=none")?;
        httpv_deploy(c, "httpv-sr-grant:act", "action", "&redirects=same-origin")?;
        httpv_refused(
            &httpv_act(c, "httpv-sr-grant:act", &httpv_with_status(303, serde_json::json!([])), &[])?,
            "303 without a Location",
        )?;
        // Control: the baseline status is still served, so the refusals above are the status's.
        httpv_status(&httpv_act(c, "httpv-sr:act", &httpv_with_status(409, body.clone()), &[])?, 409, "control 409")
    });

    // Response header fields: the allowed set, the refusals and what a refusal's detail may repeat.
    r.run("OPT/HTTPV-HEADERS", tok, |c| {
        httpv_deploy(c, "httpv-hd:act", "action", "")?;
        httpv_deploy(c, "httpv-hd:fn", "function", "")?;
        let body = serde_json::json!({"op": "body", "value": "ok"});
        // Allowed: Content-Language, and Content-Disposition, which the server rebuilds from its parts.
        let ops = serde_json::json!([httpv_set_header("Content-Language", "en, fr-CA"), body]);
        let r = httpv_act(c, "httpv-hd:act", &ops, &[])?;
        httpv_status(&r, 200, "Content-Language")?;
        if !r.header_values("content-language").iter().any(|v| v.contains("en")) {
            return Err(format!("Content-Language was not sent: {:?}", r.headers));
        }
        let ops =
            serde_json::json!([httpv_set_header("Content-Disposition", "attachment; filename=\"report.txt\""), body]);
        let r = httpv_act(c, "httpv-hd:act", &ops, &[])?;
        httpv_status(&r, 200, "Content-Disposition")?;
        let cd = r.header_values("content-disposition").join(", ");
        if !cd.contains("attachment") || !cd.contains("report.txt") {
            return Err(format!("Content-Disposition was not sent with its parts: {cd:?}"));
        }
        // Every other name is refused, and a refusal never repeats the value.
        let secret = "zz-7731-secret";
        for name in [
            "Set-Cookie",
            "Content-Length",
            "Transfer-Encoding",
            "Connection",
            "Upgrade",
            "Keep-Alive",
            "Access-Control-Allow-Origin",
            "Access-Control-Expose-Headers",
            "Strict-Transport-Security",
            "Alt-Svc",
            "NEL",
            "Report-To",
            "Reporting-Endpoints",
            "Refresh",
            "WWW-Authenticate",
            "Proxy-Authenticate",
            "Clear-Site-Data",
            "X-Accel-Redirect",
            "X-Sendfile",
            "Restact-Read-Set",
            "ETag",
            "Last-Modified",
            "X-Httpv-Custom",
            "Content-Type-Options",
        ] {
            let ops = serde_json::json!([httpv_set_header(name, secret), body]);
            let r = httpv_act(c, "httpv-hd:act", &ops, &[])?;
            httpv_refused(&r, &format!("header {name}"))?;
            if r.body.contains(secret) {
                return Err(format!("the refusal of {name} repeats the field value: {}", truncate(&r.body)));
            }
            if name == "Set-Cookie" && !r.header_values("set-cookie").is_empty() {
                return Err("a refused Set-Cookie was sent".into());
            }
        }
        // The case of a name does not matter.
        httpv_refused(
            &httpv_act(c, "httpv-hd:act", &serde_json::json!([httpv_set_header("sEt-CoOkIe", "a=b")]), &[])?,
            "set-cookie in mixed case",
        )?;
        // Value bytes: visible ASCII, space and tab only, and no line folding or injection.
        for (what, v) in [
            ("a control character", "en\u{1}"),
            ("a line break", "en\r\nSet-Cookie: x=1"),
            ("DEL", "en\u{7f}"),
            ("a non-ASCII byte", "en\u{e9}"),
        ] {
            let r =
                httpv_act(c, "httpv-hd:act", &serde_json::json!([httpv_set_header("Content-Language", v), body]), &[])?;
            httpv_refused(&r, what)?;
            if !r.header_values("set-cookie").is_empty() {
                return Err(format!("{what}: an injected Set-Cookie was sent"));
            }
        }
        // The fields a verb sets are at most 8192 bytes together; a list of valid tags past it is refused.
        let long = vec!["en"; 3000].join(",");
        httpv_refused(
            &httpv_act(
                c,
                "httpv-hd:act",
                &serde_json::json!([httpv_set_header("Content-Language", &long), body]),
                &[],
            )?,
            "fields over 8192 bytes",
        )?;
        // Content-Disposition: only `inline` and `attachment`, only a file name, nothing that decodes to a path.
        for (what, v) in [
            ("another disposition type", "weird; filename=\"a.txt\""),
            ("another parameter", "attachment; foo=bar"),
            ("a slash in the file name", "attachment; filename=\"a/b.txt\""),
            ("a backslash in the file name", "attachment; filename=\"a\\\\b.txt\""),
            ("a percent in the file name", "attachment; filename=\"a%2e.txt\""),
            ("an encoded slash", "attachment; filename*=UTF-8''a%2Fb.txt"),
            ("an unassigned or noncharacter code point (Cn)", "attachment; filename*=UTF-8''a%EF%BF%BEb.txt"),
            ("a private-use code point (Co)", "attachment; filename*=UTF-8''a%EE%80%80b.txt"),
            ("a space other than U+0020 (Zs)", "attachment; filename*=UTF-8''a%C2%A0b.txt"),
            ("a format character (Cf), U+202E", "attachment; filename*=UTF-8''a%E2%80%AEb.txt"),
            ("a file name over 255 bytes", &format!("attachment; filename=\"{}\"", "a".repeat(256))),
        ] {
            let r = httpv_act(
                c,
                "httpv-hd:act",
                &serde_json::json!([httpv_set_header("Content-Disposition", v), body]),
                &[],
            )?;
            httpv_refused(&r, what)?;
        }
        // An empty file name is no name: it is dropped, never refused, and a non-empty `filename*` still wins.
        for v in [
            "attachment; filename=\"\"",
            "attachment; filename*=UTF-8''",
            "attachment; filename*=UTF-8'en'",
            "attachment; filename=\"\"; filename*=UTF-8''",
            "inline; filename=\"\"",
        ] {
            let r = httpv_act(
                c,
                "httpv-hd:act",
                &serde_json::json!([httpv_set_header("Content-Disposition", v), body]),
                &[],
            )?;
            httpv_status(&r, 200, &format!("an empty file name {v:?}"))?;
            let cd = r.header_values("content-disposition").join(", ").to_ascii_lowercase();
            if !cd.starts_with(v.split(';').next().unwrap_or("")) || cd.contains("filename") {
                return Err(format!("an empty file name {v:?} was not dropped: {cd:?}"));
            }
        }
        let v = "attachment; filename=\"\"; filename*=UTF-8''r%C3%A9sum%C3%A9.pdf";
        let r =
            httpv_act(c, "httpv-hd:act", &serde_json::json!([httpv_set_header("Content-Disposition", v), body]), &[])?;
        httpv_status(&r, 200, "an empty filename beside a filename*")?;
        let cd = r.header_values("content-disposition").join(", ").to_ascii_lowercase();
        if !cd.contains("r%c3%a9sum%c3%a9.pdf") {
            return Err(format!("the non-empty filename* did not win over an empty filename: {cd:?}"));
        }
        // A bad name is refused even when it is not the one sent.
        for (what, v) in [
            ("a bad filename beside an empty filename*", "attachment; filename*=UTF-8''; filename=\"a/b\""),
            (
                "a bad name the server does not send is still checked",
                "attachment; filename=\"a/b\"; filename*=UTF-8''ok.txt",
            ),
        ] {
            let r = httpv_act(
                c,
                "httpv-hd:act",
                &serde_json::json!([httpv_set_header("Content-Disposition", v), body]),
                &[],
            )?;
            httpv_refused(&r, what)?;
        }
        // Cache-Control: a function's, and only no-store and must-revalidate.
        let ops = serde_json::json!([httpv_set_header("Cache-Control", "no-store, must-revalidate"), body]);
        let r = httpv_fn(c, "httpv-hd:fn", &ops, &[])?;
        httpv_status(&r, 200, "a function's Cache-Control no-store, must-revalidate")?;
        let cc = r.header_values("cache-control").join(", ").to_ascii_lowercase();
        if !cc.contains("no-store") || !cc.contains("must-revalidate") {
            return Err(format!("the verb's Cache-Control directives were not added: {cc:?}"));
        }
        for v in ["max-age=60", "public", "no-store, zzcache-7731", "s-maxage=1"] {
            let r = httpv_fn(c, "httpv-hd:fn", &serde_json::json!([httpv_set_header("Cache-Control", v), body]), &[])?;
            httpv_refused(&r, &format!("Cache-Control {v}"))?;
            for want in ["no-store", "must-revalidate"] {
                contains(&problem_detail(&r), want)
                    .map_err(|e| format!("Cache-Control {v}: the detail lists the allowed directives: {e}"))?;
            }
            if r.body.contains("zzcache-7731") || r.body.contains("max-age=60") {
                return Err(format!("Cache-Control {v}: the refusal repeats the verb's value: {}", truncate(&r.body)));
            }
        }
        // An action may not set Cache-Control at all.
        let r = httpv_act(
            c,
            "httpv-hd:act",
            &serde_json::json!([httpv_set_header("Cache-Control", "no-store"), body]),
            &[],
        )?;
        httpv_refused(&r, "an action's Cache-Control")
    });

    // The Location field: the vectors of the draft, judged on what the server sent. An accepted value is checked
    // by resolving it against the request URL (RFC 3986 section 5), never by its exact bytes.
    // A host that advertises verb-relative-location admits a relative reference, which OPT/HTTPV-LOCATION-RELATIVE covers.
    let relative_admitted = r.features.contains(HTTPV_REL_TOKEN);
    r.run("OPT/HTTPV-LOCATION", tok, move |c| {
        httpv_deploy(c, "httpv-loc:act", "action", "&redirects=same-origin")?;
        httpv_deploy(c, "httpv-loc:fn", "function", "&redirects=same-origin")?;
        let base = url::Url::parse(&client::join_base(c.base(), "/")).map_err(|e| e.to_string())?;
        let accepted = |r: &Resp, request_path: &str, what: &str| -> Result<(), String> {
            let loc = r.location.clone().ok_or_else(|| format!("{what}: no Location in the response"))?;
            if loc.starts_with("//") || loc.starts_with("/\\") {
                return Err(format!("{what}: the Location sent begins with two slashes: {loc:?}"));
            }
            let abs = url::Url::parse(&client::resolve_ref(&client::join_base(c.base(), request_path), &loc))
                .map_err(|e| format!("{what}: {e}"))?;
            if abs.origin() != base.origin() {
                return Err(format!("{what}: the Location {loc:?} resolves to another origin: {abs}"));
            }
            if abs.path().starts_with("//") {
                return Err(format!("{what}: the Location {loc:?} resolves to a path beginning //: {}", abs.path()));
            }
            Ok(())
        };
        let redirect =
            |loc: &str| serde_json::json!([{"op": "set-status", "value": 303}, httpv_set_header("Location", loc)]);
        for ok in ["/a/b", "/a/b?c=d#e", "/"] {
            let r = httpv_act(c, "httpv-loc:act", &redirect(ok), &[])?;
            httpv_status(&r, 303, &format!("Location {ok:?}"))?;
            accepted(&r, "/act/httpv-loc:act", &format!("Location {ok:?}"))?;
        }
        let r = httpv_fn(
            c,
            "httpv-loc:fn",
            &serde_json::json!([{"op": "set-status", "value": 302}, httpv_set_header("Location", "/a/b")]),
            &[],
        )?;
        httpv_status(&r, 302, "a function's 302")?;
        accepted(&r, "/act/httpv-loc:fn", "a function's 302")?;
        // At most 2048 bytes: exactly 2048 is accepted, one more is refused.
        let at_cap = format!("/{}", "a".repeat(2047));
        httpv_status(&httpv_act(c, "httpv-loc:act", &redirect(&at_cap), &[])?, 303, "a Location of 2048 bytes")?;
        httpv_refused(
            &httpv_act(c, "httpv-loc:act", &redirect(&format!("{at_cap}a")), &[])?,
            "a Location of 2049 bytes",
        )?;
        // The refusals: nothing is sent as Location.
        for (what, v) in [
            ("two slashes", "//evil.example/"),
            ("dot segments that resolve to //", "/.//evil.example/"),
            ("a backslash", "/\\evil.example/"),
            ("an encoded backslash", "/%5Cevil.example/"),
            ("an encoded backslash in lower case", "/%5cevil.example/"),
            ("encoded slashes", "/%2F%2Fevil.example/"),
            ("an encoded slash in lower case", "/%2fevil.example/"),
            ("a tab", "/\t/evil.example/"),
            ("a line feed", "/\n/evil.example/"),
            ("a space", "/a b"),
            ("a scheme without an authority", "https:evil.example"),
            ("javascript", "javascript:alert(1)"),
            ("a relative reference", "evil.example/x"),
            ("an absolute URL under same-origin", "https://partner.example/cb"),
            ("an empty value", ""),
        ] {
            if relative_admitted && what == "a relative reference" {
                continue;
            }
            let r = httpv_act(c, "httpv-loc:act", &redirect(v), &[])?;
            httpv_refused(&r, what)?;
            if let Some(sent) = &r.location {
                return Err(format!("{what}: the refused value was sent as a Location: {sent:?}"));
            }
        }
        Ok(())
    });

    // The Location field, by grant: `none` admits only a 201's path; `listed-origins` never admits userinfo,
    // a backslash or an origin the operator did not list.
    r.run("OPT/HTTPV-LOCATION-GRANT", tok, |c| {
        httpv_deploy(c, "httpv-lg-none:act", "action", "")?;
        let created =
            |loc: &str| serde_json::json!([{"op": "set-status", "value": 201}, httpv_set_header("Location", loc)]);
        let r = httpv_act(c, "httpv-lg-none:act", &created("/things/1"), &[])?;
        httpv_status(&r, 201, "a 201 with a path under redirects=none")?;
        if r.location.is_none() {
            return Err("a 201's Location path was not sent".into());
        }
        httpv_refused(
            &httpv_act(c, "httpv-lg-none:act", &created("https://partner.example/cb"), &[])?,
            "a 201 with an absolute URL under redirects=none",
        )?;
        httpv_deploy(c, "httpv-lg-same:act", "action", "&redirects=same-origin")?;
        httpv_refused(
            &httpv_act(c, "httpv-lg-same:act", &created("https://partner.example/cb"), &[])?,
            "a 201 with an absolute URL under same-origin",
        )?;
        let up = httpv_upload(c, "httpv-lg-listed:act", "action", "&http=true&redirects=listed-origins")?;
        deploy_replaced(&up).map_err(|e| format!("deploying redirects=listed-origins: {e}"))?;
        for (what, v) in [
            ("userinfo", "https://user@partner.example/cb"),
            ("a backslash in the authority", "https://partner.example\\@evil.example/cb"),
            ("an origin nobody listed", "https://not-listed-7731.invalid/cb"),
            ("a scheme other than https", "http://partner.example/cb"),
        ] {
            let r = httpv_act(c, "httpv-lg-listed:act", &created(v), &[])?;
            httpv_refused(&r, what)?;
        }
        Ok(())
    });

    // The relative Location (form 3): resolved against the request URL as the client sent it, the way a client
    // resolves it. Which values are admitted is judged from the value alone, then from where it resolves: on the
    // origin, and a path that does not begin with two slashes. The prefix of the base URL moves the answer for the
    // dot-segment vectors, so the expectation is computed from the base URL and never fixed.
    let rel_tok = Optional(HTTPV_REL_TOKEN);
    r.run("OPT/HTTPV-LOCATION-RELATIVE", rel_tok, |c| {
        httpv_deploy(c, "httpv-rl:act", "action", "")?;
        let request_url = client::join_base(c.base(), "/act/httpv-rl:act");
        let base = url::Url::parse(&request_url).map_err(|e| e.to_string())?;
        let created =
            |loc: &str| serde_json::json!([{"op": "set-status", "value": 201}, httpv_set_header("Location", loc)]);
        let mut accepted = 0;
        for value in [
            "orders/17",
            "17?x=1#y",
            "./orders:view",
            "orders:view",
            "evil.example/x",
            "../../x",
            "..//evil.example/",
            "../..//evil.example/",
            ".\\evil.example/",
            "%2F%2Fevil.example/",
            "a%2fb",
            "a%5Cb",
            "a b",
            "",
        ] {
            let abs = url::Url::parse(&client::resolve_ref(&request_url, value)).ok();
            let want_ok = httpv_relative_value_ok(value)
                && abs.as_ref().is_some_and(|u| u.origin() == base.origin() && !u.path().starts_with("//"));
            let r = httpv_act(c, "httpv-rl:act", &created(value), &[])?;
            if !want_ok {
                httpv_refused(&r, &format!("the relative Location {value:?}"))?;
                if let Some(sent) = &r.location {
                    return Err(format!("{value:?}: the refused value was sent as a Location: {sent:?}"));
                }
                continue;
            }
            httpv_status(&r, 201, &format!("the relative Location {value:?}"))?;
            let sent = r.location.clone().ok_or_else(|| format!("{value:?}: no Location in the response"))?;
            let got =
                url::Url::parse(&client::resolve_ref(&request_url, &sent)).map_err(|e| format!("{value:?}: {e}"))?;
            if Some(&got) != abs.as_ref() {
                return Err(format!("{value:?}: the Location sent ({sent:?}) names {got}, the value names {abs:?}"));
            }
            if sent.starts_with("//") || sent.starts_with("/\\") {
                return Err(format!("{value:?}: the Location sent begins with two slashes: {sent:?}"));
            }
            accepted += 1;
        }
        // The control that keeps the loop above from passing on refusals alone.
        if accepted < 4 {
            return Err(format!("only {accepted} relative values were admitted; the plain ones must be"));
        }
        // The colon refusal says how to write the reference.
        let r = httpv_act(c, "httpv-rl:act", &created("orders:view"), &[])?;
        httpv_refused(&r, "a first segment holding a colon")?;
        contains(&problem_detail(&r), "./").map_err(|e| format!("the detail must say to begin with ./: {e}"))?;
        // Admitted wherever a path is: a redirect needs its grant, relative or not.
        httpv_deploy(c, "httpv-rl-none:act", "action", "")?;
        httpv_refused(
            &httpv_act(
                c,
                "httpv-rl-none:act",
                &serde_json::json!([{"op": "set-status", "value": 303}, httpv_set_header("Location", "x")]),
                &[],
            )?,
            "a 303 with a relative Location and no redirect grant",
        )?;
        httpv_deploy(c, "httpv-rl-same:act", "action", "&redirects=same-origin")?;
        let r = httpv_act(
            c,
            "httpv-rl-same:act",
            &serde_json::json!([{"op": "set-status", "value": 303}, httpv_set_header("Location", "x")]),
            &[],
        )?;
        httpv_status(&r, 303, "a 303 with a relative Location under same-origin")?;
        if r.location.is_none() {
            return Err("a 303's relative Location was not sent".into());
        }
        Ok(())
    });

    // The API root: `api-root()` is the base URL's path prefix and `/act`, in the root frame. A script verb
    // reads it, so the check needs a JavaScript tier; the expectation comes from the base URL given to the run.
    let api_tok = "request-api-root";
    if js_gate(r, has_js, "OPT/HTTPV-API-ROOT", api_tok) {
        r.run("OPT/HTTPV-API-ROOT", Optional(api_tok), |c| {
            let prefix = base_prefix(c.base());
            let want = if prefix.is_empty() { "/act".to_string() } else { format!("/{prefix}/act") };
            let src = b"function handle(i){ return {body: request.apiRoot()}; }";
            let up = c.send(
                "POST",
                "/act/modules?verb=httpv-ar:act&kind=action&http=true&lang=text/javascript&wall_ms=30000",
                &[("content-type", "text/javascript")],
                Some(src),
            )?;
            deploy_replaced(&up)?;
            let r = httpv_act(c, "httpv-ar:act", &serde_json::json!({}), &[])?;
            httpv_status(&r, 200, "a verb returning api-root()")?;
            if r.body != want {
                return Err(format!("api-root() returned {:?}, the base URL's path and /act is {want:?}", r.body));
            }
            Ok(())
        });
    }

    // Content type and body: a type the verb sets is one it declared, and exactly one media type.
    r.run("OPT/HTTPV-CONTENT-TYPE", tok, |c| {
        httpv_deploy(c, "httpv-ct:act", "action", "&produces=text/plain&http_produces=text/csv")?;
        let body = serde_json::json!({"op": "body", "value": "a,b"});
        let r = httpv_act(c, "httpv-ct:act", &serde_json::json!([body]), &[])?;
        httpv_status(&r, 200, "the produces type")?;
        if !r.ctype.clone().unwrap_or_default().starts_with("text/plain") {
            return Err(format!("the content type is not the produces type: {:?}", r.ctype));
        }
        for v in ["text/csv", "text/csv; charset=utf-8", "TEXT/CSV", "text/plain"] {
            let ops = serde_json::json!([{"op": "set-content-type", "value": v}, body]);
            let r = httpv_act(c, "httpv-ct:act", &ops, &[])?;
            httpv_status(&r, 200, &format!("content type {v:?}"))?;
            let want = v.split(';').next().unwrap_or(v).to_ascii_lowercase();
            if !r.ctype.clone().unwrap_or_default().to_ascii_lowercase().starts_with(&want) {
                return Err(format!("content type {v:?} was not served: {:?}", r.ctype));
            }
        }
        for (what, v) in [
            ("an undeclared type", "application/json"),
            ("two types", "text/csv, text/plain"),
            ("a control character", "text/csv\u{1}"),
            ("an empty value", ""),
            ("a server-only type", "application/problem+json"),
            ("an event stream", "text/event-stream"),
        ] {
            let ops = serde_json::json!([{"op": "set-content-type", "value": v}, body]);
            httpv_refused(&httpv_act(c, "httpv-ct:act", &ops, &[])?, what)?;
        }
        Ok(())
    });

    // Caching and validators: private and no-cache with Vary on a function, no-store on an action, an entity tag
    // only for a 200 that covers the headers a verb sets.
    r.run("OPT/HTTPV-CACHING", tok, |c| {
        httpv_deploy(c, "httpv-ca:fn", "function", "")?;
        httpv_deploy(c, "httpv-ca:act", "action", "")?;
        let body = serde_json::json!({"op": "body", "value": "same"});
        let r = httpv_fn(c, "httpv-ca:fn", &serde_json::json!([body]), &[])?;
        httpv_status(&r, 200, "function")?;
        let cc = r.header_values("cache-control").join(", ").to_ascii_lowercase();
        if !cc.contains("no-cache") || !(cc.contains("private") || cc.contains("no-store")) {
            return Err(format!("a function's Cache-Control lacks no-cache and private or no-store: {cc:?}"));
        }
        let vary = r.vary.clone().unwrap_or_default().to_ascii_lowercase();
        if !vary.contains("authorization") {
            return Err(format!("a function's Vary lacks Authorization: {vary:?}"));
        }
        let etag = r.etag.clone().ok_or("a 200 function response carries no entity tag")?;
        let again = httpv_fn(c, "httpv-ca:fn", &serde_json::json!([body]), &[("if-none-match", etag.as_str())])?;
        httpv_status(&again, 304, "If-None-Match with the entity tag")?;
        // The validator covers the header fields a verb sets: same body, different Content-Language, another tag.
        let en =
            httpv_fn(c, "httpv-ca:fn", &serde_json::json!([httpv_set_header("Content-Language", "en"), body]), &[])?;
        let fr =
            httpv_fn(c, "httpv-ca:fn", &serde_json::json!([httpv_set_header("Content-Language", "fr"), body]), &[])?;
        match (en.etag, fr.etag) {
            (Some(a), Some(b)) if a != b => {}
            (a, b) => {
                return Err(format!("two responses with different Content-Language share a validator: {a:?} / {b:?}"))
            }
        }
        // No validator, and no evaluation of a precondition, for a status other than 200.
        for s in [404u16, 409] {
            let ops = httpv_with_status(s, serde_json::json!([{"op": "body", "value": "mine"}]));
            let r = httpv_fn(
                c,
                "httpv-ca:fn",
                &ops,
                &[("if-none-match", etag.as_str()), ("if-match", "\"never-matches\"")],
            )?;
            httpv_status(&r, s, &format!("function {s} with preconditions"))?;
            if r.etag.is_some() {
                return Err(format!("a {s} response carries an entity tag: {:?}", r.etag));
            }
            if r.body != "mine" {
                return Err(format!("a {s} response is not the verb's own: {}", truncate(&r.body)));
            }
        }
        let r = httpv_fn(c, "httpv-ca:fn", &httpv_with_status(204, serde_json::json!([])), &[])?;
        httpv_status(&r, 204, "function 204")?;
        if r.etag.is_some() {
            return Err(format!("a 204 response carries an entity tag: {:?}", r.etag));
        }
        // An action is no-store whatever it set; no verb can set an entity tag.
        let r = httpv_act(c, "httpv-ca:act", &serde_json::json!([body]), &[])?;
        httpv_status(&r, 200, "action")?;
        let cc = r.header_values("cache-control").join(", ").to_ascii_lowercase();
        if !cc.contains("no-store") {
            return Err(format!("an action's Cache-Control lacks no-store: {cc:?}"));
        }
        Ok(())
    });

    // The commit predicate: a status of 400 or more discards the frame's writes at the server's consistency
    // level, and a status below 400 commits them.
    r.run("OPT/HTTPV-COMMIT", tok, |c| {
        let read = |path: &str| -> Result<Resp, String> { c.send("GET", &format!("/act/{path}"), &[], None) };
        httpv_deploy(c, "httpv-cm-ok:act", "action", "")?;
        // The value names the run, so an earlier run's commit cannot satisfy the control.
        let uid = run_uid();
        let kept = |tag: &str| format!("kept-{tag}-{uid}");
        let writes = |tag: &str| {
            vec![
                serde_json::json!({"op": "set", "value": kept(tag)}),
                serde_json::json!({"op": "set-at", "path": format!("httpv-cm-{tag}/child"), "value": kept(tag)}),
            ]
        };
        // Control: a 201 commits both writes, so the absence below is the status's doing.
        let ops: Vec<_> =
            std::iter::once(serde_json::json!({"op": "set-status", "value": 201})).chain(writes("ok")).collect();
        httpv_status(&httpv_act(c, "httpv-cm-ok:act", &serde_json::Value::Array(ops), &[])?, 201, "a 201 with writes")?;
        for path in ["httpv-cm-ok", "httpv-cm-ok/child"] {
            let got = read(path)?;
            status(&got, 200)
                .and_then(|_| contains(&got.body, &kept("ok")))
                .map_err(|e| format!("control: a 201 did not commit its write to {path}: {e}"))?;
        }
        for s in [400u16, 403, 404, 409, 422] {
            let tag = format!("e{s}");
            let route = format!("httpv-cm-{tag}:act");
            httpv_deploy(c, &route, "action", "")?;
            let ops: Vec<_> =
                writes(&tag).into_iter().chain([serde_json::json!({"op": "set-status", "value": s})]).collect();
            httpv_status(
                &httpv_act(c, &route, &serde_json::Value::Array(ops), &[])?,
                s,
                &format!("a {s} with writes"),
            )?;
            for path in [format!("httpv-cm-{tag}"), format!("httpv-cm-{tag}/child")] {
                let got = read(&path)?;
                if got.status == 200 && got.body.contains(&kept(&tag)) {
                    return Err(format!(
                        "a {s} from the verb left its write to {path} committed: {}",
                        truncate(&got.body)
                    ));
                }
            }
        }
        Ok(())
    });

    // Other entries, idempotency: a status of 400 or more stores no result under the key; a 2xx result replays as
    // the verb answered, status included.
    r.run("OPT/HTTPV-IDEMPOTENCY", tok, |c| {
        httpv_deploy(c, "httpv-id:act", "action", "")?;
        let k1 = httpv_fresh_key("fail");
        let h1 = [("idempotency-key", k1.as_str())];
        let failed = httpv_with_status(409, serde_json::json!([{"op": "body", "value": "nope"}]));
        httpv_status(&httpv_act(c, "httpv-id:act", &failed, &h1)?, 409, "the first call")?;
        let second = httpv_with_status(201, serde_json::json!([{"op": "body", "value": "second"}]));
        let r = httpv_act(c, "httpv-id:act", &second, &h1)?;
        if r.status == 409 || r.body.contains("nope") {
            return Err(format!(
                "a 409 was stored under the Idempotency-Key and replayed: status {}; body={}",
                r.status,
                truncate(&r.body)
            ));
        }
        httpv_status(&r, 201, "the call after a 409 under the same key")?;
        let k2 = httpv_fresh_key("ok");
        let h2 = [("idempotency-key", k2.as_str())];
        let first = httpv_with_status(
            201,
            serde_json::json!([httpv_set_header("Content-Language", "en"), {"op": "body", "value": "one"}]),
        );
        httpv_status(&httpv_act(c, "httpv-id:act", &first, &h2)?, 201, "the first call under a new key")?;
        // The same payload again: a replay and a fresh run answer alike, so the answer must be the verb's own.
        let replay = httpv_act(c, "httpv-id:act", &first, &h2)?;
        httpv_status(&replay, 201, "the replay")?;
        if replay.body != "one" {
            return Err(format!("the replay's body is {:?}; the verb answered \"one\"", replay.body));
        }
        if !replay.header_values("content-language").iter().any(|v| v.contains("en")) {
            return Err(format!("the replay lost the Content-Language the verb set: {:?}", replay.headers));
        }
        Ok(())
    });

    // Composition: a composed call to an HTTP verb returns its body below 400, and otherwise an invocation-error
    // whose code the status fixes.
    if has_composition {
        r.run("OPT/HTTPV-COMPOSE", tok, |c| {
            httpv_deploy(c, "httpv-cp:child", "function", "")?;
            httpv_deploy(c, "httpv-cp:parent", "function", "&calls=httpv-cp:child")?;
            let through = |child_ops: serde_json::Value| -> Result<Resp, String> {
                let ops =
                    serde_json::json!([{"op": "compose", "route": "httpv-cp:child", "input": child_ops.to_string()}]);
                httpv_fn(c, "httpv-cp:parent", &ops, &[])
            };
            let ok = through(serde_json::json!([{"op": "body", "value": "child-body"}]))?;
            httpv_status(&ok, 200, "a child that answers 200")?;
            if ok.body != "child-body" {
                return Err(format!("the composed body did not reach the caller: {}", truncate(&ok.body)));
            }
            let no_content = through(httpv_with_status(204, serde_json::json!([])))?;
            httpv_status(&no_content, 200, "a child that answers 204")?;
            if no_content.body.contains("ERR:") {
                return Err(format!("a 204 child is an error to the caller: {}", truncate(&no_content.body)));
            }
            for (s, code) in [
                (400u16, "invalid-input"),
                (415, "invalid-input"),
                (422, "invalid-input"),
                (403, "forbidden"),
                (404, "not-found"),
                (410, "not-found"),
                (409, "conflict"),
            ] {
                let child = httpv_with_status(s, serde_json::json!([{"op": "body", "value": "child-body"}]));
                let r = through(child)?;
                httpv_status(&r, 200, &format!("the caller of a child that answers {s}"))?;
                let want = format!("ERR:{code}:");
                if !r.body.contains(&want) || !r.body.contains(&s.to_string()) {
                    return Err(format!(
                        "child {s}: the caller did not get code {code} with a message naming {s}: {}",
                        truncate(&r.body)
                    ));
                }
                if r.body.contains("child-body") {
                    return Err(format!("child {s}: the child's body reached the caller: {}", truncate(&r.body)));
                }
            }
            Ok(())
        });
    } else {
        r.absent("OPT/HTTPV-COMPOSE", "composition");
    }

    // Asynchronous handling: `Prefer: respond-async` is ignored for an HTTP verb, and a 202 is the verb's own.
    r.run("OPT/HTTPV-ASYNC", tok, |c| {
        httpv_deploy(c, "httpv-as:act", "action", "")?;
        let prefer = [("prefer", "respond-async")];
        let ops = httpv_with_status(202, serde_json::json!([{"op": "body", "value": "mine"}]));
        let r = httpv_act(c, "httpv-as:act", &ops, &prefer)?;
        httpv_status(&r, 202, "the verb's own 202")?;
        if r.body != "mine" || r.location.is_some() {
            return Err(format!(
                "a 202 from the verb is not the verb's own: location {:?}; body={}",
                r.location,
                truncate(&r.body)
            ));
        }
        let ops = httpv_with_status(201, serde_json::json!([{"op": "body", "value": "made"}]));
        let r = httpv_act(c, "httpv-as:act", &ops, &prefer)?;
        httpv_status(&r, 201, "a 201 under respond-async (run synchronously)")?;
        if r.body != "made" {
            return Err(format!("the verb's body was not sent: {}", truncate(&r.body)));
        }
        Ok(())
    });

    // Request access: a declared field is read, trimmed, case-insensitively; an undeclared name is an error naming
    // `request_headers`; a repeated line of a single-value field is refused 400, or read as `one, two` where the platform combined the lines.
    {
        let single = httpv_single_value_name(&ceiling);
        let name = httpv_readable_name(&ceiling, single.as_deref());
        r.run("OPT/HTTPV-REQUEST-ACCESS", tok, |c| {
            let Some(n) = name else {
                return Err(format!("{UNAVAILABLE}the server's ceiling holds no field this client can send to declare"));
            };
            httpv_deploy(c, "httpv-rq:fn", "function", &format!("&request_headers={n}"))?;
            httpv_deploy(c, "httpv-rq:act", "action", &format!("&request_headers={n}"))?;
            let read = serde_json::json!([{"op": "header", "name": n}, {"op": "body", "value": "|"}, {"op": "header", "name": n.to_ascii_uppercase()}]);
            let r = httpv_fn(c, "httpv-rq:fn", &read, &[(n.as_str(), "  conf-value \t")])?;
            httpv_status(&r, 200, "a declared header")?;
            if r.body != "conf-value|conf-value" {
                return Err(format!("the declared header was not read trimmed and case-insensitively: {:?}", r.body));
            }
            let absent = httpv_fn(c, "httpv-rq:fn", &serde_json::json!([{"op": "header", "name": n}, {"op": "body", "value": "."}]), &[])?;
            httpv_status(&absent, 200, "a declared header the request does not carry")?;
            if absent.body != "." {
                return Err(format!("an absent header was not none: {:?}", absent.body));
            }
            let undeclared = httpv_fn(c, "httpv-rq:fn", &serde_json::json!([{"op": "header", "name": "x-httpv-undeclared"}]), &[("x-httpv-undeclared", "v")])?;
            httpv_status(&undeclared, 200, "an undeclared name")?;
            for want in ["ERR:invalid-input:", "request_headers"] {
                contains(&undeclared.body, want).map_err(|e| format!("an undeclared name must be an error naming request_headers: {e}"))?;
            }
            // The method of the request: GET for a function, POST for an action.
            let m = httpv_fn(c, "httpv-rq:fn", &serde_json::json!([{"op": "method"}]), &[])?;
            if m.body != "GET" {
                return Err(format!("a function's method() is {:?}", m.body));
            }
            let m = httpv_act(c, "httpv-rq:act", &serde_json::json!([{"op": "method"}]), &[])?;
            if m.body != "POST" {
                return Err(format!("an action's method() is {:?}", m.body));
            }
            // A single-value field on two lines is refused, or, where the platform combined the lines before the
            // server saw them, read joined by ", " (Request access, Values). Only a field the ceiling makes
            // single-value can show it; any other name has said all the rest above.
            if single.as_deref() != Some(n.as_str()) {
                return Ok(Note("the ceiling holds no single-value field; the two-line leg did not run".to_string()));
            }
            let twice = httpv_fn(c, "httpv-rq:fn", &serde_json::json!([{"op": "header", "name": n}]), &[(n.as_str(), "one"), (n.as_str(), "two")])?;
            repeated_field_outcome(twice.status, &problem_code(&twice), &twice.body).map(|o| Note(format!("{n} on two field lines: {o}")))
        });
    }

    // Request access: only the root frame of a route entry sees the request; a composed call sees the synthetic one.
    if has_composition {
        let name = httpv_readable_name(&ceiling, httpv_single_value_name(&ceiling).as_deref());
        r.run("OPT/HTTPV-REQUEST-FRAMES", tok, |c| {
            let Some(n) = name else {
                return Err(format!(
                    "{UNAVAILABLE}the server's ceiling holds no field this client can send to declare"
                ));
            };
            httpv_deploy(c, "httpv-rf:child", "function", &format!("&request_headers={n}"))?;
            httpv_deploy(c, "httpv-rf:parent", "function", &format!("&request_headers={n}&calls=httpv-rf:child"))?;
            let child =
                serde_json::json!([{"op": "header", "name": n}, {"op": "body", "value": "|m="}, {"op": "method"}]);
            let ops = serde_json::json!([
                {"op": "header", "name": n}, {"op": "body", "value": "|"},
                {"op": "compose", "route": "httpv-rf:child", "input": child.to_string()}
            ]);
            let r = httpv_fn(c, "httpv-rf:parent", &ops, &[(n.as_str(), "root-value")])?;
            httpv_status(&r, 200, "the parent")?;
            if r.body != "root-value||m=GET" {
                return Err(format!(
                    "the root frame must see the field and a composed frame none, with method GET: {:?}",
                    r.body
                ));
            }
            Ok(())
        });
    } else {
        r.absent("OPT/HTTPV-REQUEST-FRAMES", "composition");
    }

    // Declared query parameters (feature `verb-http-query`): a verb declares the names it reads in `request_query`; the probe's
    // `query` op appends request.query(name) (nothing when absent, or ERR:<code>:<message>;) and `query-all`
    // appends every value, in order, as "[" + values joined by "|" + "]".
    let has_query = r.features.contains("verb-http-query");
    // The query ops need `request.query`, which a server without the token refuses at upload, so they ride a second
    // fixture (`RESTACT_FIX_HTTP_QUERY`; a check SKIPs when it is unset) and the base probe stays deployable everywhere.
    if has_query {
        r.run("OPT/HTTPV-QUERY-READ", tok, |c| {
            httpq_deploy(c, "httpv-qr:fn", "function", "&request_query=tag,n")?;
            httpq_deploy(c, "httpv-qr:act", "action", "&request_query=tag,n")?;
            let ops = serde_json::json!([
                {"op": "query", "name": "tag"}, {"op": "body", "value": "|"}, {"op": "query-all", "name": "tag"}
            ]);
            let want = [("&tag=a&tag=b", "a|[a|b]"), ("", "|[]"), ("&tag=a+b%20c", "a b c|[a b c]"), ("&tag", "|[]")];
            for (q, body) in want {
                let r = httpv_fn_q(c, "httpv-qr:fn", &ops, q)?;
                httpv_status(&r, 200, &format!("a function with {q:?}"))?;
                if r.body != body {
                    return Err(format!("{q:?}: want {body:?}, got {:?}", r.body));
                }
            }
            let h = [("content-type", "application/json")];
            let r = c.send("POST", "/act/httpv-qr:act?tag=x&n=1", &h, Some(ops.to_string().as_bytes()))?;
            httpv_status(&r, 200, "an action")?;
            if r.body != "x|[x]" {
                return Err(format!("an action reads its declared parameter: {:?}", r.body));
            }
            // A function keeps input beside a declared name.
            let r =
                c.send("GET", &format!("/act/httpv-qr:fn?input={}&tag=z", form_enc(&ops.to_string())), &[], None)?;
            httpv_status(&r, 200, "input beside a declared name")?;
            if r.body != "z|[z]" {
                return Err(format!("input beside a declared name: {:?}", r.body));
            }
            Ok(())
        });
        r.run("OPT/HTTPV-QUERY-REFUSE", tok, |c| {
            httpv_deploy(c, "httpv-qx:fn", "function", "&request_query=tag")?;
            httpv_deploy(c, "httpv-qx:act", "action", "&request_query=tag")?;
            let ops = serde_json::json!([{"op": "body", "value": "httpv-q-ran-marker"}]);
            let refused = |r: &Resp, name: &str, what: &str| -> Result<(), String> {
                vnd_problem(r, 400, "invalid-input").map_err(|e| format!("{what}: {e}"))?;
                detail_names(r, name).map_err(|e| format!("{what}: {e}"))?;
                if r.body.contains("httpv-q-ran-marker") {
                    return Err(format!("{what}: the verb ran"));
                }
                Ok(())
            };
            refused(
                &httpv_fn_q(c, "httpv-qx:fn", &ops, "&tag=a&zz=1")?,
                "zz",
                "a declared name beside an undeclared one",
            )?;
            refused(&httpv_fn_q(c, "httpv-qx:fn", &ops, "&Tag=a")?, "Tag", "names are case-sensitive")?;
            refused(&httpv_fn_q(c, "httpv-qx:fn", &ops, "&_x=1")?, "_x", "a _ name")?;
            refused(&httpv_fn_q(c, "httpv-qx:fn", &ops, "&access_token=t")?, "access_token", "access_token")?;
            refused(&httpv_fn_q(c, "httpv-qx:fn", &ops, "&tag=%FF")?, "tag", "a declared value that is not UTF-8")?;
            let post = |q: &str| {
                c.send(
                    "POST",
                    &format!("/act/httpv-qx:act{q}"),
                    &[("content-type", "application/json")],
                    Some(ops.to_string().as_bytes()),
                )
            };
            refused(&post("?zz=1")?, "zz", "an action with an undeclared name")?;
            refused(&post("?input=x")?, "input", "input on an action")?;
            httpv_status(&post("?tag=a")?, 200, "control: a declared name on an action")
        });
        r.run("OPT/HTTPV-QUERY-STAR", tok, |c| {
            httpq_deploy(c, "httpv-qs:act", "action", "&request_query=tag,*")?;
            let ops = serde_json::json!([{"op": "query", "name": "tag"}]);
            let post = |q: &str, ops: &serde_json::Value| {
                c.send(
                    "POST",
                    &format!("/act/httpv-qs:act{q}"),
                    &[("content-type", "application/json")],
                    Some(ops.to_string().as_bytes()),
                )
            };
            let r = post("?tag=a&zz=1&yy=%FF", &ops)?;
            httpv_status(&r, 200, "* accepts and drops undeclared names")?;
            if r.body != "a" {
                return Err(format!("the declared value is read beside dropped ones: {:?}", r.body));
            }
            // The verb cannot read what the server dropped.
            let r = post("?zz=1", &serde_json::json!([{"op": "query", "name": "zz"}]))?;
            httpv_status(&r, 200, "a read of a dropped name")?;
            for want in ["ERR:invalid-input:", "request_query"] {
                contains(&r.body, want).map_err(|e| format!("a dropped name is an error naming request_query: {e}"))?;
            }
            // '*' admits neither a _ name nor access_token nor input on an action.
            for (q, name) in [("?_x=1", "_x"), ("?access_token=t", "access_token"), ("?input=x", "input")] {
                let r = post(q, &ops)?;
                vnd_problem(&r, 400, "invalid-input").map_err(|e| format!("{q}: {e}"))?;
                detail_names(&r, name).map_err(|e| format!("{q}: {e}"))?;
            }
            // The star is not a parameter name: a request that sends "*" under * is dropped, and one without it is refused.
            httpq_deploy(c, "httpv-qs:plain", "action", "&request_query=tag")?;
            let r = c.send(
                "POST",
                "/act/httpv-qs:plain?*=1",
                &[("content-type", "application/json")],
                Some(ops.to_string().as_bytes()),
            )?;
            vnd_problem(&r, 400, "invalid-input")
                .map_err(|e| format!("a parameter named * without the star declared: {e}"))
        });
        r.run("OPT/HTTPV-QUERY-DEPLOY", tok, |c| {
            httpv_deploy(c, "httpv-qd:ok", "action", "&request_query=tag")?;
            let seventeen = (1..=17).map(|i| format!("p{i}")).collect::<Vec<_>>().join(",");
            let vectors: Vec<(String, &str)> = vec![
                ("&http=true&request_query=input".into(), "request_query"),
                ("&http=true&request_query=access_token".into(), "request_query"),
                ("&http=true&request_query=_x".into(), "request_query"),
                ("&http=true&request_query=a,,b".into(), "request_query"),
                ("&http=true&request_query=a%20b".into(), "request_query"),
                (format!("&http=true&request_query={seventeen}"), "request_query"),
                ("&request_query=tag".into(), "request_query"),
            ];
            for (q, name) in vectors {
                let r = httpv_upload(c, "httpv-qd:bad", "action", &q)?;
                vnd_problem(&r, 400, "invalid-input").map_err(|e| format!("{q}: {e}"))?;
                detail_names(&r, name).map_err(|e| format!("{q}: {e}"))?;
            }
            Ok(())
        });
        if has_composition {
            r.run("OPT/HTTPV-QUERY-FRAMES", tok, |c| {
                httpq_deploy(c, "httpv-qf:child", "function", "&request_query=tag")?;
                httpq_deploy(c, "httpv-qf:parent", "function", "&request_query=tag&calls=httpv-qf:child")?;
                let child = serde_json::json!([{"op": "query", "name": "tag"}, {"op": "body", "value": "|m="}, {"op": "method"}]);
                let ops = serde_json::json!([
                    {"op": "query", "name": "tag"}, {"op": "body", "value": "|"},
                    {"op": "compose", "route": "httpv-qf:child", "input": child.to_string()}
                ]);
                let r = httpv_fn_q(c, "httpv-qf:parent", &ops, "&tag=root-value")?;
                httpv_status(&r, 200, "the parent")?;
                if r.body != "root-value||m=GET" {
                    return Err(format!("the root frame reads the parameter and a composed frame none: {:?}", r.body));
                }
                Ok(())
            });
        } else {
            r.absent("OPT/HTTPV-QUERY-FRAMES", "composition");
        }
        r.run("OPT/HTTPV-QUERY-DISCOVERY", tok, |c| {
            httpv_deploy(c, "httpv-qdisc:fn", "function", "&request_query=tag,n,*")?;
            let d = c.send("GET", "/.well-known/restact", &[], None)?;
            let v: serde_json::Value = serde_json::from_str(&d.body).map_err(|e| e.to_string())?;
            let found = v["verbs"]
                .as_array()
                .and_then(|a| a.iter().find(|e| e["route"].as_str() == Some("httpv-qdisc:fn")))
                .map(|e| &e["verb"])
                .ok_or("the verb is not in discovery")?;
            let names: Vec<&str> = found["httpVerb"]["requestQuery"]
                .as_array()
                .ok_or_else(|| format!("httpVerb.requestQuery is not a list: {}", found["httpVerb"]))?
                .iter()
                .filter_map(|n| n.as_str())
                .collect();
            if names != ["tag", "n", "*"] {
                return Err(format!("requestQuery must list the declared names then *: {names:?}"));
            }
            Ok(())
        });
    } else {
        for id in [
            "OPT/HTTPV-QUERY-READ",
            "OPT/HTTPV-QUERY-REFUSE",
            "OPT/HTTPV-QUERY-STAR",
            "OPT/HTTPV-QUERY-DEPLOY",
            "OPT/HTTPV-QUERY-FRAMES",
            "OPT/HTTPV-QUERY-DISCOVERY",
        ] {
            r.absent(id, "verb-http-query");
        }
    }

    // Discovery: `service.httpVerbs` carries the ceiling, lowercase, and never a name on the fixed deny.
    r.run("OPT/HTTPV-DISCOVERY-SERVICE", tok, |c| {
        let d = c.anonymous().send("GET", "/.well-known/restact", &[], None)?;
        let v: serde_json::Value = serde_json::from_str(&d.body).map_err(|e| e.to_string())?;
        let hv = v["service"]["httpVerbs"].as_object().ok_or("service.httpVerbs is missing or not an object")?;
        let names = hv
            .get("requestHeaders")
            .and_then(|a| a.as_array())
            .ok_or("service.httpVerbs.requestHeaders is missing or not an array")?;
        for n in names {
            let n = n.as_str().ok_or("a requestHeaders entry is not a string")?;
            if n != n.to_ascii_lowercase() {
                return Err(format!("requestHeaders names {n:?}, which is not lowercase"));
            }
            if [
                "authorization",
                "proxy-authorization",
                "cookie",
                "cookie2",
                "connection",
                "keep-alive",
                "proxy-connection",
                "te",
                "trailer",
                "transfer-encoding",
                "upgrade",
            ]
            .contains(&n)
            {
                return Err(format!("requestHeaders lists {n:?}, a name on the fixed deny"));
            }
        }
        // `webhookSchemes` is present only while the server advertises webhook-verification.
        // While it is advertised the list names the schemes the server verifies, each a string.
        let names_schemes = |s: &serde_json::Value| {
            s.as_array().is_some_and(|a| !a.is_empty() && a.iter().all(|n| n.as_str().is_some_and(|n| !n.is_empty())))
        };
        match (hv.get("webhookSchemes"), has_webhooks) {
            (None, false) => Ok(()),
            (Some(s), true) if names_schemes(s) => Ok(()),
            (Some(_), false) => Err("webhookSchemes is present while webhook-verification is not advertised".into()),
            (other, true) => Err(format!("webhook-verification is advertised and webhookSchemes is {other:?}")),
        }
    });

    // Webhook verification (HTTP Verbs extension, feature `webhook-verification`): each scheme the server lists
    // verifies a signed delivery and refuses the rest. The checks write their own key under the secrets mount
    // the harness names; with none named they skip.
    {
        let wtok = Level::Optional(WEBHOOK_TOKEN);
        let listed = webhook_schemes(&disc.body);
        let owner_run = r.features.contains("runs-as-owner");
        r.run("OPT/WEBHOOK-GITHUB", wtok, |c| webhook_scheme_check(c, "github", &listed, owner_run));
        r.run("OPT/WEBHOOK-STRIPE", wtok, |c| webhook_scheme_check(c, "stripe", &listed, owner_run));
        r.run("OPT/WEBHOOK-SLACK", wtok, |c| webhook_scheme_check(c, "slack", &listed, owner_run));
        r.run("OPT/WEBHOOK-STANDARD", wtok, |c| webhook_scheme_check(c, "standard-webhooks", &listed, owner_run));
        r.run("OPT/WEBHOOK-METHOD", wtok, |c| webhook_method_check(c, owner_run));
        if gate(r, "OPT/WEBHOOK-IN-FLIGHT", "object-data-access") {
            r.run("OPT/WEBHOOK-IN-FLIGHT", wtok, |c| webhook_in_flight_check(c, &listed, owner_run));
        }
    }

    // Discovery: an HTTP verb's descriptor carries `httpVerb`, and names the world and interfaces it imports.
    {
        let name = httpv_single_value_name(&ceiling);
        r.run("OPT/HTTPV-DISCOVERY-VERB", tok, |c| {
            let declared = name.map(|n| format!("&request_headers={n}")).unwrap_or_default();
            httpv_deploy(
                c,
                "httpv-dv:fn",
                "function",
                &format!("{declared}&produces=text/plain&http_produces=text/csv&redirects=same-origin"),
            )?;
            let d = c.send("GET", "/.well-known/restact", &[], None)?;
            let v: serde_json::Value = serde_json::from_str(&d.body).map_err(|e| e.to_string())?;
            let entry = v["verbs"]
                .as_array()
                .and_then(|a| a.iter().find(|e| e["route"].as_str() == Some("httpv-dv:fn")))
                .ok_or("the deployed verb is missing from discovery")?;
            let hv = entry["verb"]["httpVerb"].as_object().ok_or_else(|| {
                format!("the verb's descriptor has no httpVerb object: {}", truncate(&entry["verb"].to_string()))
            })?;
            let names: Vec<&str> = hv
                .get("requestHeaders")
                .and_then(|a| a.as_array())
                .ok_or("httpVerb.requestHeaders missing")?
                .iter()
                .filter_map(|n| n.as_str())
                .collect();
            if declared.is_empty() != names.is_empty() || names.iter().any(|n| *n != n.to_ascii_lowercase()) {
                return Err(format!("httpVerb.requestHeaders is {names:?} for the declaration {declared:?}"));
            }
            let produces: Vec<String> = hv
                .get("produces")
                .and_then(|a| a.as_array())
                .ok_or("httpVerb.produces missing")?
                .iter()
                .filter_map(|n| n.as_str().map(|s| s.to_ascii_lowercase()))
                .collect();
            if produces.first().map(|p| p.starts_with("text/plain")) != Some(true)
                || !produces.iter().any(|p| p.starts_with("text/csv"))
            {
                return Err(format!("httpVerb.produces is {produces:?}; want the produces type first, then text/csv"));
            }
            if hv.get("redirects").and_then(|g| g.as_str()) != Some("same-origin") {
                return Err(format!("httpVerb.redirects is {:?}", hv.get("redirects")));
            }
            if hv.contains_key("verify") {
                return Err("an unverified verb's httpVerb names a verify scheme".into());
            }
            let caps = &entry["verb"]["capabilities"];
            httpv_descriptor_world(caps)?;
            Ok(())
        });
    }

    // The MCP facet's `call_action` returns the server-written object with the status, whatever the status, and a
    // tool error from 400 up; both tokens are needed.
    if has_mcp {
        r.run("OPT/HTTPV-MCP-RESPONSE", tok, |c| {
            httpv_deploy(c, "httpv-mc:act", "action", "&produces=application/json")?;
            let created = serde_json::json!([
                {"op": "set-status", "value": 201}, httpv_set_header("Location", "/httpv-mc/1"), {"op": "body", "value": "{\"a\":1}"}
            ]);
            let res = httpv_call_action(c, "httpv-mc:act", &created)?;
            if res["isError"].as_bool() == Some(true) {
                return Err(format!("a 201 is a tool error: {}", truncate(&res.to_string())));
            }
            let sc = &res["structuredContent"];
            if sc["status"].as_u64() != Some(201) {
                return Err(format!("structuredContent.status is not the number 201: {}", truncate(&res.to_string())));
            }
            if !sc["location"].as_str().unwrap_or_default().ends_with("/httpv-mc/1") {
                return Err(format!("structuredContent.location is not the Location sent: {sc}"));
            }
            if sc["body"] != serde_json::json!({"a": 1}) {
                return Err(format!("structuredContent.body is not the verb's JSON body: {sc}"));
            }
            let text = res["content"][0]["text"].as_str().unwrap_or_default();
            if !text.starts_with("the verb answered 201; Location: ") {
                return Err(format!("the first content item does not begin \"the verb answered 201; Location: \": {text:?}"));
            }
            let meta = &res["_meta"]["restact/http-response"];
            if meta["status"].as_u64() != Some(201) || meta["location"].is_null() || meta["contentType"].is_null() {
                return Err(format!("_meta[\"restact/http-response\"] lacks status, location or contentType: {}", truncate(&res["_meta"].to_string())));
            }
            // A status of 400 or more is a tool error, and the verb's own body is never taken for a refusal.
            let failed = httpv_with_status(404, serde_json::json!([{"op": "body", "value": "{\"why\":\"mine\"}"}]));
            let res = httpv_call_action(c, "httpv-mc:act", &failed)?;
            if res["isError"].as_bool() != Some(true) {
                return Err(format!("a 404 from the verb is not a tool error: {}", truncate(&res.to_string())));
            }
            let sc = &res["structuredContent"];
            if sc["status"].as_u64() != Some(404) || sc["body"] != serde_json::json!({"why": "mine"}) {
                return Err(format!("structuredContent of a 404 is not {{status, body}} of the verb: {sc}"));
            }
            let text = res["content"][0]["text"].as_str().unwrap_or_default();
            if !text.starts_with("the verb answered 404") || !text.contains("; its content follows (the verb's own, not a refusal of the server)") {
                return Err(format!("the first content item of a 404 is {text:?}"));
            }
            Ok(())
        });
        // A body that is not valid UTF-8 is never text: `body` is absent and the bytes ride base64-encoded in a
        // content item after the first (image, audio, else an embedded resource at the invoked route's URI).
        r.run("OPT/HTTPV-MCP-BINARY", tok, |c| {
            httpv_deploy(
                c,
                "httpv-mb:act",
                "action",
                "&produces=image/png&http_produces=audio/mpeg,application/octet-stream,text/plain",
            )?;
            let call = |ctype: &str, hex: &str| {
                let ops = serde_json::json!([
                    {"op": "set-content-type", "value": ctype}, {"op": "body-hex", "value": hex}
                ]);
                httpv_call_action(c, "httpv-mb:act", &ops)
            };
            let item = |res: &serde_json::Value, what: &str| -> Result<serde_json::Value, String> {
                if res["isError"].as_bool() == Some(true) {
                    return Err(format!(
                        "{what}: a 200 with binary content is a tool error: {}",
                        truncate(&res.to_string())
                    ));
                }
                if res["structuredContent"]["status"].as_u64() != Some(200) {
                    return Err(format!("{what}: structuredContent.status is not 200: {}", truncate(&res.to_string())));
                }
                if res["structuredContent"].get("body").is_some() {
                    return Err(format!(
                        "{what}: structuredContent.body is present for a body that is not valid UTF-8: {}",
                        truncate(&res.to_string())
                    ));
                }
                if res.to_string().contains('\u{fffd}') {
                    return Err(format!(
                        "{what}: a lossy text decode of the bytes reached the result: {}",
                        truncate(&res.to_string())
                    ));
                }
                let text = res["content"][0]["text"].as_str().unwrap_or_default();
                if !text.starts_with("the verb answered 200") {
                    return Err(format!("{what}: the first content item is not the lead sentence: {text:?}"));
                }
                Ok(res["content"][1].clone())
            };
            let img = item(&call("image/png", "89504e47ff00fe")?, "image")?;
            if img["type"] != "image" || img["mimeType"] != "image/png" || img["data"] != "iVBOR/8A/g==" {
                return Err(format!(
                    "image/png bytes are not an image item with their base64: {}",
                    truncate(&img.to_string())
                ));
            }
            let aud = item(&call("audio/mpeg", "fffb9044c0")?, "audio")?;
            if aud["type"] != "audio" || aud["mimeType"] != "audio/mpeg" || aud["data"] != "//uQRMA=" {
                return Err(format!(
                    "audio/mpeg bytes are not an audio item with their base64: {}",
                    truncate(&aud.to_string())
                ));
            }
            let blob = item(&call("application/octet-stream", "25504446ff00c3")?, "resource")?;
            let res = &blob["resource"];
            if blob["type"] != "resource"
                || res["blob"] != "JVBERv8Aww=="
                || res["mimeType"] != "application/octet-stream"
                || !res["uri"].as_str().is_some_and(|u| u.contains("httpv-mb:act"))
            {
                return Err(format!(
                    "other bytes are not an embedded resource at the route's URI: {}",
                    truncate(&blob.to_string())
                ));
            }
            // The control: valid UTF-8 keeps `body` and is a text item, so the rule above is about the bytes.
            let text = call("text/plain", "68c3a96c6c6f")?;
            if text["structuredContent"]["body"] != "h\u{e9}llo" || text["content"][1]["text"] != "h\u{e9}llo" {
                return Err(format!("valid UTF-8 lost its body or its text item: {}", truncate(&text.to_string())));
            }
            Ok(())
        });
    } else {
        r.absent("OPT/HTTPV-MCP-RESPONSE", "mcp-facet");
        r.absent("OPT/HTTPV-MCP-BINARY", "mcp-facet");
    }
}

/// Whether the server dispatches bare-path accessors by default (the advertised `accessorDispatch` flag).
fn r_has_dispatch(c: &Client) -> bool {
    c.anonymous()
        .send("GET", "/.well-known/restact", &[], None)
        .ok()
        .and_then(|d| serde_json::from_str::<serde_json::Value>(&d.body).ok())
        .and_then(|v| v["service"]["accessorDispatch"].as_bool())
        .unwrap_or(false)
}

/// The four members of a caller's own access (`GET <path>?meta=access`) as read, write, delete, manage; others are ignored.
fn access_bits(r: &Resp) -> Result<[bool; 4], String> {
    status(r, 200)?;
    if !r.ctype.as_deref().unwrap_or("").starts_with("application/json") {
        return Err(format!("content-type {:?} (wanted application/json)", r.ctype));
    }
    let v: serde_json::Value =
        serde_json::from_str(&r.body).map_err(|e| format!("not JSON ({e}): {}", truncate(&r.body)))?;
    let mut out = [false; 4];
    for (i, k) in ["read", "write", "delete", "manage"].iter().enumerate() {
        out[i] = v[*k].as_bool().ok_or_else(|| format!("no boolean `{k}` in {}", truncate(&r.body)))?;
    }
    Ok(out)
}

fn want_access(r: &Resp, want: [bool; 4], what: &str) -> Result<(), String> {
    let got = access_bits(r).map_err(|e| format!("{what}: {e}"))?;
    if got == want {
        Ok(())
    } else {
        Err(format!("{what}: [read, write, delete, manage] = {got:?}, wanted {want:?}"))
    }
}

/// The problem `type` of a refusal body, or `None` when it is not a JSON problem document.
fn problem_type(r: &Resp) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(&r.body).ok()?;
    v["type"].as_str().map(str::to_string)
}

/// The facet refuses a caller who may not read as a plain `GET` of the same path does: the same status, content type,
/// problem type and `restact_code` (the wording of `detail` is the server's own). Both must be problem documents
/// carrying a code, `not-found` for the `GET` as the checks on a hidden object require.
fn same_refusal_as_get(c: &Client, auth: &str, path: &str, what: &str) -> Result<(), String> {
    let h = [("authorization", auth)];
    let plain = c.send("GET", path, &h, None)?;
    status(&plain, 404).map_err(|e| format!("{what}, control GET: {e}"))?;
    let facet = c.send("GET", &format!("{path}?meta=access"), &h, None)?;
    if problem_code(&plain) != "not-found" {
        return Err(format!("{what}, control GET: restact_code {:?} (wanted \"not-found\")", problem_code(&plain)));
    }
    if facet.status != plain.status
        || facet.ctype != plain.ctype
        || problem_type(&facet) != problem_type(&plain)
        || problem_code(&facet) != problem_code(&plain)
    {
        return Err(format!(
            "{what}: the facet answered {} {} but GET answered {} {}",
            facet.status,
            truncate(&facet.body),
            plain.status,
            truncate(&plain.body)
        ));
    }
    Ok(())
}

/// `OPT/CODE-OVERRIDE-*`: saving code at a path that only inherits its verb creates the caller's own definition there.
fn code_override_checks(r: &mut Runner, alice: Option<String>, bob: Option<String>) {
    const TOK: &str = "code-management";
    let (Some(alice), Some(bob)) = (alice, bob) else {
        for id in [
            "OPT/CODE-OVERRIDE-01",
            "OPT/CODE-OVERRIDE-02",
            "OPT/CODE-OVERRIDE-03",
            "OPT/CODE-OVERRIDE-04",
            "OPT/CODE-OVERRIDE-05",
            "OPT/CODE-OVERRIDE-06",
        ] {
            r.skip(id, "no auth tokens (set RESTACT_TOKEN_ALICE/BOB)");
        }
        return;
    };
    let ah = format!("Bearer {alice}");
    let bh = format!("Bearer {bob}");
    let (ah, bh) = (ah.as_str(), bh.as_str());

    // `{o}/{id}:v` owned by alice. A coupled host also needs the caller to own the object saved at.
    let parent = |c: &Client, extra: &str| -> Result<String, String> {
        let o = format!("confco-{}", run_uid());
        if client::coupled() {
            let open = br#"{"$policy":{"read":["public"],"write":["public"]}}"#;
            let json = "application/json";
            stored(&c.send(
                "PUT",
                &format!("/act/{o}"),
                &[("authorization", ah), ("content-type", json)],
                Some(open),
            )?)?;
            for (id, who) in [("1", ah), ("2", bh), ("3", bh), ("4", ah)] {
                let h = [("authorization", who), ("content-type", json)];
                stored(&c.send("PUT", &format!("/act/{o}/{id}"), &h, Some(br#"{"k":"v"}"#))?)?;
            }
        }
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let h = [("authorization", ah), ("content-type", "application/wasm")];
        let dep = format!("/act/modules?verb={o}/%7Bid%7D:v&kind=action{extra}");
        status(&c.send("POST", &dep, &h, Some(&demo))?, 201)?;
        Ok(o)
    };
    let save = |c: &Client, auth: &str, path: &str| -> Result<Resp, String> {
        let code = fixture("RESTACT_FIX_WC")?;
        let h = [("authorization", auth), ("content-type", "application/wasm")];
        c.send("PUT", &format!("/act/{path}/code"), &h, Some(&code))
    };
    let code_of = |c: &Client, auth: &str, path: &str| -> Result<Resp, String> {
        c.send("GET", &format!("/act/{path}/code"), &[("authorization", auth)], None)
    };
    let open_read = |c: &Client, o: &str| -> Result<(), String> {
        let h = [("authorization", ah), ("content-type", "application/json")];
        let p = format!("/act/{o}/%7Bid%7D:v/policy");
        let r = c.send("PUT", &p, &h, Some(br#"{"read":["public"]}"#))?;
        if (200..300).contains(&r.status) {
            Ok(())
        } else {
            Err(format!("{UNAVAILABLE}the owner could not open the code to readers (got {})", r.status))
        }
    };

    r.run("OPT/CODE-OVERRIDE-01", Level::Optional(TOK), |c| {
        let o = parent(c, "")?;
        let above = format!("{o}/%7Bid%7D:v");
        let before = code_of(c, ah, &above)?;
        status(&before, 200)?;
        status(&save(c, ah, &format!("{o}/1:v"))?, 201)?;
        let here = code_of(c, ah, &format!("{o}/1:v"))?;
        status(&here, 200)?;
        if here.body == before.body {
            return Err("the saved code is not served at the path".into());
        }
        if code_of(c, ah, &above)?.body != before.body {
            return Err("saving at a path changed the inherited definition".into());
        }
        Ok(())
    });
    r.run("OPT/CODE-OVERRIDE-02", Level::Optional(TOK), |c| {
        let o = parent(c, "")?;
        let path = format!("{o}/1:v");
        status(&save(c, ah, &path)?, 201)?;
        let again = save(c, ah, &path)?;
        if !(200..300).contains(&again.status) || again.status == 201 {
            return Err(format!("a second save edits the definition, got {}", again.status));
        }
        Ok(())
    });
    r.run("OPT/CODE-OVERRIDE-03", Level::Optional(TOK), |c| {
        let o = parent(c, "")?;
        let path = format!("{o}/1:nothing");
        let res = save(c, ah, &path)?;
        status(&res, 404).and_then(|_| contains(&res.body, "not-found"))?;
        status(&code_of(c, ah, &path)?, 404)
    });
    r.run("OPT/CODE-OVERRIDE-04", Level::Optional(TOK), |c| {
        let o = parent(c, "")?;
        open_read(c, &o)?;
        let path = format!("{o}/2:v");
        status(&save(c, bh, &path)?, 201)?;
        let again = save(c, bh, &path)?;
        if !(200..300).contains(&again.status) {
            return Err(format!("the saver owns the new definition, got {} on their next save", again.status));
        }
        status(&save(c, ah, &path)?, 403).map_err(|e| format!("the inherited owner must not write it: {e}"))
    });
    r.run("OPT/CODE-OVERRIDE-05", Level::Optional(TOK), |c| {
        let o = parent(c, "")?;
        let path = format!("{o}/3:v");
        let read = code_of(c, bh, &path)?;
        if read.status == 200 {
            return Err(format!("{UNAVAILABLE}a fresh definition's code is readable by others here"));
        }
        status(&save(c, bh, &path)?, read.status)?;
        let above = code_of(c, ah, &format!("{o}/%7Bid%7D:v"))?;
        if code_of(c, ah, &path)?.body != above.body {
            return Err("a refused save defined something at the path".into());
        }
        Ok(())
    });
    if r.features.contains("runs-as-owner") {
        r.run("OPT/CODE-OVERRIDE-06", Level::Optional(TOK), |c| {
            let o = parent(c, "&runs_as=owner")?;
            status(&save(c, ah, &format!("{o}/4:v"))?, 409)
        });
    } else {
        r.skip("OPT/CODE-OVERRIDE-06", "runs-as-owner is not advertised");
    }
}

/// `OPT/OBJACCESS-*`: a caller's own access to an object, answered without the side effect of trying.
fn object_access_checks(r: &mut Runner, alice: Option<String>, bob: Option<String>) {
    const TOK: &str = "object-access-read";
    let (Some(alice), Some(bob)) = (alice, bob) else {
        for id in [
            "OPT/OBJACCESS-01",
            "OPT/OBJACCESS-02",
            "OPT/OBJACCESS-03",
            "OPT/OBJACCESS-04",
            "OPT/OBJACCESS-05",
            "OPT/OBJACCESS-06",
            "OPT/OBJACCESS-INHERIT-01",
            "OPT/OBJACCESS-SCOPE-01",
            "OPT/OBJACCESS-GRANT-01",
        ] {
            r.skip(id, "no auth tokens (set RESTACT_TOKEN_ALICE/BOB)");
        }
        return;
    };
    let ah = format!("Bearer {alice}");
    let bh = format!("Bearer {bob}");
    let (ah, bh) = (ah.as_str(), bh.as_str());
    let aj = [("authorization", ah), ("content-type", "application/json")];
    let public_read = r#"{"k":"v","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}"#;
    let facet = |c: &Client, auth: &str, path: &str| {
        c.send("GET", &format!("{path}?meta=access"), &[("authorization", auth)], None)
    };

    r.run("OPT/OBJACCESS-01", Level::Optional(TOK), |c| {
        let p = format!("/act/confacc{}/own", run_uid());
        stored(&c.send("PUT", &p, &aj, Some(public_read.as_bytes()))?)?;
        want_access(&facet(c, ah, &p)?, [true; 4], "the owner")
    });
    r.run("OPT/OBJACCESS-02", Level::Optional(TOK), |c| {
        let p = format!("/act/confacc{}/reader", run_uid());
        stored(&c.send("PUT", &p, &aj, Some(public_read.as_bytes()))?)?;
        want_access(&facet(c, bh, &p)?, [true, false, false, false], "a reader who may not write")
    });
    r.run("OPT/OBJACCESS-03", Level::Optional(TOK), |c| {
        same_refusal_as_get(c, bh, &format!("/act/confacc{}/absent", run_uid()), "a missing object")
    });
    r.run("OPT/OBJACCESS-04", Level::Optional(TOK), |c| {
        let uid = run_uid();
        // A write-only caller is a non-reader too: it gets the same `404` as its `GET`.
        for (name, policy) in [
            ("hidden", r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#),
            ("dropbox", r#"{"read":["owner"],"write":["public"],"delete":["owner"]}"#),
        ] {
            let p = format!("/act/confacc{uid}/{name}");
            stored(&c.send("PUT", &p, &aj, Some(format!(r#"{{"k":"v","$policy":{policy}}}"#).as_bytes()))?)?;
            same_refusal_as_get(c, bh, &p, name)?;
        }
        Ok(())
    });
    r.run("OPT/OBJACCESS-05", Level::Optional(TOK), |c| {
        let p = format!("/act/confacc{}/open", run_uid());
        let open = r#"{"k":"v","$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}"#;
        stored(&c.send("PUT", &p, &aj, Some(open.as_bytes()))?)?;
        // Writing is open to everyone; managing the policy and deleting stay the owner's.
        want_access(&facet(c, bh, &p)?, [true, true, false, false], "a non-owner on a write-public object")
    });
    r.run("OPT/OBJACCESS-06", Level::Optional(TOK), |c| {
        let p = format!("/act/confacc{}/hdr", run_uid());
        stored(&c.send("PUT", &p, &aj, Some(public_read.as_bytes()))?)?;
        let got = facet(c, ah, &p)?;
        access_bits(&got)?;
        if got.etag.is_some() || !got.header_values("etag").is_empty() {
            return Err(format!("the answer depends on the credential and carries an ETag: {:?}", got.etag));
        }
        let cc = got.cache_control.as_deref().unwrap_or("");
        if !cc.to_ascii_lowercase().contains("no-store") {
            return Err(format!("Cache-Control {cc:?} (wanted no-store)"));
        }
        Ok(())
    });

    // A governing anchor: an editor named by the anchor's policy writes through it, and still does not manage or delete.
    if gate(r, "OPT/OBJACCESS-INHERIT-01", TOK) && gate(r, "OPT/OBJACCESS-INHERIT-01", "object-policy-inheritance") {
        r.run("OPT/OBJACCESS-INHERIT-01", Level::Optional(TOK), |c| {
            let anchor = format!("/act/confaccinh{}", run_uid());
            let child = format!("{anchor}/pages/p1");
            let policy = r#"{"$policy":{"inherit":true,"read":["owner","sub:bob"],"write":["owner","sub:bob"],"delete":["owner"]}}"#;
            stored(&c.send("PUT", &anchor, &aj, Some(policy.as_bytes()))?)?;
            stored(&c.send("PUT", &child, &aj, Some(br#"{"body":"x"}"#))?)?;
            want_access(&facet(c, bh, &child)?, [true, true, false, false], "an editor through the anchor")?;
            want_access(&facet(c, ah, &child)?, [true; 4], "the anchor's owner")
        });
    }

    // A write scope bounds the write side of the answer exactly as it bounds the writes, and the answer echoes it.
    if gate(r, "OPT/OBJACCESS-SCOPE-01", TOK) && gate(r, "OPT/OBJACCESS-SCOPE-01", "invocation-write-scope") {
        r.run("OPT/OBJACCESS-SCOPE-01", Level::Optional(TOK), |c| {
            let uid = run_uid();
            let rel = format!("confaccws{uid}/a");
            let p = format!("/act/{rel}");
            stored(&c.send("PUT", &p, &aj, Some(public_read.as_bytes()))?)?;
            let with_scope = |scope: &str| {
                c.send(
                    "GET",
                    &format!("{p}?meta=access"),
                    &[("authorization", ah), ("restact-write-scope", scope)],
                    None,
                )
            };
            let outside = with_scope(&format!("\"confaccws{uid}/elsewhere\""))?;
            want_access(&outside, [true, false, false, false], "outside the write scope")?;
            if outside.header_values("restact-write-scope").is_empty() {
                return Err("the answer to a scoped request does not echo Restact-Write-Scope".into());
            }
            want_access(&with_scope(&format!("\"{rel}\""))?, [true; 4], "inside the write scope")?;
            want_access(&facet(c, ah, &p)?, [true; 4], "control: no scope")
        });
    }

    // A read-only grant never reports a write-side right; the same grant made writable does.
    if gate(r, "OPT/OBJACCESS-GRANT-01", TOK) && gate(r, "OPT/OBJACCESS-GRANT-01", "delegated-tokens") {
        r.run("OPT/OBJACCESS-GRANT-01", Level::Optional(TOK), |c| {
            let reap = Reap::new();
            let res = (|| {
                let p = format!("/act/confaccgr{}/own", run_uid());
                stored(&c.send("PUT", &p, &aj, Some(public_read.as_bytes()))?)?;
                let (_, ro, _) = grant_and_exchange(c, &reap, ah, "bob", bh, r#","read_only":true"#)?;
                want_access(&facet(c, &ro, &p)?, [true, false, false, false], "a read-only grant")?;
                let (_, rw, _) = grant_and_exchange(c, &reap, ah, "bob", bh, r#","read_only":false"#)?;
                want_access(&facet(c, &rw, &p)?, [true; 4], "a write grant, the user's own rights")
            })();
            reap.reap(c);
            res
        });
    }
}

// ---- rules with no other check ------------------------------------------------------------------

/// Core "The reference upload": an unknown query parameter refuses the whole deployment. The `errors` entry naming it
/// is a SHOULD, so its absence is a warning.
fn unknown_deploy_parameter_check(c: &Client) -> Result<Should, String> {
    let route = format!("confparam{}:v", run_uid());
    let outcome = unknown_deploy_parameter(c, &route);
    // A server that wrongly accepted the deploy holds the verb.
    if outcome.is_err() {
        remove_fixtures(c, &[], &[&format!("/act/{route}/code")]);
    }
    outcome
}

fn unknown_deploy_parameter(c: &Client, route: &str) -> Result<Should, String> {
    const NAME: &str = "conf_unknown";
    let wc = fixture("RESTACT_FIX_WC")?;
    let path = format!("/act/modules?verb={route}&kind=function&{NAME}=1");
    let r = c.send("POST", &path, &[("content-type", "application/wasm")], Some(&wc))?;
    vnd_problem(&r, 400, "invalid-input")
        .map_err(|e| format!("a deploy with an unrecognized parameter '{NAME}': {e}"))?;
    let problem = json_of(&r);
    if !problem["detail"].as_str().is_some_and(|d| d.contains(NAME)) {
        return Err(format!("the refusal's detail must name the parameter '{NAME}': {}", truncate(&r.body)));
    }
    let probe = c.send("GET", &qin(&format!("/act/{route}"), "a"), &[], None)?;
    status(&probe, 404).map_err(|e| format!("a refused deployment still deployed the verb: {e}"))?;
    let named = problem["errors"].as_array().is_some_and(|a| a.iter().any(|e| e["source"]["parameter"] == NAME));
    Ok(Should((!named).then(|| format!("no `errors` entry whose source.parameter is '{NAME}' (a SHOULD)"))))
}

/// Core "Verb properties (the program itself)": a parameter that nobody defined for a property is refused and named,
/// and changes nothing. Asked of each property that serves `GET` and, where the server `deploys` by the reference
/// upload, of the `PUT` of a verb's policy and the `DELETE` of its code. The `errors` entry naming the parameter is a
/// SHOULD.
fn property_query_check(c: &Client, deploys: bool) -> Result<Should, String> {
    let mut asked = false;
    let mut unnamed = None;
    for property in ["code", "policy", "meta", "props", "history"] {
        let path = format!("/act/conf:wc/{property}");
        if !property_offers(c, "conf:wc", property, "GET")? || c.send("GET", &path, &[], None)?.status != 200 {
            continue;
        }
        asked = true;
        unnamed = property_refuses_query(c, "GET", &path, None)?.or(unnamed);
    }
    let puts = deploys && property_offers(c, "conf:wc", "policy", "PUT")?;
    let deletes = deploys && property_offers(c, "conf:wc", "code", "DELETE")?;
    if puts || deletes {
        let route = format!("confvprop{}:v", run_uid());
        let outcome = property_query_writes(c, &route, puts, deletes);
        remove_fixtures(c, &[], &[&format!("/act/{route}/code")]);
        asked = true;
        unnamed = outcome?.or(unnamed);
    }
    if !asked {
        return Err(format!(
            "{UNAVAILABLE}no verb property answered a GET for conf:wc, and none can be asked to PUT or DELETE"
        ));
    }
    Ok(Should(unnamed))
}

/// Whether `OPTIONS` on a deployed verb's property names `method`. A refusal other than `404` is an error.
fn property_offers(c: &Client, route: &str, property: &str, method: &str) -> Result<bool, String> {
    let got = c.send("OPTIONS", &format!("/act/{route}/{property}"), &[], None)?;
    match property_answer(&got, property, &[method]) {
        Ok(()) => Ok(true),
        Err(e) if Runner::unavailable(&e).is_some() => Ok(false),
        Err(e) => Err(e),
    }
}

fn property_query_writes(c: &Client, route: &str, puts: bool, deletes: bool) -> Result<Option<String>, String> {
    let wc = fixture("RESTACT_FIX_WC")?;
    let path = format!("/act/modules?verb={route}&kind=function");
    deploy_replaced(&c.send("POST", &path, &[("content-type", "application/wasm")], Some(&wc))?)?;
    let mut unnamed = None;
    if puts {
        let path = format!("/act/{route}/policy");
        // A server may take the PUT and not serve the policy to a GET, so there is then nothing to compare.
        let policy = || c.send("GET", &path, &[], None).map(|r| (r.status == 200).then(|| json_of(&r)));
        let before = policy()?;
        let sent = br#"{"execute":["owner","role:confvprop"]}"#;
        unnamed = property_refuses_query(c, "PUT", &path, Some(sent))?;
        if before.is_some() && policy()? != before {
            return Err("a refused PUT of a verb's policy changed the policy".into());
        }
    }
    if deletes {
        unnamed = property_refuses_query(c, "DELETE", &format!("/act/{route}/code"), None)?.or(unnamed);
        status(&c.send("GET", &qin(&format!("/act/{route}"), "a"), &[], None)?, 200)
            .map_err(|e| format!("a refused DELETE of a verb's code removed the verb: {e}"))?;
    }
    Ok(unnamed)
}

/// Sends `method` to a property with each kind of unknown name. `Some` is a refusal with no `errors` entry for it.
fn property_refuses_query(c: &Client, method: &str, path: &str, body: Option<&[u8]>) -> Result<Option<String>, String> {
    const VALUE: &str = "conf-secret-value";
    let headers: &[(&str, &str)] = if body.is_some() { &[("content-type", "application/json")] } else { &[] };
    let mut unnamed = None;
    for (sent, name) in [("zz", "zz"), ("%7Az", "zz"), ("access_token", "access_token"), ("_x", "_x"), ("%5Fx", "_x")] {
        let what = format!("{method} {path}?{sent}=");
        let r = c.send(method, &format!("{path}?{sent}={VALUE}"), headers, body)?;
        vnd_problem(&r, 400, "invalid-input").map_err(|e| format!("{what}: {e}"))?;
        detail_names(&r, name).map_err(|e| format!("{what}: {e}"))?;
        if r.body.contains(VALUE) {
            return Err(format!("{what}: the refusal echoes the value: {}", truncate(&r.body)));
        }
        let errors = json_of(&r)["errors"].clone();
        if !errors.as_array().is_some_and(|a| a.iter().any(|e| e["source"]["parameter"] == name)) {
            unnamed = Some(format!("{what}: no `errors` entry whose source.parameter is '{name}' (a SHOULD)"));
        }
    }
    Ok(unnamed)
}

/// Core "The reference upload": `kind` has no default, so an upload without it deploys nothing, for a new verb and
/// over a deployed one.
fn deploy_kind_required_check(c: &Client) -> Result<(), String> {
    let ns = format!("confkind{}", run_uid());
    let outcome = deploy_kind_required(c, &ns);
    // `new` is held only by a server that wrongly accepted the deploy.
    remove_fixtures(c, &[], &[&format!("/act/{ns}:new/code"), &format!("/act/{ns}:old/code")]);
    outcome
}

fn deploy_kind_required(c: &Client, ns: &str) -> Result<(), String> {
    let wc = fixture("RESTACT_FIX_WC")?;
    let ct = [("content-type", "application/wasm")];
    let without_kind = |route: &str| -> Result<(), String> {
        let r = c.send("POST", &format!("/act/modules?verb={route}"), &ct, Some(&wc))?;
        vnd_problem(&r, 400, "invalid-input")?;
        let detail = json_of(&r)["detail"].as_str().unwrap_or("").to_string();
        match ["kind", "function", "action"].iter().find(|w| !detail.contains(**w)) {
            Some(w) => {
                Err(format!("the refusal's detail must name kind and both its values; it lacks '{w}': {detail}"))
            }
            None => Ok(()),
        }
    };

    let new = format!("{ns}:new");
    without_kind(&new).map_err(|e| format!("a new verb uploaded without kind: {e}"))?;
    status(&c.send("GET", &qin(&format!("/act/{new}"), "a"), &[], None)?, 404)
        .map_err(|e| format!("a refused upload without kind still deployed the verb: {e}"))?;

    let old = format!("{ns}:old");
    let deployed = c.send("POST", &format!("/act/modules?verb={old}&kind=function"), &ct, Some(&wc))?;
    deploy_replaced(&deployed)?;
    let call = qin(&format!("/act/{old}"), "one two");
    let before = c.send("GET", &call, &[], None)?;
    status(&before, 200)?;
    without_kind(&old).map_err(|e| format!("a replacement uploaded without kind: {e}"))?;
    let after = c.send("GET", &call, &[], None)?;
    status(&after, 200).map_err(|e| format!("a refused replacement must leave the old verb running: {e}"))?;
    if after.body != before.body {
        return Err("a refused replacement changed what the old verb answers".into());
    }
    Ok(())
}

/// Core "Grammar": on the verb-property plane `%7Bid%7D` names a definition pattern's wildcard. Only a write tells
/// the two readings apart, since an object named `{id}` resolves through the wildcard under either.
fn wildcard_property_write_check(c: &Client) -> Result<(), String> {
    let wc = fixture("RESTACT_FIX_WC")?;
    // Asked on a concrete verb: a server that reads `%7Bid%7D` literally would answer `404` there and skip.
    properties_take(c, &[], "conf:wc", &[("policy", &["PUT"]), ("code", &["DELETE"])])?;
    let ns = format!("confwild{}", run_uid());
    let outcome = wildcard_property_writes(c, &ns, &wc);
    remove_fixtures(c, &[], &[&format!("/act/{ns}/%7Bid%7D:v/code"), &format!("/act/{ns}/1")]);
    outcome
}

fn wildcard_property_writes(c: &Client, ns: &str, wc: &[u8]) -> Result<(), String> {
    let route = format!("{ns}/{{id}}:v");
    let property = format!("/act/{ns}/%7Bid%7D:v");
    let deploy = format!("/act/modules?verb={ns}/%7Bid%7D:v&kind=function");
    deploy_replaced(&c.send("POST", &deploy, &[("content-type", "application/wasm")], Some(wc))?)?;
    let json = [("content-type", "application/json")];
    // A server may need the sibling object before a verb answers on it; one without a data plane refuses this.
    let _ = c.send("PUT", &format!("/act/{ns}/1"), &json, Some(br#"{"k":"v"}"#));
    let sibling = qin(&format!("/act/{ns}/1:v"), "one two");
    status(&c.send("GET", &sibling, &[], None)?, 200)
        .map_err(|e| format!("the wildcard definition does not serve the sibling {ns}/1:v: {e}"))?;

    let policy = c.send("PUT", &format!("{property}/policy"), &json, Some(br#"{"execute":"public"}"#))?;
    policy_written(&policy).map_err(|e| format!("a policy write at %7Bid%7D: {e}"))?;
    let discovery = c.send("GET", "/.well-known/restact", &[], None)?;
    status(&discovery, 200)?;
    let below = format!("{ns}/");
    let listed: Vec<String> = json_of(&discovery)["verbs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| e["route"].as_str())
        .filter(|r| r.starts_with(&below))
        .map(String::from)
        .collect();
    if listed != [route.as_str()] {
        return Err(format!(
            "after a policy write at %7Bid%7D, discovery must list one definition, at the wildcard {route}; got {listed:?}"
        ));
    }

    let deleted = c.send("DELETE", &format!("{property}/code"), &[], None)?;
    if !matches!(deleted.status, 200 | 204) {
        return Err(format!("a code delete at %7Bid%7D: status {}: {}", deleted.status, truncate(&deleted.body)));
    }
    status(&c.send("GET", &sibling, &[], None)?, 404).map_err(|e| {
        format!("after a code delete at %7Bid%7D, the sibling {ns}/1:v must answer 404 (the wildcard is gone): {e}")
    })
}

/// The hook under test counts its own writes, each of which may fire it again.
const CHAIN_HOOK: &str =
    r#"function invoke(i){ obj.set("n", String((parseInt(obj.get("n"), 10) || 0) + 1)); return "ok"; }"#;
/// When a hook chain counts as ended or unbounded; the draft names no depth.
struct ChainTiming {
    /// How long a chain may keep firing before it is judged by its count.
    wait: Duration,
    /// How long to wait for the first firing to show.
    first: Duration,
    /// How long the count must stay still for the chain to have ended.
    quiet: Duration,
}

const CHAIN_TIMING: ChainTiming =
    ChainTiming { wait: Duration::from_secs(30), first: Duration::from_secs(15), quiet: Duration::from_secs(10) };
const CHAIN_POLL: Duration = Duration::from_millis(500);
/// A chain still firing at the deadline with no more firings than this may have a deep bound.
const CHAIN_LOW: u64 = 256;

/// What the reads of the hooked object have shown so far.
#[derive(Default)]
struct ChainWatch {
    count: Option<u64>,
    /// When the count last changed, or a read last failed to show it.
    still_since: Duration,
}

impl ChainWatch {
    /// The verdict after a read `at` so long into the chain, or `None` to keep reading.
    fn read(&mut self, t: &ChainTiming, at: Duration, status: u16, count: Option<u64>) -> Option<Result<Note, String>> {
        let grew = status == 200 && count.is_some() && count != self.count;
        let lost = count.is_none() && self.count.is_some();
        if grew || lost || status != 200 {
            self.still_since = at;
        }
        if grew {
            self.count = count;
        }
        let waited = t.wait.as_secs();
        match self.count {
            Some(n) if status == 200 && !grew && !lost && at - self.still_since >= t.quiet => {
                Some(Ok(Note(format!("the chain ended with the count at {n}"))))
            }
            None if status == 200 && at > t.first => {
                Some(Err(format!("{UNAVAILABLE}the hook did not fire, so there is no chain to bound")))
            }
            _ if at <= t.wait => None,
            // A rate limit on the runner's own reads says nothing about the chain.
            _ if status == 429 => Some(Err(format!(
                "{UNAVAILABLE}reads of the object were answered 429 past {waited} s, so the chain cannot be followed to its end"
            ))),
            _ if status != 200 => {
                Some(Err(format!("reads of the object kept failing after the hook wrote: GET answered {status}")))
            }
            _ if lost => Some(Err("the object no longer shows the count the hook wrote".to_string())),
            Some(n) if grew && n <= CHAIN_LOW => Some(Err(format!(
                "{UNAVAILABLE}the chain was still firing after {waited} s with the count at {n}: too few firings to tell from a deep bound"
            ))),
            Some(n) if grew => Some(Err(format!(
                "the hook write chain did not settle within {waited} s (count {n}): a server must bound it"
            ))),
            // Still for now: the quiet period decides, unless the count moves again.
            _ => None,
        }
    }
}

/// Deploys a JavaScript action; a server with no JavaScript source cannot run the check.
fn script_action(c: &Client, route_q: &str, source: &str) -> Result<(), String> {
    let path = format!("/act/modules?verb={route_q}&kind=action&lang=text/javascript&wall_ms=30000");
    let r = c.send("POST", &path, &[("content-type", "text/javascript")], Some(source.as_bytes()))?;
    if r.status == 415 {
        return Err(format!("{UNAVAILABLE}the server takes no JavaScript verb"));
    }
    deploy_replaced(&r).map_err(|e| format!("deploy of {route_q}: {e}"))
}

/// Follows the chain one data-plane write starts until the count stops changing.
fn hook_chain_ends(c: &Client, ns: &str, object: &str) -> Result<Note, String> {
    for hook in ["onCreate", "onChange"] {
        script_action(c, &format!("{ns}/%7Bid%7D:{hook}"), CHAIN_HOOK)?;
    }
    stored(&c.send("PUT", object, &[("content-type", "application/json")], Some(br#"{"k":"v"}"#))?)?;
    let started = std::time::Instant::now();
    let mut watch = ChainWatch::default();
    loop {
        let got = c.send("GET", object, &[], None)?;
        let count = number_at(&json_of(&got), "n");
        if let Some(verdict) = watch.read(&CHAIN_TIMING, started.elapsed(), got.status, count) {
            return verdict;
        }
        std::thread::sleep(CHAIN_POLL);
    }
}

/// A counter a script wrote, as a number or as its decimal text.
fn number_at(v: &serde_json::Value, key: &str) -> Option<u64> {
    v[key].as_str().map_or_else(|| v[key].as_u64(), |s| s.parse().ok())
}

/// Events "Events, Triggers, and Scheduling": a server must bound a hook, write, hook chain.
fn hook_chain_bound_check(c: &Client) -> Result<Note, String> {
    let ns = format!("confchain{}", run_uid());
    let object = format!("/act/{ns}/1");
    let mut outcome = hook_chain_ends(c, &ns, &object);
    // Removed whatever happened, so a server with no bound is not left running them.
    let mut left = Vec::new();
    for hook in ["onCreate", "onChange"] {
        let path = format!("/act/{ns}/%7Bid%7D:{hook}/code");
        let gone = (0..3).any(|_| match c.send("DELETE", &path, &[], None) {
            Ok(r) if matches!(r.status, 200 | 204 | 404) => true,
            _ => {
                std::thread::sleep(Duration::from_secs(1));
                false
            }
        });
        if !gone {
            left.push(path);
        }
    }
    let _ = c.send("DELETE", &object, &[], None);
    if !left.is_empty() {
        let note = format!("; could not remove {}", left.join(", "));
        outcome = match outcome {
            Ok(Note(n)) => Ok(Note(n + &note)),
            Err(e) => Err(e + &note),
        };
    }
    outcome
}

const IDEM_ASYNC_ACTION: &str = r#"function invoke(i){ var n = (parseInt(obj.get("n"), 10) || 0) + 1; obj.set("n", String(n)); return JSON.stringify({count: n}); }"#;
const IDEM_ASYNC_TRIES: u32 = 5;

/// What a keyed request's answer shows of the action's result.
enum Keyed {
    Result(serde_json::Value),
    /// The operation a `202` names reads `404`.
    Gone,
    /// The operation ended in a capacity or time error, so it holds no result.
    NoResult(u16),
    /// Capacity or time, which says nothing about the key.
    Unproven(String),
}

/// A status that says the server had no capacity or time for the request.
fn no_capacity(status: u16) -> bool {
    matches!(status, 429 | 503 | 504)
}

/// The draft leaves a result's form open, so JSON held in a string equals that JSON.
fn plain_result(v: serde_json::Value) -> serde_json::Value {
    v.as_str().and_then(|s| serde_json::from_str(s).ok()).unwrap_or(v)
}

/// How long an operation may run before it says nothing about the key.
const OPERATION_WAIT: Duration = Duration::from_secs(30);

/// The result of the operation a `202` names once done, or of a `200`'s body.
fn keyed_result(c: &Client, path: &str, r: &Resp) -> Result<Keyed, String> {
    if no_capacity(r.status) {
        return Ok(Keyed::Unproven(format!("it answered {}", r.status)));
    }
    if r.status == 200 {
        let body = serde_json::from_str(&r.body).unwrap_or_else(|_| serde_json::Value::String(r.body.clone()));
        return Ok(Keyed::Result(plain_result(body)));
    }
    let loc = match (&r.location, r.status) {
        (Some(loc), 202) => loc,
        _ => return Err(format!("status {} with no operation: {}", r.status, truncate(&r.body))),
    };
    let started = std::time::Instant::now();
    loop {
        let op = c.send_ref("GET", loc, path, &[], None)?;
        if op.status == 404 {
            return Ok(Keyed::Gone);
        }
        if no_capacity(op.status) {
            return Ok(Keyed::Unproven(format!("polling the operation answered {}", op.status)));
        }
        status(&op, 200).map_err(|e| format!("polling the operation: {e}"))?;
        let v = json_of(&op);
        if v["done"] == true {
            let refused = v["error"]["status"].as_u64().and_then(|s| u16::try_from(s).ok()).filter(|s| no_capacity(*s));
            if let Some(status) = refused {
                return Ok(Keyed::NoResult(status));
            }
            let result = v.get("result").or_else(|| v.get("error")).cloned().unwrap_or_default();
            return Ok(Keyed::Result(plain_result(result)));
        }
        if started.elapsed() >= OPERATION_WAIT {
            let waited = OPERATION_WAIT.as_secs();
            return Ok(Keyed::Unproven(format!("the operation did not finish within {waited} s")));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Core "HTTP Method Semantics", Retries: a repeated key returns the original result and does not run the action
/// again, on `respond-async` too. A repeat with another body may be refused `422` instead.
fn idempotency_async_check(c: &Client) -> Result<Note, String> {
    let ns = format!("confidem{}", run_uid());
    let outcome = keyed_async_repeats(c, &ns);
    remove_fixtures(c, &[], &[&format!("/act/{ns}/%7Bid%7D:bump/code"), &format!("/act/{ns}/1")]);
    outcome
}

fn keyed_async_repeats(c: &Client, ns: &str) -> Result<Note, String> {
    script_action(c, &format!("{ns}/%7Bid%7D:bump"), IDEM_ASYNC_ACTION)?;
    let object = format!("/act/{ns}/1");
    stored(&c.send("PUT", &object, &[("content-type", "application/json")], Some(br#"{"k":"v"}"#))?)?;
    let path = format!("{object}:bump");
    let key = httpv_fresh_key("idem-async");
    let headers = [("prefer", "respond-async"), ("idempotency-key", key.as_str()), ("content-type", "text/plain")];
    // A server may answer a repeat of a running request `409 request-in-flight`; it is sent again.
    let invoke = |body: &[u8]| -> Result<Resp, String> {
        for _ in 0..IDEM_ASYNC_TRIES {
            let r = c.send("POST", &path, &headers, Some(body))?;
            if r.status != 409 || problem_code(&r) != "request-in-flight" {
                return Ok(r);
            }
            let after = r.header_values("retry-after").first().and_then(|v| v.trim().parse::<u64>().ok());
            std::thread::sleep(Duration::from_secs(after.unwrap_or(1).min(30)));
        }
        Err(format!("still 409 request-in-flight after {IDEM_ASYNC_TRIES} tries"))
    };
    // The count once any run a repeat started has had time to commit.
    let count = || -> Result<u64, String> {
        std::thread::sleep(Duration::from_secs(1));
        let got = c.send("GET", &object, &[], None)?;
        if no_capacity(got.status) {
            return Err(format!(
                "{UNAVAILABLE}reading the count answered {}, so the runs cannot be counted",
                got.status
            ));
        }
        status(&got, 200)?;
        Ok(number_at(&json_of(&got), "n").unwrap_or(0))
    };

    let first = invoke(b"a")?;
    if first.status == 200 || (first.status == 202 && first.location.is_none()) {
        return Err(format!(
            "{UNAVAILABLE}the server did not honor Prefer: respond-async (status {}, no operation)",
            first.status
        ));
    }
    let started = keyed_result(c, &path, &first).map_err(|e| format!("the keyed async start: {e}"))?;
    let ran = count()?;
    let once = format!("one keyed start left the count at {ran}, not 1");
    if ran > 1 {
        return Err(once);
    }
    // With no original to compare: retention is only a SHOULD, and a capacity error is no result. The repeats are
    // still sent, so that a second run is caught.
    let (original, mut unproven) = match started {
        Keyed::Result(v) => (Some(v), None),
        Keyed::Gone => (None, Some("the operation the keyed start names reads 404".to_string())),
        Keyed::NoResult(s) => (None, Some(format!("the keyed start's operation ended in an error of status {s}"))),
        Keyed::Unproven(why) => return Err(format!("{UNAVAILABLE}the keyed async start proves nothing: {why}")),
    };
    if original.is_some() && ran != 1 {
        return Err(once);
    }
    let least = u64::from(original.is_some());
    let mut note = "a repeat under the key replayed the result".to_string();
    // The result every later repeat is held to: the start's, or else the first a repeat's operation reports.
    let mut held = original.clone();
    for (body, what) in [(&b"a"[..], "the same body"), (&b"b"[..], "another body")] {
        let repeat = invoke(body)?;
        let answer = if body == b"b" && repeat.status == 422 {
            contains(&repeat.body, "invalid-input").map_err(|e| format!("a repeat with another body: {e}"))?;
            note = "the same body replayed; another body was refused 422".to_string();
            None
        } else {
            Some(keyed_result(c, &path, &repeat).map_err(|e| format!("a repeat with {what}: {e}"))?)
        };
        let still_once = || -> Result<(), String> {
            match count()? {
                ran if (least..=1).contains(&ran) => Ok(()),
                ran => Err(format!(
                    "a repeat with {what} under the same key ran the action again (count {ran}): its operation must replay the original"
                )),
            }
        };
        still_once()?;
        // `unproven` keeps the first reason a result could not be compared; the count still judges every repeat.
        match (answer, &held) {
            (Some(Keyed::Result(result)), Some(held)) if result != *held => {
                let whose = if original.is_some() { "the original operation's" } else { "the earlier repeat's" };
                let differs =
                    format!("a repeat with {what} under the same key answered {result}, not {whose} result {held}");
                if repeat.status != 200 {
                    return Err(differs);
                }
                // The draft fixes no form common to an operation's result and a direct `200`.
                unproven.get_or_insert(format!("{differs}: a direct 200, whose form the draft does not fix"));
            }
            (Some(Keyed::Result(result)), None) if repeat.status == 202 => held = Some(result),
            (Some(Keyed::Gone), _) if original.is_some() && repeat.location != first.location => {
                return Err(format!("a repeat with {what}: the operation it names reads 404"));
            }
            (Some(Keyed::Gone), _) => {
                unproven.get_or_insert(format!(
                    "a repeat with {what}: the operation was evicted before its result could be compared"
                ));
            }
            (Some(Keyed::NoResult(s)), _) => {
                unproven.get_or_insert(format!(
                    "a repeat with {what} proves nothing: its operation ended in an error of status {s}"
                ));
            }
            (Some(Keyed::Unproven(why)), _) => {
                unproven.get_or_insert(format!("a repeat with {what} proves nothing: {why}"));
            }
            _ => {}
        }
        still_once()?;
    }
    match unproven {
        Some(why) => Err(format!("{UNAVAILABLE}{why}")),
        None => Ok(Note(note)),
    }
}

/// Objects "Object Binding": the cascade needs the authority a direct `DELETE /obj:verb/code` needs for every verb it
/// would remove.
fn cascade_parity_check(c: &Client, ah: &str, bh: &str) -> Result<(), String> {
    let demo = fixture("RESTACT_FIX_DEMO")?;
    let o = format!("confpar{}", run_uid());
    let outcome = cascade_parity(c, &o, &demo, ah, bh);
    remove_fixtures(c, &[("authorization", ah)], &[&format!("/act/{o}:v/code"), &format!("/act/{o}")]);
    outcome
}

fn cascade_parity(c: &Client, o: &str, demo: &[u8], ah: &str, bh: &str) -> Result<(), String> {
    let aw = [("authorization", ah), ("content-type", "application/wasm")];
    let aj = [("authorization", ah), ("content-type", "application/json")];
    let a = [("authorization", ah)];
    let b = [("authorization", bh)];
    let object = format!("/act/{o}");
    let code = format!("{object}:v/code");
    let policy = format!("{object}:v/policy");
    let opened = br#"{"k":"v","$policy":{"read":["public"],"delete":["public"]}}"#;
    stored(&c.send("PUT", &object, &aj, Some(opened))?)?;
    deploy_replaced(&c.send("POST", &format!("/act/modules?verb={o}:v&kind=action"), &aw, Some(demo))?)?;
    properties_take(c, &a, &format!("{o}:v"), &[("policy", &["GET", "PUT"]), ("code", &["DELETE"])])?;
    policy_written(&c.send("PUT", &policy, &aj, Some(br#"{"write":["owner","sub:bob"]}"#))?)?;
    let intact = |after: &str| -> Result<(), String> {
        status(&c.send("GET", &object, &a, None)?, 200)
            .map_err(|e| format!("{after}, the object is gone or unreadable: {e}"))?;
        status(&c.send("GET", &policy, &a, None)?, 200)
            .map_err(|e| format!("{after}, the verb is no longer served: {e}"))
    };
    let direct = c.send("DELETE", &code, &b, None)?;
    if (200..300).contains(&direct.status) {
        return Err(format!(
            "{UNAVAILABLE}the server lets a write grantee delete the verb directly (status {}), so there is no refused direct delete for the cascade to match",
            direct.status
        ));
    }
    if !(400..500).contains(&direct.status) {
        return Err(format!("a write grantee's DELETE {code} answered {}", direct.status));
    }
    intact("after the refused direct delete")?;
    let cascade = c.send("DELETE", &object, &b, None)?;
    if !(400..500).contains(&cascade.status) {
        return Err(format!(
            "bob may not delete the verb directly, yet the object DELETE answered {}: the cascade must be refused",
            cascade.status
        ));
    }
    intact("after the refused object DELETE")?;
    // With no verb bound bob's object DELETE goes through, so the refusal above was the verb's.
    let owned = c.send("DELETE", &code, &a, None)?;
    if !matches!(owned.status, 200 | 204) {
        return Err(format!("the owner deletes her verb: status {}: {}", owned.status, truncate(&owned.body)));
    }
    let alone = c.send("DELETE", &object, &b, None)?;
    if !(200..300).contains(&alone.status) {
        return Err(format!(
            "{UNAVAILABLE}the second caller may not delete the object even with no verb bound (status {}), so the refusal proves nothing",
            alone.status
        ));
    }
    Ok(())
}

/// `?_cascade=refuse` on an object's DELETE: refused while it would remove a verb, and any other value is `400`.
/// On the DELETE of a verb's code any value is `400`.
fn refuse_cascade_check(r: &mut Runner, binding_mode: &str) {
    const ID: &str = "OPT/DELETE-REFUSE-CASCADE";
    const TOK: &str = "delete-refuse-cascade";
    if !(gate(r, ID, TOK) && gate(r, ID, "code-management") && gate(r, ID, "verb-reference-deployment")) {
        return;
    }
    let mode = binding_mode.to_string();
    r.run("OPT/DELETE-REFUSE-CASCADE", Level::Optional(TOK), move |c| {
        let wc = fixture("RESTACT_FIX_WC")?;
        let o = format!("confrefuse{}", run_uid());
        let outcome = refuse_cascade(c, &o, &wc, &mode);
        remove_fixtures(
            c,
            &[],
            &[&format!("/act/{o}:v/code"), &format!("/act/{o}/%7Bid%7D:w/code"), &format!("/act/{o}")],
        );
        outcome
    });
}

fn refuse_cascade(c: &Client, o: &str, wc: &[u8], mode: &str) -> Result<(), String> {
    let ct = [("content-type", "application/wasm")];
    let j = [("content-type", "application/json")];
    let object = format!("/act/{o}");
    let guarded = format!("{object}?_cascade=refuse");
    let (exact, beneath) = (format!("{object}:v"), format!("{object}/%7Bid%7D:w"));
    stored(&c.send("PUT", &object, &j, Some(br#"{"k":"v"}"#))?)?;
    status(&c.send("POST", &format!("/act/modules?verb={o}:v&kind=function"), &ct, Some(wc))?, 201)?;
    status(&c.send("POST", &format!("/act/modules?verb={o}/%7Bid%7D:w&kind=function"), &ct, Some(wc))?, 201)?;
    let stands = |after: &str| -> Result<(), String> {
        for path in [object.clone(), format!("{exact}/meta"), format!("{beneath}/meta")] {
            status(&c.send("GET", &path, &[], None)?, 200).map_err(|e| format!("{after}, GET {path}: {e}"))?;
        }
        Ok(())
    };
    let bad = c.send("DELETE", &format!("{object}?_cascade=true"), &[], None)?;
    status(&bad, 400).map_err(|e| format!("another value of _cascade: {e}"))?;
    contains(&bad.body, "invalid-input")?;
    contains(&bad.body, "_cascade")?;
    stands("after the refused value")?;
    // On a verb property the parameter is refused whatever its value: ignored, this would remove the verb.
    for value in ["refuse", "true"] {
        let r = c.send("DELETE", &format!("{exact}/code?_cascade={value}"), &[], None)?;
        status(&r, 400).map_err(|e| format!("DELETE of a verb's code with _cascade={value}: {e}"))?;
        contains(&r.body, "invalid-input")?;
        contains(&r.body, "_cascade")?;
        stands("after the refused DELETE of the code")?;
    }
    let del = c.send("DELETE", &guarded, &[], None)?;
    if mode == "implicit" {
        status(&del, 204).map_err(|e| format!("implicit binding removes no verb: {e}"))?;
        status(&c.send("GET", &object, &[], None)?, 404)?;
        for path in [format!("{exact}/meta"), format!("{beneath}/meta")] {
            status(&c.send("GET", &path, &[], None)?, 200).map_err(|e| format!("the verb stays: {e}"))?;
        }
        return Ok(());
    }
    status(&del, 409)?;
    let problem: serde_json::Value =
        serde_json::from_str(&del.body).map_err(|e| format!("not a problem document: {e}"))?;
    if problem["restact_code"] != "object-binding" {
        return Err(format!("restact_code must be object-binding: {}", truncate(&del.body)));
    }
    // A server may bound the list and fixes no order.
    let routes = [format!("{o}:v"), format!("{o}/{{id}}:w")];
    let listed = problem["restact_blocking_verbs"]
        .as_array()
        .is_some_and(|a| !a.is_empty() && a.iter().all(|v| v.as_str().is_some_and(|v| routes.iter().any(|r| r == v))));
    if !listed {
        return Err(format!("restact_blocking_verbs must list some of {routes:?}: {}", truncate(&del.body)));
    }
    stands("after the refused delete")?;
    for code in [format!("{exact}/code"), format!("{beneath}/code")] {
        stored(&c.send("DELETE", &code, &[], None)?)?;
    }
    status(&c.send("DELETE", &guarded, &[], None)?, 204).map_err(|e| format!("with no verb left: {e}"))?;
    status(&c.send("GET", &object, &[], None)?, 404)
}

/// A caller refused without `?_cascade=refuse` gets the same status and code with it, on an object it may
/// read, one it may not, and an absent one.
fn cascade_refuse_parity_check(c: &Client, ah: &str, bh: &str) -> Result<(), String> {
    let demo = fixture("RESTACT_FIX_DEMO")?;
    let o = format!("confrpar{}", run_uid());
    let outcome = cascade_refuse_parity(c, &o, &demo, ah, bh);
    let a = [("authorization", ah)];
    for name in [&o, &format!("{o}hidden")] {
        remove_fixtures(c, &a, &[&format!("/act/{name}:v/code"), &format!("/act/{name}")]);
    }
    outcome
}

fn cascade_refuse_parity(c: &Client, o: &str, demo: &[u8], ah: &str, bh: &str) -> Result<(), String> {
    let aw = [("authorization", ah), ("content-type", "application/wasm")];
    let aj = [("authorization", ah), ("content-type", "application/json")];
    let a = [("authorization", ah)];
    let b = [("authorization", bh)];
    let hidden = format!("{o}hidden");
    for (name, read) in [(o, "public"), (hidden.as_str(), "owner")] {
        let body = format!(r#"{{"k":"v","$policy":{{"read":["{read}"],"delete":["public"]}}}}"#);
        stored(&c.send("PUT", &format!("/act/{name}"), &aj, Some(body.as_bytes()))?)?;
        deploy_replaced(&c.send("POST", &format!("/act/modules?verb={name}:v&kind=action"), &aw, Some(demo))?)?;
    }
    let answer = |path: &str| -> Result<(u16, String), String> {
        let r = c.send("DELETE", path, &b, None)?;
        let code = serde_json::from_str::<serde_json::Value>(&r.body)
            .ok()
            .and_then(|v| v["restact_code"].as_str().map(String::from))
            .unwrap_or_default();
        Ok((r.status, code))
    };
    for name in [o, hidden.as_str(), &format!("{o}absent")] {
        let plain = answer(&format!("/act/{name}"))?;
        if !(400..500).contains(&plain.0) {
            return Err(format!(
                "{UNAVAILABLE}the second caller's DELETE answered {}, so nothing is compared",
                plain.0
            ));
        }
        let with = answer(&format!("/act/{name}?_cascade=refuse"))?;
        if with != plain {
            return Err(format!("the parameter changed the answer for {name}: {plain:?} became {with:?}"));
        }
    }
    for name in [o, hidden.as_str()] {
        status(&c.send("GET", &format!("/act/{name}"), &a, None)?, 200)
            .map_err(|e| format!("a refused DELETE removes nothing: {e}"))?;
        status(&c.send("GET", &format!("/act/{name}:v/meta"), &a, None)?, 200)
            .map_err(|e| format!("the verb stays: {e}"))?;
    }
    Ok(())
}

/// The checks of single rules that need no second caller.
fn draft_rule_checks(r: &mut Runner) {
    use Level::{Must, Optional};
    r.run("OPT/DEPLOY-UNKNOWN-PARAM", Optional("verb-reference-deployment"), unknown_deploy_parameter_check);
    r.run("OPT/DEPLOY-KIND-REQUIRED", Optional("verb-reference-deployment"), deploy_kind_required_check);
    if gate(r, "OPT/WILDCARD-PROP-01", "code-management")
        && gate(r, "OPT/WILDCARD-PROP-01", "verb-reference-deployment")
    {
        r.run("OPT/WILDCARD-PROP-01", Optional("code-management"), wildcard_property_write_check);
    }
    // `conf/{id}:item` is deployed by the setup.
    r.run("CORE/WILDCARD-NAME-01", Must, |c| {
        let got = c.send("GET", &qin("/act/conf/%7Bid%7D:item", "one two"), &[], None)?;
        status(&got, 200).and_then(|_| contains(&got.body, "2"))
    });
    if gate(r, "OPT/HOOK-CHAIN-BOUND", "lifecycle-hooks")
        && gate(r, "OPT/HOOK-CHAIN-BOUND", "source-languages")
        && gate(r, "OPT/HOOK-CHAIN-BOUND", "object-data-access")
        && gate(r, "OPT/HOOK-CHAIN-BOUND", "data-plane")
        && gate(r, "OPT/HOOK-CHAIN-BOUND", "verb-reference-deployment")
    {
        r.run("OPT/HOOK-CHAIN-BOUND", Optional("lifecycle-hooks"), hook_chain_bound_check);
    }
    if gate(r, "OPT/IDEM-ASYNC", "idempotency-key")
        && gate(r, "OPT/IDEM-ASYNC", "async-operations")
        && gate(r, "OPT/IDEM-ASYNC", "source-languages")
        && gate(r, "OPT/IDEM-ASYNC", "object-data-access")
        && gate(r, "OPT/IDEM-ASYNC", "data-plane")
        && gate(r, "OPT/IDEM-ASYNC", "verb-reference-deployment")
    {
        if r.anonymous {
            r.skip(
                "OPT/IDEM-ASYNC",
                "no RESTACT_CONFORMANCE_TOKEN: a server may ignore an Idempotency-Key or decline respond-async from the anonymous principal",
            );
        } else {
            r.run("OPT/IDEM-ASYNC", Optional("idempotency-key"), idempotency_async_check);
        }
    }
}

const Q_READ_TIER_UPLOAD: &str = "MUST refuse at upload, with `403` (`disallowed-import`), a component that imports a \
function outside the read tier, naming each such function the component imports";

/// A script's write is denied at invoke. `false` when the server refused the seed, so the probe that catches the
/// refusal had no object to run against.
fn read_tier_script_write(c: &Client) -> Result<bool, String> {
    // The write is denied before any other check.
    let hs = [("content-type", "text/javascript")];
    let dep = c.send(
        "POST",
        "/act/modules?verb=conf-rtierw:go&kind=action&lang=text/javascript&wall_ms=30000",
        &hs,
        Some(br#"function invoke(i){ obj.set("k","v"); return "ok"; }"#),
    )?;
    deploy_replaced(&dep)?;
    let inv = c.send("POST", "/act/conf-rtierw:go", &[], Some(b"x"))?;
    status(&inv, 403).and_then(|_| contains(&inv.body, "forbidden"))?;
    // A script that catches the refusal sees `forbidden`, and the stored value stays.
    let j = &[("content-type", "application/json")];
    let seed = c.send("PUT", "/act/conf-rtierw2/1", j, Some(br#"{"k":"seed"}"#))?;
    if ![200, 201, 204].contains(&seed.status) {
        return Ok(false);
    }
    let src = br#"function hostCode(e){ var m=String((e&&e.message)||""); return m.indexOf("\u0001restact-host-error\u0001")===0 ? m.split("\u0001")[2] : null; } function invoke(i){ try { obj.set("k","v"); return "wrote"; } catch(e) { return "caught:" + hostCode(e); } }"#;
    dp_deploy(c, "conf-rtierw2/%7Bid%7D:probe", src)?;
    let got = c.send("POST", "/act/conf-rtierw2/1:probe", &[], None)?;
    status(&got, 200).and_then(|_| contains(&got.body, "caught:forbidden"))?;
    let after = c.send("GET", "/act/conf-rtierw2/1", &[], None)?;
    status(&after, 200)?;
    let v: serde_json::Value = serde_json::from_str(&after.body).map_err(|e| e.to_string())?;
    if v["k"] != "seed" {
        return Err(format!("a refused write changed the stored value: {}", after.body));
    }
    Ok(true)
}

/// The component whose `set` and `set-at` imports a read-tier server refuses, or why it is not sent.
fn read_tier_probe(features: &HashSet<String>, discovery: &str) -> Result<Vec<u8>, String> {
    if !features.contains("caller-identity") {
        return Err("caller-identity is not advertised, and the probe also imports `identity`".into());
    }
    let v: serde_json::Value = serde_json::from_str(discovery).unwrap_or_default();
    let languages = v["service"]["acceptedSourceLanguages"].as_array();
    if !languages.is_some_and(|a| a.iter().any(|l| l == "application/wasm")) {
        return Err("service.acceptedSourceLanguages does not list application/wasm".into());
    }
    fixture("RESTACT_FIX_OBJPROBE").map_err(|e| e.trim_start_matches(UNAVAILABLE).to_string())
}

fn read_tier_upload_refused(c: &Client, component: &[u8]) -> Result<(), String> {
    let ct = [("content-type", "application/wasm")];
    let r = c.send("POST", "/act/modules?verb=conf-rtierc:v&kind=action", &ct, Some(component))?;
    if r.status != 403 || problem_code(&r) != "disallowed-import" {
        return Err(format!(
            "the component upload answered {}, wanted 403 disallowed-import: \"{Q_READ_TIER_UPLOAD}\"; body={}",
            r.status,
            truncate(&r.body)
        ));
    }
    for name in ["set", "set-at"] {
        if detail_names(&r, name).is_err() {
            return Err(format!(
                "the refusal's detail does not name `{name}`: \"{Q_READ_TIER_UPLOAD}\"; detail={}",
                truncate(&problem_detail(&r))
            ));
        }
    }
    Ok(())
}

// What the strict grantee checks rest on, quoted in their failure notes. The draft sentences come first.
const Q_ROLLBACK_EXEMPT: &str = "the server MUST exempt rollback from the ancestor-ownership requirement";
const Q_ROLLBACK_RESTORES: &str = "A rollback restores a verb's code";
const Q_ROLLBACK_KEEPS: &str = "A rollback MUST NOT change the verb's owner or policy";
const Q_ROLLBACK_WRITES: &str = "A rollback is a write by the principal that requests it";
const Q_DEPLOY_SETS: &str = "A deployment through any interface sets the code and every declaration it makes";
const Q_MANAGE_POLICY: &str = "`write`, `execute` and `manage` (changing policy)";
// Not a draft sentence: the `code` row of the verb property names registry.
const Q_MANAGE_DELETE: &str = "`manage` (`DELETE`)";

/// What a grantee's rollback needs of the verb.
const ROLLBACK_PROPERTIES: [(&str, &[&str]); 3] = [("history", &["GET"]), ("rollback", &["POST"]), ("code", &["PUT"])];

/// A new verb of alice's, on an object whose `$policy` lets bob read and write it. The server is asked whether the
/// verb's properties take `needs` before anything else is done to it.
fn strict_verb(c: &Client, ah: &str, prefix: &str, needs: &[(&str, &[&str])]) -> Result<String, String> {
    let object = format!("{prefix}-{}", run_uid());
    let route = format!("{object}:v");
    let aj = [("authorization", ah), ("content-type", "application/json")];
    let aw = [("authorization", ah), ("content-type", "application/wasm")];
    let shared = br#"{"$policy":{"read":["owner","sub:bob"],"write":["owner","sub:bob"]}}"#;
    stored(&c.send("PUT", &format!("/act/{object}"), &aj, Some(shared))?)?;
    let demo = fixture("RESTACT_FIX_DEMO")?;
    status(&c.send("POST", &format!("/act/modules?verb={route}&kind=action"), &aw, Some(&demo))?, 201)?;
    properties_take(c, &[("authorization", ah)], &route, needs)?;
    Ok(route)
}

fn verb_history(c: &Client, headers: &[(&str, &str)], route: &str) -> Result<serde_json::Value, String> {
    let got = c.send("GET", &format!("/act/{route}/history"), headers, None)?;
    status(&got, 200).map_err(|e| format!("GET history: {e}"))?;
    Ok(json_of(&got))
}

/// Puts a second code version in place and returns the rollback request that names the first.
fn second_version(c: &Client, ah: &str, route: &str) -> Result<serde_json::Value, String> {
    let aw = [("authorization", ah), ("content-type", "application/wasm")];
    let code = format!("/act/{route}/code");
    stored(&c.send("PUT", &code, &aw, Some(&fixture("RESTACT_FIX_WC")?))?)?;
    earlier_version(c, &[("authorization", ah)], route)
}

/// The rollback request that names the version before the current one. The history is where its hashes come from:
/// an entity tag need not be one.
fn earlier_version(c: &Client, headers: &[(&str, &str)], route: &str) -> Result<serde_json::Value, String> {
    let entry = verb_history(c, headers, route)?["history"][0].clone();
    if !entry["sha256"].is_string() {
        return Err("GET history after a code write lists no earlier `sha256`".into());
    }
    let mut target = serde_json::json!({ "sha256": entry["sha256"] });
    if let Some(source) = entry.get("sourceSha256") {
        target["sourceSha256"] = source.clone();
        target["sourceMediaType"] = entry["sourceMediaType"].clone();
    }
    Ok(target)
}

/// Why a rollback of `route_q` cannot be asked of this server, or `None` when it can. `history` says whether
/// `verb-history` is advertised, which makes serving the history a MUST (objects draft).
fn rollback_missing(
    c: &Client,
    headers: &[(&str, &str)],
    route_q: &str,
    history: bool,
) -> Result<Option<String>, String> {
    if !history {
        return Ok(Some("verb-history is not advertised".into()));
    }
    if !verb_history(c, headers, route_q)?["history"].is_array() {
        return Err("GET history answered without a `history` array".into());
    }
    match properties_take(c, headers, route_q, &[("rollback", &["POST"])]) {
        Ok(()) => Ok(None),
        Err(e) => e.strip_prefix(UNAVAILABLE).map(|why| Some(why.to_string())).ok_or(e),
    }
}

/// Gives bob the verb's `write`.
fn open_write(c: &Client, ah: &str, route: &str) -> Result<(), String> {
    let policy = format!("/act/{route}/policy");
    let cur = c.send("GET", &policy, &[("authorization", ah)], None)?;
    status(&cur, 200)?;
    let mut doc: serde_json::Value = serde_json::from_str(&cur.body).map_err(|e| e.to_string())?;
    doc["write"] = serde_json::json!(["owner", "sub:bob"]);
    let aj = [("authorization", ah), ("content-type", "application/json")];
    policy_written(&c.send("PUT", &policy, &aj, Some(doc.to_string().as_bytes()))?)
}

/// A verb of alice's that bob holds `write` on, with the rollback request for it.
fn strict_rollback_verb(c: &Client, ah: &str, prefix: &str) -> Result<(String, serde_json::Value), String> {
    let route = strict_verb(c, ah, prefix, &[("policy", &["GET", "PUT"])])?;
    properties_take(c, &[("authorization", ah)], &route, &ROLLBACK_PROPERTIES)?;
    let target = second_version(c, ah, &route)?;
    open_write(c, ah, &route)?;
    Ok((route, target))
}

/// The code write that strict binding leaves to a grantee who does not own the object.
fn grantee_rollback(c: &Client, bh: &str, route: &str, target: &serde_json::Value) -> Result<(), String> {
    let bj = [("authorization", bh), ("content-type", "application/json")];
    let r = c.send("POST", &format!("/act/{route}/rollback"), &bj, Some(target.to_string().as_bytes()))?;
    if !(200..300).contains(&r.status) {
        return Err(format!(
            "a write-grantee's rollback answered {}: \"{Q_ROLLBACK_EXEMPT}\"; body={}",
            r.status,
            truncate(&r.body)
        ));
    }
    Ok(())
}

/// An accepted rollback put the chosen version in place.
fn rollback_restored(c: &Client, ah: &str, route: &str, target: &serde_json::Value) -> Result<(), String> {
    let now = verb_history(c, &[("authorization", ah)], route)?;
    if now["sha256"] != target["sha256"] {
        return Err(format!(
            "an accepted rollback left the current version at {}, not the chosen {}: \"{Q_ROLLBACK_RESTORES}\"",
            now["sha256"], target["sha256"]
        ));
    }
    Ok(())
}

fn strict_redeploy_grantee(c: &Client, ah: &str, bh: &str) -> Result<(), String> {
    let (route, target) = strict_rollback_verb(c, ah, "confrd2s")?;
    let policy = format!("/act/{route}/policy");
    let a_only = [("authorization", ah)];
    let before = c.send("GET", &policy, &a_only, None)?;
    status(&before, 200)?;
    grantee_rollback(c, bh, &route, &target)?;
    // A code grant is not an ownership transfer. Compared first: an owner who lost the verb cannot read its history.
    let after = c.send("GET", &policy, &a_only, None)?;
    let kept = json_of(&after);
    if after.status != 200 || kept != json_of(&before) || kept["owner"] != "alice" {
        return Err(format!(
            "\"{Q_ROLLBACK_KEEPS}\": before={} after={} {}",
            truncate(&before.body),
            after.status,
            truncate(&after.body)
        ));
    }
    rollback_restored(c, ah, &route, &target)
}

fn strict_owned_by_caller(c: &Client, ah: &str, bh: &str) -> Result<(), String> {
    let (route, target) = strict_rollback_verb(c, ah, "confo4s")?;
    let marker = |want: bool, when: &str, sentence: &str| -> Result<(), String> {
        match owned_bit(c, ah, &route)? {
            Some(got) if got == want => Ok(()),
            got => Err(format!("ownedByCaller {got:?}, wanted {want} {when}: \"{sentence}\"")),
        }
    };
    marker(true, "before anyone else writes", Q_DEPLOY_SETS)?;
    grantee_rollback(c, bh, &route, &target)?;
    rollback_restored(c, ah, &route, &target)?;
    marker(false, "after a write-grantee's rollback", Q_ROLLBACK_WRITES)?;
    let demo = fixture("RESTACT_FIX_DEMO")?;
    let aw = [("authorization", ah), ("content-type", "application/wasm")];
    let back = c.send("POST", &format!("/act/modules?verb={route}&kind=action"), &aw, Some(&demo))?;
    deploy_replaced(&back).map_err(|e| format!("the owner's redeployment: \"{Q_DEPLOY_SETS}\"; {e}"))?;
    marker(true, "after the owner deployed again", Q_DEPLOY_SETS)
}

/// Returns why the control did not run, if it did not.
fn strict_redeploy_manage(c: &Client, ah: &str, bh: &str, history: bool) -> Result<Option<String>, String> {
    let route = strict_verb(c, ah, "confrd3s", &[("policy", &["GET", "PUT"]), ("code", &["DELETE"])])?;
    // The control: bob's `write` is live, so the refusals below are not a missing grant.
    let no_control = if history {
        match properties_take(c, &[("authorization", ah)], &route, &ROLLBACK_PROPERTIES) {
            Ok(()) => None,
            Err(e) => match e.strip_prefix(UNAVAILABLE) {
                Some(why) => Some(why.to_string()),
                None => return Err(e),
            },
        }
    } else {
        Some("without verb-history".to_string())
    };
    let target = match no_control {
        None => Some(second_version(c, ah, &route)?),
        Some(_) => None,
    };
    open_write(c, ah, &route)?;
    if let Some(target) = &target {
        grantee_rollback(c, bh, &route, target)?;
        rollback_restored(c, ah, &route, target)?;
    }
    let bj = [("authorization", bh), ("content-type", "application/json")];
    let a_only = [("authorization", ah)];
    let b_only = [("authorization", bh)];
    let policy = format!("/act/{route}/policy");
    let before = c.send("GET", &policy, &a_only, None)?;
    status(&before, 200)?;
    status(&c.send("PUT", &policy, &bj, Some(br#"{"write":["sub:bob"],"execute":"public"}"#))?, 403)
        .map_err(|e| format!("a write-grantee's policy write: \"{Q_MANAGE_POLICY}\"; {e}"))?;
    status(&c.send("DELETE", &format!("/act/{route}/code"), &b_only, None)?, 403).map_err(|e| {
        format!("a write-grantee's delete: the verb property names registry gives {Q_MANAGE_DELETE}; {e}")
    })?;
    let after = c.send("GET", &policy, &a_only, None)?;
    if json_of(&after) != json_of(&before) {
        return Err(format!(
            "a refused policy write changed the policy: \"{Q_MANAGE_POLICY}\"; before={} after={}",
            truncate(&before.body),
            truncate(&after.body)
        ));
    }
    let still = c.send("POST", &format!("/act/{route}"), &a_only, Some(b"echo alive"))?;
    status(&still, 200).and_then(|_| contains(&still.body, "alive")).map_err(|e| {
        format!("the owner's verb after the refused delete (verb property names registry, {Q_MANAGE_DELETE}): {e}")
    })?;
    Ok(no_control.map(|why| format!("control not run: {why}, so nothing shows the grantee's `write` is live")))
}

/// Authorization checks against an owner-only verb (`conf:secret`, owned by
/// alice, `execute=owner`). Draft §Authorization, §Execution identity.
fn authz_checks(r: &mut Runner, alice: &str, bob: &str, has_py: bool, has_js: bool, latency_secs: u64) {
    use Level::Must;
    let ah = format!("Bearer {alice}");
    let bh = format!("Bearer {bob}");
    // Deploy the owner-only fixture as alice.
    r.run("AUTHZ/OWNER-01", Must, |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let h = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        let dep = c.send("POST", "/act/modules?verb=conf:secret&kind=action&exec=owner", &h, Some(&demo))?;
        deploy_replaced(&dep)?;
        // The owner can invoke it.
        let r = c.send("POST", "/act/conf:secret", &[("authorization", ah.as_str())], Some(b"echo ok"))?;
        status(&r, 200).and_then(|_| contains(&r.body, "ok"))
    });
    r.run("AUTHZ/ANON-401", Must, |c| {
        // Anonymous lacks credentials for a protected verb → 401. Use an explicitly
        // anonymous client (the default client authenticates so it can deploy under
        // M3's anonymous-mutation gate, so it would otherwise carry a token here).
        status(&c.anonymous().send("POST", "/act/conf:secret", &[], Some(b"echo ok"))?, 401)
    });
    r.run("AUTHZ/OTHER-403", Must, |c| {
        // Authenticated non-owner → 403.
        status(&c.send("POST", "/act/conf:secret", &[("authorization", bh.as_str())], Some(b"echo ok"))?, 403)
    });
    r.run("AUTHZ/BADTOKEN-401", Must, |c| {
        status(&c.send("POST", "/act/conf:run", &[("authorization", "Bearer not.a.jwt")], Some(b"echo x"))?, 401)
    });
    // Redeploying an existing verb is authorized against that verb's `write` action (draft
    // §Verb declaration, "Replacement"): a stranger is refused, a write-grantee may replace the code
    // without changing the owner or the policy, and neither `policy` nor deleting the verb is
    // reachable through `write` (both are `manage`). Under a coupled binding mode the object's own
    // ownership gates a non-owner's redeployment first, so there the grantee cases use a rollback instead.
    r.run("AUTHZ/REDEPLOY-NONGRANTEE-403", Must, |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let aw = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        let bw = [("authorization", bh.as_str()), ("content-type", "application/wasm")];
        stored(&c.send(
            "PUT",
            "/act/confrd1",
            &[("authorization", ah.as_str()), ("content-type", "application/json")],
            Some(br#"{"k":"v"}"#),
        )?)?;
        deploy_replaced(&c.send("POST", "/act/modules?verb=confrd1:v&kind=action", &aw, Some(&demo))?)?;
        status(&c.send("POST", "/act/modules?verb=confrd1:v&kind=action", &bw, Some(&demo))?, 403)?;
        // The refusal replaced nothing: alice still owns and runs it.
        let run = c.send("POST", "/act/confrd1:v", &[("authorization", ah.as_str())], Some(b"echo mine"))?;
        status(&run, 200).and_then(|_| contains(&run.body, "mine"))
    });
    if r.features.contains("code-management") {
        let strict = client::coupled();
        let history = r.features.contains("verb-history");
        // The strict forms share the object through its `$policy`; a missing token skips and is named.
        let level = |needs: &[&'static str]| match needs.iter().find(|t| strict && !r.features.contains(**t)) {
            Some(&token) => Level::Optional(token),
            None => Must,
        };
        let (rolls_back, shares) = (level(&["object-policy", "verb-history"]), level(&["object-policy"]));
        r.run("AUTHZ/REDEPLOY-GRANTEE", rolls_back, |c| {
            if strict {
                return strict_redeploy_grantee(c, &ah, &bh);
            }
            let demo = fixture("RESTACT_FIX_DEMO")?;
            let aw = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
            let bw = [("authorization", bh.as_str()), ("content-type", "application/wasm")];
            let aj = [("authorization", ah.as_str()), ("content-type", "application/json")];
            let a_only = [("authorization", ah.as_str())];
            deploy_replaced(&c.send("POST", "/act/modules?verb=confrd2:v&kind=action", &aw, Some(&demo))?)?;
            // alice opens `write` to bob, keeping every other action as it is.
            let cur = c.send("GET", "/act/confrd2:v/policy", &a_only, None)?;
            status(&cur, 200)?;
            let mut pol: serde_json::Value = serde_json::from_str(&cur.body).map_err(|e| e.to_string())?;
            pol["write"] = serde_json::json!(["owner", "sub:bob"]);
            policy_written(&c.send("PUT", "/act/confrd2:v/policy", &aj, Some(pol.to_string().as_bytes()))?)?;
            let before = c.send("GET", "/act/confrd2:v/policy", &a_only, None)?;
            status(&before, 200)?;
            let rep = c.send("POST", "/act/modules?verb=confrd2:v&kind=action", &bw, Some(&demo))?;
            if !(200..300).contains(&rep.status) {
                return Err(format!(
                    "a write-grantee's replacement is authorized, got {}; body={}",
                    rep.status,
                    truncate(&rep.body)
                ));
            }
            // Owner and policy are preserved: a code grant is not an ownership transfer.
            let after = c.send("GET", "/act/confrd2:v/policy", &a_only, None)?;
            status(&after, 200)?;
            if after.body != before.body {
                return Err(format!(
                    "the grantee's replacement changed the policy: before={} after={}",
                    truncate(&before.body),
                    truncate(&after.body)
                ));
            }
            contains(&after.body, "\"owner\":\"alice\"")
        });
        if gate(r, "OPT/VERB-OWNED-04", "verb-owned-by-caller")
            && (!strict
                || (gate(r, "OPT/VERB-OWNED-04", "object-policy") && gate(r, "OPT/VERB-OWNED-04", "verb-history")))
        {
            r.run_cond("OPT/VERB-OWNED-04", |c| {
                if strict {
                    return strict_owned_by_caller(c, &ah, &bh).map(|()| None);
                }
                let demo = fixture("RESTACT_FIX_DEMO")?;
                let aw = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
                let bw = [("authorization", bh.as_str()), ("content-type", "application/wasm")];
                let aj = [("authorization", ah.as_str()), ("content-type", "application/json")];
                deploy_replaced(&c.send("POST", "/act/modules?verb=confo4:v&kind=action", &aw, Some(&demo))?)?;
                policy_written(&c.send("PUT", "/act/confo4:v/policy", &aj, Some(br#"{"write":["owner","sub:bob"]}"#))?)?;
                if owned_bit(c, &ah, "confo4:v")? != Some(true) {
                    return Err("the owner must read true on a verb she deployed and opened write on, before anyone else writes".into());
                }
                // The grantee sends the bytes already in place: a code write counts whether or not it changes anything.
                // A grantee that cannot replace the code leaves nothing to observe.
                let rep = c.send("PUT", "/act/confo4:v/code", &bw, Some(&demo))?;
                if !(200..300).contains(&rep.status) {
                    return Ok(Some(format!("the server refused the write-grantee's code replacement ({}), so there is no foreign code to mark", rep.status)));
                }
                if owned_bit(c, &ah, "confo4:v")? != Some(false) {
                    return Err("the owner must read false once a write-grantee wrote the verb's code, even byte-identical".into());
                }
                // The owner putting her own code in place is the only way back.
                let back = c.send("POST", "/act/modules?verb=confo4:v&kind=action", &aw, Some(&demo))?;
                if !(200..300).contains(&back.status) {
                    return Err(format!("the owner's redeployment is authorized, got {}; body={}", back.status, truncate(&back.body)));
                }
                if owned_bit(c, &ah, "confo4:v")? != Some(true) {
                    return Err("the owner must read true again after she deployed code and declarations herself".into());
                }
                Ok(None)
            });
        }
        let mut control_note = None;
        r.run("AUTHZ/REDEPLOY-MANAGE-403", shares, |c| {
            if strict {
                return strict_redeploy_manage(c, &ah, &bh, history).map(|note| control_note = note);
            }
            let demo = fixture("RESTACT_FIX_DEMO")?;
            let aw = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
            let aj = [("authorization", ah.as_str()), ("content-type", "application/json")];
            let bj = [("authorization", bh.as_str()), ("content-type", "application/json")];
            let a_only = [("authorization", ah.as_str())];
            let b_only = [("authorization", bh.as_str())];
            deploy_replaced(&c.send("POST", "/act/modules?verb=confrd3:v&kind=action", &aw, Some(&demo))?)?;
            let cur = c.send("GET", "/act/confrd3:v/policy", &a_only, None)?;
            status(&cur, 200)?;
            let mut pol: serde_json::Value = serde_json::from_str(&cur.body).map_err(|e| e.to_string())?;
            pol["write"] = serde_json::json!(["owner", "sub:bob"]);
            policy_written(&c.send("PUT", "/act/confrd3:v/policy", &aj, Some(pol.to_string().as_bytes()))?)?;
            let before = c.send("GET", "/act/confrd3:v/policy", &a_only, None)?;
            // `write` reaches neither the policy nor the verb's existence.
            status(
                &c.send("PUT", "/act/confrd3:v/policy", &bj, Some(br#"{"write":["sub:bob"],"execute":"public"}"#))?,
                403,
            )?;
            status(&c.send("DELETE", "/act/confrd3:v/code", &b_only, None)?, 403)?;
            let after = c.send("GET", "/act/confrd3:v/policy", &a_only, None)?;
            if after.body != before.body {
                return Err(format!(
                    "a refused policy write changed the policy: before={} after={}",
                    truncate(&before.body),
                    truncate(&after.body)
                ));
            }
            let still = c.send("POST", "/act/confrd3:v", &a_only, Some(b"echo alive"))?;
            status(&still, 200).and_then(|_| contains(&still.body, "alive"))
        });
        if let Some(note) = control_note {
            r.note_pass("AUTHZ/REDEPLOY-MANAGE-403", &note);
        }
    } else {
        for id in ["AUTHZ/REDEPLOY-GRANTEE", "AUTHZ/REDEPLOY-MANAGE-403"] {
            r.absent(id, "code-management");
        }
        if gate(r, "OPT/VERB-OWNED-04", "verb-owned-by-caller") {
            r.absent("OPT/VERB-OWNED-04", "code-management");
        }
    }
    // Core "Verbs at Root Scope": with authentication configured, only an operator may define, replace or
    // roll back a verb at the unbound root or a leading-wildcard route. The caller is alice, an ordinary
    // credential. A refusal is `403` ahead of any object-binding answer, so a non-operator learns nothing
    // of the binding mode, and it registers nothing.
    r.run("AUTHZ/ROOT-SCOPE-DEFINE-403", Must, |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let aw = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        for route in [":confrootd", "%7Bid%7D:confrootd", "%7Bid%7D/x:confrootd"] {
            let refused = c.send("POST", &format!("/act/modules?verb={route}&kind=action"), &aw, Some(&demo))?;
            status(&refused, 403)
                .and_then(|_| contains(&refused.body, "forbidden"))
                .map_err(|e| format!("an ordinary credential defining '{route}': {e}"))?;
        }
        // Nothing was defined: the route does not resolve for anyone.
        status(&c.send("GET", "/act/:confrootd/meta", &[("authorization", ah.as_str())], None)?, 404)
    });
    let code_mgmt = r.features.contains("code-management");
    let history = r.features.contains("verb-history");
    match std::env::var("RESTACT_TOKEN_OPERATOR").ok().filter(|s| !s.is_empty()) {
        None => r.skip("AUTHZ/ROOT-SCOPE-REPLACE-403", "RESTACT_TOKEN_OPERATOR not set: no existing root verb to replace"),
        // Opening the verb's write policy needs `code-management`; without it a `403` could be the verb's own
        // write policy and not the root-scope rule.
        Some(_) if !code_mgmt => r.skip("AUTHZ/ROOT-SCOPE-REPLACE-403", "needs code-management to open the verb's write policy, so a 403 is the root-scope rule and not the verb's own policy"),
        Some(op) => {
            let oh = format!("Bearer {op}");
            r.run("AUTHZ/ROOT-SCOPE-REPLACE-403", Must, |c| {
                let demo = fixture("RESTACT_FIX_DEMO")?;
                let ow = [("authorization", oh.as_str()), ("content-type", "application/wasm")];
                let oj = [("authorization", oh.as_str()), ("content-type", "application/json")];
                let aw = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
                let aj = [("authorization", ah.as_str()), ("content-type", "application/json")];
                // The operator's verb is writable by everyone, so a refusal below is the root-scope rule
                // and not the verb's own write policy.
                let dep = c.send("POST", "/act/modules?verb=:confrootr&kind=action", &ow, Some(&demo))?;
                if deploy_replaced(&dep).is_err() {
                    return Err(format!("{UNAVAILABLE}the operator credential could not define ':confrootr' (got {})", dep.status));
                }
                policy_written(&c.send("PUT", "/act/:confrootr/policy", &oj, Some(br#"{"write":["public"],"execute":["public"]}"#))?)
                    .map_err(|e| format!("{UNAVAILABLE}the operator could not open ':confrootr' for writing: {e}"))?;
                // An ordinary caller's re-deploy through the deployment profile, then `PUT :code`; the rollback
                // leg runs only where `verb-history` is advertised.
                let redeploy = c.send("POST", "/act/modules?verb=:confrootr&kind=action", &aw, Some(&demo))?;
                status(&redeploy, 403).and_then(|_| contains(&redeploy.body, "forbidden")).map_err(|e| format!("an ordinary credential re-deploying a root verb: {e}"))?;
                let put = c.send("PUT", "/act/:confrootr/code", &aw, Some(&demo))?;
                status(&put, 403).and_then(|_| contains(&put.body, "forbidden")).map_err(|e| format!("an ordinary credential replacing the code of a root verb: {e}"))?;
                if history {
                    let target = br#"{"sha256":"0000000000000000000000000000000000000000000000000000000000000000"}"#;
                    let back = c.send("POST", "/act/:confrootr/rollback", &aj, Some(target))?;
                    status(&back, 403).and_then(|_| contains(&back.body, "forbidden")).map_err(|e| format!("an ordinary credential rolling back a root verb: {e}"))?;
                }
                let run = c.send("POST", "/act/:confrootr", &[("authorization", ah.as_str())], Some(b"echo mine"))?;
                status(&run, 200).and_then(|_| contains(&run.body, "mine"))
            });
        }
    }
    // Strict binding: a stranger may not define a verb on an object another principal owns,
    // and the object DELETE cascade is fail-closed.
    r.run("AUTHZ/FRESHKEY-OTHER-403", Level::Optional("object-binding"), |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let aw = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        let bw = [("authorization", bh.as_str()), ("content-type", "application/wasm")];
        stored(&c.send(
            "PUT",
            "/act/fkobj",
            &[("authorization", ah.as_str()), ("content-type", "application/json")],
            Some(br#"{"k":"v"}"#),
        )?)?;
        deploy_replaced(&c.send("POST", "/act/modules?verb=fkobj:a&kind=action", &aw, Some(&demo))?)?;
        // A fresh key on alice's object, by bob.
        status(&c.send("POST", "/act/modules?verb=fkobj:b&kind=action", &bw, Some(&demo))?, 403)?;
        // Nothing was defined: the route does not resolve for anyone.
        status(&c.send("GET", "/act/fkobj:b/meta", &[("authorization", ah.as_str())], None)?, 404)
    });
    r.run("AUTHZ/FRESHKEY-WILDCARD-403", Level::Optional("object-binding"), |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let aw = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        let bw = [("authorization", bh.as_str()), ("content-type", "application/wasm")];
        stored(&c.send(
            "PUT",
            "/act/fkroot",
            &[("authorization", ah.as_str()), ("content-type", "application/json")],
            Some(br#"{"k":"v"}"#),
        )?)?;
        deploy_replaced(&c.send("POST", "/act/modules?verb=fkroot/%7Bid%7D:a&kind=action", &aw, Some(&demo))?)?;
        // A wildcard verb under a root bob does not own.
        status(&c.send("POST", "/act/modules?verb=fkroot/%7Bid%7D:b&kind=action", &bw, Some(&demo))?, 403)
    });
    // Strict binding needs write authority over an existing object to define, replace or remove a
    // verb on it, not only ownership: an owner whose own `$policy.write` leaves her out is refused.
    r.run("AUTHZ/WRITE-AUTHORITY-OWNER-403", Level::Optional("object-binding"), |c| {
        let o = format!("wacobj-{}", run_uid());
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let aw = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        let aj = [("authorization", ah.as_str()), ("content-type", "application/json")];
        stored(&c.send("PUT", &format!("/act/{o}"), &aj, Some(br#"{"k":"v"}"#))?)?;
        status(&c.send("POST", &format!("/act/modules?verb={o}:a&kind=action"), &aw, Some(&demo))?, 201)?;
        // Close the object's write to a role the owner does not hold; the data plane then refuses her too.
        let close = c.send(
            "PUT",
            &format!("/act/{o}"),
            &aj,
            Some(br#"{"$policy":{"read":["public"],"write":["role:editor"]}}"#),
        )?;
        if !(200..300).contains(&close.status) {
            return Err(format!(
                "{UNAVAILABLE}the owner could not narrow the object's write policy (got {})",
                close.status
            ));
        }
        status(&c.send("PUT", &format!("/act/{o}"), &aj, Some(br#"{"k":"w"}"#))?, 403)
            .map_err(|e| format!("{UNAVAILABLE}the object's write policy does not refuse its owner: {e}"))?;
        let redeploy = c.send("POST", &format!("/act/modules?verb={o}:a&kind=action"), &aw, Some(&demo))?;
        status(&redeploy, 403)
            .and_then(|_| contains(&redeploy.body, "forbidden"))
            .map_err(|e| format!("re-deploying a verb: {e}"))?;
        // The three management legs need `code-management`, as OPT/CODE-02 and ROOT-SCOPE-REPLACE do.
        if code_mgmt {
            status(&c.send("PUT", &format!("/act/{o}:a/code"), &aw, Some(&demo))?, 403)
                .map_err(|e| format!("replacing the code: {e}"))?;
            status(&c.send("PUT", &format!("/act/{o}:a/policy"), &aj, Some(br#"{"execute":["public"]}"#))?, 403)
                .map_err(|e| format!("writing the verb's policy: {e}"))?;
            status(&c.send("DELETE", &format!("/act/{o}:a/code"), &[("authorization", ah.as_str())], None)?, 403)
                .map_err(|e| format!("removing the verb: {e}"))?;
        }
        status(&c.send("POST", &format!("/act/modules?verb={o}:b&kind=action"), &aw, Some(&demo))?, 403)
            .map_err(|e| format!("a fresh verb: {e}"))?;
        status(&c.send("GET", &format!("/act/{o}:b/meta"), &[("authorization", ah.as_str())], None)?, 404)
            .map_err(|e| format!("the refused definition registered nothing: {e}"))
    });
    // ADR-0118 D1: a create of X is refused 409 `ancestor-claim` when an object another principal owns
    // lies below X. Gated on the discovery token; the refusal changes nothing, and the descendant's owner
    // may still create the ancestor.
    r.run("AUTHZ/ANCESTOR-CLAIM", Level::Optional("ancestor-creation-guard"), |c| {
        let aj = [("authorization", ah.as_str()), ("content-type", "application/json")];
        let bj = [("authorization", bh.as_str()), ("content-type", "application/json")];
        // An ancestor alice already owns answers bob on ownership, so each run takes a new one.
        let base = format!("acgx-{}", run_uid());
        let (ancestor, inner) = (format!("/act/{base}"), format!("{base}/inner"));
        stored(&c.send("PUT", &format!("/act/{inner}"), &aj, Some(br#"{"k":"v"}"#))?)?;
        let refused = c.send("PUT", &ancestor, &bj, Some(br#"{"k":"v"}"#))?;
        status(&refused, 409)?;
        contains(&refused.body, "ancestor-claim")?;
        // Every decoded string is searched except one that is wholly a token (an id, a hash), which can hold
        // "alice" by chance.
        let problem = serde_json::from_str::<serde_json::Value>(&refused.body)
            .map_err(|e| format!("the refusal is a JSON problem: {e}: {}", truncate(&refused.body)))?;
        if json_names(&problem, "alice") || json_names(&problem, &inner) {
            return Err(format!(
                "the refusal must not name the other principal or their object: {}",
                truncate(&refused.body)
            ));
        }
        status(&c.send("GET", &ancestor, &[("authorization", ah.as_str())], None)?, 404)
            .map_err(|e| format!("the refused create stored nothing: {e}"))?;
        stored(&c.send("PUT", &ancestor, &aj, Some(br#"{"k":"v"}"#))?)
            .map_err(|e| format!("the descendant's owner may create the ancestor: {e}"))
    });
    // ADR-0199 (restact/restact#314): a governing anchor is deleted only by a caller who may write its
    // `$policy`, and only while no stored descendant takes its policy from it. A descendant with its own
    // `$policy` does not block. Gated on the discovery token.
    r.run("AUTHZ/ANCHOR-DELETE", Level::Optional("object-policy-inheritance"), |c| {
        let aj = [("authorization", ah.as_str()), ("content-type", "application/json")];
        let a = [("authorization", ah.as_str())];
        let b = [("authorization", bh.as_str())];
        let o = format!("agd-{}", run_uid());
        let anchor = br#"{"k":"v","$policy":{"inherit":true,"read":["owner","sub:bob"],"write":["owner"],"delete":["owner","sub:bob"]}}"#;
        stored(&c.send("PUT", &format!("/act/{o}"), &aj, Some(anchor))?)?;
        stored(&c.send("PUT", &format!("/act/{o}/governed"), &aj, Some(br#"{"k":"v"}"#))?)?;
        let own = br#"{"k":"v","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}"#;
        stored(&c.send("PUT", &format!("/act/{o}/own"), &aj, Some(own))?)?;
        // Bob is on the delete list and may read, but may not write the anchor's `$policy`.
        let by_bob = c.send("DELETE", &format!("/act/{o}"), &b, None)?;
        status(&by_bob, 403).map_err(|e| format!("a non-owner on the anchor's delete list: {e}"))?;
        let refused = c.send("DELETE", &format!("/act/{o}"), &a, None)?;
        status(&refused, 409).map_err(|e| format!("the owner, while a governed descendant exists: {e}"))?;
        contains(&refused.body, "governing-anchor")?;
        let problem = serde_json::from_str::<serde_json::Value>(&refused.body)
            .map_err(|e| format!("the refusal is a JSON problem: {e}: {}", truncate(&refused.body)))?;
        if json_names(&problem, &format!("{o}/governed")) {
            return Err(format!("the refusal must not name a descendant: {}", truncate(&refused.body)));
        }
        status(&c.send("GET", &format!("/act/{o}"), &a, None)?, 200)
            .map_err(|e| format!("the refused delete removed nothing: {e}"))?;
        // Bob reads the descendant only through the anchor's `read` list.
        status(&c.send("GET", &format!("/act/{o}/governed"), &b, None)?, 200)
            .map_err(|e| format!("the anchor still governs the descendant: {e}"))?;
        status(&c.send("DELETE", &format!("/act/{o}/governed"), &a, None)?, 204)?;
        status(&c.send("DELETE", &format!("/act/{o}"), &a, None)?, 204)
            .map_err(|e| format!("the owner, once only a self-governed descendant is left: {e}"))?;
        status(&c.send("GET", &format!("/act/{o}/own"), &b, None)?, 404)
            .map_err(|e| format!("the descendant with its own policy keeps it: {e}"))?;
        status(&c.send("GET", &format!("/act/{o}/own"), &a, None)?, 200)
            .map_err(|e| format!("the descendant with its own policy is still there: {e}"))
    });
    // ADR-0118 D1: a verb frame is never exempt, whoever invokes it. An operator invoking a verb whose
    // bound `set` would create an object above alice's is refused like anyone. (The operator signal
    // itself is host-specific and is not tested here.)
    match (std::env::var("RESTACT_TOKEN_OPERATOR").ok().filter(|t| !t.is_empty()), fixture_opt("RESTACT_FIX_COUNTER")) {
        (Some(op), Some(counter)) => {
            let oh = format!("Bearer {op}");
            r.run("AUTHZ/ANCESTOR-CLAIM-VERB-FRAME", Level::Optional("ancestor-creation-guard"), |c| {
                let aj = [("authorization", ah.as_str()), ("content-type", "application/json")];
                let aw = [("authorization", ah.as_str()), ("content-type", "text/javascript")];
                // A coupled binding mode needs the verb's anchor object first.
                stored(&c.send("PUT", "/act/acgv", &aj, Some(br#"{"k":"v"}"#))?)?;
                deploy_replaced(&c.send(
                    "POST",
                    "/act/modules?verb=acgv/%7Bid%7D:bump&kind=action&exec=public&lang=text/javascript&wall_ms=30000",
                    &aw,
                    Some(&counter),
                )?)?;
                props_exposed_as(c, &ah, "acgv/%7Bid%7D:bump", &["PUT"])?;
                status(
                    &c.send(
                        "PUT",
                        "/act/acgv/%7Bid%7D:bump/props",
                        &aj,
                        Some(br#"{"dataProperties":[{"name":"count"}]}"#),
                    )?,
                    204,
                )?;
                stored(&c.send("PUT", "/act/acgv/1/inner", &aj, Some(br#"{"k":"v"}"#))?)?;
                let refused = c.send("POST", "/act/acgv/1:bump", &[("authorization", oh.as_str())], None)?;
                status(&refused, 409)
                    .map_err(|e| format!("an operator invoking a verb that creates above alice's object: {e}"))?;
                contains(&refused.body, "ancestor-claim")?;
                status(&c.send("GET", "/act/acgv/1", &[("authorization", ah.as_str())], None)?, 404)
                    .map_err(|e| format!("the refused create stored nothing: {e}"))
            });
        }
        _ => r.skip(
            "AUTHZ/ANCESTOR-CLAIM-VERB-FRAME",
            "RESTACT_TOKEN_OPERATOR or the RESTACT_FIX_COUNTER fixture not set",
        ),
    }
    if gate(r, "AUTHZ/CASCADE-PARITY", "object-binding")
        && gate(r, "AUTHZ/CASCADE-PARITY", "code-management")
        && gate(r, "AUTHZ/CASCADE-PARITY", "verb-reference-deployment")
    {
        r.run("AUTHZ/CASCADE-PARITY", Level::Optional("object-binding"), |c| cascade_parity_check(c, &ah, &bh));
    }
    const REFUSE_PARITY: &str = "AUTHZ/CASCADE-REFUSE-PARITY";
    if gate(r, REFUSE_PARITY, "delete-refuse-cascade")
        && gate(r, REFUSE_PARITY, "object-binding")
        && gate(r, REFUSE_PARITY, "object-policy")
        && gate(r, REFUSE_PARITY, "code-management")
        && gate(r, REFUSE_PARITY, "verb-reference-deployment")
    {
        r.run("AUTHZ/CASCADE-REFUSE-PARITY", Level::Optional("delete-refuse-cascade"), |c| {
            cascade_refuse_parity_check(c, &ah, &bh)
        });
    }
    r.run("AUTHZ/CASCADE-FAILCLOSED", Level::Optional("object-binding"), |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let aw = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        let aj = [("authorization", ah.as_str()), ("content-type", "application/json")];
        // alice opens `delete` on her object to everyone, then binds a verb only she can remove.
        stored(&c.send(
            "PUT",
            "/act/fkdel",
            &aj,
            Some(br#"{"k":"v","$policy":{"read":["public"],"delete":["public"]}}"#),
        )?)?;
        deploy_replaced(&c.send("POST", "/act/modules?verb=fkdel:v&kind=action", &aw, Some(&demo))?)?;
        // bob may delete the object but not the verb: the cascade is refused and nothing is removed.
        let del = c.send("DELETE", "/act/fkdel", &[("authorization", bh.as_str())], None)?;
        if !matches!(del.status, 401 | 403) {
            return Err(format!(
                "the cascade must be refused for a caller who cannot delete every verb, got {}",
                del.status
            ));
        }
        status(&c.send("GET", "/act/fkdel", &[("authorization", ah.as_str())], None)?, 200)
            .map_err(|e| format!("the object survives a refused cascade: {e}"))?;
        status(&c.send("GET", "/act/fkdel:v/meta", &[("authorization", ah.as_str())], None)?, 200)
            .map_err(|e| format!("the verb survives a refused cascade: {e}"))
    });
    // restact#407 (ADR-0112 A1): an inherited value is gated at the HOLDING
    // ancestor. Bob owns the child `cinh/1`, yet must not read alice's owner-only value
    // through it. The draft's rule (§Declared Data Properties: inheritance "never
    // reveals more than a direct read") fixes the bob half; alice's read through bob's
    // child is host-defined, so it is deliberately NOT asserted. Binding-aware: alice
    // creates the holder BEFORE deploying on it, so a strict server passes too.
    r.run("OPT/PROPDEF-02", Level::Optional("property-inheritance"), |c| {
        let aj = [("authorization", ah.as_str()), ("content-type", "application/json")];
        let bj = [("authorization", bh.as_str()), ("content-type", "application/json")];
        stored(&c.send("PUT", "/act/cinh", &aj, Some(br#"{"seed":"0"}"#))?)?;
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let aw = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        deploy_replaced(&c.send("POST", "/act/modules?verb=cinh:decl&kind=action", &aw, Some(&demo))?)?;
        props_exposed_as(c, &ah, "cinh:decl", &["PUT"])?;
        let props = br#"{"dataProperties":[{"name":"sec","inherit":true,"acl":{"read":["owner"],"write":["owner"]}},{"name":"pub","inherit":true,"acl":{"read":["public"],"write":["owner"]}}]}"#;
        status(&c.send("PUT", "/act/cinh:decl/props", &aj, Some(props))?, 204)?;
        stored(&c.send("PUT", "/act/cinh", &aj, Some(br#"{"sec":"C-SECRET","pub":"C-OPEN"}"#))?)?;
        stored(&c.send("PUT", "/act/cinh/1", &bj, Some(br#"{"x":"1"}"#))?)?;
        let got = c.send("GET", "/act/cinh/1", &[("authorization", bh.as_str())], None)?;
        status(&got, 200)?;
        contains(&got.body, "C-OPEN")?;
        if got.body.contains("C-SECRET") {
            return Err(format!("bob read the holder's owner-only value through his own child: {}", truncate(&got.body)));
        }
        let held = c.send("GET", "/act/cinh", &[("authorization", ah.as_str())], None)?;
        status(&held, 200)?;
        contains(&held.body, "C-SECRET")
    });
    // ADR-0111 (restact#254): ownership is fixed on both planes. Nobody can give an
    // object or a verb away, restating the current owner is a no-op, and a `client:`
    // subject is never an owner. Each case uses its own route so it is independent.
    let objpol_read = r.features.contains("object-policy-read");
    r.run("AUTHZ/OWNER-FIXED-OBJ", Must, |c| {
        let bj = [("authorization", bh.as_str()), ("content-type", "application/json")];
        stored(&c.send("PUT", "/act/confown/1", &bj, Some(br#"{"k":"v"}"#))?)?;
        // The owner cannot give the object away, even to a named subject.
        // The refused write also carries a data change: it must apply nothing.
        status(&c.send("PUT", "/act/confown/1", &bj, Some(br#"{"k":"changed","$owner":"alice"}"#))?, 403)?;
        let kept = c.send("GET", "/act/confown/1", &[("authorization", bh.as_str())], None)?;
        status(&kept, 200)?;
        contains(&kept.body, "\"k\":\"v\"")?;
        // Restating the current owner is a no-op.
        stored(&c.send("PUT", "/act/confown/1", &bj, Some(br#"{"k":"v2","$owner":"bob"}"#))?)?;
        if objpol_read {
            let got = c.send("GET", "/act/confown/1?meta=policy", &[("authorization", bh.as_str())], None)?;
            status(&got, 200)?;
            contains(&got.body, "\"owner\":\"bob\"")?;
        }
        Ok(())
    });
    r.run("AUTHZ/OWNER-FIXED-VERB", Must, |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let bw = [("authorization", bh.as_str()), ("content-type", "application/wasm")];
        let bj = [("authorization", bh.as_str()), ("content-type", "application/json")];
        let b_only = [("authorization", bh.as_str())];
        deploy_replaced(&c.send("POST", "/act/modules?verb=confown:v&kind=action", &bw, Some(&demo))?)?;
        // Naming a different owner is refused and applies nothing.
        let before = c.send("GET", "/act/confown:v/policy", &b_only, None)?;
        status(&before, 200)?;
        status(&c.send("PUT", "/act/confown:v/policy", &bj, Some(br#"{"owner":"alice","execute":"public"}"#))?, 403)?;
        let cur = c.send("GET", "/act/confown:v/policy", &b_only, None)?;
        status(&cur, 200)?;
        // The 403 changed nothing: the policy reads back exactly as before (`execute` included).
        if cur.body != before.body {
            return Err(format!(
                "the refused policy PUT changed the policy: before={} after={}",
                truncate(&before.body),
                truncate(&cur.body)
            ));
        }
        contains(&cur.body, "\"owner\":\"bob\"")?;
        // An unchanged re-save (GET-then-PUT) is a no-op.
        policy_written(&c.send("PUT", "/act/confown:v/policy", &bj, Some(cur.body.as_bytes()))?)?;
        // A present-but-non-string owner is malformed.
        status(&c.send("PUT", "/act/confown:v/policy", &bj, Some(br#"{"owner":1}"#))?, 400)
    });
    r.run("AUTHZ/OWNER-CLIENT-SUBJECT", Must, |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let bw = [("authorization", bh.as_str()), ("content-type", "application/wasm")];
        let bj = [("authorization", bh.as_str()), ("content-type", "application/json")];
        deploy_replaced(&c.send("POST", "/act/modules?verb=confown:cs&kind=action", &bw, Some(&demo))?)?;
        let b_only = [("authorization", bh.as_str())];
        let vbefore = c.send("GET", "/act/confown:cs/policy", &b_only, None)?;
        status(&vbefore, 200)?;
        status(&c.send("PUT", "/act/confown:cs/policy", &bj, Some(br#"{"owner":"client:abc123"}"#))?, 403)?;
        // The refused verb-policy PUT changed nothing: the policy reads back exactly as before.
        let vafter = c.send("GET", "/act/confown:cs/policy", &b_only, None)?;
        status(&vafter, 200)?;
        if vafter.body != vbefore.body {
            return Err(format!(
                "the refused policy PUT changed the policy: before={} after={}",
                truncate(&vbefore.body),
                truncate(&vafter.body)
            ));
        }
        contains(&vafter.body, "\"owner\":\"bob\"")?;
        stored(&c.send("PUT", "/act/confown/2", &bj, Some(br#"{"k":"v"}"#))?)?;
        let obefore = c.send("GET", "/act/confown/2", &b_only, None)?;
        status(&obefore, 200)?;
        status(&c.send("PUT", "/act/confown/2", &bj, Some(br#"{"$owner":"client:abc123"}"#))?, 403)?;
        // The refused object write changed nothing: the data and (when readable) the owner are kept.
        let oafter = c.send("GET", "/act/confown/2", &b_only, None)?;
        status(&oafter, 200)?;
        if oafter.body != obefore.body {
            return Err(format!(
                "the refused object write changed the object: before={} after={}",
                truncate(&obefore.body),
                truncate(&oafter.body)
            ));
        }
        if objpol_read {
            let got = c.send("GET", "/act/confown/2?meta=policy", &b_only, None)?;
            status(&got, 200)?;
            contains(&got.body, "\"owner\":\"bob\"")?;
        }
        Ok(())
    });
    // ADR-0108: born-private verbs, strict `exec`, keep-on-replace.
    // RED-BEFORE-GREEN: the host does not advertise `verb-private-default` yet, so
    // these SKIP until the implementation lands; they then run on both backends.
    let born = Level::Optional("verb-private-default");
    r.run("AUTHZ/BORN-PRIVATE", born, |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let h = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        deploy_replaced(&c.send("POST", "/act/modules?verb=conf:born&kind=action", &h, Some(&demo))?)?;
        let a = [("authorization", ah.as_str())];
        let b = [("authorization", bh.as_str())];
        status(&c.send("POST", "/act/conf:born", &a, Some(b"echo ok"))?, 200)?;
        status(&c.send("POST", "/act/conf:born", &b, Some(b"echo ok"))?, 403)?;
        status(&c.anonymous().send("POST", "/act/conf:born", &[], Some(b"echo ok"))?, 401)?;
        status(&c.send("GET", "/act/conf:born/meta", &b, None)?, 403)?;
        status(&c.send("GET", "/act/conf:born/code", &b, None)?, 403)?;
        // ADR-0139: discovery lists a verb only to a caller who may read or invoke it, or owns it.
        let disc = |who: Option<&str>| -> Result<Vec<String>, String> {
            let d = match who {
                Some(h) => c.send("GET", "/.well-known/restact", &[("authorization", h)], None)?,
                None => c.anonymous().send("GET", "/.well-known/restact", &[], None)?,
            };
            status(&d, 200)?;
            Ok(listed_routes(&d))
        };
        if !disc(Some(ah.as_str()))?.iter().any(|r| r == "conf:born") {
            return Err("the owner must see a born-private verb in discovery".into());
        }
        if disc(Some(bh.as_str()))?.iter().any(|r| r == "conf:born") {
            return Err("another user must not see a born-private verb in discovery".into());
        }
        if disc(None)?.iter().any(|r| r == "conf:born") {
            return Err("the anonymous caller must not see a born-private verb in discovery".into());
        }
        Ok(())
    });
    r.run("AUTHZ/EXEC-STRICT", born, |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let h = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        for q in ["exec=bogus", "exec="] {
            let r = c.send("POST", &format!("/act/modules?verb=conf:strict&kind=action&{q}"), &h, Some(&demo))?;
            status(&r, 400)?;
        }
        Ok(())
    });
    r.run("AUTHZ/EXEC-PUBLIC", born, |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let h = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        deploy_replaced(&c.send("POST", "/act/modules?verb=conf:pubexec&kind=action&exec=public", &h, Some(&demo))?)?;
        let b = [("authorization", bh.as_str())];
        status(&c.send("POST", "/act/conf:pubexec", &b, Some(b"echo ok"))?, 200)?;
        // read stays owner-only
        status(&c.send("GET", "/act/conf:pubexec/meta", &b, None)?, 403)
    });
    r.run("AUTHZ/KEEP-ON-REPLACE", born, |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let h = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        deploy_replaced(&c.send("POST", "/act/modules?verb=conf:keep&kind=action", &h, Some(&demo))?)?;
        let hj = [("authorization", ah.as_str()), ("content-type", "application/json")];
        let w = c.send("PUT", "/act/conf:keep/policy", &hj, Some(br#"{"execute":["public"]}"#))?;
        policy_written(&w)?;
        deploy_replaced(&c.send("POST", "/act/modules?verb=conf:keep&kind=action", &h, Some(&demo))?)?;
        let b = [("authorization", bh.as_str())];
        status(&c.send("POST", "/act/conf:keep", &b, Some(b"echo ok"))?, 200)
    });
    // ADR-0139: discovery, `/openapi.json` and the Vary/401 rules. Must checks: the rule is not optional.
    let dv_deploy = |c: &Client, verb: &str, policy: &str| -> Result<(), String> {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let h = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        deploy_replaced(&c.send("POST", &format!("/act/modules?verb={verb}&kind=action"), &h, Some(&demo))?)?;
        let hj = [("authorization", ah.as_str()), ("content-type", "application/json")];
        policy_written(&c.send("PUT", &format!("/act/{verb}/policy"), &hj, Some(policy.as_bytes()))?)
    };
    let dv_list = |c: &Client, who: Option<&str>| -> Result<Vec<String>, String> {
        let d = match who {
            Some(h) => c.send("GET", "/.well-known/restact", &[("authorization", h)], None)?,
            None => c.anonymous().send("GET", "/.well-known/restact", &[], None)?,
        };
        status(&d, 200)?;
        Ok(listed_routes(&d))
    };
    r.run("DISCOVERY/FILTERED", Must, |c| {
        dv_deploy(c, "confdv:private", r#"{"read":["owner"],"execute":["owner"],"write":["owner"]}"#)?;
        dv_deploy(c, "confdv:open", r#"{"read":["public"],"execute":["public"],"write":["owner"]}"#)?;
        dv_deploy(c, "confdv:readonly", r#"{"read":["sub:bob"],"execute":["owner"],"write":["owner"]}"#)?;
        // The owner lists her own verbs, however restrictive their policy.
        let a = dv_list(c, Some(ah.as_str()))?;
        for v in ["confdv:private", "confdv:open", "confdv:readonly"] {
            if !a.iter().any(|r| r == v) {
                return Err(format!("the owner must list {v}; got {a:?}"));
            }
        }
        for (who, label) in [(Some(bh.as_str()), "another user"), (None, "the anonymous caller")] {
            let l = dv_list(c, who)?;
            if l.iter().any(|r| r == "confdv:private") {
                return Err(format!("{label} must not list an owner-only verb; got {l:?}"));
            }
            if !l.iter().any(|r| r == "confdv:open") {
                return Err(format!("{label} must list a verb it may read and execute; got {l:?}"));
            }
        }
        // A read-only grant is enough to see a verb.
        let b = dv_list(c, Some(bh.as_str()))?;
        if !b.iter().any(|r| r == "confdv:readonly") {
            return Err(format!("a caller the policy admits for read lists the verb; got {b:?}"));
        }
        if dv_list(c, None)?.iter().any(|r| r == "confdv:readonly") {
            return Err("the anonymous caller is not admitted by sub:bob".into());
        }
        Ok(())
    });
    r.run("DISCOVERY/EXEC-ONLY", Must, |c| {
        dv_deploy(c, "confdv:execonly", r#"{"read":["owner"],"execute":["sub:bob"],"write":["owner"]}"#)?;
        let b = dv_list(c, Some(bh.as_str()))?;
        if !b.iter().any(|r| r == "confdv:execonly") {
            return Err(format!("a caller the policy admits for execute lists the verb; got {b:?}"));
        }
        if dv_list(c, None)?.iter().any(|r| r == "confdv:execonly") {
            return Err("a caller the policy does not admit must not list it".into());
        }
        Ok(())
    });
    r.run("DISCOVERY/BADTOKEN-401", Must, |c| {
        let d = c.anonymous().send("GET", "/.well-known/restact", &[("authorization", "Bearer not.a.jwt")], None)?;
        // A bad credential is refused, never read as the anonymous caller.
        status(&d, 401)
    });
    r.run("DISCOVERY/VARY", Must, |c| {
        let varies = |resp: &Resp, what: &str| -> Result<(), String> {
            match resp.vary.as_deref() {
                Some(v) if v.to_ascii_lowercase().contains("authorization") => Ok(()),
                other => Err(format!("{what}: Vary must name Authorization, got {other:?}")),
            }
        };
        let anon = c.anonymous().send("GET", "/.well-known/restact", &[], None)?;
        status(&anon, 200)?;
        varies(&anon, "anonymous 200")?;
        let own = c.send("GET", "/.well-known/restact", &[("authorization", ah.as_str())], None)?;
        status(&own, 200)?;
        varies(&own, "authenticated 200")?;
        // A caller's response is private to it. The draft does not forbid `private` on the
        // anonymous response, so it is not checked.
        if !own.cache_control.as_deref().unwrap_or("").contains("private") {
            return Err(format!(
                "a response computed for a caller is Cache-Control: private, got {:?}",
                own.cache_control
            ));
        }
        let bad = c.anonymous().send("GET", "/.well-known/restact", &[("authorization", "Bearer not.a.jwt")], None)?;
        status(&bad, 401)?;
        varies(&bad, "401")
    });
    r.run("DISCOVERY/HIDDEN-INVOKE-403", Must, |c| {
        dv_deploy(c, "confdv:hidden", r#"{"read":["owner"],"execute":["owner"],"write":["owner"]}"#)?;
        // The verb is not listed to bob ...
        if dv_list(c, Some(bh.as_str()))?.iter().any(|r| r == "confdv:hidden") {
            return Err("precondition: bob must not list confdv:hidden".into());
        }
        // ... and still a refusal when invoked, never answered as absent.
        let b = c.send("POST", "/act/confdv:hidden", &[("authorization", bh.as_str())], Some(b"echo ok"))?;
        status(&b, 403)?;
        if b.body.contains("verb-not-deployed") {
            return Err(format!("a refusal must not read as an absent verb: {}", truncate(&b.body)));
        }
        let a = c.anonymous().send("POST", "/act/confdv:hidden", &[], Some(b"echo ok"))?;
        status(&a, 401)?;
        if a.body.contains("verb-not-deployed") {
            return Err(format!("a refusal must not read as an absent verb: {}", truncate(&a.body)));
        }
        Ok(())
    });
    r.run("OPENAPI/FILTERED", Level::Optional("openapi-document"), |c| {
        dv_deploy(c, "confdv:oapipriv", r#"{"read":["owner"],"execute":["owner"],"write":["owner"]}"#)?;
        let doc = |who: Option<&str>| -> Result<Resp, String> {
            let d = match who {
                Some(h) => c.send("GET", "/openapi.json", &[("authorization", h)], None)?,
                None => c.anonymous().send("GET", "/openapi.json", &[], None)?,
            };
            status(&d, 200)?;
            Ok(d)
        };
        let has =
            |d: &Resp| json_of(d)["paths"].as_object().map(|m| m.contains_key("/act/confdv:oapipriv")).unwrap_or(false);
        let own = doc(Some(ah.as_str()))?;
        if !has(&own) {
            return Err("the owner's /openapi.json documents her verb".into());
        }
        for (who, label) in [(Some(bh.as_str()), "another user"), (None, "the anonymous caller")] {
            if has(&doc(who)?) {
                return Err(format!("{label} must not see an owner-only verb in /openapi.json"));
            }
        }
        let anon = doc(None)?;
        if anon.etag == own.etag {
            return Err("the owner's and the anonymous caller's documents differ, so their ETags must".into());
        }
        let bad = c.anonymous().send("GET", "/openapi.json", &[("authorization", "Bearer not.a.jwt")], None)?;
        status(&bad, 401)
    });
    r.run("DISCOVERY/READERS", Level::Optional("readers-matchers"), |c| {
        let hj = [("authorization", ah.as_str()), ("content-type", "application/json")];
        let put = |read: &str| -> Result<(), String> {
            let body = format!(r#"{{"n":"1","$policy":{{"read":{read},"write":["owner"],"delete":["owner"]}}}}"#);
            stored(&c.send("PUT", "/act/confdvr/ws", &hj, Some(body.as_bytes()))?)
        };
        put(r#"["owner"]"#)?;
        dv_deploy(
            c,
            "confdv:readers",
            r#"{"read":["owner"],"execute":["owner","readers:confdvr/ws"],"write":["owner"]}"#,
        )?;
        let listed = |c: &Client| -> Result<bool, String> {
            Ok(dv_list(c, Some(bh.as_str()))?.iter().any(|r| r == "confdv:readers"))
        };
        if listed(c)? {
            return Err("bob is not yet a reader of confdvr/ws".into());
        }
        put(r#"["owner","sub:bob"]"#)?;
        if !listed(c)? {
            return Err("bob reads confdvr/ws, so he lists the verb on the next request".into());
        }
        put(r#"["owner"]"#)?;
        if listed(c)? {
            return Err("a revoked read takes effect on the next request".into());
        }
        Ok(())
    });
    r.run("DISCOVERY/SUBTOKEN-EMPTY", Level::Optional("path-scoped-tokens"), |c| {
        let hj = [("authorization", ah.as_str()), ("content-type", "application/json")];
        stored(&c.send(
            "PUT",
            "/act/confdvs/1",
            &hj,
            Some(br#"{"n":"1","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}"#),
        )?)?;
        let m = c.send("POST", "/act/tokens/sub", &hj, Some(br#"{"prefix":"confdvs/1"}"#))?;
        status(&m, 200)?;
        let sub = json_of(&m)["token"].as_str().ok_or("sub-token response has no token")?.to_string();
        let d = c.anonymous().send(
            "GET",
            "/.well-known/restact",
            &[("authorization", format!("Bearer {sub}").as_str())],
            None,
        )?;
        status(&d, 200)?;
        if !listed_routes(&d).is_empty() {
            return Err(format!(
                "a path-scoped token reaches no verb route, so it lists none; got {:?}",
                listed_routes(&d)
            ));
        }
        if json_of(&d)["service"].is_null() {
            return Err("the service object is still served".into());
        }
        Ok(())
    });
    // ADR-0108 D10 create-only. Gated on the conditional-requests token (D12); reported SKIP
    // on a host that does not advertise it.
    r.run("AUTHZ/CREATE-ONLY", Level::Optional("verb-conditional-requests"), |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let h = [("authorization", ah.as_str()), ("content-type", "application/wasm"), ("if-none-match", "*")];
        let once = format!("/act/modules?verb=confonce-{}:v&kind=action", run_uid());
        status(&c.send("POST", &once, &h, Some(&demo))?, 201)?;
        status(&c.send("POST", &once, &h, Some(&demo))?, 412)?;
        let bad = [("authorization", ah.as_str()), ("content-type", "application/wasm"), ("if-none-match", "\"x\"")];
        status(&c.send("POST", "/act/modules?verb=conf:once2&kind=action", &bad, Some(&demo))?, 400)
    });
    // ADR-0108 D8-D12: conditional verb management, gated on the one token. A
    // read-modify-write on a verb's policy/props/code is lost-update-free: the
    // facet validators come back on GET and on a successful write, a stale
    // `If-Match` is 412 and changes nothing, a fresh one succeeds.
    let vcond = Level::Optional("verb-conditional-requests");
    r.run("AUTHZ/COND-VERB-FACETS", vcond, |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let h = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        // Facets stored by an earlier run would leave the validators unchanged.
        let verb = format!("confcvf-{}:v", run_uid());
        status(&c.send("POST", &format!("/act/modules?verb={verb}&kind=action"), &h, Some(&demo))?, 201)?;
        let hj = [("authorization", ah.as_str()), ("content-type", "application/json")];
        for (facet, body) in [
            ("policy", &br#"{"execute":["public"]}"#[..]),
            ("props", &br#"{"dataProperties":[{"name":"n","scope":"shared"}]}"#[..]),
        ] {
            if facet == "props" {
                if let Err(e) = props_exposed_as(c, &ah, &verb, &["GET", "PUT"]) {
                    let why = e.strip_prefix(UNAVAILABLE).ok_or(&e)?;
                    return Ok(Some(Note(format!("props leg not run: {why}"))));
                }
            }
            let uri = format!("/act/{verb}/{facet}");
            let g = c.send("GET", &uri, &[("authorization", ah.as_str())], None)?;
            status(&g, 200)?;
            let e0 = g.etag.ok_or(format!("no ETag on GET {facet}"))?;
            // A stale tag is 412 and changes nothing.
            let stale =
                [("authorization", ah.as_str()), ("content-type", "application/json"), ("if-match", "\"stale\"")];
            status(&c.send("PUT", &uri, &stale, Some(body))?, 412)?;
            let again = c.send("GET", &uri, &[("authorization", ah.as_str())], None)?;
            if again.etag.as_deref() != Some(e0.as_str()) {
                return Err(format!("{facet}: a refused write changed the validator"));
            }
            // A fresh tag succeeds and the response carries the new validator.
            let fresh =
                [("authorization", ah.as_str()), ("content-type", "application/json"), ("if-match", e0.as_str())];
            let w = c.send("PUT", &uri, &fresh, Some(body))?;
            stored(&w)?;
            let e1 = w.etag.clone().ok_or(format!("no ETag on PUT {facet}"))?;
            if e1 == e0 {
                return Err(format!("{facet}: validator did not change with the value"));
            }
            let after = c.send("GET", &uri, &[("authorization", ah.as_str())], None)?;
            if after.etag.as_deref() != Some(e1.as_str()) {
                return Err(format!("{facet}: PUT ETag differs from the next GET's"));
            }
            // Absent If-Match stays unconditional.
            stored(&c.send("PUT", &uri, &hj, Some(body))?)?;
        }
        Ok(None)
    });
    let history = r.features.contains("verb-history");
    r.run("AUTHZ/COND-VERB-CODE", vcond, |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let wc = fixture("RESTACT_FIX_WC")?;
        let h = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        deploy_replaced(&c.send("POST", "/act/modules?verb=conf:cvc&kind=action", &h, Some(&demo))?)?;
        let a = [("authorization", ah.as_str())];
        let first = c.send("GET", "/act/conf:cvc/code", &a, None)?.etag.ok_or("no ETag on GET code")?;
        let no_rollback = rollback_missing(c, &a, "conf:cvc", history)?;
        status(&c.send("PUT", "/act/conf:cvc/code", &h, Some(&wc))?, 204)?;
        if no_rollback.is_none() {
            let head = c.send("GET", "/act/conf:cvc/code", &a, None)?.etag.ok_or("no ETag on GET code")?;
            // Rollback is compared against the CURRENT head, not the target.
            let body = earlier_version(c, &a, "conf:cvc")?.to_string();
            let send_rb = |tag: &str| -> Result<Resp, String> {
                let hr = [("authorization", ah.as_str()), ("content-type", "application/json"), ("if-match", tag)];
                c.send("POST", "/act/conf:cvc/rollback", &hr, Some(body.as_bytes()))
            };
            status(&send_rb("\"stale\"")?, 412)?;
            status(&send_rb(&first)?, 412)?; // the target's tag is not the head's
            status(&send_rb(&head)?, 204)?;
        }
        // DELETE: stale refuses and keeps the verb; fresh deletes.
        let cur = c.send("GET", "/act/conf:cvc/code", &a, None)?.etag.ok_or("no ETag")?;
        let del_stale = [("authorization", ah.as_str()), ("if-match", "\"stale\"")];
        status(&c.send("DELETE", "/act/conf:cvc/code", &del_stale, None)?, 412)?;
        status(&c.send("GET", "/act/conf:cvc/code", &a, None)?, 200)?;
        let del = [("authorization", ah.as_str()), ("if-match", cur.as_str())];
        status(&c.send("DELETE", "/act/conf:cvc/code", &del, None)?, 204)?;
        Ok(no_rollback.map(|why| Note(format!("rollback leg not run: {why}"))))
    });
    // ADR-0109 D6 c: the code of a lifecycle hook (a reserved `on…` verb, which runs
    // under its owner's authority) is the OWNER's to replace or roll back, for every
    // caller, whatever `$policy` grants. The rule itself is not gated on any delegation
    // token. An ordinary verb under the same grant is the control.
    // The case drives `PUT :verb/code` (code-management) as well as the hook itself; the rollback legs run only
    // where `verb-history` and the `rollback` property are there.
    // Under a coupled binding mode the object gate refuses bob's PUT :verb/code and redeploy on either verb before the
    // hook rule is reached. Rollback is exempt from that gate, so bob's hook rollback (403) against his control
    // rollback (204) is what tells the owner-only rule from the gate, and the check is skipped without it.
    let conditional = r.features.contains("verb-conditional-requests");
    if r.features.contains("lifecycle-hooks") && r.features.contains("code-management") {
        r.run("AUTHZ/HOOK-CODE-OWNER-ONLY", Level::Optional("lifecycle-hooks"), |c| {
            let demo = fixture("RESTACT_FIX_DEMO")?;
            let wc = fixture("RESTACT_FIX_WC")?;
            let wasm_a = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
            let wasm_b = [("authorization", bh.as_str()), ("content-type", "application/wasm")];
            let json_a = [("authorization", ah.as_str()), ("content-type", "application/json")];
            let rb_b = [("authorization", bh.as_str()), ("content-type", "application/json")];
            // alice owns a hook and a plain verb; bob is write-granted on both.
            deploy_replaced(&c.send(
                "POST",
                "/act/modules?verb=confhk/%7Bid%7D:onChange&kind=action&object=allow",
                &wasm_a,
                Some(&demo),
            )?)?;
            deploy_replaced(&c.send("POST", "/act/modules?verb=conf:hkctl&kind=action", &wasm_a, Some(&demo))?)?;
            let a_only = [("authorization", ah.as_str())];
            // `code-management` does not say that a verb's properties take these writes.
            let writes: [(&str, &[&str]); 2] = [("policy", &["PUT"]), ("code", &["PUT"])];
            properties_take(c, &a_only, "confhk/%7Bid%7D:onChange", &writes)?;
            let no_rollback = rollback_missing(c, &a_only, "confhk/%7Bid%7D:onChange", history)?;
            if let Some(why) = no_rollback.as_ref().filter(|_| client::coupled()) {
                return Err(format!(
                    "{UNAVAILABLE}only a rollback tells the owner-only rule from the object gate here: {why}"
                ));
            }
            for u in ["/act/confhk/%7Bid%7D:onChange/policy", "/act/conf:hkctl/policy"] {
                let grant = format!("{{\"write\":[\"owner\",\"sub:{}\"]}}", "bob");
                stored(&c.send("PUT", u, &json_a, Some(grant.as_bytes()))?)?;
            }
            for u in ["/act/confhk/%7Bid%7D:onChange", "/act/conf:hkctl"] {
                status(&c.send("PUT", &format!("{u}/code"), &wasm_a, Some(&wc))?, 204)?;
            }
            // The rollback request for each verb, or none where the server takes no rollback.
            let target = |route: &str| -> Result<Option<String>, String> {
                if no_rollback.is_some() {
                    return Ok(None);
                }
                Ok(Some(earlier_version(c, &a_only, route)?.to_string()))
            };
            let hook_target = target("confhk/%7Bid%7D:onChange")?;
            let control_target = target("conf:hkctl")?;
            // What names a verb's current code: the tag where conditional requests promise one, else the
            // history, else nothing.
            let code_now = |route: &str, which: &str| -> Result<Option<String>, String> {
                if conditional {
                    let got = c.send("GET", &format!("/act/{route}/code"), &a_only, None)?;
                    return got.etag.map(Some).ok_or_else(|| format!("no ETag on GET {which} code"));
                }
                if !history {
                    return Ok(None);
                }
                let sha = verb_history(c, &a_only, route)?["sha256"].as_str().map(String::from);
                sha.map(Some).ok_or_else(|| "GET history names no current `sha256`".into())
            };
            // The hook: bob's PUT :verb/code, rollback and redeploy are all 403.
            let hk_before = code_now("confhk/%7Bid%7D:onChange", "hook")?;
            status(&c.send("PUT", "/act/confhk/%7Bid%7D:onChange/code", &wasm_b, Some(&demo))?, 403)?;
            if let Some(body) = &hook_target {
                status(&c.send("POST", "/act/confhk/%7Bid%7D:onChange/rollback", &rb_b, Some(body.as_bytes()))?, 403)?;
            }
            status(
                &c.send(
                    "POST",
                    "/act/modules?verb=confhk/%7Bid%7D:onChange&kind=action&object=allow",
                    &wasm_b,
                    Some(&demo),
                )?,
                403,
            )?;
            // The refusals changed nothing.
            let hk_after = code_now("confhk/%7Bid%7D:onChange", "hook")?;
            if let Some((was, now)) = hk_before.zip(hk_after).filter(|(was, now)| was != now) {
                return Err(format!("a refused attempt changed the hook's code ({was} -> {now})"));
            }
            // The hook: the owner may roll back and replace.
            if let Some(body) = &hook_target {
                status(
                    &c.send("POST", "/act/confhk/%7Bid%7D:onChange/rollback", &json_a, Some(body.as_bytes()))?,
                    204,
                )?;
            }
            status(&c.send("PUT", "/act/confhk/%7Bid%7D:onChange/code", &wasm_a, Some(&wc))?, 204)?;
            // Control: the same grant on a plain verb still reaches its code.
            if let Some(body) = &control_target {
                status(&c.send("POST", "/act/conf:hkctl/rollback", &rb_b, Some(body.as_bytes()))?, 204)?;
            }
            if client::coupled() {
                // The object gate, not the verb's grant, refuses a non-owner's replacement.
                let ctl_before = code_now("conf:hkctl", "control")?;
                status(&c.send("PUT", "/act/conf:hkctl/code", &wasm_b, Some(&wc))?, 403)?;
                let ctl_after = code_now("conf:hkctl", "control")?;
                if let Some((was, now)) = ctl_before.zip(ctl_after).filter(|(was, now)| was != now) {
                    return Err(format!("a refused replacement changed the control's code ({was} -> {now})"));
                }
            } else {
                status(&c.send("PUT", "/act/conf:hkctl/code", &wasm_b, Some(&wc))?, 204)?;
            }
            let rollback = no_rollback.map(|why| format!("rollback legs not run: {why}"));
            let mut notes: Vec<String> = rollback.into_iter().collect();
            if !conditional && !history {
                let why = "neither verb-conditional-requests nor verb-history is advertised";
                notes.push(format!("code not compared after a refusal: {why}"));
            }
            Ok((!notes.is_empty()).then(|| Note(notes.join("; "))))
        });
    } else {
        r.skip("AUTHZ/HOOK-CODE-OWNER-ONLY", "needs lifecycle-hooks and code-management");
    }
    // Draft §Lifecycle hooks (the read gate): a hook whose registrant may not read the mutated
    // object MUST NOT run, on create, change and delete alike. bob registers the three hooks under
    // two parents, `confhgc/{id}` (alice's objects there are owner-only, so bob is shut out) and
    // `confhgo/{id}` (open). Each hook's source carries its own tag and records it on bob's log
    // object, so the check does not depend on the shape of the hook's input. The open parent's
    // tags prove the hooks run at all; the closed parent must leave none. The hooks are on
    // patterns, not concrete paths, which a coupled binding mode would cascade-delete first.
    if js_gate(r, has_js, "OPT/HOOK-READ-GATE", "lifecycle-hooks") && gate(r, "OPT/HOOK-READ-GATE", "object-policy") {
        r.run("OPT/HOOK-READ-GATE", Level::Optional("lifecycle-hooks"), |c| {
            let uid = run_uid();
            let bj = [("authorization", bh.as_str()), ("content-type", "application/json")];
            let aj = [("authorization", ah.as_str()), ("content-type", "application/json")];
            let b_js = [("authorization", bh.as_str()), ("content-type", "text/javascript")];
            let a_only = [("authorization", ah.as_str())];
            let b_only = [("authorization", bh.as_str())];
            stored(&c.send("PUT", "/act/confhglog/1", &bj, Some(br#"{"seed":"1"}"#))?)?;
            for (parent, side) in [("confhgc", "c"), ("confhgo", "o")] {
                for hook in ["onCreate", "onChange", "onDelete"] {
                    let tag = format!("{side}{uid}_{hook}");
                    let src = format!(r#"function invoke(i){{ obj.setAt("confhglog/1", "{tag}", "x"); return "ok"; }}"#);
                    let path = format!("/act/modules?verb={parent}/%7Bid%7D:{hook}&kind=action&object=allow&lang=text/javascript&wall_ms=30000");
                    let resp = c.send("POST", &path, &b_js, Some(src.as_bytes()))?;
                    if !matches!(resp.status, 200 | 201) {
                        return Err(format!("deploying hook {parent}/{{id}}:{hook}: status {}; body={}", resp.status, truncate(&resp.body)));
                    }
                }
            }
            let pol = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
            let id = format!("x{uid}");
            let closed = format!(r#"{{"color":"red","$policy":{pol}}}"#);
            let closed2 = format!(r#"{{"color":"blue","$policy":{pol}}}"#);
            // Interleave closed and open, so a hook fired for the closed object has the same
            // chance to land as the open object's.
            stored(&c.send("PUT", &format!("/act/confhgc/{id}"), &aj, Some(closed.as_bytes()))?)?;
            stored(&c.send("PUT", &format!("/act/confhgo/{id}"), &aj, Some(br#"{"color":"red"}"#))?)?;
            stored(&c.send("PUT", &format!("/act/confhgc/{id}"), &aj, Some(closed2.as_bytes()))?)?;
            stored(&c.send("PUT", &format!("/act/confhgo/{id}"), &aj, Some(br#"{"color":"blue"}"#))?)?;
            status(&c.send("DELETE", &format!("/act/confhgc/{id}"), &a_only, None)?, 204)?;
            status(&c.send("DELETE", &format!("/act/confhgo/{id}"), &a_only, None)?, 204)?;
            // A server may fire hooks after the write returns, so wait for the open parent's tags.
            let want: Vec<String> = ["onCreate", "onChange", "onDelete"].iter().map(|h| format!("o{uid}_{h}")).collect();
            let started = std::time::Instant::now();
            let mut log = String::new();
            for _ in 0..300 {
                log = c.send("GET", "/act/confhglog/1", &b_only, None)?.body;
                if want.iter().all(|w| log.contains(w.as_str())) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            for w in &want {
                if !log.contains(w.as_str()) {
                    return Err(format!("control: the hook did not record '{w}' for the object bob can read; log={}", truncate(&log)));
                }
            }
            // Give a wrongly fired closed-object hook at least as long as the control took.
            std::thread::sleep(started.elapsed().max(Duration::from_secs(1)));
            let log = c.send("GET", "/act/confhglog/1", &b_only, None)?.body;
            if log.contains(&format!("c{uid}_")) {
                return Err(format!("a hook ran for an object its registrant may not read; log={}", truncate(&log)));
            }
            Ok(())
        });
    }
    // D11: authorization is decided before the precondition.
    r.run("AUTHZ/COND-VERB-AUTHZ-FIRST", vcond, |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let h = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        deploy_replaced(&c.send("POST", "/act/modules?verb=conf:cva&kind=action", &h, Some(&demo))?)?;
        let b = [("authorization", bh.as_str()), ("content-type", "application/json"), ("if-match", "\"stale\"")];
        status(&c.send("PUT", "/act/conf:cva/policy", &b, Some(br#"{"execute":["public"]}"#))?, 403)
    });
    // ADR-0108 D7: `readers:<path>`, an optional verb-policy matcher (feature
    // `readers-matchers`). Parse and validation only; evaluation is checked below
    // (the ADR-0108 D7 block). Accepted in a verb's policy (bare string and list, every action, round-tripped as
    // written), 400 for a malformed path, and 400 in object `$policy` and in a
    // per-property ACL.
    let rdm = Level::Optional("readers-matchers");
    r.run("AUTHZ/READERS-MATCHER-VERB-POLICY", rdm, |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let h = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        deploy_replaced(&c.send("POST", "/act/modules?verb=conf:rdm&kind=action", &h, Some(&demo))?)?;
        let hj = [("authorization", ah.as_str()), ("content-type", "application/json")];
        let a = [("authorization", ah.as_str())];
        for action in ["read", "execute", "write"] {
            let body = format!(r#"{{"{action}":["owner","readers:confws/a"]}}"#);
            policy_written(&c.send("PUT", "/act/conf:rdm/policy", &hj, Some(body.as_bytes()))?)?;
            let g = c.send("GET", "/act/conf:rdm/policy", &a, None)?;
            status(&g, 200).and_then(|_| contains(&g.body, "readers:confws/a"))?;
        }
        // A single matcher is accepted as a bare string.
        policy_written(&c.send("PUT", "/act/conf:rdm/policy", &hj, Some(br#"{"execute":"readers:confws/a"}"#))?)?;
        // One leading '/' is removed before the policy is stored (core "API root").
        policy_written(&c.send("PUT", "/act/conf:rdm/policy", &hj, Some(br#"{"execute":"readers:/confws/a"}"#))?)?;
        let g = c.send("GET", "/act/conf:rdm/policy", &a, None)?;
        status(&g, 200).and_then(|_| contains(&g.body, "readers:confws/a"))?;
        if g.body.contains("readers:/") {
            return Err(format!("a stored readers: path has no leading '/': {}", truncate(&g.body)));
        }
        // Malformed paths are 400 and never normalized.
        for tok in [
            "readers:",
            "readers:/",
            "readers://abs",
            "readers:a/../b",
            "readers:./a",
            "readers:a?x",
            "readers:a:v",
            "readers:a/*",
        ] {
            let body = format!(r#"{{"execute":["{tok}"]}}"#);
            let resp = c.send("PUT", "/act/conf:rdm/policy", &hj, Some(body.as_bytes()))?;
            status(&resp, 400).map_err(|e| format!("`{tok}`: {e}"))?;
        }
        Ok(())
    });
    r.run("AUTHZ/READERS-MATCHER-REFUSED-ELSEWHERE", rdm, |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let h = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        deploy_replaced(&c.send("POST", "/act/modules?verb=conf:rdn&kind=action", &h, Some(&demo))?)?;
        let hj = [("authorization", ah.as_str()), ("content-type", "application/json")];
        // Object `$policy`: 400.
        status(
            &c.send(
                "PUT",
                "/act/confrdobj/1",
                &hj,
                Some(br#"{"n":1,"$policy":{"read":["owner","readers:confws/a"]}}"#),
            )?,
            400,
        )?;
        // Only the leg below needs `props`.
        if let Err(e) = props_exposed_as(c, &ah, "conf:rdn", &["PUT"]) {
            let why = e.strip_prefix(UNAVAILABLE).ok_or(&e)?;
            return Ok(Some(Note(format!("per-property leg not run: {why}"))));
        }
        // Per-property ACL: 400. The control (same body shape, a supported matcher) is accepted, so
        // the 400 below is the matcher's refusal and not the body's shape.
        status(
            &c.send(
                "PUT",
                "/act/conf:rdn/props",
                &hj,
                Some(br#"{"dataProperties":[{"name":"body","acl":{"read":["owner"]}}]}"#),
            )?,
            204,
        )?;
        status(
            &c.send(
                "PUT",
                "/act/conf:rdn/props",
                &hj,
                Some(br#"{"dataProperties":[{"name":"body","acl":{"read":["readers:confws/a"]}}]}"#),
            )?,
            400,
        )?;
        Ok(None)
    });
    // ADR-0108 D7: `readers:<path>` is EVALUATED, live, at every enforcement
    // site. RED against a host that parses it but treats it as deny-all. These run on
    // both executor backends (the process backend enforces inside the worker).
    let rdput = |c: &Client, path: &str, who: &str, read: &str| -> Result<(), String> {
        let hj = [("authorization", who), ("content-type", "application/json")];
        let body = format!(r#"{{"n":"1","$policy":{{"read":{read},"write":["owner"],"delete":["owner"]}}}}"#);
        stored(&c.send("PUT", &format!("/act/{path}"), &hj, Some(body.as_bytes()))?)
    };
    r.run("AUTHZ/READERS-EXECUTE-LIVE", rdm, |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let h = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        let hj = [("authorization", ah.as_str()), ("content-type", "application/json")];
        let a = [("authorization", ah.as_str())];
        let b = [("authorization", bh.as_str())];
        rdput(c, "confrdx/ws", &ah, r#"["owner"]"#)?;
        deploy_replaced(&c.send("POST", "/act/modules?verb=conf:rdx&kind=action", &h, Some(&demo))?)?;
        status(
            &c.send(
                "PUT",
                "/act/conf:rdx/policy",
                &hj,
                Some(br#"{"read":["owner"],"execute":["owner","readers:confrdx/ws"],"write":["owner"]}"#),
            )?,
            204,
        )?;
        // Not a reader yet: 403. The verb owner passes via `owner`.
        status(&c.send("POST", "/act/conf:rdx", &b, Some(b"echo ok"))?, 403)?;
        status(&c.send("POST", "/act/conf:rdx", &a, Some(b"echo ok"))?, 200)?;
        // Grant bob read on the object: admitted on the very next request.
        rdput(c, "confrdx/ws", &ah, r#"["owner","sub:bob"]"#)?;
        status(&c.send("POST", "/act/conf:rdx", &b, Some(b"echo ok"))?, 200)?;
        // Revoke: the next request is 403 (no cache).
        rdput(c, "confrdx/ws", &ah, r#"["owner"]"#)?;
        status(&c.send("POST", "/act/conf:rdx", &b, Some(b"echo ok"))?, 403)?;
        // Re-grant, then delete the object: fails closed (everyone but `owner`).
        rdput(c, "confrdx/ws", &ah, r#"["owner","sub:bob"]"#)?;
        status(&c.send("POST", "/act/conf:rdx", &b, Some(b"echo ok"))?, 200)?;
        status(&c.send("DELETE", "/act/confrdx/ws", &a, None)?, 204)?;
        status(&c.send("POST", "/act/conf:rdx", &b, Some(b"echo ok"))?, 403)?;
        status(&c.send("POST", "/act/conf:rdx", &a, Some(b"echo ok"))?, 200)
    });
    r.run("AUTHZ/READERS-MGMT-READ", rdm, |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let h = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        let hj = [("authorization", ah.as_str()), ("content-type", "application/json")];
        let b = [("authorization", bh.as_str())];
        rdput(c, "confrdm/ws", &ah, r#"["owner"]"#)?;
        deploy_replaced(&c.send("POST", "/act/modules?verb=conf:rdmr&kind=action", &h, Some(&demo))?)?;
        status(
            &c.send(
                "PUT",
                "/act/conf:rdmr/policy",
                &hj,
                Some(br#"{"read":["owner","readers:confrdm/ws"],"execute":["owner"],"write":["owner"]}"#),
            )?,
            204,
        )?;
        status(&c.send("GET", "/act/conf:rdmr/meta", &b, None)?, 403)?;
        rdput(c, "confrdm/ws", &ah, r#"["owner","sub:bob"]"#)?;
        status(&c.send("GET", "/act/conf:rdmr/meta", &b, None)?, 200)?;
        status(&c.send("GET", "/act/conf:rdmr/code", &b, None)?, 200)?;
        rdput(c, "confrdm/ws", &ah, r#"["owner"]"#)?;
        status(&c.send("GET", "/act/conf:rdmr/meta", &b, None)?, 403)
    });
    r.run("AUTHZ/READERS-REGISTRATION", Level::Optional("schedules"), |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let h = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        let hj = [("authorization", ah.as_str()), ("content-type", "application/json")];
        let bj = [("authorization", bh.as_str()), ("content-type", "application/json")];
        rdput(c, "confrdr/ws", &ah, r#"["owner"]"#)?;
        deploy_replaced(&c.send("POST", "/act/modules?verb=conf:rdr&kind=action", &h, Some(&demo))?)?;
        status(
            &c.send(
                "PUT",
                "/act/conf:rdr/policy",
                &hj,
                Some(br#"{"read":["owner"],"execute":["owner","readers:confrdr/ws"],"write":["owner"]}"#),
            )?,
            204,
        )?;
        let reg = br#"{"target":"conf:rdr","intervalSeconds":3600}"#;
        reaped(c, |reap| {
            // bob's create; whatever it made is removed as bob, one that should have been refused included.
            let create = || -> Result<Resp, String> {
                let r = c.send("POST", "/act/schedules", &bj, Some(reg))?;
                reap.add_registration(&bh, "schedules", &r);
                Ok(r)
            };
            // A registration runs with the registrant's authority: refused while bob cannot read.
            status(&create()?, 403)?;
            rdput(c, "confrdr/ws", &ah, r#"["owner","sub:bob"]"#)?;
            let ok = create()?;
            status(&ok, 201)?;
            let id = ok
                .body
                .split("\"id\":\"")
                .nth(1)
                .and_then(|t| t.split('"').next())
                .ok_or("no schedule id")?
                .to_string();
            status(&c.send("DELETE", &format!("/act/schedules/{id}"), &[("authorization", bh.as_str())], None)?, 204)?;
            rdput(c, "confrdr/ws", &ah, r#"["owner"]"#)?;
            status(&create()?, 403)
        })
    });
    if gate(r, "AUTHZ/READERS-COMPOSE", "readers-matchers") && gate(r, "AUTHZ/READERS-COMPOSE", "composition") {
        r.run(
        "AUTHZ/READERS-COMPOSE", Level::Optional("source-languages"),
        |c| {
            let ha = [("authorization", ah.as_str()), ("content-type", "text/javascript")];
            let hj = [("authorization", ah.as_str()), ("content-type", "application/json")];
            let b = [("authorization", bh.as_str())];
            rdput(c, "confrdc/ws", &ah, r#"["owner"]"#)?;
            let callee = br#"function invoke(i){ return "inner"; }"#;
            let caller = br#"function invoke(i){ return compose("rdchain:inner", i); }"#;
            deploy_replaced(&c.send("POST", "/act/modules?verb=rdchain:inner&kind=action&lang=text/javascript&wall_ms=30000", &ha, Some(callee))?)?;
            policy_written(&c.send(
                "PUT",
                "/act/rdchain:inner/policy",
                &hj,
                Some(br#"{"read":["owner"],"execute":["owner","readers:confrdc/ws"],"write":["owner"]}"#),
            )?)?;
            deploy_replaced(&c.send("POST", "/act/modules?verb=rdchain:outer&kind=action&exec=public&calls=rdchain:inner&lang=text/javascript&wall_ms=30000", &ha, Some(caller))?)?;
            status(&c.send("POST", "/act/rdchain:outer", &b, Some(b"x"))?, 403)?;
            rdput(c, "confrdc/ws", &ah, r#"["owner","sub:bob"]"#)?;
            status(&c.send("POST", "/act/rdchain:outer", &b, Some(b"x"))?, 200)?;
            rdput(c, "confrdc/ws", &ah, r#"["owner"]"#)?;
            status(&c.send("POST", "/act/rdchain:outer", &b, Some(b"x"))?, 403)
        },
    );
    }
    // verb-not-deployed (restactd#737 D4, D2 H7/C7): the code never depends on who may read an object,
    // and an execute denial is never "absent".
    if gate(r, "AUTHZ/VND-HIDDEN", "verb-not-deployed") && gate(r, "AUTHZ/VND-HIDDEN", "object-policy") {
        r.run("AUTHZ/VND-HIDDEN", Level::Optional("verb-not-deployed"), |c| {
            let hj = [("authorization", ah.as_str()), ("content-type", "application/json")];
            let b = [("authorization", bh.as_str())];
            stored(&c.send(
                "PUT",
                "/act/vndpriv",
                &hj,
                Some(br#"{"k":"topsecret","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}"#),
            )?)?;
            // Control: bob cannot read it.
            status(&c.send("GET", "/act/vndpriv", &b, None)?, 404)?;
            let norm = |r: &Resp, o: &str| {
                (r.status, problem_code(r), json_of(r)["detail"].as_str().unwrap_or("").replace(o, "<O>"))
            };
            for (method, tail) in [("POST", "x:nosuch"), ("GET", "x:nosuch")] {
                let content = (method == "POST").then_some(&b"x"[..]);
                let hidden = c.send(method, &format!("/act/vndpriv/{tail}"), &b, content)?;
                let free = c.send(method, &format!("/act/vndnever/{tail}"), &b, content)?;
                if norm(&hidden, "vndpriv") != norm(&free, "vndnever") {
                    return Err(format!(
                        "{method} {tail}: an unreadable object and a never-stored path answer differently: {} / {}",
                        hidden.body, free.body
                    ));
                }
                status(&hidden, 404)?;
                if problem_code(&hidden) != "verb-not-deployed" {
                    return Err(format!("{method} {tail}: wanted verb-not-deployed, got {}", hidden.body));
                }
                if hidden.body.contains("topsecret") {
                    return Err(format!("the answer leaks object data: {}", hidden.body));
                }
            }
            Ok(())
        });
    }
    if gate(r, "AUTHZ/VND-EXEC", "verb-not-deployed") {
        r.run("AUTHZ/VND-EXEC", Level::Optional("verb-not-deployed"), |c| {
            let demo = fixture("RESTACT_FIX_DEMO")?;
            let h = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
            deploy_replaced(&c.send("POST", "/act/modules?verb=vndx:own&kind=action&exec=owner", &h, Some(&demo))?)?;
            let b = [("authorization", bh.as_str())];
            // H7: a denied execute is 403 for bob and 401 for an anonymous caller, never "absent".
            let denied = c.send("POST", "/act/vndx:own", &b, Some(b"echo ok"))?;
            status(&denied, 403)?;
            let anon = c.anonymous().send("POST", "/act/vndx:own", &[], Some(b"echo ok"))?;
            status(&anon, 401)?;
            for r in [&denied, &anon] {
                if problem_code(r) == "verb-not-deployed" {
                    return Err(format!("an execute denial answered verb-not-deployed: {}", r.body));
                }
            }
            // The owner runs it: the route resolves.
            status(&c.send("POST", "/act/vndx:own", &[("authorization", ah.as_str())], Some(b"echo ok"))?, 200)
        });
    }
    if gate(r, "AUTHZ/VND-EXEC-COMPOSE", "compose-patterns")
        && gate(r, "AUTHZ/VND-EXEC-COMPOSE", "composition")
        && js_gate(r, has_js, "AUTHZ/VND-EXEC-COMPOSE", "verb-not-deployed")
    {
        // C7: the callee's execute policy denies the frame's principal. Never "absent".
        r.run("AUTHZ/VND-EXEC-COMPOSE", Level::Optional("verb-not-deployed"), |c| {
            let ha = [("authorization", ah.as_str()), ("content-type", "text/javascript")];
            let b = [("authorization", bh.as_str())];
            deploy_replaced(
                &c.send("POST", "/act/modules?verb=vndx2:accept&kind=action&exec=owner&lang=text/javascript&wall_ms=30000", &ha, Some(br#"function invoke(i){ return "yes"; }"#))?,
            )?;
            deploy_replaced(
                &c.send("POST", "/act/modules?verb=vndx2hall:go&kind=action&exec=public&calls=*:accept&lang=text/javascript&wall_ms=30000", &ha, Some(VND_JS_COMPOSER.as_bytes()))?,
            )?;
            let r = c.send("POST", "/act/vndx2hall:go", &b, Some(b"vndx2:accept"))?;
            status(&r, 200)?;
            // Bob is authenticated, so the denial is `forbidden` exactly.
            if r.body.starts_with("caught:forbidden:") {
                Ok(())
            } else {
                Err(format!("an execute-denied veto must read as a forbidden refusal, got '{}'", r.body))
            }
        });
    }
    // D13: the create endpoint itself is advertised. The draft makes the
    // token a MAY ("A server MAY advertise ..."), so absence is a warning.
    r.run("DISC/REFERENCE-DEPLOYMENT", Level::Should, |c| {
        let d = c.anonymous().send("GET", "/.well-known/restact", &[], None)?;
        contains(&d.body, "verb-reference-deployment")
    });
    // Async operations are OWNER-SCOPED (ADR-0031 hardening): the sequential
    // operation id is not a cross-tenant handle. alice starts an async op; bob
    // gets 404 polling it (indistinguishable from absent), alice gets 200.
    r.run("AUTHZ/ASYNC-OWNER", Level::Optional("async-operations"), |c| {
        let start = c.send(
            "POST",
            "/act/conf:run",
            &[("authorization", ah.as_str()), ("prefer", "respond-async")],
            Some(b"echo owned"),
        )?;
        status(&start, 202)?;
        let loc = start.location.ok_or("no Location for async op")?;
        status(&c.send_ref("GET", &loc, "/act/conf:run", &[("authorization", bh.as_str())], None)?, 404)?;
        status(&c.send_ref("GET", &loc, "/act/conf:run", &[("authorization", ah.as_str())], None)?, 200)?;
        // The LISTING is owner-scoped the same way (ADR-0049): alice's op
        // appears in her /operations and never in bob's.
        let id = c
            .location_id(&loc, "/act/conf:run")
            .ok_or_else(|| format!("the Location {loc:?} names no operation id"))?;
        let id = id.as_str();
        let mine = c.send("GET", "/operations", &[("authorization", ah.as_str())], None)?;
        if mine.status == 404 {
            return Ok(()); // pre-ADR-0049 host: no listing route, nothing to scope
        }
        status(&mine, 200)?;
        contains(&mine.body, id)?;
        let theirs = c.send("GET", "/operations", &[("authorization", bh.as_str())], None)?;
        status(&theirs, 200)?;
        if theirs.body.contains(id) {
            return Err("another tenant's operation leaked into the listing".into());
        }
        Ok(())
    });
    if gate(r, "AUTHZ/MCP-OPERATION-OWNER", "mcp-facet") && gate(r, "AUTHZ/MCP-OPERATION-OWNER", "async-operations") {
        r.run_cond("AUTHZ/MCP-OPERATION-OWNER", |c| {
            let start = c.send(
                "POST",
                "/act/conf:run",
                &[("authorization", ah.as_str()), ("prefer", "respond-async")],
                Some(b"echo owned"),
            )?;
            status(&start, 202)?;
            let loc = start.location.ok_or("no Location for async op")?;
            let id = c.location_id(&loc, "/act/conf:run").ok_or("the Location names no operation id")?;
            let name = format!("operations/{id}");
            let done = mcp_settled_get(c, &loc, &[("authorization", ah.as_str())])?;
            let own = mcp_call(c, Some(&ah), "get_operation", serde_json::json!({"name": name}))?;
            if mcp_is_error(&own) && mcp_op_evicted(c, &loc, &[("authorization", ah.as_str())])? {
                return Ok(Some(OP_EVICTED.into()));
            }
            if mcp_is_error(&own) || own["structuredContent"] != json_of(&done) {
                return Err(format!(
                    "control: the owner reads its operation as its GET does; facet {own}, http {}",
                    truncate(&done.body)
                ));
            }
            let http = c.send_ref("GET", &loc, "/act/conf:run", &[("authorization", bh.as_str())], None)?;
            status(&http, 404)?;
            let v = mcp_call(c, Some(&bh), "get_operation", serde_json::json!({"name": name}))?;
            let (p, want) = (&v["structuredContent"], json_of(&http));
            if !mcp_is_error(&v) || p["status"] != want["status"] || p["restact_code"] != want["restact_code"] {
                return Err(format!(
                    "another principal's operation must be refused as the GET is; facet {v}, http {}",
                    truncate(&http.body)
                ));
            }
            Ok(None)
        });
    }
    if gate(r, "AUTHZ/MCP-BADTOKEN-401", "mcp-facet") {
        r.run("AUTHZ/MCP-BADTOKEN-401", Level::Optional("mcp-facet"), |c| {
            let bad = "Bearer not.a.jwt";
            let http = c.anonymous().send("POST", "/act/conf:run", &[("authorization", bad)], Some(b"echo x"))?;
            status(&http, 401).map_err(|e| format!("basis: the HTTP route refuses the credential: {e}"))?;
            let got = mcp_tool_call(c, bad, "list_verbs", serde_json::json!({}))?;
            mcp_http_401(&got)?;
            if !got.ctype.as_deref().is_some_and(|t| t.starts_with("application/problem+json")) {
                return Err(format!("the refusal must be application/problem+json, got {:?}", got.ctype));
            }
            let (p, want) = (json_of(&got), json_of(&http));
            if p["status"] != serde_json::json!(401) || p["restact_code"] != want["restact_code"] {
                return Err(format!("the refusal must be the problem the HTTP call gets: {}", truncate(&got.body)));
            }
            let good = mcp_tool_result(&mcp_tool_call(c, &ah, "list_verbs", serde_json::json!({}))?)?;
            if mcp_is_error(&good) {
                return Err(format!("control: a good credential is admitted: {good}"));
            }
            Ok(())
        });
    }
    if gate(r, "AUTHZ/MCP-ANON-TOOL-ERROR", "mcp-facet") {
        r.run("AUTHZ/MCP-ANON-TOOL-ERROR", Level::Optional("mcp-facet"), |c| {
            let http = c.anonymous().send("POST", "/act/conf:secret", &[], Some(b"echo ok"))?;
            status(&http, 401)?;
            let args = serde_json::json!({"route": "conf:secret", "input": "echo ok"});
            // A policy refusal is the call's outcome, so it stays inside a 200 answer.
            let v = mcp_call(&c.anonymous(), None, "call_action", args.clone())?;
            let (p, want) = (&v["structuredContent"], json_of(&http));
            if p["status"] != want["status"] || p["restact_code"] != want["restact_code"] {
                return Err(format!("the tool error must carry the problem the HTTP call got: {v}"));
            }
            mcp_refusal_text(&v, "anonymous call_action")?;
            // Control: the owner's call reaches the verb. What the verb answers is its own business.
            let owner = mcp_call(c, Some(&ah), "call_action", args)?;
            if matches!(owner["structuredContent"]["status"].as_u64(), Some(401 | 403)) {
                return Err(format!("control: the owner is not refused by the policy: {owner}"));
            }
            Ok(())
        });
    }
    // Object-level $policy is ENFORCED, not just read back (review C1): alice owns
    // an object with `$policy.read:[owner]`; the owner reads it, a non-owner is
    // denied — indistinguishable from absent (404, no existence oracle). Gated on
    // the object-policy feature. Draft §Authorization, §Representations.
    r.run("AUTHZ/OBJPOL-ENFORCE", Level::Optional("object-policy"), |c| {
        let jh = [("authorization", ah.as_str()), ("content-type", "application/json")];
        let put = c.send("PUT", "/act/confpol/1", &jh, Some(br#"{"secret":"s","$policy":{"read":["owner"]}}"#))?;
        stored(&put)?;
        // The owner reads it; a non-owner gets 404 (denied, absent-indistinguishable).
        status(&c.send("GET", "/act/confpol/1", &[("authorization", ah.as_str())], None)?, 200)?;
        status(&c.send("GET", "/act/confpol/1", &[("authorization", bh.as_str())], None)?, 404)
    });
    // Writing `$policy` is the owner's alone (core draft, the `$policy` row): a caller the `write`
    // policy admits still gets `403` on an object it may read and the absent answer (`404`) on one
    // it may not, and nothing of the write is stored. Controls: that caller's ordinary write and the
    // owner's `$policy` write land, so a server that refuses everything fails.
    r.run("AUTHZ/POLICY-OWNER-ONLY", Level::Optional("object-policy"), |c| {
        let uid = run_uid();
        let aj = [("authorization", ah.as_str()), ("content-type", "application/json")];
        let bj = [("authorization", bh.as_str()), ("content-type", "application/json")];
        let a_only = [("authorization", ah.as_str())];
        let grab = r#""$policy":{"read":["public"],"write":["public"],"delete":["public"]}"#;
        for (name, policy, want) in [
            ("readable", r#"{"read":["public"],"write":["public"],"delete":["owner"]}"#, 403u16),
            ("dropbox", r#"{"read":["owner"],"write":["public"],"delete":["owner"]}"#, 404u16),
        ] {
            let path = format!("/act/confowner{uid}/{name}");
            stored(&c.send("PUT", &path, &aj, Some(format!(r#"{{"k":"v","$policy":{policy}}}"#).as_bytes()))?)?;
            stored(&c.send("PUT", &path, &bj, Some(br#"{"k":"bob"}"#))?)
                .map_err(|e| format!("control: the writer's ordinary write on the {name}: {e}"))?;
            status(&c.send("PUT", &path, &bj, Some(format!("{{{grab}}}").as_bytes()))?, want)
                .map_err(|e| format!("{name}, `$policy` alone: {e}"))?;
            status(&c.send("PUT", &path, &bj, Some(format!(r#"{{"k":"x",{grab}}}"#).as_bytes()))?, want)
                .map_err(|e| format!("{name}, `$policy` beside a member: {e}"))?;
            let after = c.send("GET", &path, &a_only, None)?;
            status(&after, 200)?;
            contains(&after.body, "\"k\":\"bob\"")
                .map_err(|e| format!("{name}: the refused write stored a member: {e}"))?;
            if status(&c.send("GET", &path, &[("authorization", bh.as_str())], None)?, 200).is_ok()
                != (name == "readable")
            {
                return Err(format!("{name}: the refused `$policy` write changed who may read the object"));
            }
            stored(&c.send("PUT", &path, &aj, Some(format!("{{{grab}}}").as_bytes()))?)
                .map_err(|e| format!("control: the owner's `$policy` write on the {name}: {e}"))?;
        }
        Ok(())
    });
    // The read-back is gated on the same authority (feature `object-policy-read`): the owner reads it,
    // every other caller, a writer included, gets not-found.
    r.run("AUTHZ/POLICY-READBACK-OWNER", Level::Optional("object-policy-read"), |c| {
        let uid = run_uid();
        let aj = [("authorization", ah.as_str()), ("content-type", "application/json")];
        for (name, policy) in [
            ("readable", r#"{"read":["public"],"write":["public"],"delete":["owner"]}"#),
            ("dropbox", r#"{"read":["owner"],"write":["public"],"delete":["owner"]}"#),
        ] {
            let path = format!("/act/confreadback{uid}/{name}");
            stored(&c.send("PUT", &path, &aj, Some(format!(r#"{{"k":"v","$policy":{policy}}}"#).as_bytes()))?)?;
            for q in ["?meta=policy", "?meta=policy&raw=1"] {
                status(&c.send("GET", &format!("{path}{q}"), &[("authorization", ah.as_str())], None)?, 200)
                    .map_err(|e| format!("control: the owner's {name}{q}: {e}"))?;
                status(&c.send("GET", &format!("{path}{q}"), &[("authorization", bh.as_str())], None)?, 404)
                    .map_err(|e| format!("a writer who is not the owner, {name}{q}: {e}"))?;
            }
        }
        Ok(())
    });
    // The draft (Prefix-inherited object policy) gives a nested anchor's `$policy`, and its read-back, to the
    // anchor's owner in place of the descendant's own; a second anchor above the outer one is left open.
    if gate(r, "AUTHZ/POLICY-NESTED-ANCHOR", "object-policy-read") {
        r.run("AUTHZ/POLICY-NESTED-ANCHOR", Level::Optional("object-policy-inheritance"), |c| {
            let uid = run_uid();
            let aj = [("authorization", ah.as_str()), ("content-type", "application/json")];
            let bj = [("authorization", bh.as_str()), ("content-type", "application/json")];
            let marked = r#""$policy":{"inherit":true,"read":["public"],"write":["public"],"delete":["owner"]}"#;
            let marked_alice_only =
                r#""$policy":{"inherit":true,"read":["public"],"write":["sub:alice"],"delete":["owner"]}"#;
            let grab = r#""$policy":{"inherit":true,"read":["public"],"write":["public"],"delete":["public"]}"#;
            let outer = format!("/act/confnest{uid}");
            let nested = format!("{outer}/agent");
            stored(&c.send("PUT", &outer, &aj, Some(format!("{{{marked}}}").as_bytes()))?)?;
            stored(&c.send("PUT", &nested, &bj, Some(br#"{"k":"bob"}"#))?)
                .map_err(|e| format!("setup: the writer creates the nested object: {e}"))?;
            stored(&c.send("PUT", &nested, &aj, Some(format!("{{{marked}}}").as_bytes()))?)
                .map_err(|e| format!("setup: the anchor's owner marks it: {e}"))?;
            for q in ["?meta=policy", "?meta=policy&raw=1"] {
                status(&c.send("GET", &format!("{nested}{q}"), &[("authorization", ah.as_str())], None)?, 200)
                    .map_err(|e| format!("the outer owner reads the nested anchor's policy back, {q}: {e}"))?;
            }
            policy_written(&c.send("PUT", &nested, &aj, Some(format!("{{{marked_alice_only}}}").as_bytes()))?)
                .map_err(|e| format!("the outer owner sets the nested anchor's policy: {e}"))?;
            status(&c.send("PUT", &nested, &bj, Some(format!("{{{grab}}}").as_bytes()))?, 403)
                .map_err(|e| format!("the nested object's own owner may not set its policy: {e}"))?;
            for q in ["?meta=policy", "?meta=policy&raw=1"] {
                status(&c.send("GET", &format!("{nested}{q}"), &[("authorization", bh.as_str())], None)?, 404)
                    .map_err(|e| format!("the nested object's own owner reads its policy back, {q}: {e}"))?;
                status(&c.anonymous().send("GET", &format!("{nested}{q}"), &[], None)?, 404)
                    .map_err(|e| format!("a caller with no credentials reads its policy back, {q}: {e}"))?;
            }
            // The refused write stored nothing: the outer owner's policy is still in force.
            status(&c.send("PUT", &nested, &bj, Some(br#"{"k":"again"}"#))?, 403)
                .map_err(|e| format!("the refused `$policy` write changed who may write the object: {e}"))
        });
    }
    // A caller who may write an object and may not read it has no representation and so no entity tag:
    // it is sent no `ETag`, its `If-Match` fails `412` whatever it carries (`*` included), and an
    // `If-None-Match` tag list never matches. Controls: the owner's real tag and `*` match.
    if gate(r, "AUTHZ/NONREADER-PRECONDITION", "conditional-requests")
        && gate(r, "AUTHZ/NONREADER-PRECONDITION", "object-policy")
    {
        r.run("AUTHZ/NONREADER-PRECONDITION", Level::Optional("conditional-requests"), |c| {
            let uid = run_uid();
            let aj = [("authorization", ah.as_str()), ("content-type", "application/json")];
            let path = format!("/act/confnrpre{uid}/box");
            stored(&c.send(
                "PUT",
                &path,
                &aj,
                Some(br#"{"k":"v","$policy":{"read":["owner"],"write":["public"],"delete":["owner"]}}"#),
            )?)?;
            let real = c.send("GET", &path, &[("authorization", ah.as_str())], None)?;
            status(&real, 200)?;
            let tag = real.etag.clone().ok_or("control: the owner's GET carries no ETag")?;
            let with = |extra: (&'static str, &str), body: &'static [u8]| -> Result<Resp, String> {
                c.send(
                    "PUT",
                    &path,
                    &[("authorization", bh.as_str()), ("content-type", "application/json"), extra],
                    Some(body),
                )
            };
            for want in [tag.as_str(), "\"deadbeef\"", "*"] {
                let got = with(("if-match", want), br#"{"k":"guess"}"#)?;
                status(&got, 412).map_err(|e| format!("If-Match {want}: {e}"))?;
                if got.etag.is_some() {
                    return Err(format!("the 412 to a caller who may not read carried an ETag: {:?}", got.etag));
                }
            }
            contains(&c.send("GET", &path, &[("authorization", ah.as_str())], None)?.body, "\"k\":\"v\"")
                .map_err(|e| format!("a refused If-Match wrote: {e}"))?;
            let got = with(("if-none-match", tag.as_str()), br#"{"k":"proceeds"}"#)?;
            stored(&got).map_err(|e| format!("a listed If-None-Match tag must not stop the write: {e}"))?;
            if got.etag.is_some() {
                return Err(format!("the write answer sent a caller who may not read an ETag: {:?}", got.etag));
            }
            status(&with(("if-none-match", "*"), br#"{"k":"x"}"#)?, 412)
                .map_err(|e| format!("If-None-Match: * on an existing object: {e}"))?;
            let fresh = c.send("GET", &path, &[("authorization", ah.as_str())], None)?;
            let tag = fresh.etag.clone().ok_or("control: no ETag after the write")?;
            stored(&c.send(
                "PUT",
                &path,
                &[("authorization", ah.as_str()), ("content-type", "application/json"), ("if-match", tag.as_str())],
                Some(br#"{"k":"owner"}"#),
            )?)
            .map_err(|e| format!("control: the owner's real tag: {e}"))?;
            stored(&c.send(
                "PUT",
                &path,
                &[("authorization", ah.as_str()), ("content-type", "application/json"), ("if-match", "*")],
                Some(br#"{"k":"owner2"}"#),
            )?)
            .map_err(|e| format!("control: the owner's *: {e}"))
        });
    }
    // `set-at-if` by a principal who may write a property and may not read it (objects draft, "Object
    // Data Access"): `expected` is never compared, so the stored value, a wrong one and none all fail
    // `precondition-failed` and the stored value stands. Controls: the owner's matching swap lands and
    // its stale one fails; at a path that holds no object, none creates it and a second call fails.
    if js_gate(r, has_js, "AUTHZ/CAS-NONREADER", "object-cas") {
        r.run("AUTHZ/CAS-NONREADER", Level::Optional("object-cas"), |c| {
            let uid = run_uid();
            let aj = [("authorization", ah.as_str()), ("content-type", "application/json")];
            let a_js = [("authorization", ah.as_str()), ("content-type", "text/javascript")];
            let src = r#"function invoke(i){ var o=JSON.parse(i); try { obj.setAtIf(o.path,o.k,o.v,o.exp); return "swapped"; } catch(e) { return String((e&&e.message)||e).indexOf("precondition-failed")>=0 ? "precondition-failed" : "other:"+String((e&&e.message)||e); } }"#;
            let path = format!("/act/confcasnr{uid}:swap");
            let dep = c.send("POST", &format!("/act/modules?verb=confcasnr{uid}:swap&kind=action&exec=public&object=allow&lang=text/javascript&wall_ms=30000"), &a_js, Some(src.as_bytes()))?;
            if !matches!(dep.status, 200 | 201) {
                return Err(format!("deploying the swap verb: status {}; body={}", dep.status, truncate(&dep.body)));
            }
            let call = |who: &str, target: &str, body: &str| -> Result<String, String> {
                let input = format!(r#"{{"path":"{target}",{body}}}"#);
                let got = c.send("POST", &path, &[("authorization", who)], Some(input.as_bytes()))?;
                status(&got, 200).map_err(|e| format!("the swap verb must run: {e}"))?;
                Ok(got.body)
            };
            let boxp = format!("confcasbox{uid}");
            stored(&c.send("PUT", &format!("/act/{boxp}"), &aj, Some(br#"{"k":"x","$policy":{"read":["owner"],"write":["public"],"delete":["owner"]}}"#))?)?;
            for (label, body) in [("the stored value", r#""k":"k","v":"bob","exp":"x""#), ("a wrong value", r#""k":"k","v":"bob","exp":"zzz""#), ("none", r#""k":"k","v":"bob""#)] {
                let got = call(bh.as_str(), &boxp, body)?;
                contains(&got, "precondition-failed").map_err(|e| format!("expected = {label}: {e}"))?;
            }
            contains(&c.send("GET", &format!("/act/{boxp}"), &[("authorization", ah.as_str())], None)?.body, "\"k\":\"x\"")
                .map_err(|e| format!("the refused calls changed the stored value: {e}"))?;
            contains(&call(ah.as_str(), &boxp, r#""k":"k","v":"alice","exp":"zzz""#)?, "precondition-failed").map_err(|e| format!("control: the owner's stale expected: {e}"))?;
            contains(&call(ah.as_str(), &boxp, r#""k":"k","v":"alice","exp":"x""#)?, "swapped").map_err(|e| format!("control: the owner's matching swap: {e}"))?;
            let free = format!("confcasfree{uid}");
            contains(&call(bh.as_str(), &free, r#""k":"k","v":"first""#)?, "swapped").map_err(|e| format!("control: none creates at a free path: {e}"))?;
            contains(&call(bh.as_str(), &free, r#""k":"k","v":"second""#)?, "precondition-failed").map_err(|e| format!("a second create-if-absent: {e}"))
        });
    }
    // restact#284: a declared property's ACL may only NARROW the
    // object's own grant, never widen it. alice deploys a verb on `cnar/{id}`
    // declaring `pub` public-read/public-write, then creates `cnar/1` with the
    // default policy (owner-only write). bob's PUT of `pub` is refused (403) and
    // persists nothing; alice's is accepted and re-reads. Draft §Declared Data
    // Properties.
    r.run("OPT/DATAPROP-NARROW-01", Level::Optional("data-properties"), |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let h_wasm = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        // Binding-aware: create the holder `cnar` BEFORE deploying on `cnar/{id}`,
        // so a strict server passes too.
        stored(&c.send("PUT", "/act/cnar", &[("authorization", ah.as_str()), ("content-type", "application/json")], Some(br#"{"seed":"0"}"#))?)?;
        deploy_replaced(&c.send("POST", "/act/modules?verb=cnar/%7Bid%7D:op&kind=action", &h_wasm, Some(&demo))?)?;
        let h_json = [("authorization", ah.as_str()), ("content-type", "application/json")];
        props_exposed_as(c, &ah, "cnar/%7Bid%7D:op", &["PUT"])?;
        status(
            &c.send(
                "PUT",
                "/act/cnar/%7Bid%7D:op/props",
                &h_json,
                Some(br#"{"dataProperties":[{"name":"pub","acl":{"read":["public"],"write":["public"]}},{"name":"tight","acl":{"read":["public"],"write":["owner"]}}]}"#),
            )?,
            204,
        )?;
        stored(&c.send("PUT", "/act/cnar/1", &h_json, Some(br#"{"seed":"0"}"#))?)?;
        let hb_json = [("authorization", bh.as_str()), ("content-type", "application/json")];
        status(&c.send("PUT", "/act/cnar/1", &hb_json, Some(br#"{"pub":"x"}"#))?, 403)?;
        let got = c.send("GET", "/act/cnar/1", &[("authorization", ah.as_str())], None)?;
        status(&got, 200)?;
        if got.body.contains("\"x\"") {
            return Err("a refused declared-member write persisted".to_string());
        }
        stored(&c.send("PUT", "/act/cnar/1", &h_json, Some(br#"{"pub":"mine"}"#))?)?;
        let got = c.send("GET", "/act/cnar/1", &[("authorization", ah.as_str())], None)?;
        status(&got, 200).and_then(|_| contains(&got.body, "mine"))
    });
    // The ACL still narrows INSIDE the grant: once alice grants bob object-level
    // write, his `pub` write passes while `tight` (write:[owner]) stays 403.
    r.run("OPT/DATAPROP-NARROW-02", Level::Optional("data-properties"), |c| {
        let h_json = [("authorization", ah.as_str()), ("content-type", "application/json")];
        let hb_json = [("authorization", bh.as_str()), ("content-type", "application/json")];
        // Depends on the fixture NARROW-01 declared; self-contained re-declare if absent.
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let h_wasm = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        // Binding-aware, as in NARROW-01: the holder exists before the deploy.
        stored(&c.send("PUT", "/act/cnar", &h_json, Some(br#"{"seed":"0"}"#))?)?;
        deploy_replaced(&c.send("POST", "/act/modules?verb=cnar/%7Bid%7D:op&kind=action", &h_wasm, Some(&demo))?)?;
        props_exposed_as(c, &ah, "cnar/%7Bid%7D:op", &["PUT"])?;
        status(
            &c.send(
                "PUT",
                "/act/cnar/%7Bid%7D:op/props",
                &h_json,
                Some(br#"{"dataProperties":[{"name":"pub","acl":{"read":["public"],"write":["public"]}},{"name":"tight","acl":{"read":["public"],"write":["owner"]}}]}"#),
            )?,
            204,
        )?;
        stored(&c.send("PUT", "/act/cnar/2", &h_json, Some(br#"{"seed":"0"}"#))?)?;
        status(
            &c.send(
                "PUT",
                "/act/cnar/2",
                &h_json,
                Some(br#"{"$policy":{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}}"#),
            )?,
            204,
        )?;
        stored(&c.send("PUT", "/act/cnar/2", &hb_json, Some(br#"{"pub":"bobs"}"#))?)?;
        status(&c.send("PUT", "/act/cnar/2", &hb_json, Some(br#"{"tight":"no"}"#))?, 403)
    });
    // Two declarations of one name match `cadd<uid>/1`; the more specific one lists more subjects. Every list must
    // admit the caller (Objects, Declared Data Properties). Both verbs are alice's, so one pair of principals
    // suffices.
    r.run("OPT/DATAPROP-ADDUP-01", Level::Optional("data-properties"), |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let h_wasm = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        let h_json = [("authorization", ah.as_str()), ("content-type", "application/json")];
        let hb_json = [("authorization", bh.as_str()), ("content-type", "application/json")];
        let ns = format!("cadd{}", run_uid());
        stored(&c.send("PUT", &format!("/act/{ns}"), &h_json, Some(br#"{"seed":"0"}"#))?)?;
        let object = br#"{"w":"v1","$policy":{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}}"#;
        stored(&c.send("PUT", &format!("/act/{ns}/1"), &h_json, Some(object))?)?;
        let rules = |read: &str, write: &str| {
            format!(
                r#"{{"dataProperties":[{{"name":"r","acl":{{"read":{read},"write":["public"]}}}},{{"name":"w","acl":{{"read":["public"],"write":{write}}}}}]}}"#
            )
        };
        let narrow = rules(r#"["sub:alice"]"#, r#"["sub:alice"]"#);
        let open = rules(r#"["public"]"#, r#"["public"]"#);
        let wide = format!("{ns}/%7Bid%7D:op");
        for (route, decls) in [(wide.clone(), narrow), (format!("{ns}/1:op"), open)] {
            status(&c.send("POST", &format!("/act/modules?verb={route}&kind=action"), &h_wasm, Some(&demo))?, 201)?;
            if route == wide {
                props_exposed_as(c, &ah, &route, &["PUT"])?;
            }
            let saved = c.send("PUT", &format!("/act/{route}/props"), &h_json, Some(decls.as_bytes()))?;
            if saved.status == 409 {
                return Err(format!("{UNAVAILABLE}the server does not accept a second declaration of a name here"));
            }
            status(&saved, 204)?;
        }
        let path = format!("/act/{ns}/1");
        stored(&c.send("PUT", &path, &h_json, Some(br#"{"r":"listed"}"#))?)?;
        let mine = c.send("GET", &path, &[("authorization", ah.as_str())], None)?;
        status(&mine, 200).and_then(|_| contains(&mine.body, "listed"))?;
        let theirs = c.send("GET", &path, &[("authorization", bh.as_str())], None)?;
        status(&theirs, 200)?;
        if theirs.body.contains("listed") {
            return Err("a caller one matching read list leaves out read the property".to_string());
        }
        status(&c.send("PUT", &path, &hb_json, Some(br#"{"w":"bobs"}"#))?, 403)?;
        let got = c.send("GET", &path, &[("authorization", ah.as_str())], None)?;
        status(&got, 200).and_then(|_| contains(&got.body, "\"w\":\"v1\""))?;
        // Control: the caller may write the object, so the refusal above is the property rule's.
        stored(&c.send("PUT", &path, &hb_json, Some(br#"{"free":"bobs"}"#))?)
    });
    // A data property not readable by `public` is kept while objects it may cover are stored: a `props` write that
    // leaves the name out and a code delete are `409`, and go through once the rule is opened.
    {
        let manages = r.features.contains("code-management");
        r.run("OPT/DATAPROP-KEPT-01", Level::Optional("data-properties"), |c| {
            let demo = fixture("RESTACT_FIX_DEMO")?;
            let h_wasm = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
            let h_json = [("authorization", ah.as_str()), ("content-type", "application/json")];
            let ns = format!("ckept{}", run_uid());
            let route = format!("{ns}/%7Bid%7D:op");
            let (props, code) = (format!("/act/{route}/props"), format!("/act/{route}/code"));
            let object = format!("/act/{ns}/1");
            stored(&c.send("PUT", &format!("/act/{ns}"), &h_json, Some(br#"{"seed":"0"}"#))?)?;
            status(&c.send("POST", &format!("/act/modules?verb={route}&kind=action"), &h_wasm, Some(&demo))?, 201)?;
            props_exposed_as(c, &ah, &route, &["PUT"])?;
            status(&c.send("PUT", &props, &h_json, Some(KEPT_CLOSED))?, 204)?;
            stored(&c.send("PUT", &object, &h_json, Some(br#"{"note":"kept"}"#))?)?;
            refused_as(&c.send("PUT", &props, &h_json, Some(br#"{"dataProperties":[]}"#))?, "conflict")
                .map_err(|e| format!("a props write that leaves the name out: {e}"))?;
            if manages {
                let del = c.send("DELETE", &code, &[("authorization", ah.as_str())], None)?;
                refused_as(&del, "conflict").map_err(|e| format!("a code delete: {e}"))?;
            }
            status(&c.send("PUT", &props, &h_json, Some(KEPT_OPENED))?, 204)
                .map_err(|e| format!("the write that opens the rule: {e}"))?;
            status(&c.send("PUT", &props, &h_json, Some(br#"{"dataProperties":[]}"#))?, 204)
                .map_err(|e| format!("removing the opened rule: {e}"))?;
            let got = c.send("GET", &object, &[("authorization", ah.as_str())], None)?;
            status(&got, 200).and_then(|_| contains(&got.body, "kept"))?;
            for path in [code, object, format!("/act/{ns}")] {
                let _ = c.send("DELETE", &path, &[("authorization", ah.as_str())], None);
            }
            Ok(())
        });
    }
    // The same rule on an object `DELETE` that would take the verb with the object (strict binding).
    if gate(r, "OPT/OBJBIND-KEPT-RULE", "object-binding") && gate(r, "OPT/OBJBIND-KEPT-RULE", "data-properties") {
        r.run("OPT/OBJBIND-KEPT-RULE", Level::Optional("object-binding"), |c| {
            let demo = fixture("RESTACT_FIX_DEMO")?;
            let h_wasm = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
            let h_json = [("authorization", ah.as_str()), ("content-type", "application/json")];
            let owner = [("authorization", ah.as_str())];
            let ns = format!("ckeptb{}", run_uid());
            let route = format!("{ns}/%7Bid%7D:op");
            let props = format!("/act/{route}/props");
            let (anchor, object) = (format!("/act/{ns}"), format!("/act/{ns}/1"));
            stored(&c.send("PUT", &anchor, &h_json, Some(br#"{"seed":"0"}"#))?)?;
            status(&c.send("POST", &format!("/act/modules?verb={route}&kind=action"), &h_wasm, Some(&demo))?, 201)?;
            props_exposed_as(c, &ah, &route, &["PUT"])?;
            status(&c.send("PUT", &props, &h_json, Some(KEPT_CLOSED))?, 204)?;
            stored(&c.send("PUT", &object, &h_json, Some(br#"{"note":"kept"}"#))?)?;
            let del = c.send("DELETE", &anchor, &owner, None)?;
            refused_as(&del, "object-binding")?;
            let listed = format!("{ns}/{{id}}:op");
            let problem: serde_json::Value =
                serde_json::from_str(&del.body).map_err(|e| format!("not a problem document: {e}"))?;
            if !problem["restact_blocking_verbs"].as_array().is_some_and(|a| a.iter().any(|v| *v == listed)) {
                return Err(format!("restact_blocking_verbs must list {listed}: {}", truncate(&del.body)));
            }
            status(&c.send("GET", &anchor, &owner, None)?, 200)
                .map_err(|e| format!("the object survives the refusal: {e}"))?;
            status(&c.send("PUT", &props, &h_json, Some(KEPT_OPENED))?, 204)
                .map_err(|e| format!("the write that opens the rule: {e}"))?;
            status(&c.send("DELETE", &anchor, &owner, None)?, 204)
                .map_err(|e| format!("with the rule opened the object deletes: {e}"))?;
            let _ = c.send("DELETE", &object, &owner, None);
            Ok(())
        });
    }
    // The verb plane: bob invokes alice's public-execute verb bound to a
    // `cnarv` object (bound `set`) and his own verb (`set-at`); both are refused.
    r.run("OPT/DATAPROP-NARROW-03", Level::Optional("source-languages"), |c| {
        let h_js_a = [("authorization", ah.as_str()), ("content-type", "text/javascript")];
        let h_json = [("authorization", ah.as_str()), ("content-type", "application/json")];
        deploy_replaced(&c.send(
            "POST",
            "/act/modules?verb=cnarv/%7Bid%7D:setter&kind=action&exec=public&lang=text/javascript&wall_ms=30000",
            &h_js_a,
            Some(br#"function invoke(i){ obj.set("pub","y"); return "ok"; }"#),
        )?)?;
        props_exposed_as(c, &ah, "cnarv/%7Bid%7D:setter", &["PUT"])?;
        status(
            &c.send(
                "PUT",
                "/act/cnarv/%7Bid%7D:setter/props",
                &h_json,
                Some(br#"{"dataProperties":[{"name":"pub","acl":{"read":["public"],"write":["public"]}}]}"#),
            )?,
            204,
        )?;
        // A value alice wrote in an earlier run would read as a persisted refused write.
        let obj = format!("cnarv/{}", run_uid());
        let (path, setter) = (format!("/act/{obj}"), format!("/act/{obj}:setter"));
        stored(&c.send("PUT", &path, &h_json, Some(br#"{"seed":"0"}"#))?)?;
        // Bound `set` by bob.
        status(&c.send("POST", &setter, &[("authorization", bh.as_str())], Some(b"x"))?, 403)?;
        // `set-at` from bob's own verb.
        let h_js_b = [("authorization", bh.as_str()), ("content-type", "text/javascript")];
        let tool = r#"function invoke(i){ obj.setAt("OBJ","pub","z"); return "ok"; }"#.replace("OBJ", &obj);
        deploy_replaced(&c.send(
            "POST",
            "/act/modules?verb=cnarvtool:setat&kind=action&exec=public&lang=text/javascript&wall_ms=30000",
            &h_js_b,
            Some(tool.as_bytes()),
        )?)?;
        status(&c.send("POST", "/act/cnarvtool:setat", &[("authorization", bh.as_str())], Some(b"x"))?, 403)?;
        let got = c.send("GET", &path, &[("authorization", ah.as_str())], None)?;
        status(&got, 200)?;
        if got.body.contains("\"y\"") || got.body.contains("\"z\"") {
            return Err("a refused verb write persisted".to_string());
        }
        // alice (both grants) succeeds through the same verb.
        status(&c.send("POST", &setter, &[("authorization", ah.as_str())], Some(b"x"))?, 200)
    });
    // A parameter never tells a non-reader whether an object exists: hidden and absent answer alike.
    if gate(r, "AUTHZ/DATAPLANE-QUERY", "object-policy") {
        r.run("AUTHZ/DATAPLANE-QUERY", Level::Optional("data-plane"), |c| {
            let owner = [("authorization", ah.as_str()), ("content-type", "application/json")];
            let other = [("authorization", bh.as_str()), ("content-type", "application/json")];
            let id = run_uid();
            let (hidden, absent) = (format!("/act/conf-qh/h{id}"), format!("/act/conf-qh/a{id}"));
            let policy = br#"{"v":"1","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}"#;
            stored(&c.send("PUT", &hidden, &owner, Some(policy))?)?;
            let get = |p: &str| c.send("GET", &format!("{p}?zz=1"), &[("authorization", bh.as_str())], None);
            let (gh, ga) = (get(&hidden)?, get(&absent)?);
            status(&gh, 404).map_err(|e| format!("GET of a hidden object: {e}"))?;
            status(&ga, 404).map_err(|e| format!("GET of an absent object: {e}"))?;
            let put = |p: &str| c.send("PUT", &format!("{p}?zz=1"), &other, Some(br#"{"v":"2"}"#));
            let (ph, pa) = (put(&hidden)?, put(&absent)?);
            if (ph.status, problem_code(&ph)) != (pa.status, problem_code(&pa)) {
                return Err(format!(
                    "PUT tells a hidden object from an absent one: {} {} vs {} {}",
                    ph.status,
                    truncate(&ph.body),
                    pa.status,
                    truncate(&pa.body)
                ));
            }
            Ok(())
        });
    }
    // The object listing applies per-property read ACL under auth: an object
    // readable only by alice MUST be omitted from bob's `GET /act` (listing ⊆
    // readable). Gated on the object-listing feature (review CI-2 / T-F1). Draft
    // §Object collection listing.
    r.run("AUTHZ/OBJLIST-FILTER", Level::Optional("object-listing"), |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        // alice deploys a verb on confvault/{id} declaring an alice-only-read,
        // publicly-writable property, then writes the only property of confvault/1.
        let h_wasm = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        deploy_replaced(&c.send(
            "POST",
            "/act/modules?verb=confvault/%7Bid%7D:op&kind=action",
            &h_wasm,
            Some(&demo),
        )?)?;
        let h_json = [("authorization", ah.as_str()), ("content-type", "application/json")];
        props_exposed_as(c, &ah, "confvault/%7Bid%7D:op", &["PUT"])?;
        status(
            &c.send(
                "PUT",
                "/act/confvault/%7Bid%7D:op/props",
                &h_json,
                Some(br#"{"dataProperties":[{"name":"sec","acl":{"read":["sub:alice"],"write":["public"]}}]}"#),
            )?,
            204,
        )?;
        stored(&c.send("PUT", "/act/confvault/1", &h_json, Some(br#"{"sec":"s"}"#))?)?;
        // alice (can read `sec`) sees it; bob (cannot) must not.
        let (a, b) = ([("authorization", ah.as_str())], [("authorization", bh.as_str())]);
        listed_object(c, "/act", &a, "confvault/1")?.ok_or("alice's listing must hold confvault/1")?;
        if hidden_object(c, "/act", &b, "bob", "confvault/1")?.is_some() {
            return Err("bob's listing must omit the alice-only object confvault/1".to_string());
        }
        Ok(())
    });
    // The prefix only narrows: an object readable only by alice stays out of bob's
    // `GET /act?prefix=` listing (listing is a subset of readable). Same shape as
    // AUTHZ/OBJLIST-FILTER. Gated on object-listing-prefix (restact#456).
    r.run("AUTHZ/OBJLIST-PREFIX", Level::Optional("object-listing-prefix"), |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let h_wasm = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        deploy_replaced(&c.send(
            "POST",
            "/act/modules?verb=confpvault/%7Bid%7D:op&kind=action",
            &h_wasm,
            Some(&demo),
        )?)?;
        let h_json = [("authorization", ah.as_str()), ("content-type", "application/json")];
        props_exposed_as(c, &ah, "confpvault/%7Bid%7D:op", &["PUT"])?;
        status(
            &c.send(
                "PUT",
                "/act/confpvault/%7Bid%7D:op/props",
                &h_json,
                Some(br#"{"dataProperties":[{"name":"sec","acl":{"read":["sub:alice"],"write":["public"]}}]}"#),
            )?,
            204,
        )?;
        stored(&c.send("PUT", "/act/confpvault/1", &h_json, Some(br#"{"sec":"s"}"#))?)?;
        let (a, b) = ([("authorization", ah.as_str())], [("authorization", bh.as_str())]);
        let uri = "/act?prefix=confpvault/";
        listed_object(c, uri, &a, "confpvault/1")?.ok_or("alice's prefixed listing must hold confpvault/1")?;
        if hidden_object(c, uri, &b, "bob", "confpvault/1")?.is_some() {
            return Err("bob's prefixed listing must omit the alice-only object confpvault/1".to_string());
        }
        Ok(())
    });
    // runs-as-caller holds for a JS (source) verb too: execute is checked against
    // the REAL caller at every hop, not the verb's owner. Gated on source-languages
    // so it skips on a server without a JS runtime. Draft §Execution identity.
    r.run("AUTHZ/JS-OTHER-403", Level::Optional("source-languages"), |c| {
        let js = br#"function invoke(i){ return "secret"; }"#;
        let h = [("authorization", ah.as_str()), ("content-type", "text/javascript")];
        let dep = c.send(
            "POST",
            "/act/modules?verb=jsconf:secret&kind=action&exec=owner&lang=text/javascript&wall_ms=30000",
            &h,
            Some(js),
        )?;
        deploy_replaced(&dep)?;
        // Owner can invoke it; an authenticated non-owner is refused (403).
        status(&c.send("POST", "/act/jsconf:secret", &[("authorization", ah.as_str())], Some(b"x"))?, 200)?;
        status(&c.send("POST", "/act/jsconf:secret", &[("authorization", bh.as_str())], Some(b"x"))?, 403)
    });
    // runs-as-caller propagates THROUGH compose: a public JS verb that composes an
    // owner-only JS callee is authorized at the inner hop against the ORIGINAL
    // caller, not the composer's owner. Owner composes through (200); a non-owner
    // is refused at the inner hop, surfacing as 403 from the outer invoke.
    // Without `composition` the host grants no `compose` interface.
    if gate(r, "AUTHZ/JS-COMPOSE-CALLER", "composition") {
        r.run("AUTHZ/JS-COMPOSE-CALLER", Level::Optional("source-languages"), |c| {
        let callee = br#"function invoke(i){ return "inner"; }"#;
        let caller = br#"function invoke(i){ return compose("jschain:inner", i); }"#;
        let ha = [("authorization", ah.as_str()), ("content-type", "text/javascript")];
        // Inner: owned by alice, owner-only. Outer: exec=public (born private otherwise,
        // and bob would be refused at the OUTER hop), declares the call.
        deploy_replaced(&c.send("POST", "/act/modules?verb=jschain:inner&kind=action&exec=owner&lang=text/javascript&wall_ms=30000", &ha, Some(callee))?)?;
        deploy_replaced(&c.send("POST", "/act/modules?verb=jschain:outer&kind=action&exec=public&calls=jschain:inner&lang=text/javascript&wall_ms=30000", &ha, Some(caller))?)?;
        status(&c.send("POST", "/act/jschain:outer", &[("authorization", ah.as_str())], Some(b"x"))?, 200)?;
        status(&c.send("POST", "/act/jschain:outer", &[("authorization", bh.as_str())], Some(b"x"))?, 403)
    });
    }
    // runs-as-caller holds for a Python (source) verb too, and propagates through
    // compose — identical to the JS cases above. Gated on `text/x-python`.
    if has_py {
        r.run("AUTHZ/PY-OTHER-403", Level::Optional("source-languages"), |c| {
            let py = b"def invoke(i): return \"secret\"";
            let h = [("authorization", ah.as_str()), ("content-type", "text/x-python")];
            let dep = c.send(
                "POST",
                "/act/modules?verb=pyconf:secret&kind=action&exec=owner&lang=text/x-python&wall_ms=30000",
                &h,
                Some(py),
            )?;
            deploy_replaced(&dep)?;
            status(&c.send("POST", "/act/pyconf:secret", &[("authorization", ah.as_str())], Some(b"x"))?, 200)?;
            status(&c.send("POST", "/act/pyconf:secret", &[("authorization", bh.as_str())], Some(b"x"))?, 403)
        });
        if gate(r, "AUTHZ/PY-COMPOSE-CALLER", "composition") {
            r.run("AUTHZ/PY-COMPOSE-CALLER", Level::Optional("source-languages"), |c| {
            let callee = b"def invoke(i): return \"inner\"";
            let caller = b"def invoke(i): return compose(\"pychain:inner\", i)";
            let ha = [("authorization", ah.as_str()), ("content-type", "text/x-python")];
            deploy_replaced(&c.send("POST", "/act/modules?verb=pychain:inner&kind=action&exec=owner&lang=text/x-python&wall_ms=30000", &ha, Some(callee))?)?;
            deploy_replaced(&c.send("POST", "/act/modules?verb=pychain:outer&kind=action&exec=public&calls=pychain:inner&lang=text/x-python&wall_ms=30000", &ha, Some(caller))?)?;
            status(&c.send("POST", "/act/pychain:outer", &[("authorization", ah.as_str())], Some(b"x"))?, 200)?;
            status(&c.send("POST", "/act/pychain:outer", &[("authorization", bh.as_str())], Some(b"x"))?, 403)
        });
        }
    } else {
        r.skip("AUTHZ/PY-OTHER-403", "text/x-python not advertised");
        r.skip("AUTHZ/PY-COMPOSE-CALLER", "text/x-python not advertised");
    }

    // Per-instance `prop:` matcher (ADR-0042, feature `prop-matchers`): a property
    // declared `read:[prop:for]` is readable only by the subject the INSTANCE's
    // `for` value names; and `prop:` is rejected (400) in verb policy, where no
    // instance exists to resolve it.
    r.run("ACL/PROP-MATCHER", Level::Optional("prop-matchers"), |c| {
        let demo = fixture("RESTACT_FIX_DEMO")?;
        let h_wasm = [("authorization", ah.as_str()), ("content-type", "application/wasm")];
        deploy_replaced(&c.send("POST", "/act/modules?verb=confmail/%7Bid%7D:op&kind=action", &h_wasm, Some(&demo))?)?;
        let h_json = [("authorization", ah.as_str()), ("content-type", "application/json")];
        // Verb policy must reject the per-instance matcher; this needs no `props`.
        let policy_refused = || {
            let body = br#"{"execute":["prop:for"]}"#;
            status(&c.send("PUT", "/act/confmail/%7Bid%7D:op/policy", &h_json, Some(body))?, 400)
        };
        policy_refused()?;
        props_exposed_as(c, &ah, "confmail/%7Bid%7D:op", &["PUT"])?;
        status(
            &c.send(
                "PUT",
                "/act/confmail/%7Bid%7D:op/props",
                &h_json,
                Some(br#"{"dataProperties":[{"name":"for","acl":{"read":["public"],"write":["public"]}},{"name":"body","acl":{"read":["prop:for"],"write":["public"]}}]}"#),
            )?,
            204,
        )?;
        // A letter addressed to bob: bob reads the body; alice (writer, not the
        // addressee) does not — the matcher resolves against the instance.
        stored(&c.send("PUT", "/act/confmail/1", &h_json, Some(br#"{"for":"bob","body":"private note"}"#))?)?;
        let rb = c.send("GET", "/act/confmail/1", &[("authorization", bh.as_str())], None)?;
        status(&rb, 200).and_then(|_| contains(&rb.body, "private note"))?;
        let ra = c.send("GET", "/act/confmail/1", &[("authorization", ah.as_str())], None)?;
        status(&ra, 200)?;
        if ra.body.contains("private note") {
            return Err("a non-addressee must not read a prop:for-gated property".to_string());
        }
        // Again with `for` declared: a declared name is no more a verb-policy matcher than an unknown one.
        policy_refused()
    });

    let has_js = r.features.contains("source-languages");

    // Wildcard compose targets (ADR-0043, feature `compose-patterns`) + runs-as-
    // owner (ADR-0044, feature `runs-as-owner`): the demo's `:accept` veto shape.
    // A dispatcher action declares `*:accept` and composes a caller-chosen
    // destination's `:accept`, deployed runs_as=owner — inside, the frame acts as
    // the verb's OWNER (alice), not the invoker (bob). Authored inline as JS.
    let real = reads_real(&r.features);
    if has_js {
        if gate(r, "COMPOSE/PATTERN-RAO", "runs-as-owner") && gate(r, "COMPOSE/PATTERN-RAO", "composition") {
            r.run("COMPOSE/PATTERN-RAO", Level::Optional("compose-patterns"), |c| {
            let ha = [("authorization", ah.as_str()), ("content-type", "text/javascript")];
            // alice's runs-as-owner accept probe: reports the acting identity.
            let accept = br#"function invoke(i){ return caller.subject()||"anon"; }"#;
            deploy_replaced(
                &c.send(
                    "POST",
                    "/act/modules?verb=dest:accept&exec=public&kind=action&runs_as=owner&lang=text/javascript&wall_ms=30000",
                    &ha,
                    Some(accept),
                )?,
            )?;
            // alice's dispatcher with the dynamic edge.
            let go = br#"function invoke(i){ return compose(String(i)+":accept", "via"); }"#;
            deploy_replaced(
                &c.send(
                    "POST",
                    "/act/modules?verb=hall:go&exec=public&kind=action&calls=*:accept&lang=text/javascript&wall_ms=30000",
                    &ha,
                    Some(go),
                )?,
            )?;
            // bob drives the dispatcher; the composed frame acts as alice.
            let resp = c.send("POST", "/act/hall:go", &[("authorization", bh.as_str())], Some(b"dest"))?;
            status(&resp, 200).and_then(|_| reading_of(real, &resp.body, "alice"))?;
            // Controls: alice's own direct call reads the same, so the composed frame is alice's; bob
            // calling an unswitched alice-owned verb reads something else.
            let own = c.send("POST", "/act/dest:accept", &[("authorization", ah.as_str())], Some(b"x"))?;
            status(&own, 200)?;
            if own.body.trim() != resp.body.trim() {
                return Err(format!("the composed frame must read what alice reads: {} vs {}", truncate(&own.body), truncate(&resp.body)));
            }
            deploy_replaced(
                &c.send(
                    "POST",
                    "/act/modules?verb=dest:plain&exec=public&kind=action&lang=text/javascript&wall_ms=30000",
                    &ha,
                    Some(br#"function invoke(i){ return caller.subject()||"anon"; }"#),
                )?,
            )?;
            let plain = c.send("POST", "/act/dest:plain", &[("authorization", bh.as_str())], Some(b"x"))?;
            status(&plain, 200).and_then(|_| reading_of(real, &plain.body, "bob"))?;
            if plain.body.trim() == resp.body.trim() {
                return Err("bob's own call of an alice-owned verb must not read what alice's switched frame reads".to_string());
            }
            // A function may not declare a dynamic edge (C2) → 400.
            let f = br#"function invoke(i){ return "f"; }"#;
            status(
                &c.send(
                    "POST",
                    "/act/modules?verb=hall:peek&kind=function&calls=*:accept&lang=text/javascript&wall_ms=30000",
                    &ha,
                    Some(f),
                )?,
                400,
            )
        });
        }
        r.run("AUTHZ/RUNS-AS-OWNER", Level::Optional("runs-as-owner"), |c| {
            let ha = [("authorization", ah.as_str()), ("content-type", "text/javascript")];
            let probe = br#"function invoke(i){ return caller.subject()||"anon"; }"#;
            deploy_replaced(&c.send(
                "POST",
                "/act/modules?verb=rao:who&exec=public&kind=action&runs_as=owner&lang=text/javascript&wall_ms=30000",
                &ha,
                Some(probe),
            )?)?;
            // Direct invocation by bob: the frame acts as the OWNER (alice).
            let resp = c.send("POST", "/act/rao:who", &[("authorization", bh.as_str())], Some(b"x"))?;
            status(&resp, 200).and_then(|_| reading_of(real, &resp.body, "alice"))?;
            // Controls: alice reads the same, and the same script without the switch reads bob's own identifier.
            let own = c.send("POST", "/act/rao:who", &[("authorization", ah.as_str())], Some(b"x"))?;
            status(&own, 200)?;
            if own.body.trim() != resp.body.trim() {
                return Err(format!(
                    "bob's switched frame must read what alice reads: {} vs {}",
                    truncate(&own.body),
                    truncate(&resp.body)
                ));
            }
            deploy_replaced(&c.send(
                "POST",
                "/act/modules?verb=rao:plain&exec=public&kind=action&lang=text/javascript&wall_ms=30000",
                &ha,
                Some(probe),
            )?)?;
            let plain = c.send("POST", "/act/rao:plain", &[("authorization", bh.as_str())], Some(b"x"))?;
            status(&plain, 200).and_then(|_| reading_of(real, &plain.body, "bob"))?;
            if plain.body.trim() == resp.body.trim() {
                return Err("an unswitched call by bob must not read what the owner's frame reads".to_string());
            }
            // The descriptor advertises the switch.
            let d = c.send("GET", "/.well-known/restact", &[], None)?;
            status(&d, 200)?;
            let v: serde_json::Value = serde_json::from_str(&d.body).map_err(|e| format!("discovery JSON: {e}"))?;
            let entry = v["verbs"]
                .as_array()
                .and_then(|a| a.iter().find(|e| e["route"] == "rao:who"))
                .ok_or("rao:who missing from discovery")?;
            if entry["verb"]["runsAs"] != "owner" {
                return Err(format!("descriptor must advertise runsAs=owner: {entry}"));
            }
            Ok(())
        });
        // ADR-0111 (restact#254) variant A end to end: bob's runs_as=owner verb cannot be
        // handed to alice. The runner has only alice and bob tokens, so the "third party"
        // who invokes it afterwards is alice.
        r.run("AUTHZ/OWNER-GIVER-CODE", Level::Optional("runs-as-owner"), |c| {
            let hb = [("authorization", bh.as_str()), ("content-type", "text/javascript")];
            let bj = [("authorization", bh.as_str()), ("content-type", "application/json")];
            let probe = br#"function invoke(i){ return caller.subject()||"anon"; }"#;
            deploy_replaced(&c.send(
                "POST",
                "/act/modules?verb=bobw:act&exec=public&kind=action&runs_as=owner&lang=text/javascript&wall_ms=30000",
                &hb,
                Some(probe),
            )?)?;
            status(&c.send("PUT", "/act/bobw:act/policy", &bj, Some(br#"{"owner":"alice"}"#))?, 403)?;
            let resp = c.send("POST", "/act/bobw:act", &[("authorization", ah.as_str())], Some(b"x"))?;
            status(&resp, 200)?;
            reading_of(real, &resp.body, "bob")?;
            // Still bob's frame: it reads what bob's own call of it reads.
            let own = c.send("POST", "/act/bobw:act", &[("authorization", bh.as_str())], Some(b"x"))?;
            status(&own, 200)?;
            if own.body.trim() != resp.body.trim() {
                return Err(format!(
                    "the verb must still run as bob: {} vs {}",
                    truncate(&own.body),
                    truncate(&resp.body)
                ));
            }
            // Ownership never moved: an unswitched bob-owned verb read by bob gives the same identifier.
            deploy_replaced(&c.send(
                "POST",
                "/act/modules?verb=bobw:plain&exec=public&kind=action&lang=text/javascript&wall_ms=30000",
                &hb,
                Some(probe),
            )?)?;
            let plain = c.send("POST", "/act/bobw:plain", &[("authorization", bh.as_str())], Some(b"x"))?;
            status(&plain, 200)?;
            if plain.body.trim() != resp.body.trim() {
                return Err(format!(
                    "the verb's owner must still be bob: {} vs {}",
                    truncate(&plain.body),
                    truncate(&resp.body)
                ));
            }
            if resp.body.trim().trim_matches('"') == "alice" {
                return Err(format!("the verb must never run as alice: {}", truncate(&resp.body)));
            }
            Ok(())
        });
    } else {
        r.skip("COMPOSE/PATTERN-RAO", "needs a JS source tier");
        r.skip("AUTHZ/RUNS-AS-OWNER", "needs a JS source tier");
        r.skip("AUTHZ/OWNER-GIVER-CODE", "needs a JS source tier");
    }

    // Each declared call's kind is recorded when the caller is written (ADR-0043, draft "The `calls`
    // parameter"), and the list is split on a literal `,` before an entry is decoded.
    if has_js {
        let call_graph = |c: &Client, route: &str| -> Result<Vec<(String, String)>, String> {
            let d = c.send("GET", "/.well-known/restact", &[("authorization", ah.as_str())], None)?;
            let v: serde_json::Value = serde_json::from_str(&d.body).map_err(|e| e.to_string())?;
            let entry = v
                .get("verbs")
                .and_then(|x| x.as_array())
                .and_then(|a| a.iter().find(|e| e.get("route").and_then(|r| r.as_str()) == Some(route)))
                .ok_or_else(|| format!("{route} is missing from discovery"))?;
            let mut edges: Vec<(String, String)> = entry["verb"]["callGraph"]
                .as_array()
                .ok_or("no callGraph")?
                .iter()
                .map(|e| (e["verb"].as_str().unwrap_or("").to_string(), e["kind"].as_str().unwrap_or("").to_string()))
                .collect();
            edges.sort();
            Ok(edges)
        };
        r.run("COMPOSE/EDGE-KIND", Level::Optional("composition"), |c| {
            let ha = [("authorization", ah.as_str()), ("content-type", "text/javascript")];
            let go = [("authorization", ah.as_str())];
            // Every deploy may replace a verb: the check redeploys `ek:t` and `ek:a`, and a rerun against the same server meets the routes an earlier run left.
            let deploy = |q: &str, src: &str| {
                deploy_replaced(&c.send(
                    "POST",
                    &format!("/act/modules?{q}&exec=public&lang=text/javascript&wall_ms=30000"),
                    &ha,
                    Some(src.as_bytes()),
                )?)
            };
            let t_fn = r#"function invoke(i){ return "t-fn-ran"; }"#;
            let t_act = r#"function invoke(i){ return "t-act-ran"; }"#;
            let caller = r#"function invoke(i){ return compose("ek:t", "{}"); }"#;
            deploy("verb=ek:t&kind=function", t_fn)?;
            deploy("verb=ek:a&kind=action&calls=ek:t", caller)?;
            let ok = c.send("POST", "/act/ek:a", &go, Some(b"{}"))?;
            status(&ok, 200).and_then(|_| contains(&ok.body, "t-fn-ran"))?;
            // The target becomes an action: the edge was recorded as a function call, so it is refused.
            deploy("verb=ek:t&kind=action", t_act)?;
            let stale = c.send("POST", "/act/ek:a", &go, Some(b"{}"))?;
            status(&stale, 403).and_then(|_| contains(&stale.body, "forbidden-side-effect"))?;
            if stale.body.contains("t-act-ran") {
                return Err(format!("the target must not run: {}", truncate(&stale.body)));
            }
            let want = vec![("ek:t".to_string(), "function".to_string())];
            if call_graph(c, "ek:a")? != want {
                return Err(format!("discovery must keep the recorded kind: {:?}", call_graph(c, "ek:a")?));
            }
            // Writing the caller again records the edge as an action call.
            deploy("verb=ek:a&kind=action&calls=ek:t", caller)?;
            let again = c.send("POST", "/act/ek:a", &go, Some(b"{}"))?;
            status(&again, 200).and_then(|_| contains(&again.body, "t-act-ran"))
        });
        r.run("COMPOSE/CALLS-COMMA", Level::Optional("composition"), |c| {
            let ha = [("authorization", ah.as_str()), ("content-type", "text/javascript")];
            let src = r#"function invoke(i){ return "x"; }"#;
            deploy_replaced(
                &c.send("POST", "/act/modules?verb=ekc:a&kind=action&calls=ekc%2Cx:go,ekc:t&exec=public&lang=text/javascript&wall_ms=30000", &ha, Some(src.as_bytes()))?,
            )?;
            let got: Vec<String> = call_graph(c, "ekc:a")?.into_iter().map(|(v, _)| v).collect();
            let want = vec!["ekc,x:go".to_string(), "ekc:t".to_string()];
            if got == want {
                Ok(())
            } else {
                Err(format!("the list splits before it decodes: wanted {want:?}, got {got:?}"))
            }
        });
    } else {
        r.skip("COMPOSE/EDGE-KIND", "needs a JS source tier");
        r.skip("COMPOSE/CALLS-COMMA", "needs a JS source tier");
    }

    // ADR-0111 D3/D5 (restact#254): the operator-only `admin-reown` recovery route. The runner
    // reads the operator's bearer from RESTACT_TOKEN_OPERATOR (the script mints it and starts
    // both backends with RESTACT_ADMIN_REOWN naming that subject); without it both checks skip.
    let operator = std::env::var("RESTACT_TOKEN_OPERATOR").ok().filter(|s| !s.is_empty());
    match operator {
        None => {
            r.skip("OPT/ADMIN-REOWN-01", "RESTACT_TOKEN_OPERATOR not set");
            r.skip("OPT/ADMIN-REOWN-02", "RESTACT_TOKEN_OPERATOR not set");
        }
        Some(op) => {
            let oh = format!("Bearer {op}");
            // Advertised implies the route exists. A caller that is not the operator is 403 and
            // a refused call changes nothing; the operator's dry run is 200 and changes nothing.
            r.run("OPT/ADMIN-REOWN-01", Level::Optional("admin-reown"), |c| {
                let bj = [("authorization", bh.as_str()), ("content-type", "application/json")];
                let aj = [("authorization", ah.as_str()), ("content-type", "application/json")];
                let oj = [("authorization", oh.as_str()), ("content-type", "application/json")];
                let b_only = [("authorization", bh.as_str())];
                stored(&c.send("PUT", "/act/confrw1/o", &bj, Some(br#"{"k":"v"}"#))?)?;
                let demo = fixture("RESTACT_FIX_DEMO")?;
                let bw = [("authorization", bh.as_str()), ("content-type", "application/wasm")];
                deploy_replaced(&c.send("POST", "/act/modules?verb=confrw1:v&kind=action", &bw, Some(&demo))?)?;
                // An ordinary bearer is refused (never 404, since the feature is advertised) ...
                let real = br#"{"from":"bob","to":"alice","path":"confrw1","subtree":true}"#;
                let denied = c.send("POST", "/admin/reown", &aj, Some(real))?;
                status(&denied, 403)?;
                contains(&denied.body, "forbidden")?;
                // ... and the refusal changed nothing: bob still owns the verb (and the object).
                let pol = c.send("GET", "/act/confrw1:v/policy", &b_only, None)?;
                status(&pol, 200)?;
                contains(&pol.body, "\"owner\":\"bob\"")?;
                // The operator's dry run reports the verb and moves nothing.
                let dry = br#"{"from":"bob","to":"alice","path":"confrw1","subtree":true,"dryRun":true}"#;
                let got = c.send("POST", "/admin/reown", &oj, Some(dry))?;
                status(&got, 200)?;
                contains(&got.body, "\"dryRun\":true")?;
                contains(&got.body, "confrw1:v")?;
                let pol = c.send("GET", "/act/confrw1:v/policy", &b_only, None)?;
                status(&pol, 200)?;
                contains(&pol.body, "\"owner\":\"bob\"")?;
                if objpol_read {
                    let o = c.send("GET", "/act/confrw1/o?meta=policy", &b_only, None)?;
                    status(&o, 200)?;
                    contains(&o.body, "\"owner\":\"bob\"")?;
                }
                Ok(())
            });
            if !has_js {
                r.skip("OPT/ADMIN-REOWN-02", "needs a JS source tier");
            } else if gate(r, "OPT/ADMIN-REOWN-02", "runs-as-owner") {
                // The operator moves bob's runs_as=owner verb and his onCreate hook to alice.
                // `meta` then shows no runsAs and `paused: true`; a write under the hook's
                // pattern does not run it; alice redeploying the hook's code clears `paused`.
                r.run("OPT/ADMIN-REOWN-02", Level::Optional("admin-reown"), |c| {
                    let hb = [("authorization", bh.as_str()), ("content-type", "text/javascript")];
                    let ha = [("authorization", ah.as_str()), ("content-type", "text/javascript")];
                    let oj = [("authorization", oh.as_str()), ("content-type", "application/json")];
                    let a_json = [("authorization", ah.as_str()), ("content-type", "application/json")];
                    let a_only = [("authorization", ah.as_str())];
                    let probe = br#"function invoke(i){ return caller.subject()||"anon"; }"#;
                    // The move hands the verbs to alice, so an earlier run's routes are no longer bob's to deploy.
                    let base = format!("confrw2-{}", run_uid());
                    let hits = format!("/act/{base}hits/h");
                    let hook = r#"function invoke(i){ try { obj.setAt("BASEhits/h", "ran", "1"); } catch (e) {} return "ok"; }"#
                        .replace("BASE", &base);
                    let hook = hook.as_bytes();
                    let deploy_hook = format!("/act/modules?verb={base}/%7Bid%7D:onCreate&kind=action&object=allow&lang=text/javascript&wall_ms=30000");
                    let who_meta = format!("/act/{base}:who/meta");
                    let hook_meta = format!("/act/{base}/%7Bid%7D:onCreate/meta");
                    let deploy_who = format!("/act/modules?verb={base}:who&exec=public&kind=action&runs_as=owner&lang=text/javascript&wall_ms=30000");
                    status(&c.send("POST", &deploy_who, &hb, Some(probe))?, 201)?;
                    status(&c.send("POST", &deploy_hook, &hb, Some(hook))?, 201)?;
                    // Precondition: the elevated verb is advertised as such before the move.
                    let before = c.send("GET", &who_meta, &[("authorization", bh.as_str())], None)?;
                    status(&before, 200)?;
                    contains(&before.body, "\"runsAs\":\"owner\"")?;
                    let body = format!(r#"{{"from":"bob","to":"alice","path":"{base}","subtree":true}}"#);
                    let moved = c.send("POST", "/admin/reown", &oj, Some(body.as_bytes()))?;
                    status(&moved, 200)?;
                    let who = c.send("GET", &who_meta, &a_only, None)?;
                    status(&who, 200)?;
                    if who.body.contains("runsAs") {
                        return Err(format!("the moved verb must lose runs_as=owner: {}", truncate(&who.body)));
                    }
                    let hk = c.send("GET", &hook_meta, &a_only, None)?;
                    status(&hk, 200)?;
                    let hv = json_of(&hk);
                    if hv["paused"] != true || hv["verb"].get("paused").is_some() {
                        return Err(format!("meta carries paused: true at its top level only: {}", truncate(&hk.body)));
                    }
                    // A write under the hook's pattern does not run the paused hook.
                    stored(&c.send("PUT", &format!("/act/{base}/c1"), &a_json, Some(br#"{"k":"v"}"#))?)?;
                    status(&c.send("GET", &hits, &a_only, None)?, 404)?;
                    // Alice redeploying the hook's code resumes it; the hook is already on the route.
                    deploy_replaced(&c.send("POST", &deploy_hook, &ha, Some(hook))?)?;
                    let hk = c.send("GET", &hook_meta, &a_only, None)?;
                    status(&hk, 200)?;
                    if hk.body.contains("paused") {
                        return Err(format!("a code act by the new owner must clear paused: {}", truncate(&hk.body)));
                    }
                    stored(&c.send("PUT", &format!("/act/{base}/c2"), &a_json, Some(br#"{"k":"v"}"#))?)?;
                    let ran = c.send("GET", &hits, &a_only, None)?;
                    status(&ran, 200)?;
                    contains(&ran.body, "ran")
                });
            }
        }
    }

    // identity.groups() (ADR-0027 addendum): the ambient identity capability also
    // exposes the caller's group memberships, advertised as `caller-groups`. The
    // probe is authored inline as a JS source verb, so it additionally needs a JS
    // tier and a token carrying a `groups` claim; skips cleanly otherwise.
    let groups_tok = std::env::var("RESTACT_TOKEN_GROUPS").ok().filter(|s| !s.is_empty());
    match groups_tok {
        Some(g) if has_js => {
            let gh = format!("Bearer {g}");
            r.run("IDENT/GROUPS", Level::Optional("caller-groups"), |c| {
                let js: &[u8] = br#"function invoke(i){ return caller.groups().join(","); }"#;
                let h = [("authorization", ah.as_str()), ("content-type", "text/javascript")];
                deploy_replaced(&c.send(
                    "POST",
                    "/act/modules?verb=gid:groups&exec=public&kind=action&lang=text/javascript&wall_ms=30000",
                    &h,
                    Some(js),
                )?)?;
                let resp = c.send("POST", "/act/gid:groups", &[("authorization", gh.as_str())], Some(b"x"))?;
                status(&resp, 200).and_then(|_| contains(&resp.body, "builders"))
            });
        }
        _ => r.skip("IDENT/GROUPS", "needs a JS source tier + RESTACT_TOKEN_GROUPS"),
    }

    // identity.invoker() (ADR-0084, feature `identity-invoker`): the frame
    // originator of an authority-switched invocation, deny-by-default behind
    // the deploy-time `?invoker=1` grant. The load-bearing contrast: under a
    // `runs_as=owner` switch, subject() reports the switched authority while
    // invoker() reports the REAL caller who triggered it — proving invoker is
    // NOT just another name for subject(), and that the grant is real (an
    // otherwise-identical ungranted verb reads none for the same caller).
    if !has_js {
        r.skip("IDENT/INVOKER", "needs a JS source tier");
    } else if gate(r, "IDENT/INVOKER", "runs-as-owner") {
        r.run("IDENT/INVOKER", Level::Optional("identity-invoker"), |c| {
            let ha = [("authorization", ah.as_str()), ("content-type", "text/javascript")];
            let probe = br#"function invoke(i){ return JSON.stringify({subj: caller.subject()||null, inv: caller.invoker()||null}); }"#;
            deploy_replaced(
                &c.send(
                    "POST",
                    "/act/modules?verb=inv:who&exec=public&kind=action&runs_as=owner&invoker=1&lang=text/javascript&wall_ms=30000",
                    &ha,
                    Some(probe),
                )?,
            )?;
            // bob triggers alice's setuid+granted verb: the frame runs AS
            // alice (subject), but invoker names the REAL trigger, bob.
            let resp = c.send("POST", "/act/inv:who", &[("authorization", bh.as_str())], Some(b"x"))?;
            status(&resp, 200)?;
            let got = invoker_probe_reading(real, &resp.body, "alice", Some("bob"))?;
            // Controls: alice's own call reads the same subject, and an unswitched alice-owned verb read
            // by bob gives the identifier the invoker must equal.
            let own = c.send("POST", "/act/inv:who", &[("authorization", ah.as_str())], Some(b"x"))?;
            status(&own, 200)?;
            if invoker_probe_reading(real, &own.body, "alice", None)?.0 != got.0 {
                return Err(format!("the switched subject must read what alice reads: {} vs {}", truncate(&own.body), truncate(&resp.body)));
            }
            deploy_replaced(
                &c.send(
                    "POST",
                    "/act/modules?verb=inv:plain&exec=public&kind=action&lang=text/javascript&wall_ms=30000",
                    &ha,
                    Some(probe),
                )?,
            )?;
            let plain = c.send("POST", "/act/inv:plain", &[("authorization", bh.as_str())], Some(b"x"))?;
            status(&plain, 200)?;
            if invoker_probe_reading(real, &plain.body, "bob", None)?.0 != got.1 {
                return Err(format!("the invoker must read what bob reads of alice's verbs: {} vs {}", truncate(&plain.body), truncate(&resp.body)));
            }
            // The descriptor advertises the grant BEFORE a caller invokes.
            let d = c.send("GET", "/.well-known/restact", &[], None)?;
            status(&d, 200)?;
            let v: serde_json::Value =
                serde_json::from_str(&d.body).map_err(|e| format!("discovery JSON: {e}"))?;
            let entry = v["verbs"]
                .as_array()
                .and_then(|a| a.iter().find(|e| e["route"] == "inv:who"))
                .ok_or("inv:who missing from discovery")?;
            if entry["verb"]["invoker"] != true {
                return Err(format!("descriptor must advertise invoker:true: {entry}"));
            }
            // Deny-by-default control: the SAME script, setuid but WITHOUT the
            // grant, must read none for the SAME real caller — proving the
            // null above is the grant working, not a broken accessor.
            deploy_replaced(
                &c.send(
                    "POST",
                    "/act/modules?verb=inv:whoUngranted&exec=public&kind=action&runs_as=owner&lang=text/javascript&wall_ms=30000",
                    &ha,
                    Some(probe),
                )?,
            )?;
            let resp2 = c.send(
                "POST",
                "/act/inv:whoUngranted",
                &[("authorization", bh.as_str())],
                Some(b"x"),
            )?;
            status(&resp2, 200)?;
            let v: serde_json::Value = serde_json::from_str(&resp2.body).map_err(|e| format!("probe JSON: {e}: {}", truncate(&resp2.body)))?;
            reading_of(real, v["subj"].as_str().unwrap_or(""), "alice")?;
            if !v["inv"].is_null() {
                return Err(format!("without the grant the invoker must read none: {}", truncate(&resp2.body)));
            }
            Ok(())
        });
    }

    // The same contract from a Python guest (restact#264): `caller.invoker()` is the real
    // caller under a `runs_as=owner` switch and `None` without the deploy-time grant.
    if !has_py {
        r.skip("IDENT/INVOKER-PY", "text/x-python not advertised");
    } else if gate(r, "IDENT/INVOKER-PY", "runs-as-owner") {
        r.run("IDENT/INVOKER-PY", Level::Optional("identity-invoker"), |c| {
            let ha = [("authorization", ah.as_str()), ("content-type", "text/x-python")];
            let probe = b"def invoke(i):\n    return {\"subj\": caller.subject(), \"inv\": caller.invoker()}\n";
            deploy_replaced(
                &c.send(
                    "POST",
                    "/act/modules?verb=invpy:who&exec=public&kind=action&runs_as=owner&invoker=1&lang=text/x-python&wall_ms=30000",
                    &ha,
                    Some(probe),
                )?,
            )?;
            let resp = c.send("POST", "/act/invpy:who", &[("authorization", bh.as_str())], Some(b"x"))?;
            status(&resp, 200)?;
            let got = invoker_probe_reading(real, &resp.body, "alice", Some("bob"))?;
            let own = c.send("POST", "/act/invpy:who", &[("authorization", ah.as_str())], Some(b"x"))?;
            status(&own, 200)?;
            if invoker_probe_reading(real, &own.body, "alice", None)?.0 != got.0 {
                return Err(format!("the switched subject must read what alice reads: {} vs {}", truncate(&own.body), truncate(&resp.body)));
            }
            deploy_replaced(
                &c.send(
                    "POST",
                    "/act/modules?verb=invpy:plain&exec=public&kind=action&lang=text/x-python&wall_ms=30000",
                    &ha,
                    Some(probe),
                )?,
            )?;
            let plain = c.send("POST", "/act/invpy:plain", &[("authorization", bh.as_str())], Some(b"x"))?;
            status(&plain, 200)?;
            if invoker_probe_reading(real, &plain.body, "bob", None)?.0 != got.1 {
                return Err(format!("the invoker must read what bob reads of alice's verbs: {} vs {}", truncate(&plain.body), truncate(&resp.body)));
            }
            // Deny-by-default control: the same script without the grant reads None.
            deploy_replaced(
                &c.send(
                    "POST",
                    "/act/modules?verb=invpy:whoUngranted&exec=public&kind=action&runs_as=owner&lang=text/x-python&wall_ms=30000",
                    &ha,
                    Some(probe),
                )?,
            )?;
            let resp2 = c.send("POST", "/act/invpy:whoUngranted", &[("authorization", bh.as_str())], Some(b"x"))?;
            status(&resp2, 200)?;
            let v: serde_json::Value = serde_json::from_str(&resp2.body).map_err(|e| format!("probe JSON: {e}: {}", truncate(&resp2.body)))?;
            reading_of(real, v["subj"].as_str().unwrap_or(""), "alice")?;
            if !v["inv"].is_null() {
                return Err(format!("without the grant the invoker must read none: {}", truncate(&resp2.body)));
            }
            Ok(())
        });
    }

    sub_read_gate_checks(r, &ah, &bh, has_js);
    ondelete_stream_gate_checks(r, &ah, &bh);
    deleg_grant_checks(r, &ah, &bh, latency_secs);
    deleg_edge_checks(r, &ah, &bh, latency_secs, has_js);
    deleg_more_checks(r, &ah, &bh, latency_secs, has_js);
    secrets_birth_checks(r, &ah, &bh);
    secrets_lists_checks(r, &ah, has_js);
    secrets_seal_checks(r, &ah, &bh, has_js);
    deleg_seal_checks(r, &ah, &bh, has_js);
    deleg_provenance_checks(r, &ah, &bh, has_js);
    deleg_actor_checks(r, &ah, &bh, has_js);
    deleg_mcp_checks(r, &ah, &bh, latency_secs, has_js);
    pairwise_identity_checks(r, &ah, &bh, has_js, has_py);
    deleg_actor_py_checks(r, &ah, &bh, has_py);
}

// ---- ADR-0110: verb subscriptions are read-gated ---------------------------
//
// Gated on `verb-subscriptions` (NOT on the new token): a server that
// advertises `verb-subscriptions` MUST implement the gate (draft §Verb
// subscriptions), so these cases are what catch a server that advertises the
// base token without the gate -- gating them on the new token would let exactly
// that server skip them all. `DISC/VERB-SUB-READ-GATE` pins the companion token.

const SUB_GATE_COUNTER_SRC: &[u8] =
    br#"function invoke(i){ var n = Number(obj.get("n")||"0")+1; obj.set("n", String(n)); return String(n); }"#;

fn deploy_js_as(c: &Client, auth: &str, verb: &str, src: &[u8]) -> Result<(), String> {
    let h = [("authorization", auth), ("content-type", "text/javascript")];
    deployed(
        verb,
        &c.send(
            "POST",
            &format!("/act/modules?verb={verb}&kind=action&lang=text/javascript&wall_ms=30000"),
            &h,
            Some(src),
        )?,
    )
}

fn put_obj_as(c: &Client, auth: &str, path: &str, body: &str) -> Result<(), String> {
    let h = [("authorization", auth), ("content-type", "application/json")];
    stored(&c.send("PUT", &format!("/act/{path}"), &h, Some(body.as_bytes()))?)
}

/// Subscribe as `auth`; whatever the server registered is left to `reap`, refusal expected or not.
fn subscribe_as(
    c: &Client,
    reap: &Reap,
    auth: &str,
    topic: &str,
    target: &str,
    event: Option<&str>,
) -> Result<Resp, String> {
    let h = [("authorization", auth), ("content-type", "application/json")];
    let body = match event {
        Some(e) => format!(r#"{{"topic":"{topic}","target":"{target}","event":"{e}"}}"#),
        None => format!(r#"{{"topic":"{topic}","target":"{target}"}}"#),
    };
    let resp = c.send("POST", "/act/subscriptions", &h, Some(body.as_bytes()))?;
    reap.add_registration(auth, "subscriptions", &resp);
    Ok(resp)
}

/// `(inputSchema, outputSchema)` of a route's discovery entry; the entry's `verb` must be an object.
fn schema_decl(c: &Client, route: &str) -> Result<(Option<serde_json::Value>, Option<serde_json::Value>), String> {
    let d = c.send("GET", "/.well-known/restact", &[], None)?;
    let v: serde_json::Value = serde_json::from_str(&d.body).map_err(|e| e.to_string())?;
    let e = v
        .get("verbs")
        .and_then(|x| x.as_array())
        .and_then(|a| a.iter().find(|e| e.get("route").and_then(|r| r.as_str()) == Some(route)))
        .ok_or_else(|| format!("{route} is missing from discovery"))?;
    let verb = e
        .get("verb")
        .filter(|x| x.is_object())
        .ok_or_else(|| format!("{route}: discovery entry has no verb object"))?;
    Ok((verb.get("inputSchema").cloned(), verb.get("outputSchema").cloned()))
}

/// The discovery ownership marker (feature `verb-owned-by-caller`): every entry carries a boolean beside
/// `route` and `verb`, the caller's own deployment reads `true`, and the anonymous principal reads `false`.
/// The runner holds one token, so the two-principal and shadow cases are the host's own tests.
fn owned_by_caller_checks(r: &mut Runner, anonymous: bool) {
    const TOKEN: &str = "verb-owned-by-caller";
    let private_default = r.features.contains("verb-private-default");
    let entries = |c: &Client, anon: bool| -> Result<Vec<serde_json::Value>, String> {
        let cl = if anon { c.anonymous() } else { c.fresh() };
        let d = cl.send("GET", "/.well-known/restact", &[], None)?;
        status(&d, 200)?;
        let v: serde_json::Value = serde_json::from_str(&d.body).map_err(|e| format!("discovery JSON: {e}"))?;
        Ok(v["verbs"].as_array().ok_or("discovery has no verbs array")?.clone())
    };
    if gate(r, "OPT/VERB-OWNED-01", TOKEN) {
        r.run("OPT/VERB-OWNED-01", Level::Optional(TOKEN), |c| {
            for anon in [false, true] {
                let list = entries(c, anon)?;
                if list.is_empty() {
                    if anon {
                        // A conformant host may list nothing to the anonymous caller.
                        continue;
                    }
                    return Err("discovery lists no verbs, so the member cannot be checked".into());
                }
                for e in &list {
                    if !e["ownedByCaller"].is_boolean() {
                        return Err(format!(
                            "entry {} carries no boolean ownedByCaller: {}",
                            e["route"],
                            truncate(&e.to_string())
                        ));
                    }
                    if e["verb"].get("ownedByCaller").is_some() {
                        return Err(format!(
                            "{}: the marker belongs to the entry, not the verb descriptor",
                            e["route"]
                        ));
                    }
                }
                if anon && list.iter().any(|e| e["ownedByCaller"] != false) {
                    return Err("the anonymous principal must read false on every entry".into());
                }
            }
            Ok(())
        });
    }
    if gate(r, "OPT/VERB-OWNED-02", TOKEN) {
        r.run_cond("OPT/VERB-OWNED-02", |c| {
            if anonymous {
                return Ok(Some("no RESTACT_CONFORMANCE_TOKEN: the runner has no principal to own a verb".into()));
            }
            let demo = fixture("RESTACT_FIX_DEMO")?;
            let q = if private_default { "&exec=public" } else { "" };
            let ct = [("content-type", "application/wasm")];
            deploy_replaced(&c.send(
                "POST",
                &format!("/act/modules?verb=confowned:v&kind=action{q}"),
                &ct,
                Some(&demo),
            )?)?;
            let mine = entries(c, false)?;
            let e = mine
                .iter()
                .find(|e| e["route"] == "confowned:v")
                .ok_or("the caller's own verb is missing from its listing")?;
            if e["ownedByCaller"] != true {
                return Err(format!("the deployer must read true on its own verb, got {}", e["ownedByCaller"]));
            }
            let anon = entries(c, true)?;
            let e = anon
                .iter()
                .find(|e| e["route"] == "confowned:v")
                .ok_or("an exec=public verb must be listed to the anonymous caller")?;
            if e["ownedByCaller"] != false {
                return Err(format!(
                    "the anonymous caller must read false on a verb it did not deploy, got {}",
                    e["ownedByCaller"]
                ));
            }
            Ok(None)
        });
    }
    if gate(r, "OPT/VERB-OWNED-03", TOKEN) && gate(r, "OPT/VERB-OWNED-03", "openapi-document") {
        r.run("OPT/VERB-OWNED-03", Level::Optional(TOKEN), |c| {
            let d = c.send("GET", "/.well-known/restact", &[], None)?;
            let v: serde_json::Value = serde_json::from_str(&d.body).map_err(|e| e.to_string())?;
            let loc = v["service"]["openapi"].as_str().ok_or("service.openapi missing from discovery")?;
            let resp = c.send_ref("GET", loc, "/.well-known/restact", &[], None)?;
            status(&resp, 200)?;
            if !resp.body.contains("x-restact-verb") {
                return Err(
                    "the OpenAPI document carries no verb descriptors, so the check would pass vacuously".into()
                );
            }
            if resp.body.contains("ownedByCaller") {
                return Err("the OpenAPI document must not carry ownedByCaller".into());
            }
            Ok(())
        });
    }
}

/// The ownership marker of `route` in the discovery document read with `auth` (a full `Bearer` value).
fn owned_bit(c: &Client, auth: &str, route: &str) -> Result<Option<bool>, String> {
    let d = c.send("GET", "/.well-known/restact", &[("authorization", auth)], None)?;
    status(&d, 200)?;
    let v: serde_json::Value = serde_json::from_str(&d.body).map_err(|e| format!("discovery JSON: {e}"))?;
    Ok(v["verbs"]
        .as_array()
        .and_then(|a| a.iter().find(|e| e["route"] == route))
        .and_then(|e| e["ownedByCaller"].as_bool()))
}

/// Whether discovery lists exactly this route (not a prefix of another).
fn route_listed(c: &Client, route: &str) -> Result<bool, String> {
    let d = c.send("GET", "/.well-known/restact", &[], None)?;
    let v: serde_json::Value = serde_json::from_str(&d.body).map_err(|e| e.to_string())?;
    Ok(v.get("verbs")
        .and_then(|x| x.as_array())
        .is_some_and(|a| a.iter().any(|e| e.get("route").and_then(|r| r.as_str()) == Some(route))))
}

/// One data property that `public` cannot read, and the same one opened.
const KEPT_CLOSED: &[u8] = br#"{"dataProperties":[{"name":"note","acl":{"read":["owner"],"write":["owner"]}}]}"#;
const KEPT_OPENED: &[u8] =
    br#"{"dataProperties":[{"name":"note","scope":"instance","acl":{"read":["public"],"write":["owner"]}}]}"#;

/// A `409` problem carrying `code`.
fn refused_as(r: &Resp, code: &str) -> Result<(), String> {
    status(r, 409)?;
    match problem_code(r) == code {
        true => Ok(()),
        false => Err(format!("restact_code must be {code}: {}", truncate(&r.body))),
    }
}

fn problem_code(r: &Resp) -> String {
    serde_json::from_str::<serde_json::Value>(&r.body)
        .ok()
        .and_then(|v| v["restact_code"].as_str().map(String::from))
        .unwrap_or_default()
}

/// Poll `GET /act/<path>` as `auth` until its body contains `needle` (5 s).
fn poll_body(c: &Client, auth: &str, path: &str, needle: &str, secs: u64) -> Result<bool, String> {
    for _ in 0..(secs * 10) {
        let g = c.send("GET", &format!("/act/{path}"), &[("authorization", auth)], None)?;
        if g.body.contains(needle) {
            return Ok(true);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Ok(false)
}

fn sub_read_gate_checks(r: &mut Runner, ah: &str, bh: &str, has_js: bool) {
    const GRANT: &str = r#""$policy":{"read":["owner","sub:bob"]}"#;
    let groups_tok = std::env::var("RESTACT_TOKEN_GROUPS").ok().filter(|s| !s.is_empty());
    if !has_js {
        let why = "needs a JS source tier to author the target";
        for id in [
            "AUTHZ/SUBREG-HIDDEN",
            "AUTHZ/SUBREG-ATTENUATED",
            "AUTHZ/SUBDELIVER-REVOKE",
            "AUTHZ/SUBDELIVER-DELETE",
            "AUTHZ/SUBREG-RUNAS",
        ] {
            r.skip(id, why);
        }
        return;
    }
    let opt = Level::Optional("verb-subscriptions");

    // Registration: an unreadable topic and an absent one are refused alike, 404.
    r.run("AUTHZ/SUBREG-HIDDEN", opt, |c| {
        let reap = Reap::new();
        let res = (|| -> Result<(), String> {
            put_obj_as(c, ah, "confrg/secret", r#"{"s":"v","$policy":{"read":["owner"]}}"#)?;
            deploy_js_as(c, bh, "confrgb:mark", SUB_GATE_COUNTER_SRC)?;
            deploy_js_as(c, ah, "confrga:mark", SUB_GATE_COUNTER_SRC)?;
            let hidden = subscribe_as(c, &reap, bh, "confrg/secret", "confrgb:mark", None)?;
            status(&hidden, 404)?;
            let absent = subscribe_as(c, &reap, bh, "confrg/absent", "confrgb:mark", None)?;
            status(&absent, 404)?;
            if problem_code(&hidden) != "not-found" || problem_code(&hidden) != problem_code(&absent) {
                return Err(format!(
                    "unreadable and absent must share restact_code `not-found`: {} vs {}",
                    problem_code(&hidden),
                    problem_code(&absent)
                ));
            }
            // Control: the owner registers on her own topic.
            status(&subscribe_as(c, &reap, ah, "confrg/secret", "confrga:mark", None)?, 201)
        })();
        reap.reap(c);
        res
    });

    // Registration: a public `runs_as=owner` relay owned by alice does NOT lend
    // alice's read to the registrant (the draft's MUST NOT) -> still 404.
    // Gated on `runs-as-owner`, and meaningful only with the read gate (it is
    // advertised by every host that advertises verb-subscriptions after PR D).
    r.run("AUTHZ/SUBREG-RUNAS", Level::Optional("runs-as-owner"), |c| {
        let reap = Reap::new();
        let res = (|| -> Result<(), String> {
            put_obj_as(c, ah, "confrg/ra", r#"{"s":"v","$policy":{"read":["owner"]}}"#)?;
            let h = [("authorization", ah), ("content-type", "text/javascript")];
            deploy_replaced(
                &c.send(
                    "POST",
                    "/act/modules?verb=confrga:fwd&kind=action&runs_as=owner&exec=public&lang=text/javascript&wall_ms=30000",
                    &h,
                    Some(SUB_GATE_COUNTER_SRC),
                )?,
            )?;
            let resp = subscribe_as(c, &reap, bh, "confrg/ra", "confrga:fwd", None)?;
            status(&resp, 404)
        })();
        reap.reap(c);
        res
    });

    // Registration: readable only through a group matcher -> honest 403.
    match groups_tok {
        Some(g) => {
            let gh = format!("Bearer {g}");
            r.run("AUTHZ/SUBREG-ATTENUATED", opt, |c| {
                let reap = Reap::new();
                let res = (|| -> Result<(), String> {
                    put_obj_as(c, ah, "confrg/grp", r#"{"s":"v","$policy":{"read":["owner","group:builders"]}}"#)?;
                    deploy_js_as(c, &gh, "confrgg:mark", SUB_GATE_COUNTER_SRC)?;
                    // Control: the group token reads it.
                    status(&c.send("GET", "/act/confrg/grp", &[("authorization", gh.as_str())], None)?, 200)?;
                    let resp = subscribe_as(c, &reap, &gh, "confrg/grp", "confrgg:mark", None)?;
                    status(&resp, 403)?;
                    if problem_code(&resp) != "forbidden" {
                        return Err(format!("expected restact_code forbidden: {}", resp.body));
                    }
                    Ok(())
                })();
                reap.reap(c);
                res
            });
        }
        None => r.skip("AUTHZ/SUBREG-ATTENUATED", "needs RESTACT_TOKEN_GROUPS"),
    }

    // Delivery: granted -> fires; revoked -> a probe write does not; re-granted
    // -> fires again (the positive controls make the negative mean something).
    // The revocation PUT is itself the probe event: the gate reads state AFTER
    // the write.
    r.run("AUTHZ/SUBDELIVER-REVOKE", opt, |c| {
        // An earlier run's counter, and its subscription if one survived, would already answer.
        let uid = run_uid();
        let (topic, base) = (format!("confrg/rv-{uid}"), format!("confrgr-{uid}"));
        let target = format!("{base}:bump");
        let reap = Reap::new();
        let res = (|| -> Result<(), String> {
            let put = |v: &str, grant: bool| {
                let body = if grant {
                    format!(r#"{{"v":"{v}",{GRANT}}}"#)
                } else {
                    format!(r#"{{"v":"{v}","$policy":{{"read":["owner"]}}}}"#)
                };
                put_obj_as(c, ah, &topic, &body)
            };
            put("0", true)?;
            deploy_js_as(c, bh, &target, SUB_GATE_COUNTER_SRC)?;
            status(&subscribe_as(c, &reap, bh, &topic, &target, None)?, 201)?;
            put("1", true)?;
            if !poll_body(c, bh, &base, "\"n\":\"1\"", 15)? {
                return Err("positive control: a granted write did not fire within 15s".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(1200)); // beyond the default gap
            put("2", false)?; // revoke; this write is the probe event
                              // A firing under process isolation spawns a worker (~1s+ cold), so give a
                              // would-be delivery of the revocation probe time to land before asserting
                              // it never does.
            std::thread::sleep(std::time::Duration::from_millis(1200));
            if poll_body(c, bh, &base, "\"n\":\"2\"", 6)? {
                return Err("a delivery fired after read was revoked".into());
            }
            put("3", true)?; // re-grant
            if !poll_body(c, bh, &base, "\"n\":\"2\"", 15)? {
                return Err("deliveries did not resume after the re-grant".into());
            }
            Ok(())
        })();
        reap.reap(c);
        res
    });

    // Deletion is gated on the authorization the object had BEFORE removal.
    r.run("AUTHZ/SUBDELIVER-DELETE", opt, |c| {
        // An earlier run's recorder already holds `saw`.
        let uid = run_uid();
        let (d1, d2) = (format!("confrg/d1-{uid}"), format!("confrg/d2-{uid}"));
        let (rec1, rec2) = (format!("confrgd1-{uid}"), format!("confrgd2-{uid}"));
        let (on1, on2) = (format!("{rec1}:rec"), format!("{rec2}:rec"));
        let reap = Reap::new();
        let res = (|| -> Result<(), String> {
            for t in [&d1, &d2] {
                put_obj_as(c, ah, t, &format!(r#"{{"v":"0",{GRANT}}}"#))?;
            }
            // One recorder per topic, each bound to its OWN object, so two concurrent
            // firings (process isolation) can never lose one another's write.
            let rec = br#"function invoke(i){ obj.set("saw", "yes"); return "ok"; }"#;
            deploy_js_as(c, bh, &on1, rec)?;
            deploy_js_as(c, bh, &on2, rec)?;
            status(&subscribe_as(c, &reap, bh, &d1, &on1, Some("onDelete"))?, 201)?;
            status(&subscribe_as(c, &reap, bh, &d2, &on2, Some("onDelete"))?, 201)?;
            // d2 is revoked BEFORE it is deleted; d1 stays readable.
            put_obj_as(c, ah, &d2, r#"{"v":"1","$policy":{"read":["owner"]}}"#)?;
            for t in [&d1, &d2] {
                status(&c.send("DELETE", &format!("/act/{t}"), &[("authorization", ah)], None)?, 204)?;
            }
            if !poll_body(c, bh, &rec1, "\"saw\":\"yes\"", 15)? {
                return Err("a reader at delete time did not receive onDelete".into());
            }
            // Let a would-be delivery for d2 land (worker spawn under process isolation).
            std::thread::sleep(std::time::Duration::from_millis(4000));
            let g = c.send("GET", &format!("/act/{rec2}"), &[("authorization", bh)], None)?;
            if g.body.contains("\"saw\":\"yes\"") {
                return Err("onDelete reached a principal revoked before the delete".into());
            }
            Ok(())
        })();
        reap.reap(c);
        res
    });
}

/// ADR-0159: an `onDelete` on a client's event stream is gated on who could read the object BEFORE it was
/// deleted. The stream opens first, so the event can only arrive live: the owner and a non-owner who can
/// still read are delivered; a principal whose read was revoked before the delete is not. A negative arm
/// ends on a sentinel the server publishes after the delete, so it proves the stream was live and drained
/// past the delete instead of timing out on silence.
fn ondelete_stream_gate_checks(r: &mut Runner, ah: &str, bh: &str) {
    let opt = Level::Optional("event-subscriptions");
    const READ_BOB: &str = r#""$policy":{"read":["owner","sub:bob"]}"#;
    const OWNER_ONLY: &str = r#""$policy":{"read":["owner"]}"#;
    // Open `stream_path` as `who`, run `act` once it is open (its failure fails the check), and read
    // until `stop` holds or the deadline passes.
    fn stream_run(
        c: &Client,
        who: &str,
        stream_path: &str,
        act: impl FnOnce() -> Result<(), String>,
        stop: impl Fn(&[client::SseFrame]) -> bool,
    ) -> Result<Vec<client::SseFrame>, String> {
        let failed = std::cell::RefCell::new(None);
        let frames = c.sse_frames(
            stream_path,
            &[("authorization", who)],
            Duration::from_secs(8),
            || {
                if let Err(e) = act() {
                    *failed.borrow_mut() = Some(e);
                }
            },
            stop,
        )?;
        match failed.into_inner() {
            Some(e) => Err(format!("the step run while the stream was open failed: {e}")),
            None => Ok(frames),
        }
    }
    let del =
        |c: &Client, p: &str| status(&c.send("DELETE", &format!("/act/{p}"), &[("authorization", ah)], None)?, 204);
    // Delete `p` and require the owner's stream to carry its onDelete.
    let delivered = |c: &Client, who: &str, stream: &str, p: &str, who_label: &str| -> Result<(), String> {
        let frames = stream_run(c, who, stream, || del(c, p), |fs| evt_has(fs, "onDelete"))?;
        if evt_has(&frames, "onDelete") {
            Ok(())
        } else {
            Err(format!(
                "{who_label}'s stream on {stream} did not receive the onDelete of {p}, a deletion she may read"
            ))
        }
    };
    if gate(r, "OPT/EVENT-ONDELETE-TOPIC-GATE", "event-subscriptions")
        && gate(r, "OPT/EVENT-ONDELETE-TOPIC-GATE", "object-policy")
    {
        r.run("OPT/EVENT-ONDELETE-TOPIC-GATE", opt, |c| {
            put_obj_as(c, ah, "confod/t1", &format!(r#"{{"v":"0",{OWNER_ONLY}}}"#))?;
            delivered(c, ah, "/act/confod/t1", "confod/t1", "the owner")?;
            // A non-owner who may read the object when it is deleted receives the event too.
            put_obj_as(c, ah, "confod/t2", &format!(r#"{{"v":"0",{READ_BOB}}}"#))?;
            delivered(c, bh, "/act/confod/t2", "confod/t2", "a non-owner reader")?;
            // Negative: bob may read t3 when his stream opens, then loses the read BEFORE the delete (the set
            // is captured at the delete, not at his subscription). Bob then creates the freed path himself:
            // his onCreate (the only one whose subject is bob) follows the delete on the bus, so seeing it
            // proves the stream was live and drained past the delete.
            put_obj_as(c, ah, "confod/t3", &format!(r#"{{"v":"0",{READ_BOB}}}"#))?;
            let revoke_delete_recreate = || {
                put_obj_as(c, ah, "confod/t3", &format!(r#"{{"v":"1",{OWNER_ONLY}}}"#))?;
                del(c, "confod/t3")?;
                put_obj_as(c, bh, "confod/t3", r#"{"v":"2"}"#)
            };
            let recreated = |fs: &[client::SseFrame]| evt_has_marked(fs, "onCreate", r#""subject":"bob""#);
            let frames = stream_run(c, bh, "/act/confod/t3", revoke_delete_recreate, recreated)?;
            if !recreated(&frames) {
                return Err("bob's own onCreate of the freed path never reached the stream, so the delete was not shown to have drained".into());
            }
            if evt_has(&frames, "onDelete") {
                return Err("an onDelete reached a stream whose principal lost read before the delete".into());
            }
            // Leave the path free for a rerun against the same server.
            let _ = c.send("DELETE", "/act/confod/t3", &[("authorization", bh)], None);
            Ok(())
        });
    }
    if gate(r, "OPT/EVENT-ONDELETE-SUBTREE-GATE", "event-subscriptions")
        && gate(r, "OPT/EVENT-ONDELETE-SUBTREE-GATE", "targeted-invalidation")
        && gate(r, "OPT/EVENT-ONDELETE-SUBTREE-GATE", "object-policy")
    {
        r.run("OPT/EVENT-ONDELETE-SUBTREE-GATE", opt, |c| {
            // The subtree anchor is an object both may read; the streams open on it.
            put_obj_as(c, ah, "confod/s", &format!(r#"{{"v":"0",{READ_BOB}}}"#))?;
            let sub = "/act/confod/s?scope=subtree";
            // The owner's subtree stream receives the delete of an owner-only object under it.
            put_obj_as(c, ah, "confod/s/2", &format!(r#"{{"v":"0",{OWNER_ONLY}}}"#))?;
            delivered(c, ah, sub, "confod/s/2", "the owner")?;
            // A non-owner who may read the object under the anchor receives its delete too.
            put_obj_as(c, ah, "confod/s/3", &format!(r#"{{"v":"0",{READ_BOB}}}"#))?;
            delivered(c, bh, sub, "confod/s/3", "a non-owner reader")?;
            // Negative: bob reads s/1 when his stream opens, loses it, and s/1 is deleted. A fresh object he
            // can read, created after the delete, is the sentinel; its onCreate can only arrive live.
            put_obj_as(c, ah, "confod/s/1", &format!(r#"{{"v":"0",{READ_BOB}}}"#))?;
            let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
            let sentinel = format!("confod/s/z{nonce}");
            let revoke_delete_sentinel = || {
                put_obj_as(c, ah, "confod/s/1", &format!(r#"{{"v":"1",{OWNER_ONLY}}}"#))?;
                del(c, "confod/s/1")?;
                put_obj_as(c, ah, &sentinel, &format!(r#"{{"v":"0",{READ_BOB}}}"#))
            };
            let seen = |fs: &[client::SseFrame]| evt_has_marked(fs, "onCreate", &sentinel);
            let frames = stream_run(c, bh, sub, revoke_delete_sentinel, seen)?;
            if !seen(&frames) {
                return Err("the sentinel object's onCreate never reached bob's subtree stream, so the delete was not shown to have drained".into());
            }
            if evt_has(&frames, "onDelete") {
                return Err("an onDelete reached bob's subtree stream after his read of the object was revoked".into());
            }
            Ok(())
        });
    }
}

// ---- ADR-0109 D1/D2: delegation grants API -------------------------------
//
// Every case is `Level::Optional("delegated-tokens")`: a host that does not advertise it
// SKIPs them, and advertising it turns them on. They run on both executor backends via
// `./scripts/conformance-test.sh`. Principals: alice = the subject, bob = a
// principal actor, gina (`RESTACT_TOKEN_GROUPS`) = the stranger. Subjects are
// the harness's own mint names (`alice`, `bob`, `gina`).

/// `serviceConfig.delegation.revocationLatencySeconds` (D12), default 0.
fn revocation_latency_secs(disc: &Resp) -> u64 {
    serde_json::from_str::<serde_json::Value>(&disc.body)
        .ok()
        .and_then(|v| v["service"]["delegation"]["revocationLatencySeconds"].as_u64())
        .unwrap_or(0)
}

/// The longest `Retry-After` slept for a throttled grant; the reference host's window is a minute.
const GRANT_WAIT_CAP: u64 = 75;
const GRANT_RETRIES: u32 = 3;

/// A request on the grant routes. Creating or changing a grant is retried on `429`, since the runner does both often
/// as one subject. Nothing else is: checks on other routes assert a `429` of their own.
fn grants_req(c: &Client, method: &str, path: &str, auth: Option<&str>, body: Option<&str>) -> Result<Resp, String> {
    let limited = match method {
        "POST" => path == "/act/tokens/grants",
        "PATCH" => path.starts_with("/act/tokens/grants/"),
        _ => false,
    };
    let mut h: Vec<(&str, &str)> = Vec::new();
    if let Some(a) = auth {
        h.push(("authorization", a));
    }
    if body.is_some() {
        h.push(("content-type", "application/json"));
    }
    let mut waits = 0;
    loop {
        let r = c.anonymous().send(method, path, &h, body.map(str::as_bytes))?;
        if !limited || r.status != 429 || waits == GRANT_RETRIES {
            return Ok(r);
        }
        let after = r.header_values("retry-after").first().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(1);
        if after > GRANT_WAIT_CAP {
            return Ok(r);
        }
        eprintln!("note: a grant was throttled; retrying in {after} s");
        std::thread::sleep(Duration::from_secs(after));
        waits += 1;
    }
}

/// D2: every response is `no-store` and carries none of `snapshot`,
/// `secret_hash`, `code_challenge`.
fn grants_wire_clean(r: &Resp) -> Result<(), String> {
    match r.cache_control.as_deref() {
        Some(cc) if cc.contains("no-store") => {}
        other => return Err(format!("missing Cache-Control: no-store (got {other:?}) on status {}", r.status)),
    }
    for banned in ["snapshot", "secret_hash", "code_challenge"] {
        if r.body.contains(banned) {
            return Err(format!("`{banned}` on the wire: {}", truncate(&r.body)));
        }
    }
    Ok(())
}

/// `status` + `grants_wire_clean` in one.
fn grants_status(r: &Resp, want: u16) -> Result<(), String> {
    status(r, want)?;
    grants_wire_clean(r)
}

fn grant_id(r: &Resp) -> Result<String, String> {
    serde_json::from_str::<serde_json::Value>(&r.body)
        .ok()
        .and_then(|v| v["id"].as_str().map(String::from))
        .ok_or_else(|| format!("no grant id in {}", truncate(&r.body)))
}

fn deleg_grant_checks(r: &mut Runner, ah: &str, bh: &str, latency_secs: u64) {
    let opt = Level::Optional("delegated-tokens");
    let wait = || std::thread::sleep(std::time::Duration::from_secs(latency_secs));
    const GRANTS: &str = "/act/tokens/grants";

    r.run("AUTHZ/DELEG-GRANT-CRUD", opt, |c| {
        let created = grants_req(c, "POST", GRANTS, Some(ah), Some(r#"{"actor":"bob","label":"conf"}"#))?;
        grants_status(&created, 201)?;
        let id = grant_id(&created)?;
        let one = format!("{GRANTS}/{id}");
        let list = grants_req(c, "GET", GRANTS, Some(ah), None)?;
        grants_status(&list, 200)?;
        contains(&list.body, &id)?;
        grants_status(&grants_req(c, "GET", &one, Some(ah), None)?, 200)?;
        let patched = grants_req(c, "PATCH", &one, Some(ah), Some(r#"{"read_only":false}"#))?;
        grants_status(&patched, 200)?;
        contains(&patched.body, "\"read_only\":false")?;
        wait();
        let del = grants_req(c, "DELETE", &one, Some(ah), None)?;
        grants_status(&del, 204)?;
        wait();
        grants_status(&grants_req(c, "GET", &one, Some(ah), None)?, 404)
    });

    match std::env::var("RESTACT_TOKEN_GROUPS").ok().filter(|s| !s.is_empty()) {
        Some(g) => {
            let gh = format!("Bearer {g}");
            r.run("AUTHZ/DELEG-GRANT-NOT-YOURS", opt, |c| {
                let reap = Reap::new();
                let res = (|| -> Result<(), String> {
                    let id = grant_id(&{
                        let cr = grants_req(c, "POST", GRANTS, Some(ah), Some(r#"{"actor":"bob"}"#))?;
                        grants_status(&cr, 201)?;
                        cr
                    })?;
                    reap.add(ah, &id);
                    let one = format!("{GRANTS}/{id}");
                    grants_status(&grants_req(c, "GET", &one, Some(&gh), None)?, 404)?;
                    grants_status(&grants_req(c, "PATCH", &one, Some(&gh), Some(r#"{"read_only":false}"#))?, 404)?;
                    grants_status(&grants_req(c, "DELETE", &one, Some(&gh), None)?, 404)?;
                    // The actor is not the subject either, and nothing above changed the grant.
                    grants_status(&grants_req(c, "GET", &one, Some(bh), None)?, 404)?;
                    let still = grants_req(c, "GET", &one, Some(ah), None)?;
                    grants_status(&still, 200)?;
                    contains(&still.body, "\"read_only\":true")
                })();
                reap.reap(c);
                res
            });
        }
        None => r.skip("AUTHZ/DELEG-GRANT-NOT-YOURS", "needs RESTACT_TOKEN_GROUPS"),
    }

    r.run("AUTHZ/DELEG-GRANT-ANON", opt, |c| {
        grants_status(&grants_req(c, "POST", GRANTS, None, Some(r#"{"actor":"bob"}"#))?, 401)?;
        grants_status(&grants_req(c, "GET", GRANTS, None, None)?, 401)
    });

    r.run("AUTHZ/DELEG-GRANT-SELF-ACTOR", opt, |c| {
        let resp = grants_req(c, "POST", GRANTS, Some(ah), Some(r#"{"actor":"alice"}"#))?;
        grants_status(&resp, 400)?;
        if problem_code(&resp) != "invalid-input" {
            return Err(format!("expected restact_code invalid-input: {}", truncate(&resp.body)));
        }
        Ok(())
    });

    // Gated on the base token AND on `delegated-prefixes` being absent: a server
    // that advertises `delegated-prefixes` accepts a list, so the refusal does not apply.
    if r.features.contains("delegated-prefixes") {
        r.skip("AUTHZ/DELEG-PREFIXES-REFUSED", "delegated-prefixes is advertised");
        return;
    }
    r.run("AUTHZ/DELEG-PREFIXES-REFUSED", opt, |c| {
        let reap = Reap::new();
        let res = (|| -> Result<(), String> {
            let before = grants_req(c, "GET", GRANTS, Some(ah), None)?;
            grants_status(&before, 200)?;
            let seed = grants_req(c, "POST", GRANTS, Some(ah), Some(r#"{"actor":"bob","label":"keep"}"#))?;
            grants_status(&seed, 201)?;
            let id = grant_id(&seed)?;
            reap.add(ah, &id);
            let one = format!("{GRANTS}/{id}");
            for prefixes in [r#"["ws/1"]"#, "[]", "null"] {
                let post = grants_req(
                    c,
                    "POST",
                    GRANTS,
                    Some(ah),
                    Some(&format!(r#"{{"actor":"bob","prefixes":{prefixes}}}"#)),
                )?;
                // A server that accepts the list has made a grant.
                if let Ok(made) = grant_id(&post) {
                    reap.add(ah, &made);
                }
                grants_status(&post, 400)?;
                if problem_code(&post) != "invalid-input" {
                    return Err(format!("POST prefixes={prefixes}: expected invalid-input: {}", truncate(&post.body)));
                }
                let patch = grants_req(
                    c,
                    "PATCH",
                    &one,
                    Some(ah),
                    Some(&format!(r#"{{"label":"changed","prefixes":{prefixes}}}"#)),
                )?;
                grants_status(&patch, 400)?;
                if problem_code(&patch) != "invalid-input" {
                    return Err(format!(
                        "PATCH prefixes={prefixes}: expected invalid-input: {}",
                        truncate(&patch.body)
                    ));
                }
            }
            wait();
            // Nothing was created and the refused PATCHes changed nothing.
            let got = grants_req(c, "GET", &one, Some(ah), None)?;
            grants_status(&got, 200)?;
            contains(&got.body, "\"label\":\"keep\"")?;
            let list = grants_req(c, "GET", GRANTS, Some(ah), None)?;
            grants_status(&list, 200)?;
            let count = |b: &str| b.matches("\"id\":").count();
            if count(&list.body) != count(&before.body) + 1 {
                return Err(format!("a refused POST created a grant: {}", truncate(&list.body)));
            }
            Ok(())
        })();
        reap.reap(c);
        res
    });
}

// ---- ADR-0109 delegated tokens: exchange, bind-on-first-use, client actors, D6 c -------
//
// Every case is `Level::Optional("delegated-tokens")` (or the
// stricter pair named at the case), so each SKIPs on a host that does not advertise;
// run with `RESTACT_CONFORMANCE_REQUIRE_FEATURES=delegated-tokens` to make "not
// advertised" a FAIL. Principals as above: alice = the subject, bob = the actor,
// gina (`RESTACT_TOKEN_GROUPS`) = the stranger / the role-bearing subject.

const EXCHANGE: &str = "/act/tokens/exchange";
const REDEEM: &str = "/act/tokens/grants/redeem";
const GT_EXCHANGE: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
const TT_GRANT: &str = "urn:restact:params:oauth:token-type:grant";
const TT_ACCESS: &str = "urn:ietf:params:oauth:token-type:access_token";
const TT_SECRET: &str = "urn:restact:params:oauth:token-type:grant-secret";
// RFC 7636 appendix B: the S256 challenge of this verifier (so no hash is needed here).
const PKCE_VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const PKCE_CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

fn form_enc(v: &str) -> String {
    v.chars()
        .map(|ch| match ch {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' | '.' | '~' => ch.to_string(),
            other => other.to_string().bytes().map(|b| format!("%{b:02X}")).collect(),
        })
        .collect()
}

fn raw_token(bearer: &str) -> &str {
    bearer.strip_prefix("Bearer ").unwrap_or(bearer)
}

/// `POST /act/tokens/exchange`, form-encoded, with NO credentials of its own.
fn exchange_raw(
    c: &Client,
    grant: &str,
    actor_tok: &str,
    actor_type: &str,
    auth: Option<&str>,
) -> Result<Resp, String> {
    let body = format!(
        "grant_type={}&subject_token={}&subject_token_type={}&actor_token={}&actor_token_type={}",
        form_enc(GT_EXCHANGE),
        form_enc(grant),
        form_enc(TT_GRANT),
        form_enc(actor_tok),
        form_enc(actor_type)
    );
    let mut h = vec![("content-type", "application/x-www-form-urlencoded")];
    if let Some(a) = auth {
        h.push(("authorization", a));
    }
    c.anonymous().send("POST", EXCHANGE, &h, Some(body.as_bytes()))
}

/// The `route` of every entry in a discovery document's `verbs[]`.
fn listed_routes(r: &Resp) -> Vec<String> {
    json_of(r)["verbs"]
        .as_array()
        .map(|a| a.iter().filter_map(|e| e["route"].as_str().map(String::from)).collect())
        .unwrap_or_default()
}

fn json_of(r: &Resp) -> serde_json::Value {
    serde_json::from_str(&r.body).unwrap_or(serde_json::Value::Null)
}

/// What this case made that outlives it, so a failing case leaves neither a live grant that binds
/// `bob` for the cases after it nor a registration that keeps firing. Holds `(auth, path)` pairs; no auth means
/// the client's own credential.
struct Reap(std::cell::RefCell<Vec<(Option<String>, String)>>);
impl Reap {
    fn new() -> Self {
        Reap(std::cell::RefCell::new(Vec::new()))
    }
    fn add(&self, owner_auth: &str, id: &str) {
        self.0.borrow_mut().push((Some(owner_auth.to_string()), format!("/act/tokens/grants/{id}")));
    }
    /// The schedule or subscription a `201` names, removed as `auth`: its own principal, not a delegated token.
    fn add_registration(&self, auth: &str, collection: &str, created: &Resp) {
        self.add_made(Some(auth), collection, created);
    }
    /// As `add_registration`, for one the client's own credential made.
    fn add_own_registration(&self, collection: &str, created: &Resp) {
        self.add_made(None, collection, created);
    }
    fn add_made(&self, auth: Option<&str>, collection: &str, created: &Resp) {
        if let Some(id) = json_of(created)["id"].as_str() {
            self.0.borrow_mut().push((auth.map(str::to_string), format!("/act/{collection}/{id}")));
        }
    }
    /// Best effort: a cleanup error must not hide the case's own failure.
    fn reap(&self, c: &Client) {
        for (auth, path) in self.0.borrow().iter() {
            let _ = match auth {
                Some(a) => grants_req(c, "DELETE", path, Some(a), None),
                None => c.send("DELETE", path, &[], None),
            };
        }
    }
}

/// Runs `check`, then removes what it registered, whether it passed or failed.
fn reaped<T>(c: &Client, check: impl FnOnce(&Reap) -> Result<T, String>) -> Result<T, String> {
    let reap = Reap::new();
    let res = check(&reap);
    reap.reap(c);
    res
}

/// alice (`subject_auth`) grants `actor` (a subject name), exchanged by `actor_auth`.
/// Returns (grant id, `Bearer <delegated token>`, exchange body).
fn grant_and_exchange(
    c: &Client,
    reap: &Reap,
    subject_auth: &str,
    actor: &str,
    actor_auth: &str,
    extra: &str,
) -> Result<(String, String, serde_json::Value), String> {
    let created = grants_req(
        c,
        "POST",
        "/act/tokens/grants",
        Some(subject_auth),
        Some(&format!(r#"{{"actor":"{actor}"{extra}}}"#)),
    )?;
    grants_status(&created, 201)?;
    let gid = grant_id(&created)?;
    reap.add(subject_auth, &gid);
    let x = exchange_raw(c, &gid, raw_token(actor_auth), TT_ACCESS, None)?;
    status(&x, 200)?;
    let v = json_of(&x);
    let tok = v["access_token"].as_str().ok_or_else(|| format!("no access_token in {}", truncate(&x.body)))?;
    Ok((gid, format!("Bearer {tok}"), v))
}

fn advertised_token_max(c: &Client) -> u64 {
    c.send("GET", "/.well-known/restact", &[], None)
        .ok()
        .and_then(|d| serde_json::from_str::<serde_json::Value>(&d.body).ok())
        .and_then(|v| v["service"]["delegation"]["tokenTtl"]["maxSeconds"].as_u64())
        .unwrap_or(900)
}

fn is_delegation_bound(r: &Resp) -> Result<(), String> {
    status(r, 403)?;
    if problem_code(r) != "delegation-bound" {
        return Err(format!("expected restact_code delegation-bound: {}", truncate(&r.body)));
    }
    Ok(())
}

/// A `403 delegation-bound` to the actor names grant `gid` in `restact_bound_by`, with the expiry its
/// subject reads. A server may bound the list, so only its non-emptiness is assumed beyond that.
fn names_binding_grant(r: &Resp, gid: &str, expires_at: u64) -> Result<(), String> {
    is_delegation_bound(r)?;
    let body = json_of(r);
    let list = body["restact_bound_by"]
        .as_array()
        .filter(|l| !l.is_empty())
        .ok_or_else(|| format!("restact_bound_by must be a non-empty array: {}", truncate(&r.body)))?;
    for e in list {
        let members = e.as_object().map(|o| o.len()).unwrap_or(0);
        if members != 2 || !e["id"].is_string() || !e["expires_at"].is_u64() {
            return Err(format!("each entry is exactly {{id, expires_at}}: {}", truncate(&e.to_string())));
        }
    }
    if !list.iter().any(|e| e["id"] == gid && e["expires_at"] == expires_at) {
        return Err(format!("no entry for grant {gid} expiring {expires_at}: {}", truncate(&r.body)));
    }
    Ok(())
}

fn deleg_edge_checks(r: &mut Runner, ah: &str, bh: &str, latency_secs: u64, has_js: bool) {
    const GRANTS: &str = "/act/tokens/grants";
    let opt = Level::Optional("delegated-tokens");
    let wait = || std::thread::sleep(std::time::Duration::from_secs(latency_secs));
    let groups = std::env::var("RESTACT_TOKEN_GROUPS").ok().filter(|s| !s.is_empty()).map(|g| format!("Bearer {g}"));
    let has_psc = r.features.contains("path-scoped-tokens");
    let has_client = r.features.contains("delegated-client-actors");

    r.run("AUTHZ/DELEG-EXCHANGE", opt, |c| {
        let reap = Reap::new();
        let res = (|| {
            put_obj_as(c, ah, "dgx/priv", r#"{"s":"v","$policy":{"read":["owner"],"write":["owner"]}}"#)?;
            let (_g, dt, v) = grant_and_exchange(c, &reap, ah, "bob", bh, "")?;
            if v["subject"] != "alice" {
                return Err(format!("the exchange's subject must be alice: {}", truncate(&v.to_string())));
            }
            if v["issued_token_type"] != TT_ACCESS {
                return Err(format!("issued_token_type: {v}"));
            }
            let h = [("authorization", dt.as_str())];
            status(&c.anonymous().send("GET", "/act/dgx/priv", &h, None)?, 200)?;
            // The actor adds nothing: bob's own bearer is refused alice's owner-only object.
            let own = c.anonymous().send("GET", "/act/dgx/priv", &[("authorization", bh)], None)?;
            if own.status == 200 {
                return Err("bob's own bearer read alice's owner-only object".into());
            }
            // The default grant is read-only (D1): a write is delegation-bound.
            let hj = [("authorization", dt.as_str()), ("content-type", "application/json")];
            is_delegation_bound(&c.anonymous().send("PUT", "/act/dgx/priv", &hj, Some(br#"{"s":"x"}"#))?)
        })();
        reap.reap(c);
        res
    });

    r.run("AUTHZ/DELEG-EXCHANGE-MISMATCH", opt, |c| {
        let reap = Reap::new();
        let res = (|| {
            let created = grants_req(c, "POST", GRANTS, Some(ah), Some(r#"{"actor":"bob"}"#))?;
            grants_status(&created, 201)?;
            let gid = grant_id(&created)?;
            reap.add(ah, &gid);
            let bt = raw_token(bh);
            // An Authorization header of any kind is a malformed request (D3 step 1).
            status(&exchange_raw(c, &gid, bt, TT_ACCESS, Some(ah))?, 400)?;
            // The refusals that name no cause: identical bodies, all 401.
            let unknown = exchange_raw(c, "00000000000000000000000000000000", bt, TT_ACCESS, None)?;
            status(&unknown, 401)?;
            let forged = exchange_raw(c, &gid, "not.a.jwt", TT_ACCESS, None)?;
            status(&forged, 401)?;
            if let Some(g) = &groups {
                let stranger = exchange_raw(c, &gid, raw_token(g), TT_ACCESS, None)?;
                status(&stranger, 401)?;
                if stranger.body != unknown.body {
                    return Err("a stranger's 401 differs from an unknown grant's: an existence oracle".into());
                }
            }
            let gone = grants_req(c, "POST", GRANTS, Some(ah), Some(r#"{"actor":"bob"}"#))?;
            let gid2 = grant_id(&gone)?;
            grants_status(&grants_req(c, "DELETE", &format!("{GRANTS}/{gid2}"), Some(ah), None)?, 204)?;
            wait();
            let revoked = exchange_raw(c, &gid2, bt, TT_ACCESS, None)?;
            status(&revoked, 401)?;
            if revoked.body != unknown.body {
                return Err("a revoked grant's 401 differs from an unknown grant's".into());
            }
            Ok(())
        })();
        reap.reap(c);
        res
    });

    r.run("AUTHZ/DELEG-TTL-CLAMP", opt, |c| {
        let reap = Reap::new();
        let res = (|| {
            let max = advertised_token_max(c);
            let (_g, _dt, v) = grant_and_exchange(c, &reap, ah, "bob", bh, r#","ttl_seconds":30"#)?;
            let ei = v["expires_in"].as_u64().ok_or("no expires_in")?;
            if ei == 0 || ei > max || ei > 30 {
                return Err(format!("expires_in {ei} must be 1..=min(advertised max {max}, the grant's remaining 30)"));
            }
            // A TTL past the grant maximum is clamped, never refused.
            let big = grants_req(c, "POST", GRANTS, Some(ah), Some(r#"{"actor":"bob","ttl_seconds":99999999999}"#))?;
            grants_status(&big, 201)?;
            reap.add(ah, &grant_id(&big)?);
            Ok(())
        })();
        reap.reap(c);
        res
    });

    r.run("AUTHZ/DELEG-NO-REDELEGATION", opt, |c| {
        let reap = Reap::new();
        let res = (|| {
            let (_g, dt, _v) = grant_and_exchange(c, &reap, ah, "bob", bh, "")?;
            let hj = [("authorization", dt.as_str()), ("content-type", "application/json")];
            let any = c.anonymous();
            is_delegation_bound(&any.send("POST", GRANTS, &hj, Some(br#"{"actor":"bob"}"#))?)?;
            // A delegated token as the exchange's actor_token.
            let created = grants_req(c, "POST", GRANTS, Some(ah), Some(r#"{"actor":"bob"}"#))?;
            let gid = grant_id(&created)?;
            reap.add(ah, &gid);
            is_delegation_bound(&exchange_raw(c, &gid, raw_token(&dt), TT_ACCESS, None)?)?;
            if has_psc {
                is_delegation_bound(&any.send("POST", "/act/tokens/sub", &hj, Some(br#"{"prefix":"dgx/priv"}"#))?)?;
            }
            if has_client {
                is_delegation_bound(&any.send("POST", REDEEM, &hj, Some(br#"{"code":"x","code_verifier":"y"}"#))?)?;
            }
            Ok(())
        })();
        reap.reap(c);
        res
    });

    // bind-on-first-use: naming bob does not bind him; his first
    // exchange does; revocation unbinds. `probe` = (create, renew, sub-token mint).
    let probe = |c: &Client, bg: &str, reap: &Reap| -> Result<[u16; 3], String> {
        let make = grants_req(c, "POST", GRANTS, Some(bh), Some(r#"{"actor":"alice"}"#))?;
        if make.status == 201 {
            reap.add(bh, &grant_id(&make)?);
        } else if make.status == 403 {
            is_delegation_bound(&make)?;
        }
        let renew = grants_req(c, "PATCH", &format!("{GRANTS}/{bg}"), Some(bh), Some(r#"{"label":"renewed"}"#))?;
        let sub = if has_psc {
            let h = [("authorization", bh), ("content-type", "application/json")];
            c.anonymous().send("POST", "/act/tokens/sub", &h, Some(br#"{"prefix":"dgnb/bobs"}"#))?.status
        } else {
            0
        };
        Ok([make.status, renew.status, sub])
    };
    let sub_ok = |want: u16| if has_psc { want } else { 0 };

    r.run("AUTHZ/DELEG-ACTOR-NAMED-NOT-BOUND", opt, |c| {
        let reap = Reap::new();
        let res = (|| {
            put_obj_as(c, bh, "dgnb/bobs", r#"{"s":"v"}"#)?;
            let bg = grants_req(c, "POST", GRANTS, Some(bh), Some(r#"{"actor":"alice"}"#))?;
            grants_status(&bg, 201)?;
            let bg = grant_id(&bg)?;
            reap.add(bh, &bg);
            let named = grants_req(c, "POST", GRANTS, Some(ah), Some(r#"{"actor":"bob"}"#))?;
            grants_status(&named, 201)?;
            let g1 = grant_id(&named)?;
            reap.add(ah, &g1);
            let before = probe(c, &bg, &reap)?;
            if before != [201, 200, sub_ok(200)] {
                return Err(format!("named but unexchanged, bob must create/renew/mint freely: {before:?}"));
            }
            status(&exchange_raw(c, &g1, raw_token(bh), TT_ACCESS, None)?, 200)?;
            let bound = probe(c, &bg, &reap)?;
            if bound != [403, 403, sub_ok(403)] {
                return Err(format!("after bob's exchange all three must be 403 delegation-bound: {bound:?}"));
            }
            grants_status(&grants_req(c, "DELETE", &format!("{GRANTS}/{g1}"), Some(ah), None)?, 204)?;
            wait();
            let after = probe(c, &bg, &reap)?;
            if after != [201, 200, sub_ok(200)] {
                return Err(format!("after alice revokes, bob is unbound again: {after:?}"));
            }
            Ok(())
        })();
        reap.reap(c);
        res
    });

    r.run("AUTHZ/DELEG-ACTOR-NO-MINT", opt, |c| {
        let reap = Reap::new();
        let res = (|| {
            put_obj_as(c, bh, "dgnb/bobs", r#"{"s":"v"}"#)?;
            let bg = grants_req(c, "POST", GRANTS, Some(bh), Some(r#"{"actor":"alice"}"#))?;
            grants_status(&bg, 201)?;
            let bg = grant_id(&bg)?;
            reap.add(bh, &bg);
            let named = grants_req(c, "POST", GRANTS, Some(ah), Some(r#"{"actor":"bob"}"#))?;
            grants_status(&named, 201)?;
            let g1 = grant_id(&named)?;
            reap.add(ah, &g1);
            let before = probe(c, &bg, &reap)?;
            if before != [201, 200, sub_ok(200)] {
                return Err(format!("before the exchange bob is not refused: {before:?}"));
            }
            status(&exchange_raw(c, &g1, raw_token(bh), TT_ACCESS, None)?, 200)?;
            let bound = probe(c, &bg, &reap)?;
            if bound != [403, 403, sub_ok(403)] {
                return Err(format!("a live-grant actor's own bearer must be 403 delegation-bound: {bound:?}"));
            }
            // Each refusal names the binding grant, with the expiry its subject reads.
            let read = grants_req(c, "GET", &format!("{GRANTS}/{g1}"), Some(ah), None)?;
            grants_status(&read, 200)?;
            let exp = json_of(&read)["expires_at"].as_u64().ok_or("the grant has no expires_at")?;
            let post = grants_req(c, "POST", GRANTS, Some(bh), Some(r#"{"actor":"alice"}"#))?;
            names_binding_grant(&post, &g1, exp)?;
            let one = format!("{GRANTS}/{bg}");
            names_binding_grant(&grants_req(c, "PATCH", &one, Some(bh), Some(r#"{"label":"x"}"#))?, &g1, exp)?;
            if has_psc {
                let h = [("authorization", bh), ("content-type", "application/json")];
                let mint = c.anonymous().send("POST", "/act/tokens/sub", &h, Some(br#"{"prefix":"dgnb/bobs"}"#))?;
                names_binding_grant(&mint, &g1, exp)?;
            }
            // Revoking and reading are always allowed.
            grants_status(&grants_req(c, "GET", &format!("{GRANTS}/{bg}"), Some(bh), None)?, 200)?;
            grants_status(&grants_req(c, "DELETE", &format!("{GRANTS}/{bg}"), Some(bh), None)?, 204)?;
            if let Some(g) = &groups {
                let ok = grants_req(c, "POST", GRANTS, Some(g), Some(r#"{"actor":"alice"}"#))?;
                grants_status(&ok, 201)?;
                reap.add(g, &grant_id(&ok)?);
            }
            Ok(())
        })();
        reap.reap(c);
        res
    });

    if has_psc {
        r.run("AUTHZ/DELEG-SUBTOKEN-NOT-A-PATH-IN", opt, |c| {
            let reap = Reap::new();
            let res = (|| {
                put_obj_as(c, ah, "dgsub/o", r#"{"s":"v"}"#)?;
                let m = grants_req(c, "POST", "/act/tokens/sub", Some(ah), Some(r#"{"prefix":"dgsub/o"}"#))?;
                status(&m, 200)?;
                let sub = json_of(&m)["token"].as_str().ok_or("no sub-token")?.to_string();
                let subh = format!("Bearer {sub}");
                status(&grants_req(c, "GET", GRANTS, Some(&subh), None)?, 403)?;
                status(&grants_req(c, "POST", GRANTS, Some(&subh), Some(r#"{"actor":"bob"}"#))?, 403)?;
                let created = grants_req(c, "POST", GRANTS, Some(ah), Some(r#"{"actor":"bob"}"#))?;
                let gid = grant_id(&created)?;
                reap.add(ah, &gid);
                status(&exchange_raw(c, &gid, &sub, TT_ACCESS, None)?, 403)
            })();
            reap.reap(c);
            res
        });
    } else {
        r.skip("AUTHZ/DELEG-SUBTOKEN-NOT-A-PATH-IN", "path-scoped-tokens not advertised");
    }

    // ---- delegated-client-actors (D8): code + PKCE verifier -> a one-time secret ----
    r.run("AUTHZ/DELEG-CLIENT", Level::Optional("delegated-client-actors"), |c| {
        let reap = Reap::new();
        let res = (|| {
            let body = format!(
                r#"{{"client":{{"label":"conformance","code_challenge":"{PKCE_CHALLENGE}","code_challenge_method":"S256"}},"read_only":true}}"#
            );
            let made = grants_req(c, "POST", GRANTS, Some(ah), Some(&body))?;
            grants_status(&made, 201)?;
            reap.add(ah, &grant_id(&made)?);
            let code = json_of(&made)["code"].as_str().ok_or("no one-time `code` on the client grant")?.to_string();
            let redeem = |code: &str, verifier: &str| -> Result<Resp, String> {
                let b = format!(r#"{{"code":"{code}","code_verifier":"{verifier}"}}"#);
                grants_req(c, "POST", REDEEM, None, Some(&b))
            };
            // A wrong verifier consumes the code (so it cannot be guessed online).
            if redeem(&code, "A".repeat(43).as_str())?.status == 200 {
                return Err("a wrong verifier redeemed".into());
            }
            if redeem(&code, PKCE_VERIFIER)?.status == 200 {
                return Err("the code survived a failed redeem".into());
            }
            // A fresh sign-in for the happy path.
            let made = grants_req(c, "POST", GRANTS, Some(ah), Some(&body))?;
            grants_status(&made, 201)?;
            let gid = grant_id(&made)?;
            reap.add(ah, &gid);
            let code = json_of(&made)["code"].as_str().ok_or("no code")?.to_string();
            let ok = redeem(&code, PKCE_VERIFIER)?;
            status(&ok, 200)?;
            let v = json_of(&ok);
            let secret = v["grant_secret"].as_str().ok_or("no grant_secret")?.to_string();
            if v["grant_id"] != gid.as_str() {
                return Err(format!("redeem returned another grant: {}", truncate(&ok.body)));
            }
            if redeem(&code, PKCE_VERIFIER)?.status == 200 {
                return Err("a second redeem of the same code succeeded".into());
            }
            // The secret exchanges and rotates.
            let x = exchange_raw(c, &gid, &secret, TT_SECRET, None)?;
            status(&x, 200)?;
            let new_secret = json_of(&x)["grant_secret"].as_str().ok_or("exchange returned no new secret")?.to_string();
            if new_secret == secret {
                return Err("the grant secret did not rotate".into());
            }
            // The superseded secret is a reuse: 401, and it revokes the grant.
            status(&exchange_raw(c, &gid, &secret, TT_SECRET, None)?, 401)?;
            wait();
            status(&exchange_raw(c, &gid, &new_secret, TT_SECRET, None)?, 401)
        })();
        reap.reap(c);
        res
    });

    // ---- delegated-client-actors (D8): the `client:` subject reservation ----
    // `RESTACT_TOKEN_CLIENT` is an ordinary bearer whose subject begins `client:` (the harness
    // signs it with the host's secret; the suite never holds the secret). A server advertising the
    // token refuses it `401` everywhere, so a principal cannot pose as a client actor in `actor()`
    // and provenance. Alice's own bearer is the control, so a red run names the missing rule.
    match std::env::var("RESTACT_TOKEN_CLIENT").ok().filter(|s| !s.is_empty()) {
        Some(ct) => {
            let ct = format!("Bearer {ct}");
            r.run("AUTHZ/DELEG-CLIENT-SUBJECT", Level::Optional("delegated-client-actors"), |c| {
                let obj = format!("dgcs{}/probe", run_uid());
                let get = |auth: &str, path: &str| c.anonymous().send("GET", path, &[("authorization", auth)], None);
                status(&get(ah, GRANTS)?, 200)?;
                put_obj_as(c, ah, &obj, r#"{"v":"1"}"#)?;
                status(&get(ah, &format!("/act/{obj}"))?, 200)?;
                let refused = get(&ct, GRANTS)?;
                status(&refused, 401)?;
                let put = c.anonymous().send(
                    "PUT",
                    &format!("/act/{obj}-by-client"),
                    &[("authorization", ct.as_str()), ("content-type", "application/json")],
                    Some(br#"{"v":"1"}"#),
                )?;
                status(&put, 401)?;
                // The refusal is the ordinary unauthenticated problem: it does not say why.
                let low = refused.body.to_lowercase();
                if low.contains("reserved") || low.contains("client:") {
                    return Err(format!("the refusal reveals the reservation: {}", truncate(&refused.body)));
                }
                // A refused write has no effect.
                status(&get(ah, &format!("/act/{obj}-by-client"))?, 404)
            });
        }
        // mirror the required-feature rule. A harness that REQUIRES the feature must not
        // let a missing token hide a regression of the reservation behind a SKIP.
        None if require_features().iter().any(|t| t == "delegated-client-actors") => r.fail(
            "AUTHZ/DELEG-CLIENT-SUBJECT", "feature 'delegated-client-actors' is required by RESTACT_CONFORMANCE_REQUIRE_FEATURES but RESTACT_TOKEN_CLIENT is not set",
        ),
        None => r.skip("AUTHZ/DELEG-CLIENT-SUBJECT", "needs RESTACT_TOKEN_CLIENT"),
    }

    // ---- D6 c: the stamp --------------------------------------------------------------
    let stamp_ids = [
        "AUTHZ/DELEG-ELEVATED-DOOR",
        "AUTHZ/DELEG-ELEVATED-DOOR-POLICY",
        "AUTHZ/DELEG-ROLLBACK-RESTAMP",
        "AUTHZ/DELEG-BOUND-NOT-FORGEABLE",
    ];
    if !has_js || !r.features.contains("runs-as-owner") {
        for id in stamp_ids {
            r.skip(id, "needs a JS source tier and runs-as-owner");
        }
        return;
    }
    const PLAIN_SRC: &[u8] = br#"function invoke(i){ return "plain"; }"#;
    let meta_bound_via = |c: &Client, auth: &str, route: &str| -> Result<Option<String>, String> {
        let m = c.anonymous().send("GET", &format!("/act/{route}/meta"), &[("authorization", auth)], None)?;
        status(&m, 200)?;
        let body = json_of(&m);
        if body["verb"].get("boundVia").is_some() {
            return Err(format!("boundVia is a member of meta, never of its verb: {}", truncate(&m.body)));
        }
        Ok(body["boundVia"].as_str().map(String::from))
    };
    let hit = |c: &Client, auth: &str, route: &str| {
        c.anonymous().send("POST", &format!("/act/{route}"), &[("authorization", auth)], Some(b"x"))
    };
    let patch_ro = |c: &Client, gid: &str, ro: bool| -> Result<(), String> {
        grants_status(
            &grants_req(c, "PATCH", &format!("{GRANTS}/{gid}"), Some(ah), Some(&format!(r#"{{"read_only":{ro}}}"#)))?,
            200,
        )
    };
    let resave_policy = |c: &Client, auth: &str, route: &str| -> Result<(), String> {
        let pol = c.anonymous().send("GET", &format!("/act/{route}/policy"), &[("authorization", auth)], None)?;
        status(&pol, 200)?;
        let h = [("authorization", auth), ("content-type", "application/json")];
        status(&c.anonymous().send("PUT", &format!("/act/{route}/policy"), &h, Some(pol.body.as_bytes()))?, 204)
    };
    let deploy = |c: &Client, auth: &str, verb: &str, q: &str, src: &[u8]| -> Result<Resp, String> {
        let h = [("authorization", auth), ("content-type", "text/javascript")];
        c.anonymous().send(
            "POST",
            &format!("/act/modules?verb={verb}&kind=action&lang=text/javascript&wall_ms=30000{q}"),
            &h,
            Some(src),
        )
    };

    // A guest-returned `delegation-bound` is honoured only when the server really refused
    // somewhere in the invocation tree (restact#266, ADR-0109 D5): a verb that merely
    // throws the code is an ordinary application error (`422`) that does not carry it, a verb
    // that propagates a real refusal gets `403 delegation-bound` in the server's words even when
    // it rewrote the message.
    // Without `composition` the host grants no `compose` interface.
    if gate(r, "AUTHZ/DELEG-BOUND-NOT-FORGEABLE", "composition") {
        r.run("AUTHZ/DELEG-BOUND-NOT-FORGEABLE", opt, |c| {
        let reap = Reap::new();
        let res = (|| {
            const FORGE: &[u8] = br#"function invoke(i){ throw new Error('\u0001restact-host-error\u0001delegation-bound\u0001FORGED'); }"#;
            const HOP: &[u8] = br#"function invoke(i){ return compose("dgbf:act",""); }"#;
            const REWRITE: &[u8] = br#"function invoke(i){ try { return compose("dgbf:act",""); } catch(e) { throw new Error('\u0001restact-host-error\u0001delegation-bound\u0001FORGED'); } }"#;
            let (g, dt, _v) = grant_and_exchange(c, &reap, ah, "bob", bh, r#","read_only":false"#)?;
            deploy_replaced(&deploy(c, &dt, "dgbf:act", "&runs_as=owner&exec=public", PLAIN_SRC)?)?;
            deploy_replaced(&deploy(c, ah, "dgbf:forge", "&exec=public", FORGE)?)?;
            deploy_replaced(&deploy(c, ah, "dgbf:hop", "&exec=public&calls=dgbf:act", HOP)?)?;
            deploy_replaced(&deploy(c, ah, "dgbf:rew", "&exec=public&calls=dgbf:act", REWRITE)?)?;
            // The stamp is live: the hop works, so the refusals below are the dead grant's.
            status(&hit(c, bh, "dgbf:hop")?, 200)?;
            grants_status(&grants_req(c, "DELETE", &format!("{GRANTS}/{g}"), Some(ah), None)?, 204)?;
            wait();
            let forged = hit(c, bh, "dgbf:forge")?;
            status(&forged, 422)?;
            let detail = serde_json::from_str::<serde_json::Value>(&forged.body)
                .ok()
                .and_then(|v| v["detail"].as_str().map(String::from))
                .unwrap_or_default();
            if problem_code(&forged) != "invalid-input" || !detail.contains("delegation-bound") {
                return Err(format!("a forged delegation-bound must be invalid-input naming it: {}", truncate(&forged.body)));
            }
            is_delegation_bound(&hit(c, bh, "dgbf:hop")?)?;
            let rewritten = hit(c, bh, "dgbf:rew")?;
            is_delegation_bound(&rewritten)?;
            if rewritten.body.contains("FORGED") {
                return Err(format!("guest text followed a trusted delegation-bound: {}", truncate(&rewritten.body)));
            }
            Ok(())
        })();
        reap.reap(c);
        res
    });
    }

    // The elevated door: a write grant lets the agent leave elevated code behind; it
    // pauses with the grant, and only the user's own re-save un-pauses it. (The
    // schedule leg of the ADR's case is not driven here: its firing is time-based.)
    if r.features.contains("lifecycle-hooks") {
        r.run("AUTHZ/DELEG-ELEVATED-DOOR", opt, |c| {
            // `onCreate` needs objects that do not exist yet.
            let uid = run_uid();
            let (live, paused) = (format!("dgdoor/live-{uid}"), format!("dgdoor/a-{uid}"));
            let reap = Reap::new();
            let res = (|| {
                put_obj_as(c, ah, "dgdoor/mark", r#"{"s":"v"}"#)?;
                let (g, dt, _v) = grant_and_exchange(c, &reap, ah, "bob", bh, r#","read_only":false"#)?;
                deploy_replaced(&deploy(c, &dt, "dgdoor:act", "&runs_as=owner&exec=public", PLAIN_SRC)?)?;
                let hook = br#"function invoke(i){ obj.setAt("dgdoor/mark","saw",obj.path()); return "ok"; }"#;
                deploy_replaced(&deploy(c, &dt, "dgdoor/%7Bid%7D:onCreate", "", hook)?)?;
                if meta_bound_via(c, ah, "dgdoor:act")?.as_deref() != Some("bob") {
                    return Err("meta must show boundVia = bob while the verb is stamped".into());
                }
                status(&hit(c, bh, "dgdoor:act")?, 200)?;
                // Live control: the stamped hook fires while the grant is live (so the
                // "skipped" check below cannot pass vacuously).
                put_obj_as(c, ah, &live, r#"{"v":"1"}"#)?;
                if !poll_body(c, ah, "dgdoor/mark", &format!("\"saw\":\"{live}\""), 15)? {
                    return Err("the stamped hook did not fire while the grant was live".into());
                }
                // Read-only: the stamped action pauses (403 delegation-bound) and the hook is skipped.
                patch_ro(c, &g, true)?;
                wait();
                is_delegation_bound(&hit(c, bh, "dgdoor:act")?)?;
                put_obj_as(c, ah, &paused, r#"{"v":"1"}"#)?;
                std::thread::sleep(std::time::Duration::from_millis(1500));
                let m = c.anonymous().send("GET", "/act/dgdoor/mark", &[("authorization", ah)], None)?;
                if m.body.contains(&paused) {
                    return Err(format!("the stamped hook fired under a read-only grant: {}", truncate(&m.body)));
                }
                // After the grant ends, the action stays paused until the user's own re-save.
                grants_status(&grants_req(c, "DELETE", &format!("{GRANTS}/{g}"), Some(ah), None)?, 204)?;
                wait();
                is_delegation_bound(&hit(c, bh, "dgdoor:act")?)?;
                resave_policy(c, ah, "dgdoor:act")?;
                status(&hit(c, bh, "dgdoor:act")?, 200)?;
                if meta_bound_via(c, ah, "dgdoor:act")?.is_some() {
                    return Err("boundVia must be gone after the user's re-save".into());
                }
                Ok(())
            })();
            reap.reap(c);
            res
        });
    } else {
        r.skip("AUTHZ/DELEG-ELEVATED-DOOR", "lifecycle-hooks not advertised");
    }

    r.run("AUTHZ/DELEG-ELEVATED-DOOR-POLICY", opt, |c| {
        let reap = Reap::new();
        let res = (|| {
            // alice's own elevated action, execute NOT admitting bob.
            deploy_replaced(&deploy(c, ah, "dgpol:act", "&runs_as=owner&exec=owner", PLAIN_SRC)?)?;
            let refused = hit(c, bh, "dgpol:act")?;
            status(&refused, 403)?;
            if problem_code(&refused) == "delegation-bound" {
                return Err("control: bob's refusal before any delegation is an ordinary one".into());
            }
            let (g, dt, _v) = grant_and_exchange(c, &reap, ah, "bob", bh, r#","read_only":false"#)?;
            let h = [("authorization", dt.as_str()), ("content-type", "application/json")];
            let admit = br#"{"execute":["owner","sub:bob"]}"#;
            policy_written(&c.anonymous().send("PUT", "/act/dgpol:act/policy", &h, Some(admit))?)?;
            if meta_bound_via(c, ah, "dgpol:act")?.as_deref() != Some("bob") {
                return Err("a delegated policy write stamps the elevated verb (boundVia = bob)".into());
            }
            status(&hit(c, bh, "dgpol:act")?, 200)?;
            grants_status(&grants_req(c, "DELETE", &format!("{GRANTS}/{g}"), Some(ah), None)?, 204)?;
            wait();
            is_delegation_bound(&hit(c, bh, "dgpol:act")?)?;
            resave_policy(c, ah, "dgpol:act")?;
            status(&hit(c, bh, "dgpol:act")?, 200)?;
            if meta_bound_via(c, ah, "dgpol:act")?.is_some() {
                return Err("boundVia must be gone after the user's re-save".into());
            }
            Ok(())
        })();
        reap.reap(c);
        res
    });

    // ROLLBACK-RESTAMP needs verb-history, and the groups principal as the grant subject.
    match (&groups, r.features.contains("verb-history")) {
        (Some(g), true) => {
            let gh = g.clone();
            r.run("AUTHZ/DELEG-ROLLBACK-RESTAMP", opt, move |c| {
                // Under a coupled mode the object gate refuses a delegate acting for a principal who does not own
                // the verb's object, so the groups principal owns the anchor and the verb and bob is its delegate.
                let ah = if client::coupled() { gh.as_str() } else { ah };
                let reap = Reap::new();
                let res = (|| {
                    let ver = |label: &str| format!(r#"function invoke(i){{ return "{label}"; }}"#);
                    deploy_replaced(&deploy(c, ah, "dgrr:act", "&exec=public", ver("one").as_bytes())?)?;
                    let h = [("authorization", ah), ("content-type", "application/json")];
                    status(
                        &c.anonymous().send(
                            "PUT",
                            "/act/dgrr:act/policy",
                            &h,
                            Some(br#"{"write":["owner","sub:gina"]}"#),
                        )?,
                        204,
                    )
                    .map_err(|e| format!("giving the groups principal write (its sub must be `gina`): {e}"))?;
                    let (g, dt, _v) = grant_and_exchange(c, &reap, &gh, "bob", bh, r#","read_only":false"#)?;
                    // Versions two and three replace the verb deployed above.
                    deploy_replaced(&deploy(c, &dt, "dgrr:act", "", ver("two").as_bytes())?)?;
                    if meta_bound_via(c, ah, "dgrr:act")?.is_some() {
                        return Err("version 2 is an ordinary verb: no stamp".into());
                    }
                    deploy_replaced(&deploy(
                        c,
                        ah,
                        "dgrr:act",
                        "&runs_as=owner&exec=public",
                        ver("three").as_bytes(),
                    )?)?;
                    let hist = c.anonymous().send("GET", "/act/dgrr:act/history", &[("authorization", ah)], None)?;
                    status(&hist, 200)?;
                    let e = json_of(&hist)["history"][0].clone();
                    if e["deployedVia"] != "bob" {
                        return Err(format!(
                            "the entry for version 2 must record deployedVia = bob: {}",
                            truncate(&hist.body)
                        ));
                    }
                    let coupled = client::coupled();
                    let drop_grant = || -> Result<(), String> {
                        grants_status(&grants_req(c, "DELETE", &format!("{GRANTS}/{g}"), Some(&gh), None)?, 204)?;
                        wait();
                        Ok(())
                    };
                    if !coupled {
                        drop_grant()?;
                    }
                    let mut rb = serde_json::json!({"sha256": e["sha256"]});
                    if let Some(s) = e.get("sourceSha256") {
                        rb["sourceSha256"] = s.clone();
                        rb["sourceMediaType"] = e["sourceMediaType"].clone();
                    }
                    // Under a coupled mode the owner is the grant's subject, so her own rollback is her "keep this" and re-stamps nothing
                    // (ADR-0109 D6 c); the stamp is measured on the delegate's rollback while the grant lives.
                    let hj = [
                        ("authorization", if coupled { dt.as_str() } else { ah }),
                        ("content-type", "application/json"),
                    ];
                    status(
                        &c.anonymous().send("POST", "/act/dgrr:act/rollback", &hj, Some(rb.to_string().as_bytes()))?,
                        204,
                    )?;
                    if coupled {
                        drop_grant()?;
                    }
                    let meta = c.anonymous().send("GET", "/act/dgrr:act/meta", &[("authorization", ah)], None)?;
                    let mv = json_of(&meta);
                    if mv["verb"]["runsAs"] != "owner"
                        || mv["boundVia"] != "bob"
                        || mv["verb"].get("boundVia").is_some()
                    {
                        return Err(format!(
                            "the rollback keeps runs_as=owner and re-stamps boundVia = bob: {}",
                            truncate(&meta.body)
                        ));
                    }
                    is_delegation_bound(&hit(c, bh, "dgrr:act")?)?;
                    let after_hist =
                        c.anonymous().send("GET", "/act/dgrr:act/history", &[("authorization", ah)], None)?;
                    for (what, text) in [("meta", &meta.body), ("history", &after_hist.body)] {
                        if text.contains(&g) {
                            return Err(format!("{what} carries a grant id"));
                        }
                    }
                    resave_policy(c, ah, "dgrr:act")?;
                    status(&hit(c, bh, "dgrr:act")?, 200)?;
                    if meta_bound_via(c, ah, "dgrr:act")?.is_some() {
                        return Err("boundVia must be gone after the re-save".into());
                    }
                    Ok(())
                })();
                reap.reap(c);
                res
            });
        }
        (None, _) => r.skip("AUTHZ/DELEG-ROLLBACK-RESTAMP", "needs RESTACT_TOKEN_GROUPS"),
        (_, false) => r.skip("AUTHZ/DELEG-ROLLBACK-RESTAMP", "verb-history not advertised"),
    }
}

// ---- ADR-0109 §Conformance, the remaining cases ----------------------
//
// REVOKE, EXPIRE, CEILING, READONLY, REFUSED-SURFACES, REGISTRATION, TRACES, SECRET-VALUE
// and the schedule leg of the elevated door. Not here (they need `identity-actor`
// or `object-provenance`): AUTHZ/DELEG-ACTOR (in `deleg_actor_checks`) and
// AUTHZ/DELEG-EVENT-ACTOR-FRAMES (identity.actor()), AUTHZ/DELEG-PROVENANCE
// (?meta=provenance).

const COUNT_SRC: &[u8] =
    br#"function invoke(i){ var n=Number(obj.get("n")||"0")+1; obj.set("n",String(n)); return String(n); }"#;

fn deploy_kind(c: &Client, auth: &str, verb: &str, kind: &str, q: &str, src: &[u8]) -> Result<Resp, String> {
    let h = [("authorization", auth), ("content-type", "text/javascript")];
    c.anonymous().send(
        "POST",
        &format!("/act/modules?verb={verb}&kind={kind}&lang=text/javascript&wall_ms=30000{q}"),
        &h,
        Some(src),
    )
}

/// The numeric member `n` of object `path` as `auth` (0 when the object is absent, 404, or, on a coupled-mode
/// server, holds only `$` members, the shape of its anchor). Any other failure (transport, status, a body that is not JSON with a numeric
/// `n`, a body with other members and no `n`) is an `Err`, never a silent 0: a failed read must not look like "the
/// counter did not move".
fn read_n(c: &Client, auth: &str, path: &str) -> Result<u64, String> {
    let r = c
        .anonymous()
        .send("GET", &format!("/act/{path}"), &[("authorization", auth)], None)
        .map_err(|e| format!("read_n({path}): {e}"))?;
    if r.status == 404 {
        return Ok(0);
    }
    if r.status != 200 {
        return Err(format!("read_n({path}): status {}: {}", r.status, truncate(&r.body)));
    }
    let v: serde_json::Value = serde_json::from_str(&r.body)
        .map_err(|e| format!("read_n({path}): body is not JSON ({e}): {}", truncate(&r.body)))?;
    if client::coupled() && v.as_object().is_some_and(|o| o.keys().all(|k| k.starts_with('$'))) {
        return Ok(0);
    }
    v["n"]
        .as_str()
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| format!("read_n({path}): no numeric `n`: {}", truncate(&r.body)))
}

/// Poll until `read_n` reaches `want` (up to `secs`). A read error is returned, not retried away.
fn wait_n(c: &Client, auth: &str, path: &str, want: u64, secs: u64) -> Result<bool, String> {
    for _ in 0..(secs * 5) {
        if read_n(c, auth, path)? >= want {
            return Ok(true);
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    Ok(false)
}

fn now_unix() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Wait until the schedule(s) `owner_auth` owns that target `target` have claimed a firing in a
/// second strictly after `since` (their `lastFiredAt`; the host stamps it at CLAIM time, also for
/// a claim it then refuses). The sweep is serial and awaits each firing, so a claim after the
/// PATCH proves every earlier firing has returned: a counter read after this is a true baseline.
/// Clock reliance: `since` comes from the runner's clock (`now_unix`) and `lastFiredAt` is a
/// server-defined stamp from the host's clock, so this assumes both share one clock (same box).
fn wait_claim_after(c: &Client, owner_auth: &str, target: &str, since: u64, secs: u64) -> Result<(), String> {
    let mut seen = 0;
    let mut last_body = String::new();
    for _ in 0..(secs * 2) {
        let r = c
            .anonymous()
            .send("GET", "/act/schedules", &[("authorization", owner_auth)], None)
            .map_err(|e| format!("list schedules: {e}"))?;
        if r.status != 200 {
            return Err(format!("list schedules: status {}: {}", r.status, truncate(&r.body)));
        }
        seen = json_of(&r)["schedules"]
            .as_array()
            .map(|a| {
                a.iter().filter(|s| s["target"] == target).filter_map(|s| s["lastFiredAt"].as_u64()).max().unwrap_or(0)
            })
            .unwrap_or(0);
        if seen > since {
            return Ok(());
        }
        last_body = r.body;
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    Err(format!(
        "no claim of {target} after the PATCH within {secs}s (lastFiredAt {seen}, PATCH at {since}); schedules: {}",
        truncate(&last_body)
    ))
}

/// How long the counter must hold still before a "no firing after the revoke" check takes its
/// baseline. Only a backstop: the schedule cases first wait for a claim after the PATCH
/// ([`wait_claim_after`]), the deterministic barrier (8 s was shorter than the 7.8-8.9 s firing
/// latency measured under load). A firing that passed the grant gate JUST before the revoke is legitimately still
/// running afterwards, and under `RESTACT_ISOLATION=process` a debug worker takes ~1 to 5 s per
/// invocation (measured, 40 runs: median 2.7 s, max 4.9 s), so a fixed 2 s settle read its
/// baseline too early and counted that finishing firing as a new one (the intermittent
/// `AUTHZ/DELEG-REGISTRATION` and `AUTHZ/DELEG-ELEVATED-DOOR-SCHEDULE` failures).
const QUIESCE_SECS: u64 = 8;
/// The longest single invocation a firing can still be running for (measured under process
/// isolation: max 4.9 s, so 6 s with margin).
const MAX_INVOCATION_SECS: u64 = 6;
/// The schedule interval used when the server does not state its floor (its default, 10 s).
const DEFAULT_SCHEDULE_INTERVAL_SECS: u64 = 10;
/// The lowest interval the delegated-schedule checks register at, whatever floor the host allows.
/// It also keeps the gap between alice's 28th and 29th grant write above the 60 s fixed grant-write
/// window (see [`own_owner_auth`] and the assertion below).
const MIN_SCHEDULE_INTERVAL_SECS: u64 = 2;
const _: () = assert!(5 * (MIN_SCHEDULE_INTERVAL_SECS + MAX_INVOCATION_SECS) + 3 * QUIESCE_SECS > 60);

/// The quiet window in which an illegal firing would have to show: one full schedule interval
/// plus the longest invocation (16 s at the default 10 s interval).
fn quiet_window_secs(interval: u64) -> u64 {
    interval + MAX_INVOCATION_SECS
}

/// Read the floor out of the problem detail a below-floor registration gets
/// ("intervalSeconds=1 is below the server floor N").
fn floor_from_detail(body: &str) -> Option<u64> {
    let detail = serde_json::from_str::<serde_json::Value>(body).ok()?["detail"].as_str()?.to_string();
    let tail = detail.split("server floor").nth(1)?;
    tail.trim().split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

/// The interval the delegated-schedule checks register at: the server's own minimum (read from
/// the `400` that a 1 s registration of `target` gets with `hdrs`), never below
/// [`MIN_SCHEDULE_INTERVAL_SECS`], else 10 s when the server does not state a floor. A host with
/// the default floor therefore sees the 10 s schedules and 16 s quiet windows it always did.
/// If the probe is accepted (a floor of 1 s or less) its schedule is deleted again, and that
/// delete must return 204. `owner` is the subject's own credential, which removes a probe the check could not.
fn schedule_interval_secs(
    c: &Client,
    reap: &Reap,
    owner: &str,
    hdrs: &[(&str, &str)],
    target: &str,
) -> Result<u64, String> {
    let body = format!(r#"{{"target":"{target}","intervalSeconds":1}}"#);
    let Ok(r) = c.anonymous().send("POST", "/act/schedules", hdrs, Some(body.as_bytes())) else {
        return Ok(DEFAULT_SCHEDULE_INTERVAL_SECS);
    };
    reap.add_registration(owner, "schedules", &r);
    if r.status == 201 {
        let id = json_of(&r)["id"].as_str().ok_or("the 1 s probe schedule had no id")?.to_string();
        let d = c.anonymous().send("DELETE", &format!("/act/schedules/{id}"), hdrs, None)?;
        status(&d, 204)?;
        return Ok(MIN_SCHEDULE_INTERVAL_SECS);
    }
    Ok(floor_from_detail(&r.body).map_or(DEFAULT_SCHEDULE_INTERVAL_SECS, |f| f.max(MIN_SCHEDULE_INTERVAL_SECS)))
}

/// Wait until every counter in `paths` has held still for [`QUIESCE_SECS`] (at most 60 s) and
/// return the settled values. A firing claimed after the revoke is skipped by the host, so
/// only a firing already in flight can still move a counter here.
fn settled_counts(c: &Client, auth: &str, paths: &[&str]) -> Result<Vec<u64>, String> {
    let mut last: Vec<u64> = paths.iter().map(|p| read_n(c, auth, p)).collect::<Result<_, _>>()?;
    let mut still = 0;
    for _ in 0..60 {
        std::thread::sleep(std::time::Duration::from_secs(1));
        let now: Vec<u64> = paths.iter().map(|p| read_n(c, auth, p)).collect::<Result<_, _>>()?;
        if now == last {
            still += 1;
            if still >= QUIESCE_SECS {
                break;
            }
        } else {
            still = 0;
            last = now;
        }
    }
    Ok(last)
}

/// The grant routes allow 30 writes per SUBJECT per minute (ADR-0109 D2), so a long case that
/// writes many grants takes its own owner principal (`env`, minted by the harness) and starts in
/// a fresh bucket. Without that token (a server driven with only alice/bob) it falls back to the
/// shared owner after waiting out the window, so the case still runs.
///
/// Alice keeps the grant writes of `deleg_grant_checks`, `deleg_edge_checks`, the rest of
/// `deleg_more_checks`, `deleg_provenance_checks`, `deleg_actor_checks` and the two of
/// `deleg_seal_checks`. Together they stay
/// under 30 per window only because the QUIET/settle waits in those cases (at least 64 s at the
/// 2 s schedule interval, 104 s at 10 s, between her 28th and 29th write, per review; the fixed window is 60 s) span a window boundary. Recount over those
/// functions before shortening any wait.
fn own_owner_auth(env: &str, shared: &str) -> String {
    match std::env::var(env).ok().filter(|s| !s.is_empty()) {
        Some(t) => format!("Bearer {t}"),
        None => {
            std::thread::sleep(std::time::Duration::from_secs(61));
            shared.to_string()
        }
    }
}

// ---- The secrets mount's `seal` verb (feature `secrets-management`) --------

const SEAL_VALUE: &str = "sk-test-conformance-0000";
const SEAL_VALUE_2: &str = "sk-test-conformance-1111";

fn seal(c: &Client, auth: &str, path: &str, body: &serde_json::Value, extra: &[(&str, &str)]) -> Result<Resp, String> {
    let mut h = vec![("authorization", auth), ("content-type", "application/json")];
    h.extend_from_slice(extra);
    c.send("POST", &format!("/act/{path}:seal"), &h, Some(body.to_string().as_bytes()))
}

/// The version a successful `seal` answers.
fn seal_version(r: &Resp) -> Result<String, String> {
    status(r, 200)?;
    match serde_json::from_str::<serde_json::Value>(&r.body).ok().and_then(|v| v["version"].as_str().map(String::from))
    {
        Some(v) if !v.is_empty() => Ok(v),
        _ => Err(format!("a successful seal answers {{\"version\":\"...\"}}: {}", truncate(&r.body))),
    }
}

fn client_error(r: &Resp, what: &str) -> Result<(), String> {
    if (400..500).contains(&r.status) {
        Ok(())
    } else {
        Err(format!("{what} is not refused with a 4xx: {} {}", r.status, truncate(&r.body)))
    }
}

/// A discovery entry for `seal` whose route pattern covers `path`.
fn is_seal_entry(e: &serde_json::Value, path: &str) -> bool {
    let route = e["route"].as_str().unwrap_or("").trim_start_matches('/');
    let Some((pattern, "seal")) = route.rsplit_once(':') else {
        return false;
    };
    let (pat, got): (Vec<_>, Vec<_>) = (pattern.split('/').collect(), path.split('/').collect());
    pat.len() == got.len() && pat.iter().zip(&got).all(|(p, g)| (p.starts_with('{') && p.ends_with('}')) || p == g)
}

/// Whether an MCP tool name is the `seal` of the mount that holds `path`: bare, or beside the mount's collection segment.
fn names_seal_tool(name: &str, path: &str) -> bool {
    let collection = path.rsplit('/').nth(1).unwrap_or_default();
    let tokens: Vec<&str> = name.split(|c: char| !c.is_ascii_alphanumeric()).filter(|t| !t.is_empty()).collect();
    tokens.contains(&"seal")
        && (tokens.len() == 1 || tokens.iter().any(|t| *t == collection || *t == collection.trim_end_matches('s')))
}

/// What a caller sees of an answer, by part: the status, each header field but `Date`, and each member of the body.
type AnswerParts = std::collections::BTreeMap<String, String>;

/// `path` is masked, so answers at two paths can be compared.
fn answer_parts(r: &Resp, path: &str) -> AnswerParts {
    let mut parts = AnswerParts::from([("status".to_string(), r.status.to_string())]);
    for (name, value) in r.headers.iter().filter(|(n, _)| !n.eq_ignore_ascii_case("date")) {
        let part = parts.entry(format!("header {}", name.to_ascii_lowercase())).or_default();
        part.push_str(&value.replace(path, "<path>"));
        part.push('\n');
    }
    match serde_json::from_str::<serde_json::Value>(&r.body) {
        Ok(serde_json::Value::Object(members)) => {
            parts.extend(members.iter().map(|(k, v)| (format!("body {k}"), v.to_string().replace(path, "<path>"))));
        }
        _ => {
            parts.insert("body".into(), r.body.replace(path, "<path>"));
        }
    }
    parts
}

/// A part that tells the answers at existing references from those at free paths: one side always gives one value (or
/// always lacks the part), and the other never does. A part that varies within both sides, such as a request id, a
/// timing or a hash of the body, tells nothing.
fn telling_part(existing: &[AnswerParts], free: &[AnswerParts]) -> Option<String> {
    let values = |side: &[AnswerParts], part: &str| -> Vec<Option<String>> {
        let mut seen: Vec<_> = side.iter().map(|a| a.get(part).cloned()).collect();
        seen.sort();
        seen.dedup();
        seen
    };
    let parts: std::collections::BTreeSet<&String> = existing.iter().chain(free).flat_map(|a| a.keys()).collect();
    parts.into_iter().find_map(|part| {
        let (held, open) = (values(existing, part), values(free, part));
        let marks = |one: &[Option<String>], other: &[Option<String>]| one.len() == 1 && !other.contains(&one[0]);
        let tells = marks(&held, &open) || marks(&open, &held);
        tells.then(|| format!("{part}: {held:?} where a reference exists, {open:?} at a free path"))
    })
}

/// Runs `check` with a fresh name under the mount, then deletes every reference it named.
fn with_references<T>(c: &Client, ah: &str, check: impl FnOnce(&mut dyn FnMut(&str) -> String) -> T) -> T {
    let mut made: Vec<String> = Vec::new();
    let base = std::env::var("RESTACT_CONFORMANCE_SECRETS_PATH").unwrap_or_default();
    let res = check(&mut |tag| {
        let p = format!("{base}-{}", httpv_fresh_key(tag));
        made.push(p.clone());
        p
    });
    for p in &made {
        let _ = c.send("DELETE", &format!("/act/{p}"), &[("authorization", ah)], None);
    }
    res
}

/// A registration of `target` is refused; the control registers `control` first, so the refusal is about the target.
fn seal_registration_refused(c: &Client, ah: &str, list: &str, control: &str, target: &str) -> Result<(), String> {
    let h = [("authorization", ah), ("content-type", "application/json")];
    for (body, refused) in [(control, false), (target, true)] {
        let r = c.send("POST", list, &h, Some(body.as_bytes()))?;
        if let Some(id) =
            serde_json::from_str::<serde_json::Value>(&r.body).ok().and_then(|v| v["id"].as_str().map(String::from))
        {
            let _ = c.send("DELETE", &format!("{list}/{id}"), &[("authorization", ah)], None);
        }
        if refused {
            status(&r, 403).map_err(|e| format!("a registration at {list} targeting `seal`: {e}"))?;
        } else {
            status(&r, 201).map_err(|e| format!("control: an ordinary registration at {list}: {e}"))?;
        }
    }
    Ok(())
}

/// Both invocation tools refuse `seal` at the free path `p` for the credential `auth`, and nothing is stored there.
fn facet_refuses_seal(c: &Client, ah: &str, auth: &str, p: &str) -> Result<(), String> {
    let args = serde_json::json!({"route": format!("{p}:seal"), "input": {"value": SEAL_VALUE}});
    for tool in ["call_function", "call_action"] {
        let got = mcp_tool_result(&mcp_tool_call(c, auth, tool, args.clone())?)?;
        let problem = &got["structuredContent"];
        if !mcp_is_error(&got) || problem["status"] != 403 || problem["restact_code"] != "forbidden" {
            return Err(format!(
                "{tool} of the mount's `seal` is not a tool error with a 403 forbidden problem: {got}"
            ));
        }
        status(&c.send("GET", &format!("/act/{p}"), &[("authorization", ah)], None)?, 404)
            .map_err(|e| format!("the refused {tool} stored something: {e}"))?;
    }
    // Control: `ah` may seal the same path over HTTP, so the refusal is the facet's.
    seal_version(&seal(c, ah, p, &serde_json::json!({"value": SEAL_VALUE}), &[])?)
        .map(|_| ())
        .map_err(|e| format!("control: seal over HTTP: {e}"))
}

/// The facet names no `seal` of the mount and calls none, so no secret reaches it through a model.
fn secrets_seal_facet_check(r: &mut Runner, ah: &str, path: &str) {
    if !gate(r, "OPT/SECRETS-SEAL-FACET", "mcp-facet") {
        return;
    }
    r.run("OPT/SECRETS-SEAL-FACET", Level::Optional("secrets-management"), |c| {
        let list = mcp_request(c, Some(ah), "tools/list", serde_json::json!({}))?;
        let tools = list["tools"].as_array().ok_or_else(|| format!("no tools: {list}"))?;
        if tools.iter().any(|t| t["name"].as_str().is_none_or(|n| names_seal_tool(n, path))) {
            return Err(format!("tools/list names a `seal` tool: {list}"));
        }
        let listed = mcp_tool_result(&mcp_tool_call(c, ah, "list_verbs", serde_json::json!({}))?)?;
        let verbs = listed["structuredContent"]["verbs"]
            .as_array()
            .ok_or_else(|| format!("list_verbs has no verbs array: {listed}"))?;
        if verbs.iter().any(|e| is_seal_entry(e, path)) {
            return Err(format!("list_verbs names the mount's `seal` for {path}"));
        }
        with_references(c, ah, |fresh| {
            let p = fresh("facet");
            facet_refuses_seal(c, ah, ah, &p)
        })
    });
}

/// A verb that declares `seal` and calls it is refused, for a caller who may seal the same path over HTTP.
fn secrets_seal_compose_check(r: &mut Runner, ah: &str, has_js: bool) {
    if !js_gate(r, has_js, "OPT/SECRETS-SEAL-COMPOSE", "composition") {
        return;
    }
    r.run("OPT/SECRETS-SEAL-COMPOSE", Level::Optional("secrets-management"), |c| {
        with_references(c, ah, |fresh| composition_refuses_seal(c, ah, ah, &fresh("cmp")))
    });
}

/// A verb of `ah` that declares `seal` at the free path `p` and calls it, invoked with the credential `auth`, is
/// refused as `forbidden`, and nothing is stored there.
fn composition_refuses_seal(c: &Client, ah: &str, auth: &str, p: &str) -> Result<(), String> {
    let c = &c.anonymous();
    let space = httpv_fresh_key("sealcmp");
    let (plain, run, seal_route) = (format!("{space}:plain"), format!("{space}:run"), format!("{p}:seal"));
    let res = (|| {
        status(&deploy_kind(c, ah, &plain, "action", "&exec=public", PLAIN_SRC_RO)?, 201)?;
        // A body `seal` takes, so a server that ran it would store the value.
        let input = format!(r#"'{{"value":"{SEAL_VALUE}"}}'"#);
        let src = VND_JS_COMPOSER.replace(r#""p""#, &input);
        let calls = format!("&exec=public&calls={plain},{seal_route}");
        status(&deploy_kind(c, ah, &run, "action", &calls, src.as_bytes())?, 201)
            .map_err(|e| format!("deploying a verb that calls `seal`: {e}"))?;
        let call = |target: &str| {
            let got = c.send("POST", &format!("/act/{run}"), &[("authorization", auth)], Some(target.as_bytes()))?;
            status(&got, 200)?;
            Ok::<_, String>(got.body)
        };
        let ran = call(&plain)?;
        if !ran.starts_with("ok:") {
            return Err(format!("control: a composed call of a plain verb: {}", truncate(&ran)));
        }
        let got = call(&seal_route)?;
        if !got.starts_with("caught:forbidden:") {
            return Err(format!("a composed call of `seal` is not refused as forbidden: {}", truncate(&got)));
        }
        status(&c.send("GET", &format!("/act/{p}"), &[("authorization", ah)], None)?, 404)
            .map_err(|e| format!("the refused call stored something: {e}"))?;
        // Control: the verb's owner may seal this path over HTTP, so the refusal is the composition's.
        seal_version(&seal(c, ah, p, &serde_json::json!({"value": SEAL_VALUE}), &[])?)
            .map(|_| ())
            .map_err(|e| format!("control: seal over HTTP: {e}"))
    })();
    let made = [format!("/act/{run}/code"), format!("/act/{plain}/code"), format!("/act/{space}")];
    remove_fixtures(c, &[("authorization", ah)], &made.each_ref().map(String::as_str));
    res
}

/// `seal` under a delegated token, where the refusal is the one any caller gets and not `delegation-bound`.
fn deleg_seal_checks(r: &mut Runner, ah: &str, bh: &str, has_js: bool) {
    let has_path = std::env::var("RESTACT_CONFORMANCE_SECRETS_PATH").is_ok_and(|p| !p.is_empty());
    let has_mount = r.features.contains("secrets-management");
    if !has_path || !has_mount {
        for id in ["AUTHZ/DELEG-SECRET-FACET", "AUTHZ/DELEG-SECRET-COMPOSE"] {
            if has_mount {
                r.skip(id, "needs RESTACT_CONFORMANCE_SECRETS_PATH");
            } else {
                r.absent(id, "secrets-management");
            }
        }
        return;
    }
    r.run("AUTHZ/DELEG-SECRET-FACET", Level::Optional("mcp-delegated-tokens"), |c| {
        let c = &c.anonymous();
        let reap = Reap::new();
        let res = with_references(c, ah, |fresh| {
            let (_g, dt, _v) = grant_and_exchange(c, &reap, ah, "bob", bh, "")?;
            // Controls: the facet admits the token, and its grant is read-only.
            let listed = mcp_tool_result(&mcp_tool_call(c, &dt, "list_verbs", serde_json::json!({}))?)?;
            if mcp_is_error(&listed) {
                return Err(format!("control: list_verbs under the delegated token: {listed}"));
            }
            let h = [("authorization", dt.as_str()), ("content-type", "application/json")];
            let put = c.send("PUT", &format!("/act/{}", fresh("dgro")), &h, Some(br#"{"label":"x"}"#))?;
            is_delegation_bound(&put).map_err(|e| format!("control: a write under a read-only grant: {e}"))?;
            facet_refuses_seal(c, ah, &dt, &fresh("dgfacet"))
        });
        reap.reap(c);
        res
    });
    if js_gate(r, has_js, "AUTHZ/DELEG-SECRET-COMPOSE", "composition") {
        r.run("AUTHZ/DELEG-SECRET-COMPOSE", Level::Optional("delegated-tokens"), |c| {
            let c = &c.anonymous();
            let reap = Reap::new();
            let res = with_references(c, ah, |fresh| {
                let (_g, dt, _v) = grant_and_exchange(c, &reap, ah, "bob", bh, r#","read_only":false"#)?;
                composition_refuses_seal(c, ah, &dt, &fresh("dgcmp"))
            });
            reap.reap(c);
            res
        });
    }
}

/// A query parameter on `seal` is refused without looking at the reference, so a caller who may not read it (`bh`)
/// gets one answer whether or not it exists.
fn secrets_seal_query_check(r: &mut Runner, ah: &str, bh: &str) {
    r.run("OPT/SECRETS-SEAL-QUERY", Level::Optional("secrets-management"), |c| {
        with_references(c, ah, |fresh| {
            // Tags of one length, so no two paths differ in a `Content-Length`.
            let held = [fresh("qh1"), fresh("qh2")];
            let free = [fresh("qf1"), fresh("qf2")];
            let mut versions = Vec::new();
            for path in &held {
                versions.push(seal_version(&seal(c, ah, path, &serde_json::json!({"value": SEAL_VALUE}), &[])?)?);
            }
            for path in held.iter().chain(&free) {
                status(&c.send("GET", &format!("/act/{path}"), &[("authorization", bh)], None)?, 404)
                    .map_err(|e| format!("control: the second caller must not read {path}: {e}"))?;
            }
            for query in ["conformance=1", "input=1"] {
                let ask = |auth: &str, path: &str| -> Result<Resp, String> {
                    let h = [("authorization", auth), ("content-type", "application/json")];
                    let body = serde_json::json!({"value": SEAL_VALUE_2}).to_string();
                    let got = c.send("POST", &format!("/act/{path}:seal?{query}"), &h, Some(body.as_bytes()))?;
                    if got.status != 400 || problem_code(&got) != "invalid-input" {
                        return Err(format!(
                            "a seal with ?{query} is not 400 invalid-input: {} {}",
                            got.status,
                            truncate(&got.body)
                        ));
                    }
                    Ok(got)
                };
                ask(ah, &held[0]).map_err(|e| format!("the owner, an existing reference: {e}"))?;
                ask(ah, &free[0]).map_err(|e| format!("the owner, a free path: {e}"))?;
                let (mut at_held, mut at_free) = (Vec::new(), Vec::new());
                // Each round turns the order, so a value that moves with time or with the replica sits on both sides.
                for round in 0..4 {
                    for existing in [round % 2 == 0, round % 2 != 0] {
                        let (path, side, what) = if existing {
                            (&held[round / 2], &mut at_held, "an existing reference")
                        } else {
                            (&free[round / 2], &mut at_free, "a free path")
                        };
                        let got = ask(bh, path).map_err(|e| format!("a caller who may not read it, {what}: {e}"))?;
                        side.push(answer_parts(&got, path));
                    }
                }
                if let Some(part) = telling_part(&at_held, &at_free) {
                    return Err(format!("the refusal of ?{query} tells a caller whether the reference exists: {part}"));
                }
            }
            for path in &free {
                status(&c.send("GET", &format!("/act/{path}"), &[("authorization", ah)], None)?, 404)
                    .map_err(|e| format!("a refused seal created the reference: {e}"))?;
            }
            for (path, version) in held.iter().zip(versions) {
                seal_version(&seal(c, ah, path, &serde_json::json!({"value": SEAL_VALUE, "ifVersion": version}), &[])?)
                    .map_err(|e| format!("a refused seal changed the version: {e}"))?;
            }
            Ok(())
        })
    });
}

/// The Events draft only asks (SHOULD) that a target no firing could run is refused at registration;
/// refusing the firing itself is the MUST.
fn secrets_seal_registration_check(r: &mut Runner, ah: &str, has_js: bool) {
    let (has_sched, has_subs) = (r.features.contains("schedules"), r.features.contains("verb-subscriptions"));
    if !has_js || !(has_sched || has_subs) {
        r.skip("OPT/SECRETS-SEAL-REGISTRATION", "needs a JavaScript source tier and schedules or verb-subscriptions");
        return;
    }
    r.run("OPT/SECRETS-SEAL-REGISTRATION", Level::Should, |c| {
        with_references(c, ah, |fresh| {
            let p = fresh("reg");
            seal_version(&seal(c, ah, &p, &serde_json::json!({"value": SEAL_VALUE}), &[])?)?;
            let run = format!("{}:run", httpv_fresh_key("sealreg"));
            status(&deploy_kind(c, ah, &run, "action", "&exec=public", PLAIN_SRC_RO)?, 201)?;
            let res = (|| {
                if has_sched {
                    let body = |t: &str| format!(r#"{{"target":"{t}","intervalSeconds":3600}}"#);
                    seal_registration_refused(c, ah, "/act/schedules", &body(&run), &body(&format!("{p}:seal")))?;
                }
                if has_subs {
                    let topic = format!("{}/t", httpv_fresh_key("sealtopic"));
                    put_obj_as(c, ah, &topic, r#"{"s":"v"}"#)?;
                    let body = |t: &str| format!(r#"{{"topic":"{topic}","target":"{t}"}}"#);
                    let res = seal_registration_refused(
                        c,
                        ah,
                        "/act/subscriptions",
                        &body(&run),
                        &body(&format!("{p}:seal")),
                    );
                    let _ = c.send("DELETE", &format!("/act/{topic}"), &[("authorization", ah)], None);
                    res?;
                }
                Ok::<(), String>(())
            })();
            let _ = c.send("DELETE", &format!("/act/{run}/code"), &[("authorization", ah)], None);
            res
        })
    });
}

fn secrets_seal_checks(r: &mut Runner, ah: &str, bh: &str, has_js: bool) {
    const IDS: [&str; 11] = [
        "OPT/SECRETS-SEAL-FACET",
        "OPT/SECRETS-SEAL-COMPOSE",
        "OPT/SECRETS-SEAL-QUERY",
        "OPT/SECRETS-SEAL-REGISTRATION",
        "OPT/SECRETS-SEAL",
        "OPT/SECRETS-SEAL-IFVERSION",
        "OPT/SECRETS-SEAL-REFUSALS",
        "OPT/SECRETS-SEAL-DISCOVERY",
        "OPT/SECRETS-SEAL-OFF-MOUNT",
        "OPT/SECRETS-SEAL-DEPLOY",
        "OPT/SECRETS-PUT-VALUE",
    ];
    let Some(path) = std::env::var("RESTACT_CONFORMANCE_SECRETS_PATH").ok().filter(|p| !p.is_empty()) else {
        for id in IDS {
            r.skip(id, "needs RESTACT_CONFORMANCE_SECRETS_PATH");
        }
        return;
    };
    secrets_seal_facet_check(r, ah, &path);
    secrets_seal_compose_check(r, ah, has_js);
    secrets_seal_query_check(r, ah, bh);
    let opt = Level::Optional("secrets-management");
    secrets_seal_registration_check(r, ah, has_js);
    let value = serde_json::json!({"value": SEAL_VALUE});

    r.run("OPT/SECRETS-SEAL", opt, |c| {
        with_references(c, ah, |fresh| {
            let p = fresh("seal");
            let mut last = String::new();
            for (step, v) in [("create", SEAL_VALUE), ("rotate", SEAL_VALUE_2)] {
                let version = seal_version(&seal(c, ah, &p, &serde_json::json!({"value": v}), &[])?)
                    .map_err(|e| format!("{step}: {e}"))?;
                if version == last {
                    return Err(format!("{step}: the version did not change from {last}"));
                }
                last = version;
                let g = c.send("GET", &format!("/act/{p}"), &[("authorization", ah)], None)?;
                status(&g, 200).map_err(|e| format!("GET after {step}: {e}"))?;
                if g.body.contains(SEAL_VALUE) || g.body.contains(SEAL_VALUE_2) {
                    return Err(format!("GET after {step} returns the secret value"));
                }
            }
            Ok(())
        })
    });

    r.run("OPT/SECRETS-SEAL-IFVERSION", opt, |c| {
        with_references(c, ah, |fresh| {
            let p = fresh("ifv");
            let at =
                |path: &str, v: &str| seal(c, ah, path, &serde_json::json!({"value": SEAL_VALUE, "ifVersion": v}), &[]);
            let mismatch = |r: Resp, what: &str| -> Result<(), String> {
                status(&r, 412).map_err(|e| format!("{what}: {e}"))?;
                if problem_code(&r) != "precondition-failed" {
                    return Err(format!("{what}: the 412 is not precondition-failed: {}", truncate(&r.body)));
                }
                Ok(())
            };
            let v1 = seal_version(&at(&p, "0")?).map_err(|e| format!("\"0\" on an absent path: {e}"))?;
            let v2 = seal_version(&at(&p, &v1)?).map_err(|e| format!("a matching ifVersion: {e}"))?;
            mismatch(at(&p, &v1)?, "a stale ifVersion")?;
            mismatch(at(&p, "0")?, "\"0\" on a reference that has a value")?;
            seal_version(&at(&p, &v2)?)
                .map_err(|e| format!("after two mismatches the version must be unchanged: {e}"))?;

            let meta = fresh("ifm");
            stored(&c.send(
                "PUT",
                &format!("/act/{meta}"),
                &[("authorization", ah), ("content-type", "application/json")],
                Some(br#"{"label":"x"}"#),
            )?)?;
            seal_version(&at(&meta, "0")?).map_err(|e| format!("\"0\" on a reference with no value: {e}"))?;

            let absent = fresh("ifa");
            mismatch(at(&absent, "1")?, "a version on an absent path")?;
            status(&c.send("GET", &format!("/act/{absent}"), &[("authorization", ah)], None)?, 404)
                .map_err(|e| format!("the refused seal created the reference: {e}"))
        })
    });

    r.run("OPT/SECRETS-SEAL-REFUSALS", opt, |c| {
        with_references(c, ah, |fresh| {
            let p = fresh("ref");
            let version = seal_version(&seal(c, ah, &p, &value, &[])?)?;
            let key = httpv_fresh_key("sealkey");
            let next = serde_json::json!({"value": SEAL_VALUE_2});
            for (what, header) in [
                ("Prefer: respond-async", ("prefer", "respond-async")),
                ("Idempotency-Key", ("idempotency-key", key.as_str())),
                ("If-Match", ("if-match", "*")),
            ] {
                let got = seal(c, ah, &p, &next, &[header])?;
                if got.status != 400 || problem_code(&got) != "invalid-input" {
                    return Err(format!(
                        "a seal with {what} is not 400 invalid-input: {} {}",
                        got.status,
                        truncate(&got.body)
                    ));
                }
            }
            let absent = fresh("refa");
            for (what, body) in [
                ("an unknown member", serde_json::json!({"value": SEAL_VALUE_2, "ifversion": version})),
                ("a number as value", serde_json::json!({"value": 1})),
                ("a null value", serde_json::json!({"value": null})),
            ] {
                for path in [&p, &absent] {
                    let got = seal(c, ah, path, &body, &[])?;
                    status(&got, 400).map_err(|e| format!("a seal with {what}: {e}"))?;
                    if problem_code(&got) != "invalid-input" {
                        return Err(format!("a seal with {what} is not invalid-input: {}", truncate(&got.body)));
                    }
                }
            }
            status(&c.send("GET", &format!("/act/{absent}"), &[("authorization", ah)], None)?, 404)
                .map_err(|e| format!("a refused seal created the reference: {e}"))?;
            seal_version(&seal(c, ah, &p, &serde_json::json!({"value": SEAL_VALUE, "ifVersion": version}), &[])?)
                .map_err(|e| format!("a refused seal changed the version: {e}"))?;
            Ok(())
        })
    });

    if r.anonymous {
        r.skip("OPT/SECRETS-SEAL-DISCOVERY", "needs RESTACT_CONFORMANCE_TOKEN");
    } else {
        r.run("OPT/SECRETS-SEAL-DISCOVERY", opt, |c| {
            let entries = |resp: &Resp| -> Result<Vec<serde_json::Value>, String> {
                status(resp, 200)?;
                Ok(json_of(resp)["verbs"]
                    .as_array()
                    .ok_or("discovery has no verbs array")?
                    .iter()
                    .filter(|e| is_seal_entry(e, &path))
                    .cloned()
                    .collect())
            };
            let own = entries(&c.send("GET", "/.well-known/restact", &[("authorization", ah)], None)?)?;
            if !own.iter().any(|e| e["verb"]["kind"] == "action") {
                return Err(format!("discovery lists no `seal` action whose route covers {path}"));
            }
            let anon = c.anonymous().send("GET", "/.well-known/restact", &[], None)?;
            if anon.status != 401 && !entries(&anon)?.is_empty() {
                return Err("discovery lists `seal` to the anonymous principal".into());
            }
            Ok(())
        });
    }

    r.run("OPT/SECRETS-SEAL-OFF-MOUNT", opt, |c| {
        let p = format!("{}/o", httpv_fresh_key("sealoff"));
        let both = [("idempotency-key", "\"sealoff\""), ("prefer", "respond-async")];
        for extra in [&[][..], &both[..]] {
            let res = seal(c, ah, &p, &value, extra)?;
            status(&res, 404).map_err(|e| format!("seal off the mount {extra:?}: {e}"))?;
            if problem_code(&res) != "not-found" {
                return Err(format!("seal off the mount {extra:?} is not `not-found`: {}", truncate(&res.body)));
            }
        }
        status(&c.send("GET", &format!("/act/{p}"), &[("authorization", ah)], None)?, 404)
            .map_err(|e| format!("seal off the mount stored something: {e}"))
    });

    if has_js {
        r.run("OPT/SECRETS-SEAL-DEPLOY", opt, |c| {
            // The name is reserved at every path, so one path is on the mount and one is off it.
            let paths = [format!("{path}-{}", httpv_fresh_key("dep")), format!("{}/o", httpv_fresh_key("sealdep"))];
            let drop_at = |suffix: &str| {
                for at in &paths {
                    let _ = c.send("DELETE", &format!("/act/{at}{suffix}"), &[("authorization", ah)], None);
                }
            };
            let check = || {
                for at in &paths {
                    // A strict-binding server deploys only on an object that exists.
                    put_obj_as(c, ah, at, r#"{"label":"x"}"#)?;
                    let refused = deploy_kind(c, ah, &format!("{at}:seal"), "action", "&exec=public", PLAIN_SRC_RO)?;
                    client_error(&refused, &format!("a deployment of {at}:seal"))?;
                    // Control: another verb name deploys at the same path.
                    let other = deploy_kind(c, ah, &format!("{at}:rotate"), "action", "&exec=public", PLAIN_SRC_RO)?;
                    status(&other, 201).map_err(|e| format!("control: {at}:rotate: {e}"))?;
                }
                Ok(())
            };
            let result = check();
            drop_at(":seal/code");
            drop_at(":rotate/code");
            drop_at("");
            result
        });
    } else {
        r.skip("OPT/SECRETS-SEAL-DEPLOY", "needs a JavaScript source tier to author the probe verb");
    }

    r.run("OPT/SECRETS-PUT-VALUE", opt, |c| {
        with_references(c, ah, |fresh| {
            let p = fresh("put");
            let hj = [("authorization", ah), ("content-type", "application/json")];
            let refused = |body: String| -> Result<(), String> {
                let r = c.send("PUT", &format!("/act/{p}"), &hj, Some(body.as_bytes()))?;
                status(&r, 400).map_err(|e| format!("PUT of value: {e}"))?;
                let detail = json_of(&r)["detail"].as_str().unwrap_or("").to_string();
                if problem_code(&r) != "invalid-input" || !detail.contains("seal") {
                    return Err(format!("the refusal is not invalid-input naming `seal`: {}", truncate(&r.body)));
                }
                Ok(())
            };
            refused(format!(r#"{{"value":"{SEAL_VALUE}"}}"#))?;
            status(&c.send("GET", &format!("/act/{p}"), &[("authorization", ah)], None)?, 404)
                .map_err(|e| format!("the refused PUT created the reference: {e}"))?;
            stored(&c.send("PUT", &format!("/act/{p}"), &hj, Some(br#"{"label":"x"}"#))?)
                .map_err(|e| format!("control: a metadata PUT on a mount path: {e}"))?;
            refused(format!(r#"{{"value":"{SEAL_VALUE}","label":"y"}}"#))?;
            refused(r#"{"value":null}"#.to_string())?;
            let version = seal_version(&seal(c, ah, &p, &serde_json::json!({"value": SEAL_VALUE}), &[])?)?;
            let absent = fresh("putv");
            for body in [r#"{"version":"9"}"#, r#"{"version":null,"label":"z"}"#] {
                for path in [&p, &absent] {
                    let got = c.send("PUT", &format!("/act/{path}"), &hj, Some(body.as_bytes()))?;
                    status(&got, 400).map_err(|e| format!("PUT of version: {e}"))?;
                    if problem_code(&got) != "invalid-input" {
                        return Err(format!("the PUT of version is not invalid-input: {}", truncate(&got.body)));
                    }
                }
            }
            status(&c.send("GET", &format!("/act/{absent}"), &[("authorization", ah)], None)?, 404)
                .map_err(|e| format!("the refused PUT of version created the reference: {e}"))?;
            seal_version(&seal(c, ah, &p, &serde_json::json!({"value": SEAL_VALUE, "ifVersion": version}), &[])?)
                .map_err(|e| format!("a refused PUT changed the version: {e}"))?;
            let g = c.send("GET", &format!("/act/{p}"), &[("authorization", ah)], None)?;
            status(&g, 200)?;
            if g.body.contains(SEAL_VALUE) || json_of(&g)["label"] != "x" {
                return Err(format!("a refused PUT changed the reference: {}", truncate(&g.body)));
            }
            Ok(())
        })
    });
}

// A reference born at the secrets mount is owner-only: a creating write whose own `$policy` is broader is
// refused and creates nothing, and the reference `seal` creates is owner-only. The harness names a path under the mount in
// RESTACT_CONFORMANCE_SECRETS_PATH (discovery does not advertise it).
fn secrets_birth_checks(r: &mut Runner, ah: &str, bh: &str) {
    let Some(path) = std::env::var("RESTACT_CONFORMANCE_SECRETS_PATH").ok().filter(|p| !p.is_empty()) else {
        r.skip("OPT/SECRETS-BIRTH-POLICY", "needs RESTACT_CONFORMANCE_SECRETS_PATH");
        return;
    };
    r.run("OPT/SECRETS-BIRTH-POLICY", Level::Optional("secrets-management"), |c| {
        let hj = [("authorization", ah), ("content-type", "application/json")];
        let broader = [
            ("public read", r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#),
            ("subject read", r#"{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}"#),
            ("extra writer", r#"{"read":["owner"],"write":["owner","sub:bob"],"delete":["owner"]}"#),
            ("extra deleter", r#"{"read":["owner"],"write":["owner"],"delete":["owner","sub:bob"]}"#),
        ];
        let mut made = Vec::new();
        let res = (|| {
            for (i, (label, policy)) in broader.iter().enumerate() {
                let p = format!("{path}-bp{i}");
                made.push(p.clone());
                let body = format!(r#"{{"$policy":{policy}}}"#);
                let put = c.send("PUT", &format!("/act/{p}"), &hj, Some(body.as_bytes()))?;
                if put.status != 400 || problem_code(&put) != "invalid-input" {
                    return Err(format!(
                        "a creating write with a broader $policy ({label}) is not 400 invalid-input: {} {}",
                        put.status,
                        truncate(&put.body)
                    ));
                }
                status(&c.send("GET", &format!("/act/{p}"), &[("authorization", ah)], None)?, 404)
                    .map_err(|e| format!("the refused creating write ({label}) created the reference: {e}"))?;
            }
            // `seal` takes no policy, so the reference it creates is owner-only too.
            let sealed = format!("{path}-bps");
            made.push(sealed.clone());
            seal_version(&seal(c, ah, &sealed, &serde_json::json!({"value": SEAL_VALUE}), &[])?)
                .map_err(|e| format!("control: seal does not create the reference: {e}"))?;
            status(&c.send("GET", &format!("/act/{sealed}"), &[("authorization", bh)], None)?, 404)
                .map_err(|e| format!("the reference seal created is not owner-only, another caller finds it: {e}"))?;
            // Controls: an owner-only policy stands, and a policy-less create is born owner-only.
            for (i, body) in
                [r#"{"$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}"#, r#"{"label":"x"}"#]
                    .iter()
                    .enumerate()
            {
                let p = format!("{path}-ctl{i}");
                made.push(p.clone());
                stored(&c.send("PUT", &format!("/act/{p}"), &hj, Some(body.as_bytes()))?)
                    .map_err(|e| format!("control: an owner-only creating write is refused: {e}"))?;
                status(&c.send("GET", &format!("/act/{p}"), &[("authorization", bh)], None)?, 404)
                    .map_err(|e| format!("control: the reference is not owner-only, another caller finds it: {e}"))?;
            }
            Ok(())
        })();
        for p in &made {
            let _ = c.send("DELETE", &format!("/act/{p}"), &[("authorization", ah)], None);
        }
        res
    });
}

// A read of a secret reference shows `connectors` and `verifiers` only as the reference stores them, never a default or
// an inherited value (connectors "Destination affinity", http-verbs "The verifiers member").
fn secrets_lists_checks(r: &mut Runner, ah: &str, has_js: bool) {
    let path = std::env::var("RESTACT_CONFORMANCE_SECRETS_PATH").ok().filter(|p| !p.is_empty());
    // The features under which the drafts give `connectors` a meaning; without one it is an ordinary member.
    let listed = ["mediated-egress", "llm-connector", "webhook-connector", "webhook-verification"];
    if !listed.iter().any(|t| r.features.contains(*t)) {
        r.skip("OPT/SECRETS-LISTS-CONNECTORS", &format!("needs one of {}", listed.join(", ")));
    } else if gate(r, "OPT/SECRETS-LISTS-CONNECTORS", "secrets-management")
        && gate(r, "OPT/SECRETS-LISTS-CONNECTORS", "property-inheritance")
        && js_gate(r, has_js, "OPT/SECRETS-LISTS-CONNECTORS", "data-properties")
    {
        match &path {
            None => r.skip("OPT/SECRETS-LISTS-CONNECTORS", "needs RESTACT_CONFORMANCE_SECRETS_PATH"),
            Some(path) => {
                r.run("OPT/SECRETS-LISTS-CONNECTORS", Level::Optional("secrets-management"), |c| {
                    secrets_list_unstored(c, ah, path, "connectors")
                });
            }
        }
    }
    if gate(r, "OPT/SECRETS-LISTS-VERIFIERS", "secrets-management")
        && gate(r, "OPT/SECRETS-LISTS-VERIFIERS", "webhook-verification")
        && gate(r, "OPT/SECRETS-LISTS-VERIFIERS", "property-inheritance")
        && js_gate(r, has_js, "OPT/SECRETS-LISTS-VERIFIERS", "data-properties")
    {
        match &path {
            None => r.skip("OPT/SECRETS-LISTS-VERIFIERS", "needs RESTACT_CONFORMANCE_SECRETS_PATH"),
            Some(path) => {
                r.run("OPT/SECRETS-LISTS-VERIFIERS", Level::Optional("secrets-management"), |c| {
                    secrets_list_unstored(c, ah, path, "verifiers")
                });
            }
        }
    }
}

/// Declares `member` and an ordinary property alike over the folder of `base`, then reads a reference there. The
/// ordinary property shows what a read does with a default and an inherited value, so an absent `member` means something.
fn secrets_list_unstored(c: &Client, ah: &str, base: &str, member: &str) -> Result<(), String> {
    let (folder, _) = base.rsplit_once('/').ok_or("RESTACT_CONFORMANCE_SECRETS_PATH names no parent path")?;
    let u = run_uid();
    let (reference, label) = (format!("{base}-lists-{u}"), format!("conflists{u}"));
    let carrier = format!("{folder}/%7Bid%7D:lists{u}");
    let h = [("authorization", ah), ("content-type", "application/json")];
    let auth = [("authorization", ah)];
    let folder_uri = format!("/act/{folder}");
    // Read before the deploy, which may create the folder's object. A stored one is the operator's: left alone.
    let above = c.send("GET", &folder_uri, &auth, None)?;
    if above.status == 200 {
        return Err(format!("{UNAVAILABLE}{folder} already holds an object, which this check would change"));
    }
    status(&above, 404).map_err(|e| format!("control: GET {folder_uri}: {e}"))?;
    deploy_js_as(c, ah, &carrier, br#"function invoke(i){ return "{}"; }"#)?;
    let res = (|| {
        props_exposed_as(c, ah, &carrier, &["PUT"])?;
        // Each value is the JSON text of a list, as the member holds it.
        let list = |tag: &str| {
            let name = format!("{reference}-{tag}");
            if member == "verifiers" {
                serde_json::json!([{"route": format!("{name}:hook"), "owner": "conformance"}]).to_string()
            } else {
                serde_json::json!([name]).to_string()
            }
        };
        let acl = serde_json::json!({"read": ["public"], "write": ["owner"]});
        let declare = |name: &str, default: String| serde_json::json!({"name": name, "inherit": true, "default": default, "acl": acl});
        let decls = serde_json::json!({"dataProperties": [
            declare(member, list("default")),
            declare(&label, "from-default".into()),
        ]});
        let props = format!("/act/{carrier}/props");
        status(&c.send("PUT", &props, &h, Some(decls.to_string().as_bytes()))?, 204)
            .map_err(|e| format!("declaring {member}: {e}"))?;
        let uri = format!("/act/{reference}");
        stored(&c.send("PUT", &uri, &h, Some(br#"{"note":"conformance"}"#))?)?;
        let read = |want_label: &str, what: &str| -> Result<serde_json::Value, String> {
            let got = c.send("GET", &uri, &auth, None)?;
            status(&got, 200)?;
            let v = json_of(&got);
            if v[&label] != want_label {
                return Err(format!(
                    "control: {what} of an ordinary property does not show in a read of the reference: {}",
                    truncate(&got.body)
                ));
            }
            Ok(v)
        };
        if !read("from-default", "a declared default")?[member].is_null() {
            return Err(format!("a read of the reference shows a declared default as `{member}`"));
        }
        let above = serde_json::json!({ label.as_str(): "from-ancestor", member: list("ancestor") });
        stored(&c.send("PUT", &folder_uri, &h, Some(above.to_string().as_bytes()))?)?;
        if !read("from-ancestor", "an inherited value")?[member].is_null() {
            return Err(format!("a read of the reference shows an inherited value as `{member}`"));
        }
        let own = list("own");
        let body = serde_json::json!({ member: own }).to_string();
        stored(&c.send("PUT", &uri, &h, Some(body.as_bytes()))?)?;
        if read("from-ancestor", "an inherited value")?[member] != own.as_str() {
            return Err(format!("a read of the reference does not show the `{member}` it stores"));
        }
        Ok(())
    })();
    // Other checks share this mount: the reference, the folder's values and the declarations all go.
    let _ = c.send("DELETE", &format!("/act/{reference}"), &auth, None);
    let _ = c.send("DELETE", &folder_uri, &auth, None);
    let _ = c.send("PUT", &format!("/act/{carrier}/props"), &h, Some(br#"{"dataProperties":[]}"#));
    let _ = c.send("DELETE", &format!("/act/{carrier}/code"), &auth, None);
    res
}

fn deleg_more_checks(r: &mut Runner, ah: &str, bh: &str, latency_secs: u64, has_js: bool) {
    const GRANTS: &str = "/act/tokens/grants";
    let opt = Level::Optional("delegated-tokens");
    let wait = || std::thread::sleep(std::time::Duration::from_secs(latency_secs));
    let groups = std::env::var("RESTACT_TOKEN_GROUPS").ok().filter(|s| !s.is_empty()).map(|g| format!("Bearer {g}"));
    let feat = |t: &str| r.features.contains(t);
    // A server that admits delegated tokens at /mcp (ADR-0188) is held to AUTHZ/DELEG-MCP-* instead of the refusal.
    let mcp_refuses_delegated = feat("mcp-facet") && !feat("mcp-delegated-tokens");
    let (has_hist, has_sched, has_subs, has_sse, has_mcp, has_hooks, has_ti, has_secrets, has_ro) = (
        feat("verb-history"),
        feat("schedules"),
        feat("verb-subscriptions"),
        feat("event-subscriptions"),
        mcp_refuses_delegated,
        feat("lifecycle-hooks"),
        feat("targeted-invalidation"),
        feat("secrets-management"),
        feat("runs-as-owner"),
    );
    let any = |c: &Client| c.anonymous();

    r.run("AUTHZ/DELEG-REVOKE", opt, |c| {
        let reap = Reap::new();
        let res = (|| {
            put_obj_as(c, ah, "dgrv/o", r#"{"s":"v","$policy":{"read":["owner"]}}"#)?;
            let (g, dt, _v) = grant_and_exchange(c, &reap, ah, "bob", bh, "")?;
            let h = [("authorization", dt.as_str())];
            status(&any(c).send("GET", "/act/dgrv/o", &h, None)?, 200)?;
            grants_status(&grants_req(c, "DELETE", &format!("{GRANTS}/{g}"), Some(ah), None)?, 204)?;
            wait();
            // Not a cached success: the very next request is 401, and so is a fresh exchange.
            status(&any(c).send("GET", "/act/dgrv/o", &h, None)?, 401)?;
            status(&exchange_raw(c, &g, raw_token(bh), TT_ACCESS, None)?, 401)
        })();
        reap.reap(c);
        res
    });

    r.run("AUTHZ/DELEG-EXPIRE", opt, |c| {
        let reap = Reap::new();
        let res = (|| {
            put_obj_as(c, ah, "dgex/o", r#"{"s":"v","$policy":{"read":["owner"]}}"#)?;
            let (_g, dt, _v) = grant_and_exchange(c, &reap, ah, "bob", bh, r#","ttl_seconds":2"#)?;
            let h = [("authorization", dt.as_str())];
            status(&any(c).send("GET", "/act/dgex/o", &h, None)?, 200)?;
            std::thread::sleep(std::time::Duration::from_secs(5 + latency_secs));
            status(&any(c).send("GET", "/act/dgex/o", &h, None)?, 401)
        })();
        reap.reap(c);
        res
    });

    r.run("AUTHZ/DELEG-CEILING", opt, |c| {
        let reap = Reap::new();
        let res = (|| {
            put_obj_as(c, ah, "dgce/alices", r#"{"s":"a","$policy":{"read":["owner"]}}"#)?;
            put_obj_as(c, bh, "dgce/bobs", r#"{"s":"b","$policy":{"read":["owner"]}}"#)?;
            let (_g, dt, _v) = grant_and_exchange(c, &reap, ah, "bob", bh, "")?;
            let h = [("authorization", dt.as_str())];
            status(&any(c).send("GET", "/act/dgce/alices", &h, None)?, 200)?;
            // The actor adds nothing: an object only bob may read is refused through alice's grant.
            let bobs = any(c).send("GET", "/act/dgce/bobs", &h, None)?;
            if bobs.status == 200 {
                return Err("alice's delegated token read an object only bob may read".into());
            }
            status(&any(c).send("GET", "/act/dgce/bobs", &[("authorization", bh)], None)?, 200)?;
            if let Some(g) = &groups {
                put_obj_as(c, bh, "dgce/grp", r#"{"s":"g","$policy":{"read":["group:builders"]}}"#)?;
                // Through a grant whose SUBJECT is the groups principal, the group-gated object is readable.
                let (_g2, dt2, _v2) = grant_and_exchange(c, &reap, g, "bob", bh, "")?;
                status(&any(c).send("GET", "/act/dgce/grp", &[("authorization", dt2.as_str())], None)?, 200)?;
                // Through alice's grant to the groups principal, it is not: the actor's groups never join the snapshot.
                let (_g3, dt3, _v3) = grant_and_exchange(c, &reap, ah, "gina", g, "")?;
                let res = any(c).send("GET", "/act/dgce/grp", &[("authorization", dt3.as_str())], None)?;
                if res.status == 200 {
                    return Err("the actor's groups joined the delegated snapshot".into());
                }
            }
            Ok(())
        })();
        reap.reap(c);
        res
    });

    if has_js {
        r.run("AUTHZ/DELEG-READONLY", opt, |c| {
            let reap = Reap::new();
            let res = (|| {
                put_obj_as(c, ah, "dgro/o", r#"{"s":"v"}"#)?;
                deploy_replaced(&deploy_kind(c, ah, "dgro:act", "action", "&exec=public", PLAIN_SRC_RO)?)?;
                deploy_replaced(&deploy_kind(c, ah, "dgro:fn", "function", "&exec=public", PLAIN_SRC_RO)?)?;
                let (g, dt, _v) = grant_and_exchange(c, &reap, ah, "bob", bh, "")?;
                let hj = [("authorization", dt.as_str()), ("content-type", "application/json")];
                let hs = [("authorization", dt.as_str())];
                let hjs = [("authorization", dt.as_str()), ("content-type", "text/javascript")];
                // The same token reads and runs a function (200).
                status(&any(c).send("GET", "/act/dgro:fn", &hs, None)?, 200)?;
                is_delegation_bound(&any(c).send("PUT", "/act/dgro/o", &hj, Some(br#"{"s":"x"}"#))?)?;
                is_delegation_bound(&any(c).send("DELETE", "/act/dgro/o", &hs, None)?)?;
                is_delegation_bound(&any(c).send(
                    "PUT",
                    "/act/dgro:act/policy",
                    &hj,
                    Some(br#"{"execute":["public"]}"#),
                )?)?;
                is_delegation_bound(&any(c).send(
                    "POST",
                    "/act/modules?verb=dgro:new&kind=action&lang=text/javascript&wall_ms=30000",
                    &hjs,
                    Some(PLAIN_SRC_RO),
                )?)?;
                is_delegation_bound(&any(c).send("POST", "/act/dgro:act", &hs, Some(b"x"))?)?;
                if has_hist {
                    // A second version so there is something to roll back to; it replaces the first.
                    deploy_replaced(&deploy_kind(c, ah, "dgro:act", "action", "&exec=public", PLAIN_SRC_RO2)?)?;
                    let hist = any(c).send("GET", "/act/dgro:act/history", &[("authorization", ah)], None)?;
                    status(&hist, 200)?;
                    let sha = json_of(&hist)["history"][0]["sha256"].as_str().ok_or("no rollback target")?.to_string();
                    let body = format!(r#"{{"sha256":"{sha}"}}"#);
                    is_delegation_bound(&any(c).send("POST", "/act/dgro:act/rollback", &hj, Some(body.as_bytes()))?)?;
                }
                // A server that accepts one of these leaves it behind, so alice removes it.
                if has_sched {
                    let body = br#"{"target":"dgro:act","intervalSeconds":3600}"#;
                    let made = any(c).send("POST", "/act/schedules", &hj, Some(body))?;
                    reap.add_registration(ah, "schedules", &made);
                    is_delegation_bound(&made)?;
                }
                if has_subs {
                    let body = br#"{"topic":"dgro/o","target":"dgro:act"}"#;
                    let made = any(c).send("POST", "/act/subscriptions", &hj, Some(body))?;
                    reap.add_registration(ah, "subscriptions", &made);
                    is_delegation_bound(&made)?;
                }
                // Nothing above changed anything; and after PATCH read_only:false the same token's PUT works.
                grants_status(
                    &grants_req(c, "PATCH", &format!("{GRANTS}/{g}"), Some(ah), Some(r#"{"read_only":false}"#))?,
                    200,
                )?;
                wait();
                stored(&any(c).send("PUT", "/act/dgro/o", &hj, Some(br#"{"s":"after"}"#))?)
            })();
            reap.reap(c);
            res
        });
    } else {
        r.skip("AUTHZ/DELEG-READONLY", "needs a JS source tier");
    }

    r.run("AUTHZ/DELEG-REFUSED-SURFACES", opt, |c| {
        let reap = Reap::new();
        let res = (|| {
            put_obj_as(c, ah, "dgrs/o", r#"{"s":"v"}"#)?;
            let (_g, dt, _v) = grant_and_exchange(c, &reap, ah, "bob", bh, r#","read_only":false"#)?;
            let mut checked = 0;
            if has_sse {
                // Control: alice's own bearer is not refused (status before any stream is the gate).
                let h = [("authorization", dt.as_str()), ("accept", "text/event-stream")];
                status(&any(c).send("GET", "/act/dgrs/o", &h, None)?, 403)?;
                checked += 1;
            }
            if has_mcp {
                // The MCP draft decides per tool call: the request is answered 200 and the tool result is the
                // refusal, a 403 `delegation-bound` problem; a transport-level 403 is not that.
                let call =
                    br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_verbs","arguments":{}}}"#;
                let mcp = |auth: &str| {
                    let h = [
                        ("authorization", auth),
                        ("content-type", "application/json"),
                        ("accept", "application/json, text/event-stream"),
                        ("mcp-protocol-version", "2025-06-18"),
                    ];
                    any(c).send("POST", "/mcp", &h, Some(call))
                };
                let own = mcp(ah)?;
                status(&own, 200)?;
                // `isError` is optional and defaults to false.
                if httpv_mcp_result(&own)?["isError"].as_bool() == Some(true) {
                    return Err(format!(
                        "control: the subject's own bearer was refused on /mcp: {}",
                        truncate(&own.body)
                    ));
                }
                let refused = mcp(dt.as_str())?;
                status(&refused, 200)?;
                let v = httpv_mcp_result(&refused)?;
                let sc = &v["structuredContent"];
                if v["isError"].as_bool() != Some(true)
                    || sc["restact_code"] != serde_json::json!("delegation-bound")
                    || sc["status"] != serde_json::json!(403)
                {
                    return Err(format!(
                        "a delegated token's tools/call is not a 403 delegation-bound tool error: {}",
                        truncate(&refused.body)
                    ));
                }
                checked += 1;
            }
            // The reference host's operator route, when it exists at all.
            let own = any(c).send("POST", "/admin/checkpoint", &[("authorization", ah)], None)?;
            if own.status != 404 {
                status(&any(c).send("POST", "/admin/checkpoint", &[("authorization", dt.as_str())], None)?, 403)?;
                checked += 1;
            }
            if checked == 0 {
                return Err("no refused surface is exposed by this server to check".into());
            }
            Ok(())
        })();
        reap.reap(c);
        res
    });

    // AUTHZ/DELEG-SECRET-VALUE needs the secrets mount's path, which discovery does not
    // advertise: the harness names a path under it in RESTACT_CONFORMANCE_SECRETS_PATH.
    match std::env::var("RESTACT_CONFORMANCE_SECRETS_PATH").ok().filter(|p| !p.is_empty()) {
        Some(path) if has_secrets => {
            r.run("AUTHZ/DELEG-SECRET-VALUE", opt, |c| {
                let reap = Reap::new();
                let res = (|| {
                    let (_g, dt, _v) = grant_and_exchange(c, &reap, ah, "bob", bh, r#","read_only":false"#)?;
                    let hj = [("authorization", dt.as_str()), ("content-type", "application/json")];
                    let p = format!("{path}-{}", httpv_fresh_key("deleg"));
                    let value = serde_json::json!({"value": SEAL_VALUE});
                    let res = (|| {
                        is_delegation_bound(&seal(&any(c), &dt, &p, &value, &[])?)?;
                        status(&any(c).send("GET", &format!("/act/{p}"), &[("authorization", ah)], None)?, 404)?;
                        // Control: the subject's own bearer seals the same path.
                        seal_version(&seal(&any(c), ah, &p, &value, &[])?)?;
                        // A metadata-only create is allowed.
                        stored(&any(c).send("PUT", &format!("/act/{p}-meta"), &hj, Some(br#"{"label":"x"}"#))?)
                    })();
                    for made in [p.clone(), format!("{p}-meta")] {
                        let _ = any(c).send("DELETE", &format!("/act/{made}"), &[("authorization", ah)], None);
                    }
                    res
                })();
                reap.reap(c);
                res
            });
        }
        _ => r.skip("AUTHZ/DELEG-SECRET-VALUE", "needs secrets-management and RESTACT_CONFORMANCE_SECRETS_PATH"),
    }

    // TRACES: $owner is the subject; the history entry names the actor (deployedVia) and no
    // grant; the event payload of a delegated data-plane write carries `actor`. The payload is
    // observed through an onCreate hook, which receives it as its input.
    if has_js && has_hist && has_ti && has_hooks {
        r.run("AUTHZ/DELEG-TRACES", opt, |c| {
            // `onCreate` needs objects that do not exist yet.
            let uid = run_uid();
            let (mine, deleg) = (format!("dgtr/own-{uid}"), format!("dgtr/deleg-{uid}"));
            let reap = Reap::new();
            let res = (|| {
                put_obj_as(c, ah, "dgtrm/mark", r#"{"s":"v"}"#)?;
                let hook = br#"function invoke(i){ obj.setAt("dgtrm/mark","ev",i); return "ok"; }"#;
                deploy_replaced(&deploy_kind(c, ah, "dgtr/%7Bid%7D:onCreate", "action", "", hook)?)?;
                // Control: alice's own create publishes no actor.
                put_obj_as(c, ah, &mine, r#"{"v":"1"}"#)?;
                if !poll_body(c, ah, "dgtrm/mark", &mine, 15)? {
                    return Err("control: alice's own hook did not fire".into());
                }
                let ev = |c: &Client| -> serde_json::Value {
                    let m = any(c).send("GET", "/act/dgtrm/mark", &[("authorization", ah)], None).ok();
                    m.and_then(|m| serde_json::from_str::<serde_json::Value>(&m.body).ok())
                        .and_then(|v| v["ev"].as_str().and_then(|e| serde_json::from_str(e).ok()))
                        .unwrap_or(serde_json::Value::Null)
                };
                let own = ev(c);
                if own.get("actor").is_some() || own["subject"] != "alice" {
                    return Err(format!("an ordinary write's event has subject alice and no actor: {own}"));
                }
                let (g, dt, _v) = grant_and_exchange(c, &reap, ah, "bob", bh, r#","read_only":false"#)?;
                let hj = [("authorization", dt.as_str()), ("content-type", "application/json")];
                stored(&any(c).send("PUT", &format!("/act/{deleg}"), &hj, Some(br#"{"v":"1"}"#))?)?;
                if !poll_body(c, ah, "dgtrm/mark", &deleg, 15)? {
                    return Err("the hook did not fire for the delegated create".into());
                }
                let e = ev(c);
                if e["actor"] != "bob" || e["subject"] != "alice" || e.to_string().contains(&g) {
                    return Err(format!(
                        "the delegated write's event must carry actor=bob beside subject=alice and no grant id: {e}"
                    ));
                }
                // $owner of the delegated create is alice.
                let pol = any(c).send("GET", &format!("/act/{deleg}?meta=policy"), &[("authorization", ah)], None)?;
                status(&pol, 200)?;
                if json_of(&pol)["owner"] != "alice" {
                    return Err(format!("$owner of a delegated create must be the subject: {}", truncate(&pol.body)));
                }
                // The history entry of a delegated deploy: deployedVia = bob, no grant id.
                deploy_replaced(&deploy_kind(c, &dt, "dgtr:act", "action", "&exec=public", PLAIN_SRC_RO)?)?;
                // A second delegated deploy, so the first version lands in the history.
                deploy_replaced(&deploy_kind(c, &dt, "dgtr:act", "action", "&exec=public", PLAIN_SRC_RO2)?)?;
                let hist = any(c).send("GET", "/act/dgtr:act/history", &[("authorization", ah)], None)?;
                status(&hist, 200)?;
                if json_of(&hist)["history"][0]["deployedVia"] != "bob" || hist.body.contains(&g) {
                    return Err(format!("history: deployedVia = bob and no grant id: {}", truncate(&hist.body)));
                }
                Ok(())
            })();
            reap.reap(c);
            res
        });
    } else {
        r.skip("AUTHZ/DELEG-TRACES", "needs a JS tier, verb-history, targeted-invalidation and lifecycle-hooks");
    }

    // REGISTRATION: a subscription and a schedule registered under the grant fire while it is
    // live and are skipped once the grant is read-only (target is an action) and after DELETE.
    // Timing: the schedule runs at the server's minimum interval (10 s by default, so about 75 s;
    // 2 s under the harness) and each quiet window is that interval plus the longest invocation.
    if has_js && has_sched && has_subs {
        r.run("AUTHZ/DELEG-REGISTRATION", opt, |c| {
            let own = own_owner_auth("RESTACT_TOKEN_DELEG_REG", ah);
            let ah = own.as_str();
            // Counters an earlier run left would satisfy "fired at least once".
            let uid = run_uid();
            let (timed, subbed) = (format!("dgrgs-{uid}"), format!("dgrgb-{uid}"));
            let (tick, onev) = (format!("{timed}:tick"), format!("{subbed}:onev"));
            let reap = Reap::new();
            let res = (|| {
                put_obj_as(c, ah, "dgrg/topic", r#"{"x":"0"}"#)?;
                status(&deploy_kind(c, ah, &tick, "action", "&exec=public", COUNT_SRC)?, 201)?;
                status(&deploy_kind(c, ah, &onev, "action", "&exec=public", COUNT_SRC)?, 201)?;
                let (g, dt, _v) = grant_and_exchange(c, &reap, ah, "bob", bh, r#","read_only":false"#)?;
                let hj = [("authorization", dt.as_str()), ("content-type", "application/json")];
                let interval = schedule_interval_secs(c, &reap, ah, &hj, &tick)?;
                let quiet = quiet_window_secs(interval);
                let sched = any(c).send("POST", "/act/schedules", &hj, Some(format!(r#"{{"target":"{tick}","intervalSeconds":{interval}}}"#).as_bytes()))?;
                reap.add_registration(ah, "schedules", &sched);
                status(&sched, 201)?;
                let body = format!(r#"{{"topic":"dgrg/topic","target":"{onev}"}}"#);
                let sub = any(c).send("POST", "/act/subscriptions", &hj, Some(body.as_bytes()))?;
                reap.add_registration(ah, "subscriptions", &sub);
                status(&sub, 201)?;
                let bump = |c: &Client, v: &str| put_obj_as(c, ah, "dgrg/topic", &format!(r#"{{"x":"{v}"}}"#));
                // Live: both fire. These windows are upper bounds that break early; process-isolation
                // firing latency was measured at 11-27 s under load.
                bump(c, "1")?;
                if !wait_n(c, ah, &subbed, 1, 30)? {
                    return Err("the subscription did not fire while the grant was live".into());
                }
                if !wait_n(c, ah, &timed, 1, 45)? {
                    return Err("the schedule did not fire while the grant was live".into());
                }
                // Read-only: both are skipped.
                grants_status(&grants_req(c, "PATCH", &format!("{GRANTS}/{g}"), Some(ah), Some(r#"{"read_only":true}"#))?, 200)?;
                let patched = now_unix();
                wait();
                wait_claim_after(c, ah, &tick, patched, 60)?;
                let (sn, bn) = match settled_counts(c, ah, &[&timed, &subbed])?[..] {
                    [s, b] => (s, b),
                    _ => unreachable!(),
                };
                bump(c, "2")?;
                std::thread::sleep(std::time::Duration::from_secs(quiet));
                let (s2, b2) = (read_n(c, ah, &timed)?, read_n(c, ah, &subbed)?);
                if s2 != sn || b2 != bn {
                    return Err(format!(
                        "a registration fired under a read-only grant (target is an action): {timed} {sn} -> {s2}, {subbed} {bn} -> {b2}"
                    ));
                }
                // Deleted: both are skipped for good.
                grants_status(&grants_req(c, "PATCH", &format!("{GRANTS}/{g}"), Some(ah), Some(r#"{"read_only":false}"#))?, 200)?;
                grants_status(&grants_req(c, "DELETE", &format!("{GRANTS}/{g}"), Some(ah), None)?, 204)?;
                let deleted = now_unix();
                wait();
                wait_claim_after(c, ah, &tick, deleted, 60)?;
                let (sn, bn) = match settled_counts(c, ah, &[&timed, &subbed])?[..] {
                    [s, b] => (s, b),
                    _ => unreachable!(),
                };
                bump(c, "3")?;
                std::thread::sleep(std::time::Duration::from_secs(quiet));
                let (s2, b2) = (read_n(c, ah, &timed)?, read_n(c, ah, &subbed)?);
                if s2 != sn || b2 != bn {
                    return Err(format!("a registration fired after its grant was deleted: {timed} {sn} -> {s2}, {subbed} {bn} -> {b2}"));
                }
                Ok(())
            })();
            reap.reap(c);
            res
        });
    } else {
        r.skip("AUTHZ/DELEG-REGISTRATION", "needs a JS tier, schedules and verb-subscriptions");
    }

    // ELEVATED-DOOR, schedule leg: bob's own schedule targeting the stamped action stops with
    // the grant and STAYS stopped after the owner's re-save (it recorded the grant).
    if has_js && has_sched && has_ro {
        r.run("AUTHZ/DELEG-ELEVATED-DOOR-SCHEDULE", opt, |c| {
            let own = own_owner_auth("RESTACT_TOKEN_DELEG_DOOR", ah);
            let ah = own.as_str();
            // A counter an earlier run left would satisfy "fired at least once".
            let counter = format!("dgds-{}", run_uid());
            let act = format!("{counter}:act");
            let reap = Reap::new();
            let res = (|| {
                let (g, dt, _v) = grant_and_exchange(c, &reap, ah, "bob", bh, r#","read_only":false"#)?;
                status(&deploy_kind(c, &dt, &act, "action", "&runs_as=owner&exec=public", COUNT_SRC)?, 201)?;
                let hb = [("authorization", bh), ("content-type", "application/json")];
                let interval = schedule_interval_secs(c, &reap, bh, &hb, &act)?;
                let quiet = quiet_window_secs(interval);
                let sched = any(c).send(
                    "POST",
                    "/act/schedules",
                    &hb,
                    Some(format!(r#"{{"target":"{act}","intervalSeconds":{interval}}}"#).as_bytes()),
                )?;
                reap.add_registration(bh, "schedules", &sched);
                status(&sched, 201)?;
                // Upper bound that breaks early; process-isolation firing latency was measured at 11-27 s under load.
                if !wait_n(c, ah, &counter, 1, 45)? {
                    return Err("bob's schedule did not fire while the grant was live".into());
                }
                // Read-only: skipped.
                grants_status(
                    &grants_req(c, "PATCH", &format!("{GRANTS}/{g}"), Some(ah), Some(r#"{"read_only":true}"#))?,
                    200,
                )?;
                let patched = now_unix();
                wait();
                wait_claim_after(c, bh, &act, patched, 60)?;
                let n1 = settled_counts(c, ah, &[&counter])?[0];
                std::thread::sleep(std::time::Duration::from_secs(quiet));
                let now = read_n(c, ah, &counter)?;
                if now != n1 {
                    return Err(format!(
                        "bob's schedule fired against a stamped action under a read-only grant: {counter} {n1} -> {now}"
                    ));
                }
                // Deleted: still skipped. Writable again first, so only the DELETE can keep it skipped.
                grants_status(
                    &grants_req(c, "PATCH", &format!("{GRANTS}/{g}"), Some(ah), Some(r#"{"read_only":false}"#))?,
                    200,
                )?;
                grants_status(&grants_req(c, "DELETE", &format!("{GRANTS}/{g}"), Some(ah), None)?, 204)?;
                let deleted = now_unix();
                wait();
                wait_claim_after(c, bh, &act, deleted, 60)?;
                let n1 = settled_counts(c, ah, &[&counter])?[0];
                std::thread::sleep(std::time::Duration::from_secs(quiet));
                let now = read_n(c, ah, &counter)?;
                if now != n1 {
                    return Err(format!("bob's schedule fired after the grant was deleted: {counter} {n1} -> {now}"));
                }
                // the owner's re-save un-pauses bob's own invocation, but the schedule stays skipped.
                let pol = any(c).send("GET", &format!("/act/{act}/policy"), &[("authorization", ah)], None)?;
                status(&pol, 200)?;
                let ha = [("authorization", ah), ("content-type", "application/json")];
                policy_written(&any(c).send("PUT", &format!("/act/{act}/policy"), &ha, Some(pol.body.as_bytes()))?)?;
                status(&any(c).send("POST", &format!("/act/{act}"), &[("authorization", bh)], Some(b"x"))?, 200)?;
                let n2 = read_n(c, ah, &counter)?;
                std::thread::sleep(std::time::Duration::from_secs(quiet));
                let now = read_n(c, ah, &counter)?;
                if now != n2 {
                    return Err(format!(
                        "bob's schedule resumed after the owner's re-save (it recorded the grant): {counter} {n2} -> {now}"
                    ));
                }
                Ok(())
            })();
            reap.reap(c);
            res
        });
    } else {
        r.skip("AUTHZ/DELEG-ELEVATED-DOOR-SCHEDULE", "needs a JS tier, schedules and runs-as-owner");
    }
}

const PLAIN_SRC_RO: &[u8] = br#"function invoke(i){ return "plain"; }"#;
const PLAIN_SRC_RO2: &[u8] = br#"function invoke(i){ return "plain2"; }"#;

// ---- ADR-0109 D9/D10: the provenance facet and the event actor in frames ---------
//
// AUTHZ/DELEG-PROVENANCE is gated on `object-provenance` (the facet's own token, D10 "Why a
// separate token"). AUTHZ/DELEG-EVENT-ACTOR-FRAMES is gated on `identity-actor` (D9: writes in
// every frame D6 binds carry the actor on a server advertising it), plus `targeted-invalidation`,
// `lifecycle-hooks` and a JS tier to observe the payload. Both also need `delegated-tokens`.

/// The run ids handed out, so [`deployed`] can tell a new route from a fixed one.
static RUN_IDS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn issued(id: String) -> String {
    RUN_IDS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(id.clone());
    id
}

/// A path component unique to this run, so a persistent server's earlier objects cannot make
/// "fresh object" assertions lie.
fn run_uid() -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    issued(format!("{t:x}"))
}

/// One `created`/`updated` member of a provenance body: only `subject`, `actor`, `at`; the given
/// subject; the given actor (`None` = absent).
fn check_prov_member(body: &serde_json::Value, member: &str, subject: &str, actor: Option<&str>) -> Result<(), String> {
    let m = body[member].as_object().ok_or_else(|| format!("no `{member}` object in {body}"))?;
    for k in m.keys() {
        if !matches!(k.as_str(), "subject" | "actor" | "at") {
            return Err(format!("`{member}` carries `{k}` (only subject, actor, at): {body}"));
        }
    }
    if m.get("subject").and_then(|v| v.as_str()) != Some(subject) {
        return Err(format!("`{member}.subject` must be {subject}: {body}"));
    }
    if m.get("actor").and_then(|v| v.as_str()) != actor {
        return Err(format!("`{member}.actor` must be {actor:?} (None = absent): {body}"));
    }
    let at = m.get("at").and_then(|v| v.as_str()).unwrap_or("");
    if at.len() != 20 || !at.ends_with('Z') || at.as_bytes()[10] != b'T' {
        return Err(format!("`{member}.at` must be an RFC 3339 UTC instant: {body}"));
    }
    Ok(())
}

fn deleg_provenance_checks(r: &mut Runner, ah: &str, bh: &str, has_js: bool) {
    let groups = std::env::var("RESTACT_TOKEN_GROUPS").ok().filter(|s| !s.is_empty()).map(|g| format!("Bearer {g}"));
    let feat = |t: &str| r.features.contains(t);
    let (has_deleg, has_ti, has_hooks) =
        (feat("delegated-tokens"), feat("targeted-invalidation"), feat("lifecycle-hooks"));
    let any = |c: &Client| c.anonymous();

    if has_deleg {
        r.run("AUTHZ/DELEG-PROVENANCE", Level::Optional("object-provenance"), |c| {
            let reap = Reap::new();
            let res = (|| {
                let u = run_uid();
                let (own, dlg, private) = (format!("dgpv{u}/own"), format!("dgpv{u}/deleg"), format!("dgpv{u}/priv"));
                let facet = |auth: &str, path: &str| {
                    any(c).send("GET", &format!("/act/{path}?meta=provenance"), &[("authorization", auth)], None)
                };
                // alice's own write: subject only.
                put_obj_as(c, ah, &own, r#"{"v":"1"}"#)?;
                let f = facet(ah, &own)?;
                status(&f, 200)?;
                let b = json_of(&f);
                check_prov_member(&b, "created", "alice", None)?;
                check_prov_member(&b, "updated", "alice", None)?;
                // A delegated create and update carry the actor beside the subject.
                let (g, dt, _v) = grant_and_exchange(c, &reap, ah, "bob", bh, r#","read_only":false"#)?;
                let hj = [("authorization", dt.as_str()), ("content-type", "application/json")];
                stored(&any(c).send("PUT", &format!("/act/{dlg}"), &hj, Some(br#"{"v":"1"}"#))?)?;
                let f = facet(ah, &dlg)?;
                status(&f, 200)?;
                let b = json_of(&f);
                check_prov_member(&b, "created", "alice", Some("bob"))?;
                check_prov_member(&b, "updated", "alice", Some("bob"))?;
                if f.body.contains(&g) {
                    return Err(format!("a grant id appeared in the facet: {}", truncate(&f.body)));
                }
                // A delegated UPDATE of alice's own object: `updated` gains the actor, `created` keeps none.
                stored(&any(c).send("PUT", &format!("/act/{own}"), &hj, Some(br#"{"v":"2"}"#))?)?;
                let f = facet(ah, &own)?;
                status(&f, 200)?;
                let b = json_of(&f);
                check_prov_member(&b, "created", "alice", None)?;
                check_prov_member(&b, "updated", "alice", Some("bob"))?;
                if f.body.contains(&g) {
                    return Err(format!("a grant id appeared in the facet: {}", truncate(&f.body)));
                }
                // A later ordinary write by alice: the actor does not stick.
                put_obj_as(c, ah, &own, r#"{"v":"3"}"#)?;
                let f = facet(ah, &own)?;
                status(&f, 200)?;
                check_prov_member(&json_of(&f), "updated", "alice", None)?;
                // Read-gated exactly like a GET: a stranger gets the object's own refusal.
                if let Some(stranger) = &groups {
                    put_obj_as(c, ah, &private, r#"{"v":"1","$policy":{"read":["owner"]}}"#)?;
                    let get = any(c).send("GET", &format!("/act/{private}"), &[("authorization", stranger)], None)?;
                    if get.status == 200 {
                        return Err("control: the stranger must not read the private object".into());
                    }
                    let fct = facet(stranger, &private)?;
                    if fct.status != get.status || problem_code(&fct) != problem_code(&get) {
                        return Err(format!(
                            "the stranger's facet must answer as GET does ({} {}): {} {}",
                            get.status,
                            problem_code(&get),
                            fct.status,
                            truncate(&fct.body)
                        ));
                    }
                }
                Ok(())
            })();
            reap.reap(c);
            res
        });
    } else {
        r.skip("AUTHZ/DELEG-PROVENANCE", "needs delegated-tokens");
    }

    if has_deleg && has_js && has_ti && has_hooks {
        r.run("AUTHZ/DELEG-EVENT-ACTOR-FRAMES", Level::Optional("identity-actor"), |c| {
            let reap = Reap::new();
            let res = (|| {
                let u = run_uid();
                let (mark, tgt, act) = (format!("dgef{u}/mark"), format!("dgef{u}/tgt"), format!("dgef{u}/act"));
                put_obj_as(c, ah, &mark, r#"{"s":"v"}"#)?;
                put_obj_as(c, ah, &tgt, r#"{"v":"1"}"#)?;
                put_obj_as(c, ah, &act, r#"{"v":"1"}"#)?;
                // The action writes `tgt` from inside its frame, a different value each call.
                let writer = format!(
                    r#"function invoke(i){{ var n=Number(obj.get("n")||"0")+1; obj.set("n",String(n)); obj.setAt("{tgt}","k",String(n)); return String(n); }}"#
                );
                status(&deploy_kind(c, ah, &format!("{act}:run"), "action", "", writer.as_bytes())?, 201)?;
                // The hook on `tgt` records the event payload it receives.
                let hook = format!(r#"function invoke(i){{ obj.setAt("{mark}","ev",i); return "ok"; }}"#);
                status(&deploy_kind(c, ah, &format!("{tgt}:onChange"), "action", "", hook.as_bytes())?, 201)?;
                let ev = |c: &Client| -> serde_json::Value {
                    let m = any(c).send("GET", &format!("/act/{mark}"), &[("authorization", ah)], None).ok();
                    m.and_then(|m| serde_json::from_str::<serde_json::Value>(&m.body).ok())
                        .and_then(|v| v["ev"].as_str().and_then(|e| serde_json::from_str(e).ok()))
                        .unwrap_or(serde_json::Value::Null)
                };
                // Control: alice's own call publishes no actor.
                let own = any(c).send("POST", &format!("/act/{act}:run"), &[("authorization", ah)], Some(b"x"))?;
                status(&own, 200)?;
                if !poll_body(c, ah, &mark, "onChange", 15)? {
                    return Err("control: the hook did not fire for alice's own frame write".into());
                }
                let e = ev(c);
                if e.get("actor").is_some() || e["subject"] != "alice" {
                    return Err(format!("an ordinary frame write has subject alice and no actor: {e}"));
                }
                // Delegated: the same write, inside the verb's frame, carries actor = bob.
                let (g, dt, _v) = grant_and_exchange(c, &reap, ah, "bob", bh, r#","read_only":false"#)?;
                let called = any(c).send("POST", &format!("/act/{act}:run"), &[("authorization", dt.as_str())], Some(b"x"))?;
                status(&called, 200)?;
                if !poll_body(c, ah, &mark, "bob", 15)? {
                    return Err(format!("the frame write's event never carried actor=bob; last payload: {}", ev(c)));
                }
                let e = ev(c);
                if e["actor"] != "bob" || e["subject"] != "alice" || e.to_string().contains(&g) {
                    return Err(format!("the frame write must publish actor=bob beside subject=alice and no grant id: {e}"));
                }
                Ok(())
            })();
            reap.reap(c);
            res
        });
    } else {
        r.skip(
            "AUTHZ/DELEG-EVENT-ACTOR-FRAMES",
            "needs delegated-tokens, a JS tier, targeted-invalidation and lifecycle-hooks",
        );
    }
}

// ---- ADR-0188: the MCP facet admits a delegated token ---------------------------------
//
// AUTHZ/DELEG-MCP-* are gated on `mcp-delegated-tokens`, which a server advertises only with both
// `mcp-facet` and `delegated-tokens`. A server without it keeps the refusal AUTHZ/DELEG-REFUSED-SURFACES
// pins. AUTHZ/MCP-SUBTOKEN-REFUSED holds on every server with the facet and sub-tokens.

/// One `tools/call` at `/mcp` as `auth` (a full `Bearer ...` value).
fn mcp_tool_call(c: &Client, auth: &str, tool: &str, args: serde_json::Value) -> Result<Resp, String> {
    let req = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}});
    let h = [
        ("authorization", auth),
        ("content-type", "application/json"),
        ("accept", "application/json, text/event-stream"),
        ("mcp-protocol-version", "2025-06-18"),
    ];
    c.anonymous().send("POST", "/mcp", &h, Some(req.to_string().as_bytes()))
}

/// The HTTP refusal of a credential that failed verification.
fn mcp_http_401(r: &Resp) -> Result<(), String> {
    status(r, 401)?;
    let challenge = r.headers.iter().find(|(k, _)| k == "www-authenticate");
    if challenge.is_none_or(|(_, v)| v.is_empty()) {
        return Err("a 401 must carry a WWW-Authenticate field".into());
    }
    Ok(())
}

/// The one text item of a tool result that carries `structuredContent`.
fn mcp_only_text<'a>(v: &'a serde_json::Value, what: &str) -> Result<&'a str, String> {
    let texts: Vec<&str> = v["content"]
        .as_array()
        .map(|c| c.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect())
        .unwrap_or_default();
    match texts[..] {
        [t] if v.get("structuredContent").is_some() => Ok(t),
        _ => Err(format!("{what}: want structuredContent and exactly one text item: {v}")),
    }
}

/// A refusal's text item says what its structured content says.
fn mcp_refusal_text(v: &serde_json::Value, what: &str) -> Result<(), String> {
    let text = mcp_only_text(v, what)?;
    let parsed: serde_json::Value = serde_json::from_str(text).map_err(|e| format!("{what}: the text ({e}): {v}"))?;
    if !mcp_is_error(v) || parsed != v["structuredContent"] {
        return Err(format!("{what}: want a tool error whose text equals its structuredContent: {v}"));
    }
    Ok(())
}

/// The tool result of a call the server answered `200`.
fn mcp_tool_result(r: &Resp) -> Result<serde_json::Value, String> {
    status(r, 200)?;
    httpv_mcp_result(r)
}

fn mcp_is_error(v: &serde_json::Value) -> bool {
    v["isError"].as_bool() == Some(true)
}

/// What `list_objects` answers on a server that does not advertise `object-listing`.
fn mcp_no_listing(v: &serde_json::Value) -> Result<(), String> {
    let sc = &v["structuredContent"];
    if !mcp_is_error(v) || sc["status"] != 501 || sc["restact_code"] != "unsupported-feature" {
        return Err(format!(
            "list_objects without object-listing must be a tool error with 501 unsupported-feature: {v}"
        ));
    }
    Ok(())
}

/// The first text block of a tool result.
fn mcp_text(v: &serde_json::Value) -> String {
    v["content"].as_array().and_then(|c| c.iter().find_map(|b| b["text"].as_str())).unwrap_or("").to_string()
}

/// The tool result is a tool error whose structured content is exactly `http`'s JSON problem.
fn mcp_matches_problem(v: &serde_json::Value, http: &Resp, what: &str) -> Result<(), String> {
    if !mcp_is_error(v) || v["structuredContent"] != json_of(http) {
        return Err(format!(
            "{what}: the facet's tool error must carry the problem the HTTP call got; facet {v}, http {}",
            truncate(&http.body)
        ));
    }
    Ok(())
}

fn deleg_mcp_checks(r: &mut Runner, ah: &str, bh: &str, latency_secs: u64, has_js: bool) {
    let feat = |t: &str| r.features.contains(t);
    let (has_mcp_deleg, has_mcp, has_psc) =
        (feat("mcp-delegated-tokens"), feat("mcp-facet"), feat("path-scoped-tokens"));
    let (has_prov, has_actor, has_hooks, has_ti) =
        (feat("object-provenance"), feat("identity-actor"), feat("lifecycle-hooks"), feat("targeted-invalidation"));
    let (has_listing, has_listing_prefix) = (feat("object-listing"), feat("object-listing-prefix"));
    let any = |c: &Client| c.anonymous();
    let opt = Level::Optional("mcp-delegated-tokens");

    if has_mcp_deleg && has_js {
        r.run("AUTHZ/DELEG-MCP-READONLY", opt, |c| {
            let reap = Reap::new();
            let res = (|| {
                let u = run_uid();
                let (obj, act, func, private, nope) = (format!("dgmr{u}/o"), format!("dgmr{u}:act"), format!("dgmr{u}:fn"), format!("dgmrp{u}:act"), format!("dgmr{u}:nope"));
                put_obj_as(c, ah, &obj, r#"{"s":"v"}"#)?;
                let writer = format!(r#"function invoke(i){{ obj.setAt("{obj}","k","1"); return "wrote"; }}"#);
                status(&deploy_kind(c, ah, &act, "action", "&exec=public", writer.as_bytes())?, 201)?;
                status(&deploy_kind(c, ah, &func, "function", "&exec=public", PLAIN_SRC_RO)?, 201)?;
                // An action only bob may run: alice's delegated token fails policy, but the refusal comes first.
                status(&deploy_kind(c, bh, &private, "action", "&exec=owner", PLAIN_SRC_RO)?, 201)?;
                let (_g, dt, _v) = grant_and_exchange(c, &reap, ah, "bob", bh, "")?;
                let h = [("authorization", dt.as_str())];

                // Reads: what the same token's HTTP reads answer.
                let http = any(c).send("GET", &format!("/act/{obj}"), &h, None)?;
                status(&http, 200)?;
                let v = mcp_tool_result(&mcp_tool_call(c, &dt, "get_object", serde_json::json!({"path": obj}))?)?;
                if mcp_is_error(&v) || v["structuredContent"] != json_of(&http) {
                    return Err(format!("get_object must return what GET returns for the same token; facet {v}, http {}", truncate(&http.body)));
                }
                let prefix = obj.split('/').next().unwrap_or("");
                let list = |args: &serde_json::Value| mcp_tool_result(&mcp_tool_call(c, &dt, "list_objects", args.clone())?);
                let args = serde_json::json!({"prefix": format!("{prefix}/")});
                // Read to the end, one entry per path: a page may be short or empty while a token remains.
                let mut entries = BTreeMap::<String, serde_json::Value>::new();
                if has_listing {
                    let page = |token: Option<&str>| -> Result<serde_json::Value, String> {
                        let mut args = args.clone();
                        if let Some(token) = token {
                            args["pageToken"] = token.into();
                        }
                        let v = list(&args)?;
                        if mcp_is_error(&v) {
                            return Err(format!("list_objects must list {obj}: {v}"));
                        }
                        Ok(v["structuredContent"].clone())
                    };
                    let below = |o: &serde_json::Value| {
                        o["path"].as_str().is_some_and(|p| p.starts_with(&format!("{prefix}/")))
                    };
                    read_pages("list_objects", None, page, |rows, _| {
                        if let Some(o) = rows.iter().find(|o| !below(o)) {
                            return Err(format!("list_objects must list only what is below {prefix}/, not {o}"));
                        }
                        entries.extend(rows.iter().map(|o| (o["path"].to_string(), o.clone())));
                        Ok(false)
                    })?;
                    if !entries.values().any(|o| o["path"] == obj.as_str()) {
                        return Err(format!("list_objects must list {obj}; it listed {} entries", entries.len()));
                    }
                } else {
                    mcp_no_listing(&list(&args)?)?;
                }
                // The tool takes a prefix wherever there is a listing; the HTTP listing needs its own token for one.
                if has_listing && has_listing_prefix {
                    let listed = listed_entries(&any(c), &format!("/act?prefix={prefix}/"), &h)?;
                    if !entries.values().eq(&listed) {
                        let facet = serde_json::Value::from(entries.into_values().collect::<Vec<_>>());
                        let listed = serde_json::Value::from(listed);
                        return Err(format!(
                            "list_objects must list what GET /act?prefix= lists ({obj}); facet {}, http {}",
                            truncate(&facet.to_string()),
                            truncate(&listed.to_string())
                        ));
                    }
                }
                let disc = any(c).send("GET", "/.well-known/restact", &h, None)?;
                status(&disc, 200)?;
                let v = mcp_tool_result(&mcp_tool_call(c, &dt, "list_verbs", serde_json::json!({}))?)?;
                let held = v.to_string();
                if mcp_is_error(&v) {
                    return Err(format!("list_verbs must be admitted: {held}"));
                }
                for route in listed_routes(&disc) {
                    if !held.contains(&route) {
                        return Err(format!("list_verbs must hold every route discovery holds for the token; missing {route}"));
                    }
                }
                let hv = any(c).send("GET", &format!("/act/{func}"), &h, None)?;
                status(&hv, 200)?;
                let v = mcp_tool_result(&mcp_tool_call(c, &dt, "call_function", serde_json::json!({"route": func}))?)?;
                if mcp_is_error(&v) || !mcp_text(&v).contains("plain") || !hv.body.contains("plain") {
                    return Err(format!("call_function of a function must return what GET returns; facet {v}, http {}", truncate(&hv.body)));
                }

                // An action: the HTTP POST's refusal, and the object it would write is unchanged.
                for route in [&act, &private] {
                    let post = any(c).send("POST", &format!("/act/{route}"), &h, Some(b"x"))?;
                    is_delegation_bound(&post)?;
                    let v = mcp_tool_result(&mcp_tool_call(c, &dt, "call_action", serde_json::json!({"route": route}))?)?;
                    mcp_matches_problem(&v, &post, route)?;
                }
                // Control: the private action is refused by policy for the subject's own bearer, so the
                // delegation-bound above is the ordering and not the policy.
                let own_priv = mcp_tool_result(&mcp_tool_call(c, ah, "call_action", serde_json::json!({"route": private}))?)?;
                if !mcp_is_error(&own_priv) || own_priv["structuredContent"]["restact_code"] != serde_json::json!("forbidden") {
                    return Err(format!("control: the subject's own call to {private} must be forbidden by policy: {own_priv}"));
                }
                let after = any(c).send("GET", &format!("/act/{obj}"), &[("authorization", ah)], None)?;
                if json_of(&after).get("k").is_some() {
                    return Err(format!("the refused action wrote the object: {}", truncate(&after.body)));
                }

                // An undeployed route: the 404 the subject's own token gets.
                let own = mcp_tool_result(&mcp_tool_call(c, ah, "call_action", serde_json::json!({"route": nope}))?)?;
                let via = mcp_tool_result(&mcp_tool_call(c, &dt, "call_action", serde_json::json!({"route": nope}))?)?;
                if !mcp_is_error(&own) || own["structuredContent"]["restact_code"] == serde_json::json!("delegation-bound") {
                    return Err(format!("control: the subject's own call to an undeployed route: {own}"));
                }
                if via["structuredContent"] != own["structuredContent"] {
                    return Err(format!("an undeployed route must answer the delegated token as it answers the subject; own {own}, delegated {via}"));
                }
                Ok(())
            })();
            reap.reap(c);
            res
        });

        r.run("AUTHZ/DELEG-MCP-WRITE", opt, |c| {
            let reap = Reap::new();
            let res = (|| {
                let u = run_uid();
                let (act_h, act_m, tgt_h, tgt_m) = (format!("dgmw{u}/h"), format!("dgmw{u}/m"), format!("dgmw{u}/th"), format!("dgmw{u}/tm"));
                for o in [&act_h, &act_m, &tgt_h, &tgt_m] {
                    put_obj_as(c, ah, o, r#"{"v":"1"}"#)?;
                }
                let writer = |tgt: &str| {
                    format!(
                        r#"function invoke(i){{ var n=Number(obj.get("n")||"0")+1; obj.set("n",String(n)); obj.setAt("{tgt}","k",String(n)); return JSON.stringify({{a: (typeof caller.actor==="function" ? (caller.actor() || null) : null)}}); }}"#
                    )
                };
                status(&deploy_kind(c, ah, &format!("{act_h}:run"), "action", "&exec=public", writer(&tgt_h).as_bytes())?, 201)?;
                status(&deploy_kind(c, ah, &format!("{act_m}:run"), "action", "&exec=public", writer(&tgt_m).as_bytes())?, 201)?;
                let (_g, dt, _v) = grant_and_exchange(c, &reap, ah, "bob", bh, r#","read_only":false"#)?;
                let h = [("authorization", dt.as_str())];
                let http = any(c).send("POST", &format!("/act/{act_h}:run"), &h, Some(b"x"))?;
                status(&http, 200)?;
                let v = mcp_tool_result(&mcp_tool_call(c, &dt, "call_action", serde_json::json!({"route": format!("{act_m}:run")}))?)?;
                if mcp_is_error(&v) {
                    return Err(format!("a write grant's action must run through the facet: {v}"));
                }
                if has_actor {
                    let (hb, mb): (serde_json::Value, serde_json::Value) = (
                        serde_json::from_str(http.body.trim()).unwrap_or(serde_json::Value::Null),
                        serde_json::from_str(mcp_text(&v).trim()).unwrap_or(serde_json::Value::Null),
                    );
                    if hb["a"].is_null() || hb["a"] != mb["a"] {
                        return Err(format!("caller.actor() through the facet must equal the HTTP call's; facet {mb}, http {hb}"));
                    }
                }
                if has_prov {
                    let facet = |path: &str| any(c).send("GET", &format!("/act/{path}?meta=provenance"), &[("authorization", ah)], None);
                    let (fh, fm) = (facet(&tgt_h)?, facet(&tgt_m)?);
                    status(&fh, 200)?;
                    status(&fm, 200)?;
                    check_prov_member(&json_of(&fh), "updated", "alice", Some("bob"))?;
                    check_prov_member(&json_of(&fm), "updated", "alice", Some("bob")).map_err(|e| format!("the facet's write: {e}"))?;
                }
                if has_hooks && has_ti {
                    let (mark, hooked) = (format!("dgmw{u}/mark"), format!("dgmw{u}/ht"));
                    put_obj_as(c, ah, &mark, r#"{"s":"v"}"#)?;
                    put_obj_as(c, ah, &hooked, r#"{"v":"1"}"#)?;
                    let evact = format!("dgmw{u}/ev");
                    put_obj_as(c, ah, &evact, r#"{"v":"1"}"#)?;
                    status(&deploy_kind(c, ah, &format!("{evact}:run"), "action", "&exec=public", writer(&hooked).as_bytes())?, 201)?;
                    let hook = format!(r#"function invoke(i){{ obj.setAt("{mark}","ev",i); return "ok"; }}"#);
                    status(&deploy_kind(c, ah, &format!("{hooked}:onChange"), "action", "", hook.as_bytes())?, 201)?;
                    let called = mcp_tool_result(&mcp_tool_call(c, &dt, "call_action", serde_json::json!({"route": format!("{evact}:run")}))?)?;
                    if mcp_is_error(&called) {
                        return Err(format!("the hooked action must run through the facet: {called}"));
                    }
                    if !poll_body(c, ah, &mark, "bob", 15)? {
                        return Err("the frame write made through the facet never published actor=bob".into());
                    }
                }
                Ok(())
            })();
            reap.reap(c);
            res
        });
    } else if has_mcp_deleg {
        r.skip("AUTHZ/DELEG-MCP-READONLY", "needs a JS source tier");
        r.skip("AUTHZ/DELEG-MCP-WRITE", "needs a JS source tier");
    } else {
        r.absent("AUTHZ/DELEG-MCP-READONLY", "mcp-delegated-tokens");
        r.absent("AUTHZ/DELEG-MCP-WRITE", "mcp-delegated-tokens");
    }

    if has_mcp_deleg {
        r.run("AUTHZ/DELEG-MCP-REVOKE", opt, |c| {
            let reap = Reap::new();
            let res = (|| {
                let (g, dt, _v) = grant_and_exchange(c, &reap, ah, "bob", bh, "")?;
                let live = mcp_tool_result(&mcp_tool_call(c, &dt, "list_verbs", serde_json::json!({}))?)?;
                if mcp_is_error(&live) {
                    return Err(format!("control: a live delegated token must be admitted at /mcp: {live}"));
                }
                grants_status(&grants_req(c, "DELETE", &format!("/act/tokens/grants/{g}"), Some(ah), None)?, 204)?;
                std::thread::sleep(std::time::Duration::from_secs(latency_secs));
                // An HTTP 401, not a tool error: it is what makes a client renew its credential.
                let after = mcp_tool_call(c, &dt, "list_verbs", serde_json::json!({}))?;
                mcp_http_401(&after).map_err(|e| format!("after the grant is deleted: {e}"))
            })();
            reap.reap(c);
            res
        });
    } else {
        r.absent("AUTHZ/DELEG-MCP-REVOKE", "mcp-delegated-tokens");
    }

    if has_mcp && has_psc {
        r.run("AUTHZ/MCP-SUBTOKEN-REFUSED", Level::Optional("mcp-facet"), |c| {
            let u = run_uid();
            let obj = format!("dgms{u}/o");
            put_obj_as(c, ah, &obj, r#"{"s":"v"}"#)?;
            let hj = [("authorization", ah), ("content-type", "application/json")];
            let m = c.send("POST", "/act/tokens/sub", &hj, Some(format!(r#"{{"prefix":"{obj}"}}"#).as_bytes()))?;
            status(&m, 200)?;
            let sub = format!("Bearer {}", json_of(&m)["token"].as_str().ok_or("sub-token response has no token")?);
            // Control: the same sub-token reads the object over HTTP.
            status(&any(c).send("GET", &format!("/act/{obj}"), &[("authorization", sub.as_str())], None)?, 200)?;
            for (tool, args) in [
                ("list_verbs", serde_json::json!({})),
                ("list_objects", serde_json::json!({})),
                ("get_object", serde_json::json!({"path": obj})),
                ("call_function", serde_json::json!({"route": format!("dgms{u}:none")})),
                ("call_action", serde_json::json!({"route": format!("dgms{u}:none")})),
                ("get_operation", serde_json::json!({"name": format!("operations/dgms{u}")})),
            ] {
                let v = mcp_tool_result(&mcp_tool_call(c, &sub, tool, args)?)?;
                let sc = &v["structuredContent"];
                if !mcp_is_error(&v)
                    || sc["restact_code"] != serde_json::json!("forbidden")
                    || sc["status"] != serde_json::json!(403)
                {
                    return Err(format!("{tool}: a sub-token must get a 403 forbidden tool error at /mcp: {v}"));
                }
            }
            Ok(())
        });
    } else {
        r.absent("AUTHZ/MCP-SUBTOKEN-REFUSED", if has_mcp { "path-scoped-tokens" } else { "mcp-facet" });
    }
}

// ---- ADR-0109 D11: identity.actor() ------------------------------------------------
//
// AUTHZ/DELEG-ACTOR is gated on `identity-actor` (a server advertises it only alongside
// `delegated-tokens`, D12). A JS verb reads `caller.actor()` and reports `{s, a}`:
// `actor()` returns the actor (`delegated` unless the host discloses, then bob) in a direct call,
// a composition hop, a switched frame, a hook fired by a delegated write, a firing of a
// registration made under delegation, and a stamped verb invoked by bob's OWN bearer; it returns
// none under bob's own bearer elsewhere, under alice's own, and anonymous. (The
// asynchronous-operation leg is covered by the host's own tests: the draft makes it "where
// supported" and the suite has no portable way to detect support.) Run with
// `RESTACT_CONFORMANCE_REQUIRE_FEATURES=identity-actor` to make "not advertised" a FAIL, so a
// case written ahead of its implementation cannot pass by skipping.

const ACTOR_PROBE_SRC: &[u8] = br#"function invoke(i){ var r = JSON.stringify({s: caller.subject() || null, a: caller.actor() || null}); return r; }"#;

fn deleg_actor_checks(r: &mut Runner, ah: &str, bh: &str, has_js: bool) {
    let feat = |t: &str| r.features.contains(t);
    let (has_deleg, has_hooks, has_sched, has_ro) =
        (feat("delegated-tokens"), feat("lifecycle-hooks"), feat("schedules"), feat("runs-as-owner"));
    let any = |c: &Client| c.anonymous();
    let real = reads_real(&r.features);
    // The composed-hop leg needs `composition`; the rest of the check does not.
    let has_comp = r.features.contains("composition");
    if !(has_deleg && has_js) {
        r.skip("AUTHZ/DELEG-ACTOR", "needs delegated-tokens and a JS tier");
        return;
    }
    r.run("AUTHZ/DELEG-ACTOR", Level::Optional("identity-actor"), |c| {
        let reap = Reap::new();
        let res = (|| {
            let u = run_uid();
            let (d, hop) = (format!("dgac{u}d"), format!("dgac{u}h"));
            for o in [&d, &hop] {
                put_obj_as(c, ah, o, r#"{"v":"1"}"#)?;
            }
            status(&deploy_kind(c, ah, &format!("{d}:run"), "action", "&exec=public", ACTOR_PROBE_SRC)?, 201)?;
            if has_comp {
                let hop_src = format!(
                    r#"function invoke(i){{ return JSON.stringify({{o: {{s: caller.subject() || null, a: caller.actor() || null}}, i: compose("{d}:run","")}}); }}"#
                );
                status(&deploy_kind(c, ah, &format!("{hop}:run"), "action", &format!("&exec=public&calls={d}:run"), hop_src.as_bytes())?, 201)?;
            }
            let (_g, dt, _v) = grant_and_exchange(c, &reap, ah, "bob", bh, r#","read_only":false"#)?;
            let call = |auth: Option<&str>, route: &str| -> Result<serde_json::Value, String> {
                let h: Vec<(&str, &str)> = auth.map(|a| vec![("authorization", a)]).unwrap_or_default();
                let resp = any(c).send("POST", &format!("/act/{route}"), &h, Some(b"{}"))?;
                status(&resp, 200)?;
                serde_json::from_str(&resp.body).map_err(|e| format!("{route}: body is not the probe JSON ({e}): {}", truncate(&resp.body)))
            };
            let dr = format!("{d}:run");
            // What each principal reads of this owner's verbs: its own identifier, from its own direct calls
            // (the name itself on an `identity-real` host). A delegated frame's actor reads `delegated`
            // unless the host discloses (then the actor's name; ADR-0173 D4).
            let ra = call(Some(ah), &dr)?["s"].as_str().unwrap_or("").to_string();
            let rb = call(Some(bh), &dr)?["s"].as_str().unwrap_or("").to_string();
            reading_of(real, &ra, "alice")?;
            reading_of(real, &rb, "bob")?;
            if ra == rb {
                return Err("alice and bob must read different identifiers of the same owner's verb".to_string());
            }
            let reading = |n: Option<&str>| -> Option<String> {
                match n {
                    Some("alice") => Some(ra.clone()),
                    Some("bob") => Some(rb.clone()),
                    _ => None,
                }
            };
            // The actor of a delegated frame: its id on a host that discloses, else the fixed string `delegated`.
            let actor_reading = |n: Option<&str>| -> Option<String> { n.map(|n| if real { n.to_string() } else { "delegated".to_string() }) };
            let want = |v: &serde_json::Value, s: Option<&str>, a: Option<&str>, what: &str| -> Result<(), String> {
                if v["s"].as_str().map(str::to_string) != reading(s) || v["a"].as_str().map(str::to_string) != actor_reading(a) {
                    return Err(format!("{what}: want subject {s:?} actor {a:?} (as read: {:?} {:?}), got {v}", reading(s), actor_reading(a)));
                }
                Ok(())
            };
            // none: alice's own, bob's own bearer, anonymous.
            want(&call(Some(ah), &dr)?, Some("alice"), None, "alice's own call")?;
            want(&call(Some(bh), &dr)?, Some("bob"), None, "bob's own bearer")?;
            want(&call(None, &dr)?, None, None, "an anonymous caller")?;
            // Direct, delegated.
            want(&call(Some(&dt), &dr)?, Some("alice"), Some("bob"), "delegated direct call")?;
            // Composition hop: both frames.
            if has_comp {
                let v = call(Some(&dt), &format!("{hop}:run"))?;
                want(&v["o"], Some("alice"), Some("bob"), "hop, outer frame")?;
                let inner: serde_json::Value = serde_json::from_str(v["i"].as_str().unwrap_or("")).map_err(|_| format!("hop inner: {v}"))?;
                want(&inner, Some("alice"), Some("bob"), "hop, inner frame")?;
            }
            // A switched frame and a stamped verb.
            if has_ro {
                let (sw, st) = (format!("dgac{u}s"), format!("dgac{u}k"));
                for o in [&sw, &st] {
                    put_obj_as(c, ah, o, r#"{"v":"1"}"#)?;
                }
                status(&deploy_kind(c, ah, &format!("{sw}:run"), "action", "&exec=public&runs_as=owner", ACTOR_PROBE_SRC)?, 201)?;
                want(&call(Some(&dt), &format!("{sw}:run"))?, Some("alice"), Some("bob"), "switched frame")?;
                want(&call(Some(ah), &format!("{sw}:run"))?, Some("alice"), None, "switched frame, alice's own call")?;
                // bob deploys an elevated verb under delegation (stamped); whoever calls it.
                status(&deploy_kind(c, &dt, &format!("{st}:run"), "action", "&exec=public&runs_as=owner", ACTOR_PROBE_SRC)?, 201)?;
                want(&call(Some(bh), &format!("{st}:run"))?, Some("alice"), Some("bob"), "stamped verb, bob's own bearer")?;
            }
            // A hook fired by a delegated write.
            if has_hooks {
                let (coll, mark) = (format!("dgac{u}c"), format!("dgac{u}m"));
                put_obj_as(c, ah, &mark, r#"{"v":"1"}"#)?;
                let hook = format!(
                    r#"function invoke(i){{ obj.setAt("{mark}","seen",JSON.stringify({{s: caller.subject() || null, a: caller.actor() || null}})); return "ok"; }}"#
                );
                status(&deploy_kind(c, ah, &format!("{coll}/{{id}}:onCreate"), "action", "", hook.as_bytes())?, 201)?;
                put_obj_as(c, ah, &format!("{coll}/own"), r#"{"v":"1"}"#)?;
                if !poll_body(c, ah, &mark, "seen", 15)? {
                    return Err("control: the hook did not fire for alice's own write".into());
                }
                let seen_of = |c: &Client| -> serde_json::Value {
                    let m = any(c).send("GET", &format!("/act/{mark}"), &[("authorization", ah)], None).ok();
                    m.and_then(|m| serde_json::from_str::<serde_json::Value>(&m.body).ok())
                        .and_then(|v| v["seen"].as_str().and_then(|e| serde_json::from_str(e).ok()))
                        .unwrap_or(serde_json::Value::Null)
                };
                want(&seen_of(c), Some("alice"), None, "a hook fired by a non-delegated write")?;
                let hj = [("authorization", dt.as_str()), ("content-type", "application/json")];
                stored(&any(c).send("PUT", &format!("/act/{coll}/dg"), &hj, Some(br#"{"v":"1"}"#))?)?;
                if !poll_body(c, ah, &mark, &actor_reading(Some("bob")).unwrap_or_default(), 15)? {
                    return Err(format!("the hook fired by a delegated write never reported the delegated actor; last: {}", seen_of(c)));
                }
                want(&seen_of(c), Some("alice"), Some("bob"), "a hook fired by a delegated write")?;
            }
            // A firing of a schedule registered under delegation (at the server's own minimum interval).
            if has_sched {
                let tick = format!("dgac{u}t");
                put_obj_as(c, ah, &tick, r#"{"v":"1"}"#)?;
                let src = r#"function invoke(i){ obj.set("seen", JSON.stringify({s: caller.subject() || null, a: caller.actor() || null})); return "ok"; }"#;
                status(&deploy_kind(c, ah, &format!("{tick}:tick"), "action", "&exec=public", src.as_bytes())?, 201)?;
                let hj = [("authorization", dt.as_str()), ("content-type", "application/json")];
                let interval = schedule_interval_secs(c, &reap, ah, &hj, &format!("{tick}:tick"))?;
                let sched = any(c).send("POST", "/act/schedules", &hj, Some(format!(r#"{{"target":"{tick}:tick","intervalSeconds":{interval}}}"#).as_bytes()))?;
                reap.add_registration(ah, "schedules", &sched);
                status(&sched, 201)?;
                if !poll_body(c, ah, &tick, "seen", 30)? {
                    return Err("the schedule made under delegation never fired".into());
                }
                let m = any(c).send("GET", &format!("/act/{tick}"), &[("authorization", ah)], None)?;
                let seen: serde_json::Value = json_of(&m)["seen"].as_str().and_then(|e| serde_json::from_str(e).ok()).unwrap_or(serde_json::Value::Null);
                want(&seen, Some("alice"), Some("bob"), "a firing of a registration made under delegation")?;
            }
            Ok(())
        })();
        reap.reap(c);
        res
    });
}

/// `AUTHZ/DELEG-ACTOR-PY`: the Python twin of `AUTHZ/DELEG-ACTOR` (restact#264).
fn deleg_actor_py_checks(r: &mut Runner, ah: &str, bh: &str, has_py: bool) {
    // The same contract from a Python guest (restact#264): `caller.actor()` is `delegated` (bob
    // on a disclosing host) in a direct delegated call and a composition hop, and None under
    // alice's own, bob's own and anonymous.
    let has_deleg = r.features.contains("delegated-tokens");
    let any = |c: &Client| c.anonymous();
    let real = reads_real(&r.features);
    // The composed-hop leg needs `composition`; the rest of the check does not.
    let has_comp = r.features.contains("composition");
    if !(has_py && has_deleg) {
        r.skip("AUTHZ/DELEG-ACTOR-PY", "needs delegated-tokens and a Python tier");
        return;
    }
    r.run("AUTHZ/DELEG-ACTOR-PY", Level::Optional("identity-actor"), |c| {
        let reap = Reap::new();
        let res = (|| {
            let u = run_uid();
            let (d, hop) = (format!("dgacpy{u}d"), format!("dgacpy{u}h"));
            for o in [&d, &hop] {
                put_obj_as(c, ah, o, r#"{"v":"1"}"#)?;
            }
            let h = [("authorization", ah), ("content-type", "text/x-python")];
            let deploy_py = |verb: &str, q: &str, src: &str| -> Result<Resp, String> {
                any(c).send("POST", &format!("/act/modules?verb={verb}&kind=action&lang=text/x-python&wall_ms=30000{q}"), &h, Some(src.as_bytes()))
            };
            status(&deploy_py(&format!("{d}:run"), "&exec=public", "def invoke(i):\n    return {\"s\": caller.subject(), \"a\": caller.actor()}\n")?, 201)?;
            if has_comp {
                status(
                    &deploy_py(
                        &format!("{hop}:run"),
                        &format!("&exec=public&calls={d}:run"),
                        &format!("def invoke(i):\n    return {{\"o\": {{\"s\": caller.subject(), \"a\": caller.actor()}}, \"i\": compose(\"{d}:run\", \"\")}}\n"),
                    )?,
                    201,
                )?;
            }
            let (_g, dt, _v) = grant_and_exchange(c, &reap, ah, "bob", bh, r#","read_only":false"#)?;
            let call = |auth: Option<&str>, route: &str| -> Result<serde_json::Value, String> {
                let hh: Vec<(&str, &str)> = auth.map(|a| vec![("authorization", a)]).unwrap_or_default();
                let resp = any(c).send("POST", &format!("/act/{route}"), &hh, Some(b"{}"))?;
                status(&resp, 200)?;
                serde_json::from_str(&resp.body).map_err(|e| format!("{route}: body is not the probe JSON ({e}): {}", truncate(&resp.body)))
            };
            let dr = format!("{d}:run");
            // What each principal reads of this owner's verbs: its own identifier, from its own direct calls
            // (the name itself on an `identity-real` host). A delegated frame's actor reads `delegated`
            // unless the host discloses (then the actor's name; ADR-0173 D4).
            let ra = call(Some(ah), &dr)?["s"].as_str().unwrap_or("").to_string();
            let rb = call(Some(bh), &dr)?["s"].as_str().unwrap_or("").to_string();
            reading_of(real, &ra, "alice")?;
            reading_of(real, &rb, "bob")?;
            if ra == rb {
                return Err("alice and bob must read different identifiers of the same owner's verb".to_string());
            }
            let reading = |n: Option<&str>| -> Option<String> {
                match n {
                    Some("alice") => Some(ra.clone()),
                    Some("bob") => Some(rb.clone()),
                    _ => None,
                }
            };
            // The actor of a delegated frame: its id on a host that discloses, else the fixed string `delegated`.
            let actor_reading = |n: Option<&str>| -> Option<String> { n.map(|n| if real { n.to_string() } else { "delegated".to_string() }) };
            let want = |v: &serde_json::Value, s: Option<&str>, a: Option<&str>, what: &str| -> Result<(), String> {
                if v["s"].as_str().map(str::to_string) != reading(s) || v["a"].as_str().map(str::to_string) != actor_reading(a) {
                    return Err(format!("{what}: want subject {s:?} actor {a:?} (as read: {:?} {:?}), got {v}", reading(s), actor_reading(a)));
                }
                Ok(())
            };
            want(&call(Some(ah), &dr)?, Some("alice"), None, "alice's own call")?;
            want(&call(Some(bh), &dr)?, Some("bob"), None, "bob's own bearer")?;
            want(&call(None, &dr)?, None, None, "an anonymous caller")?;
            want(&call(Some(&dt), &dr)?, Some("alice"), Some("bob"), "delegated direct call")?;
            if has_comp {
                let v = call(Some(&dt), &format!("{hop}:run"))?;
                want(&v["o"], Some("alice"), Some("bob"), "hop, outer frame")?;
                let inner: serde_json::Value = serde_json::from_str(v["i"].as_str().unwrap_or("")).map_err(|_| format!("hop inner: {v}"))?;
                want(&inner, Some("alice"), Some("bob"), "hop, inner frame")?;
            }
            Ok(())
        })();
        reap.reap(c);
        res
    });
}

// ---- reporting ------------------------------------------------------------

/// One check's output line: the table row, or the JSON object under `--format json`.
fn record_line(rec: &Record, text: bool, color: bool, timing: bool) -> String {
    // (result, SGR colour, reason, the table's decoration of the reason)
    let (name, sgr, detail, shown) = match &rec.outcome {
        Outcome::Pass => {
            ("PASS", "32", rec.note.as_ref(), rec.note.as_ref().map_or(String::new(), |n| format!(" ({n})")))
        }
        Outcome::Fail(m) => ("FAIL", "31", Some(m), format!(" — {m}")),
        Outcome::Skip(m) => ("SKIP", "90", Some(m), format!(" ({m})")),
        Outcome::Warn(m) => ("WARN", "33", Some(m), format!(" — {m}")),
    };
    if !text {
        return serde_json::json!({"id": rec.id, "result": name, "detail": detail}).to_string();
    }
    let tag = if color { format!("\x1b[{sgr}m{name}\x1b[0m") } else { name.to_string() };
    let took = if timing { format!(" [{} ms]", rec.ms) } else { String::new() };
    format!("  {tag} {:<13} {:<22}{shown}{took}", rec.id, rec.label)
}

fn report_and_exit(records: &[Record], format: Format) {
    use std::io::IsTerminal as _;
    let (mut pass, mut fail, mut skip, mut warn) = (0, 0, 0, 0);
    let text = format == Format::Text;
    let timing = text && std::env::var("RESTACT_CONFORMANCE_TIMING").is_ok_and(|v| v == "1" || v == "true");
    let color = colour(std::io::stdout().is_terminal(), std::env::var_os("NO_COLOR").as_deref());
    if text {
        println!();
    }
    for rec in records {
        match rec.outcome {
            Outcome::Pass => pass += 1,
            Outcome::Fail(_) => fail += 1,
            Outcome::Skip(_) => skip += 1,
            Outcome::Warn(_) => warn += 1,
        }
        println!("{}", record_line(rec, text, color, timing));
    }
    if text {
        println!("\n{pass} passed, {fail} failed, {warn} warned, {skip} skipped");
    }
    if timing {
        let mut slow: Vec<&Record> = records.iter().collect();
        slow.sort_by_key(|r| std::cmp::Reverse(r.ms));
        println!("\nslowest 10 checks:");
        for rec in slow.iter().filter(|r| r.ms > 0).take(10) {
            println!("{:>6} ms  {}", rec.ms, rec.id);
        }
    }
    // A runner bug, not a server verdict: reported after the table so the results are not lost.
    let mut seen = std::collections::BTreeSet::new();
    for rec in records {
        if !seen.insert(rec.id.as_str()) {
            eprintln!("runner bug: check id {} was recorded twice", rec.id);
            std::process::exit(2);
        }
    }
    if fail > 0 {
        std::process::exit(1);
    }
}

/// PUT each body to a fresh path under `/act/<root>/` and require `400 invalid-input` with no
/// object left behind.
fn reserved_member_puts(c: &Client, root: &str, bodies: &[&str]) -> Result<(), String> {
    for (i, body) in bodies.iter().enumerate() {
        let path = format!("/act/{root}/{i}");
        let resp = c.send("PUT", &path, &[("content-type", "application/json")], Some(body.as_bytes()))?;
        status(&resp, 400)
            .and_then(|_| contains(&resp.body, "invalid-input"))
            .map_err(|e| format!("PUT {body}: {e}"))?;
        let got = c.send("GET", &path, &[], None)?;
        status(&got, 404).map_err(|e| format!("a refused PUT of {body} left an object: {e}"))?;
    }
    Ok(())
}

// ---- ADR-0173: pairwise caller identity ----------------------------------------------
//
// Each pairwise check holds only what the draft's "Caller Identity" section requires (`[A-Za-z0-9_-]`, at most 64 characters and at least
// 128 bits of output, so 22 or more is derived; never a length or a key), and pairs every assertion with a control: the same owner
// reads the same value, another owner or another caller reads a different one, so a constant cannot pass.
// The checks that need a pairwise server skip on one that discloses (`identity-real`); IDENT/REAL runs only there.

const IDENT_PROBE_JS: &str = r#"function invoke(i){ return JSON.stringify({s: caller.subject()||null, k: caller.subjectKind(), c: caller.claim("sub")||null}); }"#;
const IDENT_PROBE_PY: &str = "def invoke(i):\n    return {\"s\": caller.subject(), \"k\": caller.subject_kind(), \"c\": caller.claim(\"sub\")}\n";
const IDENT_TEXT_JS: &str = r#"function invoke(i){ return caller.subject()||"anon"; }"#;
const IDENT_TEXT_PY: &str = "def invoke(i):\n    return caller.subject() or \"anon\"\n";
const IDENT_INV_JS: &str =
    r#"function invoke(i){ return JSON.stringify({s: caller.subject()||null, i: caller.invoker()||null}); }"#;
const IDENT_INV_PY: &str = "def invoke(i):\n    return {\"s\": caller.subject(), \"i\": caller.invoker()}\n";
// `sv` names the caller through set-subject; `pw` writes subject() into the same property, which no matcher may honor.
const IDENT_CLAIM_JS: &str = r#"function invoke(i){ if (i === "pw") { obj.set("for", caller.subject()); } else { obj.setSubject("for"); } return "ok"; }"#;
const IDENT_CLAIM_PY: &str = "def invoke(i):\n    if i == \"pw\":\n        obj.set(\"for\", caller.subject())\n    else:\n        obj.set_subject(\"for\")\n    return \"ok\"\n";
const IDENT_CLAIM_PROPS: &[u8] = br#"{"dataProperties":[{"name":"for","acl":{"read":["public"],"write":["public"]}},{"name":"body","acl":{"read":["prop:for"],"write":["public"]}}]}"#;

fn ident_src(py: bool, js: &'static str, pys: &'static str) -> &'static str {
    if py {
        pys
    } else {
        js
    }
}

fn ident_deploy(c: &Client, auth: &str, route: &str, kind: &str, q: &str, py: bool, src: &str) -> Result<(), String> {
    let ct = if py { "text/x-python" } else { "text/javascript" };
    let h = [("authorization", auth), ("content-type", ct)];
    let path = format!("/act/modules?verb={route}&kind={kind}&lang={ct}&wall_ms=30000{q}");
    deployed(route, &c.anonymous().send("POST", &path, &h, Some(src.as_bytes()))?)
}

/// The body of a `POST` of `route` as `auth` (anonymous when none).
fn ident_text(c: &Client, auth: Option<&str>, route: &str) -> Result<String, String> {
    let h: Vec<(&str, &str)> = auth.map(|a| vec![("authorization", a)]).unwrap_or_default();
    let resp = c.anonymous().send("POST", &format!("/act/{route}"), &h, Some(b"x"))?;
    status(&resp, 200)?;
    Ok(resp.body.trim().trim_matches('"').to_string())
}

fn ident_json(c: &Client, auth: Option<&str>, route: &str) -> Result<serde_json::Value, String> {
    let body = ident_text(c, auth, route)?;
    serde_json::from_str(&body).map_err(|e| format!("{route}: not the probe JSON ({e}): {}", truncate(&body)))
}

fn ident_str(v: &serde_json::Value, k: &str) -> String {
    v[k].as_str().unwrap_or("").to_string()
}

fn ident_lang(py: bool) -> &'static str {
    if py {
        "p"
    } else {
        "j"
    }
}

fn chk_ident_subject_kind(c: &Client, ah: &str, bh: &str, py: bool, disclosing: bool) -> Result<(), String> {
    let route = format!("idk{}{}:kind", run_uid(), ident_lang(py));
    ident_deploy(c, ah, &route, "action", "&exec=public", py, ident_src(py, IDENT_PROBE_JS, IDENT_PROBE_PY))?;
    let want = if disclosing { "real" } else { "pairwise" };
    // Alice, bob and the anonymous caller all read the same kind: it is the server's setting.
    for (who, auth) in [("alice", Some(ah)), ("bob", Some(bh)), ("anonymous", None)] {
        let got = ident_str(&ident_json(c, auth, &route)?, "k");
        if got != want {
            return Err(format!(
                "{who}: subject-kind must be {want:?} (identity-real {}advertised), got {got:?}",
                if disclosing { "" } else { "not " }
            ));
        }
    }
    Ok(())
}

/// `composes` adds the cross-owner hop, which a server without `composition` cannot run.
fn chk_ident_pairwise(c: &Client, ah: &str, bh: &str, py: bool, composes: bool) -> Result<(), String> {
    let (u, l) = (run_uid(), ident_lang(py));
    let (oa, ob) = (format!("pwa{u}{l}"), format!("pwb{u}{l}"));
    let probe = ident_src(py, IDENT_PROBE_JS, IDENT_PROBE_PY);
    let text = ident_src(py, IDENT_TEXT_JS, IDENT_TEXT_PY);
    ident_deploy(c, ah, &format!("{oa}:one"), "action", "&exec=public", py, probe)?;
    ident_deploy(c, ah, &format!("{oa}:two"), "action", "&exec=public", py, probe)?;
    ident_deploy(c, bh, &format!("{ob}:one"), "action", "&exec=public", py, probe)?;
    if composes {
        ident_deploy(c, bh, &format!("{ob}:s"), "action", "&exec=public", py, text)?;
        let hop = if py {
            format!("def invoke(i):\n    return (caller.subject() or \"anon\") + \"|\" + compose(\"{ob}:s\", \"\")\n")
        } else {
            format!(r#"function invoke(i){{ return (caller.subject()||"anon") + "|" + compose("{ob}:s", ""); }}"#)
        };
        ident_deploy(c, ah, &format!("{oa}:hop"), "action", &format!("&exec=public&calls={ob}:s"), py, &hop)?;
    }
    let read = |auth: Option<&str>, route: &str| -> Result<String, String> {
        Ok(ident_str(&ident_json(c, auth, route)?, "s"))
    };
    let a_one = read(Some(ah), &format!("{oa}:one"))?;
    reading_of(false, &a_one, "alice")?;
    // The same owner's other verb, and a second read of the same verb: equal.
    if read(Some(ah), &format!("{oa}:two"))? != a_one || read(Some(ah), &format!("{oa}:one"))? != a_one {
        return Err(
            "two verbs of one owner (and two reads of one verb) must read the same identifier for a caller".into()
        );
    }
    // Another caller of the same owner's verb: different.
    let b_of_a = read(Some(bh), &format!("{oa}:one"))?;
    reading_of(false, &b_of_a, "bob")?;
    if b_of_a == a_one {
        return Err("two callers must read different identifiers of one owner's verb".into());
    }
    // The same caller of another owner's verb: different.
    let a_of_b = read(Some(ah), &format!("{ob}:one"))?;
    reading_of(false, &a_of_b, "alice")?;
    if a_of_b == a_one {
        return Err("two owners must give one caller different identifiers".into());
    }
    // Anonymous has no subject.
    if !ident_json(c, None, &format!("{oa}:one"))?["s"].is_null() {
        return Err("an anonymous caller must read no subject".into());
    }
    // Composition across two owners: each frame reads its own owner's identifier for alice.
    if composes {
        let hopped = ident_text(c, Some(ah), &format!("{oa}:hop"))?;
        let (outer, inner) = hopped.split_once('|').ok_or_else(|| format!("hop answered {hopped:?}"))?;
        if outer != a_one || inner != a_of_b {
            return Err(format!(
                "the outer frame must read {a_one:?} and bob's composed frame {a_of_b:?}, got {hopped:?}"
            ));
        }
    }
    Ok(())
}

fn chk_ident_invoker_pairwise(c: &Client, ah: &str, bh: &str, py: bool) -> Result<(), String> {
    let (u, l) = (run_uid(), ident_lang(py));
    let o = format!("ipw{u}{l}");
    ident_deploy(
        c,
        ah,
        &format!("{o}:who"),
        "action",
        "&exec=public&runs_as=owner&invoker=1",
        py,
        ident_src(py, IDENT_INV_JS, IDENT_INV_PY),
    )?;
    ident_deploy(
        c,
        ah,
        &format!("{o}:plain"),
        "action",
        "&exec=public",
        py,
        ident_src(py, IDENT_PROBE_JS, IDENT_PROBE_PY),
    )?;
    // What each principal reads of this owner's verbs, from unswitched direct calls.
    let a_reads = ident_str(&ident_json(c, Some(ah), &format!("{o}:plain"))?, "s");
    let b_reads = ident_str(&ident_json(c, Some(bh), &format!("{o}:plain"))?, "s");
    reading_of(false, &a_reads, "alice")?;
    reading_of(false, &b_reads, "bob")?;
    let v = ident_json(c, Some(bh), &format!("{o}:who"))?;
    // In the owner's frame, bob invoking: subject is alice's, the invoker is bob's, both for this owner.
    if ident_str(&v, "s") != a_reads || ident_str(&v, "i") != b_reads || a_reads == b_reads {
        return Err(format!("want subject {a_reads:?} and invoker {b_reads:?}, got {v}"));
    }
    Ok(())
}

fn chk_ident_claim_sub(c: &Client, ah: &str, bh: &str, py: bool) -> Result<(), String> {
    let route = format!("ics{}{}:who", run_uid(), ident_lang(py));
    ident_deploy(c, ah, &route, "action", "&exec=public", py, ident_src(py, IDENT_PROBE_JS, IDENT_PROBE_PY))?;
    for (who, auth) in [("alice", ah), ("bob", bh)] {
        let v = ident_json(c, Some(auth), &route)?;
        // The control: the same call does read a subject, so the null claim is the withholding.
        if v["s"].as_str().is_none() || !v["c"].is_null() {
            return Err(format!("{who}: claim(\"sub\") must be none while subject() is read, got {v}"));
        }
    }
    Ok(())
}

fn chk_ident_real(c: &Client, ah: &str, bh: &str, py: bool) -> Result<(), String> {
    let route = format!("irl{}{}:who", run_uid(), ident_lang(py));
    ident_deploy(c, ah, &route, "action", "&exec=public", py, ident_src(py, IDENT_PROBE_JS, IDENT_PROBE_PY))?;
    for (name, auth) in [("alice", ah), ("bob", bh)] {
        let v = ident_json(c, Some(auth), &route)?;
        if v["s"] != name || v["k"] != "real" || v["c"] != name {
            return Err(format!(
                "{name}: an identity-real server must give subject, kind real and claim sub as {name:?}, got {v}"
            ));
        }
    }
    Ok(())
}

fn chk_ident_requires_real(c: &Client, ah: &str, py: bool, disclosing: bool) -> Result<(), String> {
    let (route, src) =
        (format!("irq{}{}:who", run_uid(), ident_lang(py)), ident_src(py, IDENT_PROBE_JS, IDENT_PROBE_PY));
    let ct = if py { "text/x-python" } else { "text/javascript" };
    let h = [("authorization", ah), ("content-type", ct)];
    let path = format!("/act/modules?verb={route}&kind=action&lang={ct}&wall_ms=30000&requires=identity-real");
    let resp = c.anonymous().send("POST", &path, &h, Some(src.as_bytes()))?;
    if disclosing {
        return status(&resp, 201);
    }
    status(&resp, 501).and_then(|_| contains(&resp.body, "unsupported-feature"))
}

/// A server may require the caller's consent before a verb stores their real subject; the test tokens carry
/// the scope `identity:disclose`, which a server that does not require consent ignores. The refusal itself is
/// not checked here: it is a server's choice, not part of the standard.
fn chk_set_subject(c: &Client, ah: &str, bh: &str, py: bool, disclosing: bool) -> Result<(), String> {
    let (u, l) = (run_uid(), ident_lang(py));
    let (o, of) = (format!("ssub{u}{l}"), format!("ssubf{u}{l}"));
    let src = ident_src(py, IDENT_CLAIM_JS, IDENT_CLAIM_PY);
    let route = format!("{o}/%7Bid%7D:claim");
    ident_deploy(c, ah, &route, "action", "&exec=public&object=allow", py, src)?;
    let hj = [("authorization", ah), ("content-type", "application/json")];
    props_exposed_as(c, ah, &route, &["PUT"])?;
    status(&c.anonymous().send("PUT", &format!("/act/{route}/props"), &hj, Some(IDENT_CLAIM_PROPS))?, 204)?;
    let put = |obj: &str, n: &str| {
        stored(&c.anonymous().send(
            "PUT",
            &format!("/act/{obj}/{n}"),
            &hj,
            Some(br#"{"body":"private note","$policy":{"read":["public"],"write":["public"]}}"#),
        )?)
    };
    let get = |auth: &str, obj: &str, n: &str| -> Result<String, String> {
        let r = c.anonymous().send("GET", &format!("/act/{obj}/{n}"), &[("authorization", auth)], None)?;
        status(&r, 200)?;
        Ok(r.body)
    };
    let claim = |auth: Option<&str>, n: &str, input: &str| {
        let h: Vec<(&str, &str)> = auth.map(|a| vec![("authorization", a)]).unwrap_or_default();
        c.anonymous().send("POST", &format!("/act/{o}/{n}:claim"), &h, Some(input.as_bytes()))
    };
    for n in ["1", "2", "3"] {
        put(&o, n)?;
    }
    if get(bh, &o, "1")?.contains("private note") {
        return Err("control: before any claim, bob must not read the prop:for-gated property".into());
    }
    // set-subject names the real caller: bob now reads the property, alice (who wrote it) does not.
    status(&claim(Some(bh), "1", "sv")?, 200)?;
    contains(&get(bh, &o, "1")?, "private note").map_err(|e| format!("after set-subject bob must read it: {e}"))?;
    if get(ah, &o, "1")?.contains("private note") {
        return Err("set-subject named bob, so alice must not read the prop:for-gated property".into());
    }
    // Negative: subject() written by the verb is a pairwise string, which no matcher honors.
    if !disclosing {
        status(&claim(Some(bh), "2", "pw")?, 200)?;
        // The write landed: `for` holds bob's pairwise identifier, so the missing admission is the matcher's.
        let stored_for: serde_json::Value =
            serde_json::from_str(&get(ah, &o, "2")?).map_err(|e| format!("object 2: {e}"))?;
        reading_of(false, stored_for["for"].as_str().unwrap_or(""), "bob")
            .map_err(|e| format!("the pw write did not land: {e}"))?;
        if get(bh, &o, "2")?.contains("private note") {
            return Err("a pairwise subject written into a prop:for property must not admit its caller".into());
        }
    }
    // The anonymous caller has no subject to write: forbidden, and nothing written.
    let anon = claim(None, "3", "sv")?;
    status(&anon, 403).and_then(|_| contains(&anon.body, "forbidden"))?;
    if get(ah, &o, "3")?.contains("\"for\"") {
        return Err("a refused anonymous set-subject must write nothing".into());
    }
    // A function may not write: forbidden-side-effect, nothing written.
    let froute = format!("{of}/%7Bid%7D:claim");
    ident_deploy(c, ah, &froute, "function", "&exec=public&object=allow", py, src)?;
    put(&of, "1")?;
    let f = c.anonymous().send_get_content(&format!("/act/{of}/1:claim"), &[("authorization", bh)], b"sv")?;
    status(&f, 403).and_then(|_| contains(&f.body, "forbidden-side-effect"))?;
    if get(ah, &of, "1")?.contains("\"for\"") {
        return Err("a function's refused set-subject must write nothing".into());
    }
    Ok(())
}

fn pairwise_identity_checks(r: &mut Runner, ah: &str, bh: &str, has_js: bool, has_py: bool) {
    let kind_tok = r.features.contains("identity-subject-kind");
    let disclosing = r.features.contains("identity-real");
    let set_subject_ok = r.features.contains("prop-matchers");
    let composes = r.features.contains("composition");
    // Whether a check can run: the tier it is authored in, and (for the pairwise ones) a server that is pairwise.
    let tier = |r: &mut Runner, id: &'static str, have: bool, py: bool| -> bool {
        if !have {
            r.skip(id, if py { "text/x-python not advertised" } else { "needs a JS source tier" });
        }
        have
    };
    let pairwise_only = |r: &mut Runner, id: &'static str, have: bool, py: bool| -> bool {
        if !tier(r, id, have, py) {
            false
        } else if !kind_tok {
            r.absent(id, "identity-subject-kind");
            false
        } else if disclosing {
            r.skip(id, "the server discloses the real identity (identity-real)");
            false
        } else {
            true
        }
    };

    if tier(r, "IDENT/SUBJECT-KIND", has_js, false) {
        r.run("IDENT/SUBJECT-KIND", Level::Optional("identity-subject-kind"), |c| {
            chk_ident_subject_kind(c, ah, bh, false, disclosing)
        });
    }
    if tier(r, "IDENT/SUBJECT-KIND-PY", has_py, true) {
        r.run("IDENT/SUBJECT-KIND-PY", Level::Optional("identity-subject-kind"), |c| {
            chk_ident_subject_kind(c, ah, bh, true, disclosing)
        });
    }
    if pairwise_only(r, "IDENT/PAIRWISE", has_js, false) {
        r.run("IDENT/PAIRWISE", Level::Optional("identity-subject-kind"), |c| {
            chk_ident_pairwise(c, ah, bh, false, composes)
        });
    }
    if pairwise_only(r, "IDENT/PAIRWISE-PY", has_py, true) {
        r.run("IDENT/PAIRWISE-PY", Level::Optional("identity-subject-kind"), |c| {
            chk_ident_pairwise(c, ah, bh, true, composes)
        });
    }
    if pairwise_only(r, "IDENT/INVOKER-PAIRWISE", has_js, false) && gate(r, "IDENT/INVOKER-PAIRWISE", "runs-as-owner") {
        r.run("IDENT/INVOKER-PAIRWISE", Level::Optional("identity-invoker"), |c| {
            chk_ident_invoker_pairwise(c, ah, bh, false)
        });
    }
    if pairwise_only(r, "IDENT/INVOKER-PAIRWISE-PY", has_py, true)
        && gate(r, "IDENT/INVOKER-PAIRWISE-PY", "runs-as-owner")
    {
        r.run("IDENT/INVOKER-PAIRWISE-PY", Level::Optional("identity-invoker"), |c| {
            chk_ident_invoker_pairwise(c, ah, bh, true)
        });
    }
    if pairwise_only(r, "IDENT/CLAIM-SUB", has_js, false) {
        r.run("IDENT/CLAIM-SUB", Level::Optional("identity-subject-kind"), |c| chk_ident_claim_sub(c, ah, bh, false));
    }
    if pairwise_only(r, "IDENT/CLAIM-SUB-PY", has_py, true) {
        r.run("IDENT/CLAIM-SUB-PY", Level::Optional("identity-subject-kind"), |c| chk_ident_claim_sub(c, ah, bh, true));
    }
    if tier(r, "IDENT/REAL", has_js, false) {
        r.run("IDENT/REAL", Level::Optional("identity-real"), |c| chk_ident_real(c, ah, bh, false));
    }
    if tier(r, "IDENT/REAL-PY", has_py, true) {
        r.run("IDENT/REAL-PY", Level::Optional("identity-real"), |c| chk_ident_real(c, ah, bh, true));
    }
    if tier(r, "IDENT/REQUIRES-REAL", has_js, false) {
        r.run("IDENT/REQUIRES-REAL", Level::Optional("identity-subject-kind"), |c| {
            chk_ident_requires_real(c, ah, false, disclosing)
        });
    }
    if tier(r, "IDENT/REQUIRES-REAL-PY", has_py, true) {
        r.run("IDENT/REQUIRES-REAL-PY", Level::Optional("identity-subject-kind"), |c| {
            chk_ident_requires_real(c, ah, true, disclosing)
        });
    }
    for (py, have) in [(false, has_js), (true, has_py)] {
        let id: &'static str = if py { "OBJ/SET-SUBJECT-PY" } else { "OBJ/SET-SUBJECT" };
        if !tier(r, id, have, py) {
            continue;
        }
        if !set_subject_ok {
            r.absent(id, "prop-matchers");
        } else if !r.features.contains("object-policy") {
            r.absent(id, "object-policy");
        } else if py {
            r.run("OBJ/SET-SUBJECT-PY", Level::Optional("object-set-subject"), |c| {
                chk_set_subject(c, ah, bh, true, disclosing)
            });
        } else {
            r.run("OBJ/SET-SUBJECT", Level::Optional("object-set-subject"), |c| {
                chk_set_subject(c, ah, bh, false, disclosing)
            });
        }
    }
}

#[cfg(test)]
mod profile_tests;

#[cfg(test)]
mod chain_tests {
    use super::{ChainWatch, CHAIN_TIMING};
    use std::time::Duration;

    /// The verdict on reads made at whole seconds, as `(second, status, count)`.
    fn verdict(reads: impl IntoIterator<Item = (u64, u16, Option<u64>)>) -> Option<(u64, String)> {
        let mut watch = ChainWatch::default();
        reads.into_iter().find_map(|(at, status, count)| {
            let got = watch.read(&CHAIN_TIMING, Duration::from_secs(at), status, count)?;
            Some((at, got.map_or_else(|e| e, |n| n.0)))
        })
    }

    #[track_caller]
    fn judged(got: Option<(u64, String)>, second: u64, words: &str) {
        let (at, text) = got.expect("no verdict");
        assert!(at == second && text.contains(words), "at {at} s: {text}");
    }

    #[test]
    fn a_chain_has_ended_only_after_ten_still_seconds() {
        judged(verdict((0..60).map(|s| (s, 200, Some(1)))), 10, "ended with the count at 1");
        // A second firing 9 s after the first restarts the quiet period.
        judged(verdict((0..60).map(|s| (s, 200, Some(if s < 9 { 1 } else { 2 })))), 19, "ended with the count at 2");
        // So does a read that fails.
        judged(verdict((0..60).map(|s| (s, if s == 9 { 503 } else { 200 }, Some(1)))), 19, "ended");
        // A chain that stops just before the deadline gets its quiet period after it.
        judged(verdict((0..60).map(|s| (s, 200, Some(s.min(28))))), 38, "ended with the count at 28");
    }

    #[test]
    fn a_chain_still_firing_at_the_deadline_is_judged_by_its_count() {
        judged(verdict((0..60).map(|s| (s, 200, Some(s * 8)))), 31, "too few firings");
        judged(verdict((0..60).map(|s| (s, 200, Some(s * 9)))), 31, "a server must bound it");
        // Exactly the low mark is still inconclusive, one more is not.
        judged(verdict([(1, 200, Some(1)), (31, 200, Some(256))]), 31, "unavailable: ");
        judged(verdict([(1, 200, Some(1)), (31, 200, Some(257))]), 31, "a server must bound it");
    }

    #[test]
    fn a_count_that_vanishes_is_not_an_end() {
        judged(verdict((0..60).map(|s| (s, 200, (s < 2).then_some(1)))), 31, "no longer shows the count");
        // A read without the count restarts the quiet period.
        judged(verdict((0..60).map(|s| (s, 200, (s != 9).then_some(1)))), 19, "ended with the count at 1");
    }

    #[test]
    fn a_throttled_read_is_never_a_failure() {
        judged(
            verdict((0..60).map(|s| (s, if s < 2 { 200 } else { 429 }, Some(1)))),
            31,
            "unavailable: reads of the object were answered 429",
        );
        judged(verdict((0..60).map(|s| (s, 429, None))), 31, "unavailable: ");
        // A single one only restarts the quiet period.
        judged(verdict((0..60).map(|s| (s, if s == 9 { 429 } else { 200 }, Some(1)))), 19, "ended");
    }

    #[test]
    fn a_hook_that_never_shows_is_unavailable_and_failing_reads_fail() {
        judged(verdict((0..60).map(|s| (s, 200, None))), 16, "did not fire");
        judged(verdict((0..60).map(|s| (s, if s < 2 { 200 } else { 503 }, Some(1)))), 31, "kept failing");
    }
}

#[cfg(test)]
mod tests {
    use super::{
        detail_names, detail_names_any, problem_detail, qin, reading_of, reads_real, record_line,
        repeated_field_outcome, Outcome, Record, Resp,
    };

    fn answer(status: u16, headers: &[(&str, &str)], body: &str) -> Resp {
        Resp { status, headers: headers.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect(), ..problem(body) }
    }

    #[test]
    fn telling_part_finds_what_marks_one_side_and_nothing_that_varies_within_it() {
        let body = |path: &str, detail: &str| {
            format!(
                r#"{{"status":400,"restact_code":"invalid-input","detail":"{detail}","instance":"/act/{path}:seal"}}"#
            )
        };
        // Four answers at two paths of one side, the n-th made by `at(n, path)`.
        let side = |s: &str, at: &dyn Fn(usize, &str) -> Resp| -> Vec<super::AnswerParts> {
            (0..4)
                .map(|n| {
                    let path = format!("m/{s}{}", n / 2);
                    super::answer_parts(&at(n, &path), &path)
                })
                .collect()
        };
        let plain = |_: usize, p: &str| answer(400, &[("vary", "origin")], &body(p, "no"));
        let held = side("a", &plain);
        assert_eq!(super::telling_part(&held, &side("b", &plain)), None);

        // Tags the mask leaves alone, so these values differ between the sides too: the date, a request id, a hash
        // over a body that names the path, a coarse clock.
        let noisy = |ticks: [&'static str; 4]| {
            move |n: usize, p: &str| {
                let tag = p.replace('/', "-");
                let (id, hash) = (format!("{tag}-{n}"), format!("\"{tag}\""));
                let h = [("date", id.as_str()), ("x-request-id", &id), ("etag", &hash), ("x-service-time", ticks[n])];
                answer(400, &h, &body(p, "no"))
            }
        };
        let (a, b) = (side("a", &noisy(["1", "1", "1", "1"])), side("b", &noisy(["1", "1", "2", "2"])));
        assert_eq!(super::telling_part(&a, &b), None);

        let told = |part: &str, got: Option<String>| {
            let got = got.unwrap_or_else(|| panic!("{part}: the difference was missed"));
            assert!(got.starts_with(&format!("{part}:")), "{part}: {got}");
        };
        let h = [("vary", "origin")];
        type At<'a> = &'a dyn Fn(usize, &str) -> Resp;
        let cases: [(&str, At); 8] = [
            ("status", &|_, p| answer(404, &h, &body(p, "no"))),
            ("header vary", &|_, p| answer(400, &[], &body(p, "no"))),
            ("header etag", &|_, p| answer(400, &[h[0], ("etag", "\"1\"")], &body(p, "no"))),
            ("body detail", &|_, p| answer(400, &h, &body(p, "yes"))),
            ("body extra", &|_, p| answer(400, &h, &body(p, "no").replace("{\"status\"", "{\"extra\":1,\"status\""))),
            ("body", &|_, _| answer(400, &h, "not JSON")),
            // A value of its own for each reference, where a free path always gives the same.
            ("body detail", &|n, p| answer(400, &h, &body(p, &format!("version {}", n / 2)))),
            // A new value each time, on one side only.
            ("header x-backend-id", &|n, p| answer(400, &[h[0], ("x-backend-id", &n.to_string())], &body(p, "no"))),
        ];
        for (part, at) in cases {
            let other = side("b", at);
            told(part, super::telling_part(&held, &other));
            told(part, super::telling_part(&other, &held));
        }
    }

    #[test]
    fn runner_helpers_formatting_leak_scan_and_identity() {
        use std::sync::atomic::Ordering::Relaxed;
        // Anchoring policy.
        let _g = crate::client::tests::FLAGS.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(super::advertised_binding(r#"{"service":{}}"#), "implicit");
        assert_eq!(super::advertised_binding(r#"{"service":{"objectBinding":"strict"}}"#), "strict");
        crate::client::COUPLED_BINDING.store(false, Relaxed);
        assert!(!super::Runner::anchoring("OPT/DATAPLANE-04"));
        crate::client::COUPLED_BINDING.store(true, Relaxed);
        assert!(super::Runner::anchoring("OPT/DATAPLANE-04"));
        for id in [
            "OPT/OBJBIND-STRICT",
            "OPT/DELETE-REFUSE-CASCADE",
            "AUTHZ/FRESHKEY-01",
            "AUTHZ/CASCADE-FAILCLOSED",
            "AUTHZ/CASCADE-PARITY",
            "AUTHZ/CASCADE-REFUSE-PARITY",
            "AUTHZ/ANCESTOR-CLAIM-VERB-FRAME",
            "AUTHZ/ROOT-SCOPE-DEFINE-403",
        ] {
            assert!(!super::Runner::anchoring(id), "{id} measures the absent object");
        }
        crate::client::COUPLED_BINDING.store(false, Relaxed);

        // Pass note formatting in text and JSON.
        let mut rec = Record::new("OPT/X-01", Outcome::Pass);
        rec.label = "doc §s".to_string();
        assert!(!record_line(&rec, true, false, false).contains('('), "a bare PASS has no suffix");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&record_line(&rec, false, false, false)).unwrap()["detail"],
            serde_json::Value::Null
        );
        rec.note = Some("refused 400".to_string());
        assert!(record_line(&rec, true, false, false).ends_with(" (refused 400)"));
        let j: serde_json::Value = serde_json::from_str(&record_line(&rec, false, false, false)).unwrap();
        assert_eq!((j["result"].as_str(), j["detail"].as_str()), (Some("PASS"), Some("refused 400")));

        // Repeated field outcomes.
        let ok = |s, c, b| repeated_field_outcome(s, c, b).map_or_else(|e| format!("ERR {e}"), String::from);
        assert!(ok(400, "invalid-input", "").starts_with("refused"));
        assert!(ok(200, "", "one, two").starts_with("passed combined"));
        assert!(ok(204, "", "one, two").starts_with("passed combined"));
        for (s, c, b) in [
            (200, "", "one"),
            (200, "", "two"),
            (422, "invalid-input", ""),
            (200, "", "two, one"),
            (200, "", " one, two "),
            (200, "", "one,two"),
            (200, "", ""),
            (403, "forbidden", ""),
            (500, "", "one, two"),
            (400, "forbidden", ""),
            (400, "", ""),
        ] {
            assert!(ok(s, c, b).starts_with("ERR"), "{s} {c:?} {b:?}");
        }

        // Leak scan passes over whole tokens only.
        let v = |j: &str| serde_json::from_str::<serde_json::Value>(j).unwrap();
        assert!(
            !super::json_names(&v(r#"{"id":"V99aS38PaYalicetsAzkvtmuRiRG64RmEKq9dcmhNimI"}"#), "alice"),
            "a whole token is passed over"
        );
        assert!(super::json_names(&v(r#"{"x":[{"detail":"held by alice"}]}"#), "alice"), "a nested value is searched");
        assert!(super::json_names(&v(r#"{"owner":{"alice":true}}"#), "alice"), "a member name is searched");
        assert!(
            super::json_names(&v(r#"{"instance":"acgx\/inner"}"#), "acgx/inner"),
            "an escaped path is searched decoded"
        );
        assert!(super::json_names(&v(r#"{"t":"xxxxxxxxxxxxxxxxalice"}"#), "alice"), "21 characters is not a token");
        assert!(!super::json_names(&v(r#"{"t":"xxxxxxxxxxxxxxxxxalice"}"#), "alice"), "22 characters is");

        // Identity reading, consistency, and read-tier implications.
        let set = |t: &[&str]| t.iter().map(|s| s.to_string()).collect::<std::collections::HashSet<_>>();
        assert!(reads_real(&set(&["caller-identity"])));
        assert!(reads_real(&set(&["identity-subject-kind", "identity-real"])));
        assert!(!reads_real(&set(&["caller-identity", "identity-subject-kind"])));
        assert!(reading_of(reads_real(&set(&["identity-subject-kind"])), "alice", "alice").is_err());

        let pw = "A".repeat(43);
        assert!(reading_of(true, "alice", "alice").is_ok());
        assert!(reading_of(true, &pw, "alice").is_err());
        assert!(reading_of(false, &pw, "alice").is_ok());
        assert!(reading_of(false, "alice", "alice").is_err());
        assert!(reading_of(false, &format!("{pw}+"), "alice").is_err());
        assert!(reading_of(false, &"A".repeat(21), "alice").is_err());

        assert!(super::identity_consistency(&set(&["prop-matchers", "object-data-access"])).is_ok());
        assert!(super::identity_consistency(&set(&["caller-identity"])).is_err());
        assert!(super::identity_consistency(&set(&["caller-identity", "identity-subject-kind"])).is_ok());
        let pw_set = ["caller-identity", "identity-subject-kind", "prop-matchers", "object-data-access"];
        assert!(super::identity_consistency(&set(&pw_set)).is_err());
        let mut with_ss = pw_set.to_vec();
        with_ss.push("object-set-subject");
        assert!(super::identity_consistency(&set(&with_ss)).is_ok());
        let mut with_real = pw_set.to_vec();
        with_real.push("identity-real");
        assert!(super::identity_consistency(&set(&with_real)).is_ok());

        assert!(super::read_tier_implications(&set(&[])).is_ok());
        assert!(super::read_tier_implications(&set(&["object-data-read", "object-self-path"])).is_ok());
        assert!(super::read_tier_implications(&set(&["object-data-access", "object-data-read", "object-cas"])).is_ok());
        for broken in [
            &["object-data-access"][..],
            &["object-self-path"],
            &["object-binary"],
            &["verb-object-query"],
            &["object-data-read", "object-cas"],
            &["object-data-read", "object-remove"],
            &["object-data-read", "object-set-subject"],
            &["object-data-read", "object-binary-write"],
        ] {
            assert!(super::read_tier_implications(&set(broken)).is_err(), "{broken:?}");
        }
    }

    fn problem(body: &str) -> Resp {
        Resp {
            status: 400,
            etag: None,
            allow: None,
            location: None,
            ctype: None,
            nosniff: None,
            csp: None,
            cache_control: None,
            vary: None,
            read_set: None,
            body: body.to_string(),
            headers: Vec::new(),
            body_bytes: body.as_bytes().to_vec(),
        }
    }

    #[test]
    fn a_second_delivery_the_server_held_fails_even_when_it_is_then_refused_in_flight() {
        let answer = |status: u16| {
            let mut r = problem(r#"{"restact_code":"request-in-flight"}"#);
            r.status = status;
            r.headers = vec![("retry-after".to_string(), "1".to_string())];
            r
        };
        let prompt = super::Held::Answered { repeat: answer(409), first: answer(200) };
        assert!(super::second_delivery_refused_at_once(&prompt).is_ok());
        for held in [super::Held::Waited(answer(409), answer(200)), super::Held::Waited(answer(200), answer(409))] {
            let why = super::second_delivery_refused_at_once(&held).expect_err("held past the bound");
            assert!(why.contains("not answered at once"), "{why}");
        }
    }

    #[test]
    fn a_fixed_route_may_answer_200_and_a_route_new_to_this_run_must_answer_201() {
        let reply = |status: u16| {
            let mut r = problem("{}");
            r.status = status;
            r
        };
        let verb = format!("conft-{}:v", super::run_uid());
        let keyed = format!("{}:run", super::httpv_fresh_key("t").replace('-', ""));
        let calling = format!("conf:v&kind=action&calls={}:v", super::run_uid());
        for fixed in ["conf:v&kind=action", "conf/%7Bid%7D:item", calling.as_str()] {
            assert!(super::deployed(fixed, &reply(200)).is_ok(), "{fixed}");
            assert!(super::deployed(fixed, &reply(201)).is_ok(), "{fixed}");
            assert!(super::deployed(fixed, &reply(204)).is_err(), "{fixed}");
        }
        for fresh in [verb.as_str(), keyed.as_str()] {
            assert!(super::deployed(fresh, &reply(201)).is_ok(), "{fresh}");
            assert!(super::deployed(fresh, &reply(200)).is_err(), "{fresh}");
            assert!(super::deployed(fresh, &reply(204)).is_err(), "{fresh}");
        }
    }

    #[test]
    fn problem_detail_deploy_status_qin_and_schedule_helpers() {
        for (code, ok) in [(200, true), (201, true), (204, false), (202, false), (400, false), (409, false)] {
            let mut r = problem("{}");
            r.status = code;
            assert_eq!(super::deploy_replaced(&r).is_ok(), ok, "{code}");
        }

        let named = problem(r#"{"detail":"the parameter http is not recognized"}"#);
        assert!(detail_names(&named, "http").is_ok());
        for detail in [
            "the parameter https is not recognized",
            "the parameter http_produces is not recognized",
            "the parameter httpv-absent is not recognized",
            "the parameter xhttp is not recognized",
            "",
        ] {
            let r = problem(&format!(r#"{{"detail":"{detail}"}}"#));
            assert!(detail_names(&r, "http").is_err(), "{detail:?} does not name `http`");
        }
        for detail in ["http is not recognized", "unrecognized: http", "unrecognized (http=true)", "`http`"] {
            let r = problem(&format!(r#"{{"detail":"{detail}"}}"#));
            assert!(detail_names(&r, "http").is_ok(), "{detail:?} names `http`");
        }
        assert!(
            detail_names(&problem(r#"{"type":"https://x/http","title":"http","detail":"nothing"}"#), "http").is_err()
        );
        for body in ["not json", "{}", r#"{"detail":7}"#, r#"{"detail":null}"#] {
            assert!(detail_names(&problem(body), "http").is_err(), "{body}");
        }

        let r = problem(r#"{"detail":"request_headers is not recognized"}"#);
        assert!(detail_names_any(&r, &["http", "request_headers"]).is_ok());
        let e = detail_names_any(&problem(r#"{"detail":"nothing to see"}"#), &["http", "request_headers"])
            .expect_err("names neither");
        assert!(e.contains("`http`") && e.contains("`request_headers`"), "{e}");

        assert_eq!(problem_detail(&problem(r#"{"detail":"x y"}"#)), "x y");
        for body in ["", "[]", r#"{"detail":1}"#, "{"] {
            assert_eq!(problem_detail(&problem(body)), "", "{body:?}");
        }

        for (path, input, want) in [
            ("/act/x:f", "a b", "/act/x:f?input=a%20b"),
            ("/p", "x:y+z", "/p?input=x%3Ay%2Bz"),
            ("/p", "A-z_0.9~", "/p?input=A-z_0.9~"),
            ("/p", "100%", "/p?input=100%25"),
            ("/p", "é", "/p?input=%C3%A9"),
        ] {
            assert_eq!(qin(path, input), want, "qin({path:?}, {input:?})");
        }

        let c = crate::client::Client::new("http://127.0.0.1:9".to_string(), None);
        let e = c.send("GET", "/act/x:f", &[], Some(b"in")).err().unwrap_or_default();
        assert!(e.contains("GET with content"), "{e}");
        let ok = c.send("GET", "/act/x:f", &[], Some(b"")).err().unwrap_or_default();
        assert!(!ok.contains("GET with content"), "{ok}");
        let allowed = c.send_get_content("/act/x:f", &[], b"in").err().unwrap_or_default();
        assert!(allowed.starts_with("transport"), "{allowed}");

        assert_eq!(quiet_window_secs(10), 16);
        assert_eq!(quiet_window_secs(2), 8);

        assert_eq!(
            floor_from_detail(r#"{"detail":"intervalSeconds=1 is below the server floor 10","status":400}"#),
            Some(10)
        );
        assert_eq!(floor_from_detail(r#"{"detail":"intervalSeconds=1 is below the server floor 2."}"#), Some(2));
        assert_eq!(floor_from_detail(r#"{"detail":"target 'a:b' does not resolve to a deployed verb"}"#), None);
        assert_eq!(floor_from_detail("not json"), None);
    }

    use super::{floor_from_detail, openapi_path_key, quiet_window_secs};

    /// The literal ids at the `call` sites in `src`. A first argument that is not a string
    /// literal panics: the guard could not see its id, so the call must be written with one.
    fn site_ids(src: &str, call: &str) -> Vec<String> {
        let mut ids = Vec::new();
        let mut rest = src;
        while let Some(at) = rest.find(call) {
            rest = &rest[at + call.len()..];
            let after = rest.trim_start();
            let lit = after.strip_prefix('"');
            let end = lit.and_then(|l| l.find('"'));
            match (lit, end) {
                (Some(l), Some(end)) => ids.push(l[..end].to_string()),
                _ => {
                    let head: String = after.chars().take(40).collect();
                    assert!(call == "r.skip(" || call == "r.fail(", "{call} needs a string-literal id, found `{head}`");
                }
            }
        }
        ids
    }

    /// The ids at the call sites that RUN a check (`r.run`, `r.run_cond`). A check id names one
    /// check in the report and in docs, so it may be run from one place only. A `r.skip` or
    /// `r.fail` for the same id is another arm of the same check (feature, fixture or token
    /// absent), which is why those are not counted here.
    fn run_site_ids(src: &str) -> Vec<String> {
        let mut ids = site_ids(src, "r.run(");
        ids.extend(site_ids(src, "r.run_cond("));
        ids
    }

    fn duplicates(ids: &[String]) -> Vec<String> {
        let mut seen = std::collections::BTreeSet::new();
        let mut dup = std::collections::BTreeSet::new();
        for id in ids {
            if !seen.insert(id) {
                dup.insert(id.clone());
            }
        }
        dup.into_iter().collect()
    }

    #[test]
    fn runner_source_id_and_limit_invariants() {
        // Guard selftest: duplicate run vs run+skip.
        let dup_src = r#"r.run("CORE/X-01", "d", Must, |c| ok); r.run(
            "CORE/X-01", "d", Must, |c| ok); r.skip("CORE/X-01", "d", "why");"#;
        assert_eq!(duplicates(&run_site_ids(dup_src)), vec!["CORE/X-01".to_string()]);
        let ok_src = r#"r.run("CORE/X-02", "d", Must, |c| ok); r.skip("CORE/X-02", "d", "why");"#;
        assert!(duplicates(&run_site_ids(ok_src)).is_empty());

        let src = runner_source();

        // Compute limit is SHOULD, and OPT/COMP-04 accepts both 504 timeout and 429 cpu-budget.
        assert!(src.contains(r#"r.run("CORE/LIM-02", Should,"#), "CORE/LIM-02 must stay a SHOULD check");
        let comp = &src[src.find(r#"r.run("OPT/COMP-04""#).expect("OPT/COMP-04 is registered")..];
        let comp = &comp[..comp.find("});").expect("the check ends")];
        assert!(
            comp.contains("504 =>") && comp.contains("429 =>"),
            "OPT/COMP-04 must accept 504 timeout and 429 cpu-budget"
        );

        // Every check id is run from exactly one place.
        let ids = run_site_ids(&src);
        assert!(ids.len() > 150, "the scan found only {} run sites; the pattern drifted", ids.len());
        assert_eq!(duplicates(&ids), Vec::<String>::new(), "check ids run from more than one place");

        // Every skip/fail id has a run site.
        let runs: std::collections::BTreeSet<String> = ids.into_iter().collect();
        let mut orphans: Vec<String> = site_ids(&src, "r.skip(")
            .into_iter()
            .chain(site_ids(&src, "r.fail("))
            .filter(|id| !runs.contains(id))
            .collect();
        let mut rest = src.as_str();
        while let Some(at) = rest.find("for id in [") {
            rest = &rest[at + "for id in [".len()..];
            let Some(end) = rest.find(']') else { break };
            for lit in rest[..end].split('"').skip(1).step_by(2) {
                if !runs.contains(lit) {
                    orphans.push(lit.to_string());
                }
            }
        }
        orphans.sort();
        orphans.dedup();
        assert_eq!(orphans, Vec::<String>::new(), "skip/fail ids with no run site");
    }

    /// The checks that leave state on the server, so a second run must name other objects.
    const LASTING_STATE_IDS: [&str; 22] = [
        "OPT/DATAPROP-01",
        "OPT/DATAPROP-02",
        "OPT/PROPDEF-01",
        "AUTHZ/CREATE-ONLY",
        "AUTHZ/COND-VERB-FACETS",
        "OPT/DATAPROP-NARROW-03",
        "OPT/ADMIN-REOWN-02",
        "AUTHZ/SUBDELIVER-REVOKE",
        "AUTHZ/DELEG-TRACES",
        "OPT/PUTNULL-FINAL",
        "CONS/ATOMIC-DISCARD",
        "AUTHZ/ANCESTOR-CLAIM",
        "REC/IDEM-01",
        "OPT/PROPDEF-03",
        "OPT/HOOK-ONCREATE",
        "OPT/HOOK-NO-FAIL-TRIGGER",
        "REG/SUBSCRIPTION-FIRES",
        "OPT/HTTPV-COMMIT",
        "AUTHZ/SUBDELIVER-DELETE",
        "AUTHZ/DELEG-ELEVATED-DOOR",
        "AUTHZ/DELEG-REGISTRATION",
        "AUTHZ/DELEG-ELEVATED-DOOR-SCHEDULE",
    ];

    /// The ids among `ids` whose run block (the `|c| {` closure) does not call `run_uid()`.
    fn without_run_uid(src: &str, ids: &[&str]) -> Vec<String> {
        let block = |id: &str| -> Option<String> {
            for call in ["r.run(", "r.run_cond("] {
                for (at, _) in src.match_indices(call) {
                    let rest = &src[at + call.len()..];
                    let Some(after) = rest.trim_start().strip_prefix('"').and_then(|l| l.strip_prefix(id)) else {
                        continue;
                    };
                    let Some(after) = after.strip_prefix('"') else { continue };
                    let body: Vec<char> = after[after.find("|c| {")?..].chars().collect();
                    let open = body.iter().position(|c| *c == '{')?;
                    let close = matching_brace(&body, open)?;
                    return Some(body[open..=close].iter().collect());
                }
            }
            None
        };
        ids.iter()
            .filter(|id| {
                let body = block(id).unwrap_or_else(|| panic!("no `|c| {{` run block found for {id}"));
                !body.contains("run_uid()")
            })
            .map(|id| id.to_string())
            .collect()
    }

    #[test]
    fn checks_with_lasting_state_name_their_objects_per_run() {
        // Guard selftest: the second block's call must not count for the first, whose id is a prefix of it.
        let two = r#"r.run("T/A", Must, |c| { put("fixed/}"); Ok(()) });
            r.run(
                "T/A-2", Must, |c| { let u = run_uid(); put(&u) });"#;
        assert_eq!(without_run_uid(two, &["T/A", "T/A-2"]), vec!["T/A".to_string()]);

        assert_eq!(
            without_run_uid(&runner_source(), &LASTING_STATE_IDS),
            Vec::<String>::new(),
            "each of these checks must call run_uid()"
        );
    }

    fn runner_source() -> String {
        let src = include_str!("main.rs").replace("\r\n", "\n");
        match src.split_once("#[cfg(test)]\nmod tests") {
            Some((head, _)) => head.to_string(),
            None => panic!("the test module marker moved; update runner_source"),
        }
    }

    /// Every string literal in `src` (plain, byte and raw), with its 1-based line. Comments are
    /// skipped, `//` inside a string is not a comment, and char literals are not mistaken for
    /// the start of a string.
    fn string_literals(src: &str) -> Vec<(usize, String)> {
        let b: Vec<char> = src.chars().collect();
        let mut out = Vec::new();
        let (mut i, mut line) = (0usize, 1usize);
        while i < b.len() {
            let c = b[i];
            if c == '\n' {
                line += 1;
                i += 1;
            } else if c == '/' && b.get(i + 1) == Some(&'/') {
                while i < b.len() && b[i] != '\n' {
                    i += 1;
                }
            } else if c == '/' && b.get(i + 1) == Some(&'*') {
                let mut depth = 0;
                while i < b.len() {
                    if b[i] == '/' && b.get(i + 1) == Some(&'*') {
                        depth += 1;
                        i += 2;
                    } else if b[i] == '*' && b.get(i + 1) == Some(&'/') {
                        depth -= 1;
                        i += 2;
                        if depth == 0 {
                            break;
                        }
                    } else {
                        if b[i] == '\n' {
                            line += 1;
                        }
                        i += 1;
                    }
                }
            } else if (c == 'r' || (c == 'b' && b.get(i + 1) == Some(&'r')))
                && (i == 0 || !(b[i - 1].is_alphanumeric() || b[i - 1] == '_'))
                && {
                    let mut j = i + if c == 'b' { 2 } else { 1 };
                    while b.get(j) == Some(&'#') {
                        j += 1;
                    }
                    b.get(j) == Some(&'"')
                }
            {
                let mut j = i + if c == 'b' { 2 } else { 1 };
                let mut hashes = 0;
                while b[j] == '#' {
                    hashes += 1;
                    j += 1;
                }
                j += 1;
                let start = j;
                let close: Vec<char> = std::iter::once('"').chain(std::iter::repeat_n('#', hashes)).collect();
                while j < b.len() && b[j..].len() >= close.len() && b[j..j + close.len()] != close[..] {
                    j += 1;
                }
                let lit: String = b[start..j.min(b.len())].iter().collect();
                line += lit.matches('\n').count();
                out.push((line - lit.matches('\n').count(), lit));
                i = j + close.len();
            } else if c == '"' {
                let start_line = line;
                let mut j = i + 1;
                let mut lit = String::new();
                while j < b.len() && b[j] != '"' {
                    if b[j] == '\\' {
                        lit.push(b[j]);
                        j += 1;
                    }
                    if j < b.len() {
                        if b[j] == '\n' {
                            line += 1;
                        }
                        lit.push(b[j]);
                        j += 1;
                    }
                }
                out.push((start_line, lit));
                i = j + 1;
            } else if c == '\'' {
                // A char literal ('x', '\n', '\u{..}', '"') or a lifetime ('a).
                if b.get(i + 1) == Some(&'\\') {
                    let mut j = i + 2;
                    while j < b.len() && b[j] != '\'' {
                        j += 1;
                    }
                    i = j + 1;
                } else if b.get(i + 2) == Some(&'\'') {
                    i += 3;
                } else {
                    i += 1;
                }
            } else {
                i += 1;
            }
        }
        out
    }

    /// Index of the `}` that closes the `{` at `open`, counting braces outside strings, char
    /// literals and comments with the same rules as `string_literals`. `None` if unbalanced.
    fn matching_brace(b: &[char], open: usize) -> Option<usize> {
        let (mut i, mut depth) = (open, 0usize);
        while i < b.len() {
            let c = b[i];
            if c == '/' && b.get(i + 1) == Some(&'/') {
                while i < b.len() && b[i] != '\n' {
                    i += 1;
                }
            } else if c == '/' && b.get(i + 1) == Some(&'*') {
                let mut d = 0;
                while i < b.len() {
                    if b[i] == '/' && b.get(i + 1) == Some(&'*') {
                        d += 1;
                        i += 2;
                    } else if b[i] == '*' && b.get(i + 1) == Some(&'/') {
                        d -= 1;
                        i += 2;
                        if d == 0 {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
            } else if (c == 'r' || (c == 'b' && b.get(i + 1) == Some(&'r')))
                && (i == 0 || !(b[i - 1].is_alphanumeric() || b[i - 1] == '_'))
                && {
                    let mut j = i + if c == 'b' { 2 } else { 1 };
                    while b.get(j) == Some(&'#') {
                        j += 1;
                    }
                    b.get(j) == Some(&'"')
                }
            {
                let mut j = i + if c == 'b' { 2 } else { 1 };
                let mut hashes = 0;
                while b[j] == '#' {
                    hashes += 1;
                    j += 1;
                }
                j += 1;
                let close: Vec<char> = std::iter::once('"').chain(std::iter::repeat_n('#', hashes)).collect();
                while j < b.len() && b[j..].len() >= close.len() && b[j..j + close.len()] != close[..] {
                    j += 1;
                }
                i = j + close.len();
            } else if c == '"' {
                let mut j = i + 1;
                while j < b.len() && b[j] != '"' {
                    j += if b[j] == '\\' { 2 } else { 1 };
                }
                i = j + 1;
            } else if c == '\'' {
                if b.get(i + 1) == Some(&'\\') {
                    let mut j = i + 2;
                    while j < b.len() && b[j] != '\'' {
                        j += 1;
                    }
                    i = j + 1;
                } else if b.get(i + 2) == Some(&'\'') {
                    i += 3;
                } else {
                    i += 1;
                }
            } else {
                if c == '{' {
                    depth += 1;
                } else if c == '}' {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                i += 1;
            }
        }
        None
    }

    /// `src` with every `#[cfg(test)] mod name { .. }` block (at any nesting) blanked to spaces,
    /// newlines kept so line numbers stay right. Code before and after each block is kept.
    fn without_test_modules(src: &str) -> String {
        let mut b: Vec<char> = src.chars().collect();
        let attr: Vec<char> = "#[cfg(test)]".chars().collect();
        let mut i = 0;
        while i + attr.len() <= b.len() {
            let at_line_start = b[..i].iter().rev().take_while(|c| **c != '\n').all(|c| c.is_whitespace());
            if at_line_start && b[i..i + attr.len()] == attr[..] {
                let mut j = i + attr.len();
                while b.get(j).is_some_and(|c| c.is_whitespace()) {
                    j += 1;
                }
                let line: String = b[j..].iter().take_while(|c| **c != '\n').collect();
                let trimmed = line.trim_end();
                let decl = trimmed.strip_prefix("pub ").unwrap_or(trimmed);
                if decl.starts_with("mod ") && trimmed.ends_with('{') {
                    let open = j + trimmed.chars().count() - 1;
                    if let Some(close) = matching_brace(&b, open) {
                        for c in &mut b[i..=close] {
                            if *c != '\n' {
                                *c = ' ';
                            }
                        }
                        i = close + 1;
                        continue;
                    }
                }
            }
            i += 1;
        }
        b.into_iter().collect()
    }

    /// restact#425: check labels carry no design-record id, and the guard skips test modules.
    #[test]
    fn check_labels_carry_no_design_record_id() {
        let sample = "#[cfg(test)]\nmod t {\n fn x() { let _ = \"}\"; let _ = \"ADR-0009\"; }\n}\nfn prod() { let s = \"ADR-0001\"; }";
        let lits: Vec<String> = string_literals(&without_test_modules(sample)).into_iter().map(|(_, l)| l).collect();
        assert_eq!(lits, vec!["ADR-0001".to_string()]);

        let mut hits = Vec::new();
        for (line, lit) in string_literals(&without_test_modules(&include_str!("main.rs").replace("\r\n", "\n"))) {
            let c: Vec<char> = lit.chars().collect();
            let digit = |k: usize| c.get(k).is_some_and(char::is_ascii_digit);
            let starts = |at: usize, pat: &str| pat.chars().enumerate().all(|(k, p)| c.get(at + k) == Some(&p));
            for at in 0..c.len() {
                let hit = (starts(at, "ADR-") && (4..8).all(|k| digit(at + k)))
                    || (starts(at, "restact#") && digit(at + 8))
                    || (starts(at, "(D") && digit(at + 2));
                if hit {
                    hits.push(format!(
                        "line {line}: {}",
                        c[at.saturating_sub(20)..(at + 30).min(c.len())].iter().collect::<String>()
                    ));
                }
            }
        }
        assert_eq!(hits, Vec::<String>::new(), "design-record ids inside string literals");
    }

    #[test]
    #[should_panic(expected = "needs a string-literal id")]
    fn a_non_literal_run_id_is_refused() {
        run_site_ids("r.run(id, \"d\", Must, |c| ok);");
    }

    #[test]
    fn openapi_path_key_wildcard_and_colon_rules() {
        let cases: &[(&str, &str)] = &[
            ("docs/{id}:read", "/act/docs/{id}:read"),
            ("a/{id}/b/{id}:probe", "/act/a/{id}/b/{id2}:probe"),
            ("a/{id}/b/{id}/c/{id}:v", "/act/a/{id}/b/{id2}/c/{id3}:v"),
            ("docs:list", "/act/docs:list"),
            ("docs", "/act/:docs"),
            ("id2/{id}/id2/{id}:v", "/act/id2/{id}/id2/{id2}:v"),
            ("a/{id2}/{id}:v", "/act/a/{id2}/{id}:v"),
            ("a:b/{id}/c/{id}:v", "/act/a:b/{id}/c/{id2}:v"),
            (":bulkImport", "/act/:bulkImport"),
            ("noColon", "/act/:noColon"),
        ];
        for (route, want) in cases {
            assert_eq!(openapi_path_key(route), *want, "route={route:?}");
        }

        let mut paths = serde_json::Map::new();
        paths.insert("/act/a/{id}/b/{id2}:probe".into(), serde_json::json!({}));
        assert!(paths.contains_key(&openapi_path_key("a/{id}/b/{id}:probe")));
        assert!(!paths.contains_key(&openapi_path_key("a/{id}/b/{id}:other")));
        assert!(!paths.contains_key(&openapi_path_key("a/{id}/c/{id}:probe")));
        assert_ne!(openapi_path_key("a/{id}/b/{id}:probe"), "/act/a/{id}/b/{id}:probe");
    }

    #[test]
    fn a_tool_name_is_the_mounts_seal_only_if_it_names_it() {
        let path = "ws/1/secrets/conf-birth";
        for name in ["seal", "secrets_seal", "seal-secret", "ws/{ws}/secrets/{name}:seal"] {
            assert!(super::names_seal_tool(name, path), "{name}");
        }
        for name in ["unseal", "sealed_secrets", "seal_envelope", "call_action", "list_objects"] {
            assert!(!super::names_seal_tool(name, path), "{name}");
        }
    }
}
