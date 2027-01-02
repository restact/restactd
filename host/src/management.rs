//! The management plane: verb upload + verb-property CRUD.
//!
//! `POST /act/modules` (upload/register a verb — wasm or interpreted source) and
//! the `:verb/{code,policy,meta,props}` property plane (GET/PUT/DELETE), each
//! gated by the verb's policy. Content negotiation on `code` (source vs wasm),
//! F-2 conditional requests, and source-deploy quota metering live here.

use super::*;

use crate::discovery::{deployment_tag, verb_meta_json};
use crate::executors::{DeclarationOverlap, PropsWrite, RefusedName};
use crate::policy::{render_subjects, Subject};
use crate::registry::{NativeConflict, NativeWrite};
use crate::wasm_exec::{CodeTarget, InputRefusal, ParamCause, Retry};
use crate::write_rules::{
    canonical_call_entry, check_canonical_route, check_description_len, check_new_code_route, check_presentation_kind,
    check_produces_len, check_produces_media, hidden_route, non_canonical_object_path, parse_exec, parse_kind,
    placeholder_call_warnings, WriteRules,
};

#[derive(Deserialize)]
pub(crate) struct UploadParams {
    /// Route id to deploy under, e.g. `docs:summarize` or `docs/{id}:wordCount`.
    verb: String,
    /// Invocation taxonomy: `function` (GET) or `action` (POST, default).
    kind: Option<String>,
    /// Execute visibility: `public` (default) or `owner` (MOO subset; ADR-0017).
    exec: Option<String>,
    /// Capability grant: `allow` or `deny`; anything else is 400. `deny` withholds the compose capability even if the
    /// component imports it (E-3 attenuation). Omitted: granted on a first deploy, else the stored grant (ADR-0205).
    compose: Option<String>,
    /// Capability grant: `allow` or `deny`; anything else is 400. `deny` withholds the object-data capability even if the
    /// component imports it (ADR-0023). Omitted: granted on a first deploy, else the stored grant (ADR-0205).
    object: Option<String>,
    /// Capability grant: `allow` or `deny`; anything else is 400. Only `allow` grants the event-publish capability
    /// (ADR-0030). Omitted: withheld on a first deploy, else the stored grant (ADR-0205).
    event: Option<String>,
    /// Capability grant: `allow` or `deny`; anything else is 400. Only `allow` grants the `llm` typed-connector
    /// capability (ADR-0095). Omitted: withheld on a first deploy, else the stored grant (ADR-0205). D4's deploy-time
    /// purity check runs first, so a `function` that imports `llm` is refused regardless of this param.
    llm: Option<String>,
    /// Capability grant: `allow` or `deny`. This host has no `webhook` capability, so `deny` is accepted and
    /// `allow` is refused (ADR-0205).
    webhook: Option<String>,
    /// Output media type the invocation response should carry (e.g. `text/html`).
    /// Absent → `application/json` for a script verb (#2201), else the default `application/octet-stream` (ADR-0023).
    produces: Option<String>,
    /// Comma-separated verb ids this module may call (declared call graph). Never read: the list is
    /// split before it is decoded, so `declared_call_entries` reads the raw query. The field keeps the
    /// name known to the extractor, which refuses a repeat.
    #[allow(dead_code)]
    calls: Option<String>,
    fuel: Option<u64>,
    mem_mb: Option<usize>,
    wall_ms: Option<u64>,
    /// The body's source language, a media type (ADR-0010). Absent, the `Content-Type` declares it.
    lang: Option<String>,
    /// Execution authority (ADR-0044): `caller` (default — runs-as-caller) or
    /// `owner` (setuid-style: the verb executes with its OWNER's authority; the
    /// uploader opts their own authority in). Anything else → 400.
    runs_as: Option<String>,
    /// The invoker grant (ADR-0084): `1` opts this verb into reading
    /// `identity.invoker()` — the frame originator of an authority-switched
    /// invocation. Deny-by-default (absent = not granted). Mirrors `runs_as`'s
    /// deploy-time-only idiom exactly; anything but `1` → 400.
    invoker: Option<String>,
    // NOTE: `description` (ADR-0102), `input_schema` and `output_schema` (ADR-0137), and `requires` are
    // deliberately NOT fields here. Axum's
    // typed `Query<UploadParams>` extractor decodes every string field via
    // `serde_urlencoded`, which falls back to LOSSY UTF-8 on invalid bytes
    // (`form_urlencoded`'s `decode_utf8_lossy`) — the ADR requires a
    // deployer-authored description or schema to be REFUSED, not silently mangled,
    // when it isn't valid UTF-8. `upload_module` reads them from the raw query string
    // instead (`RawQuery` + `strict_decode_param`), so it gets this
    // host's own non-lossy decode.
}

/// Every query parameter `POST /act/modules` understands: `UploadParams`' fields plus the three
/// read from the raw query. Any other name is refused, so a typo or a parameter this server
/// lacks (a newer protocol's) cannot be silently ignored.
pub(crate) const DEPLOY_PARAMS: &[&str] = &[
    "verb",
    "kind",
    "exec",
    "compose",
    "object",
    "event",
    "llm",
    "webhook",
    "produces",
    "calls",
    "fuel",
    "mem_mb",
    "wall_ms",
    "lang",
    "runs_as",
    "invoker",
    "description",
    "input_schema",
    "output_schema",
    "requires",
];

/// The deploy parameters this server accepts: the core list plus those the enabled switches add
/// (ADR-0161 D5).
pub(crate) fn deploy_params(state: &AppState) -> Vec<&'static str> {
    let mut v = DEPLOY_PARAMS.to_vec();
    if let Some(h) = &state.http_verbs {
        v.extend(HTTP_PARAMS);
        v.extend(QUERY_PARAMS);
        if h.webhooks.is_some() {
            v.extend(WEBHOOK_PARAMS);
        }
    }
    v
}

/// Added under `verb-http-handler`.
const HTTP_PARAMS: [&str; 4] = ["http", "request_headers", "http_produces", "redirects"];
/// Added under `verb-http-query`, which is advertised with `verb-http-handler`.
const QUERY_PARAMS: [&str; 1] = ["request_query"];
/// Added under `webhook-verification`.
const WEBHOOK_PARAMS: [&str; 2] = ["verify", "verify_secret"];

/// A `400 invalid-input` naming the first (alphabetically) of `keys` outside `known`; keys are
/// matched case-sensitively. The name is echoed escaped and clipped, only to a caller that has already authenticated.
fn unknown_param_problem(keys: &[&str], known: &[&str], verb: &str) -> Response {
    let name = keys.iter().filter(|k| !known.contains(k)).min().copied().unwrap_or("");
    let esc: String = name.chars().flat_map(char::escape_default).take(64).collect();
    let needs = if HTTP_PARAMS.contains(&name) {
        Some(crate::http_verb::TOKEN_HANDLERS)
    } else if QUERY_PARAMS.contains(&name) {
        Some(crate::http_verb::TOKEN_QUERY)
    } else if WEBHOOK_PARAMS.contains(&name) {
        Some(crate::http_verb::TOKEN_WEBHOOK)
    } else {
        None
    };
    let detail = if let Some(token) = needs {
        format!(
            "unknown deploy parameter '{esc}': it needs the feature '{token}', which this server does not advertise"
        )
    } else {
        format!("unknown deploy parameter '{esc}'; the parameters are {}", known.join(", "))
    };
    problem_naming(StatusCode::BAD_REQUEST, "invalid-input", detail, verb, Some(&esc))
}

/// The parameter names of a raw query, decoded as the typed extractor decodes them (`%6Bind` is `kind`).
fn query_keys(raw_query: Option<&str>) -> Vec<String> {
    raw_query
        .unwrap_or("")
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let k = pair.split('=').next().unwrap_or("").replace('+', " ");
            percent_encoding::percent_decode_str(&k).decode_utf8_lossy().into_owned()
        })
        .collect()
}

/// A `400 invalid-input` naming the first parameter in `known` whose value is not UTF-8.
fn invalid_utf8_param(raw_query: Option<&str>, known: &[&str], verb: &str) -> Option<Response> {
    known.iter().find(|name| strict_decode_all(raw_query, name).is_err()).map(|name| {
        let detail = format!("{name} is not valid UTF-8");
        problem_naming(StatusCode::BAD_REQUEST, "invalid-input", detail, verb, Some(name))
    })
}

/// The parameter the typed extractor refused, found by asking it about each pair in turn: the first value it cannot
/// read or field it reads twice, else the required `verb`. Its own message is not read.
fn unreadable_param(raw_query: Option<&str>) -> Option<String> {
    let reads = |pairs: &str, key: &str| {
        let verb = if key == "verb" { "" } else { "&verb=x" };
        let uri = format!("/?{pairs}{verb}").parse::<axum::http::Uri>();
        uri.is_ok_and(|uri| Query::<UploadParams>::try_from_uri(&uri).is_ok())
    };
    let mut seen: HashSet<String> = HashSet::new();
    for pair in raw_query.unwrap_or("").split('&').filter(|pair| !pair.is_empty()) {
        let key = query_keys(Some(pair)).pop()?;
        // The repeat is asked about by key alone, so a long value is read once.
        let raw_key = pair.split('=').next().unwrap_or("");
        if !reads(pair, &key) || (seen.contains(&key) && !reads(&format!("{raw_key}=1&{raw_key}=1"), &key)) {
            return Some(key);
        }
        seen.insert(key);
    }
    (!seen.contains("verb")).then(|| "verb".to_string())
}

/// The answer when the typed extractor refused the query: a parameter that is not UTF-8 is named
/// as such, anything else (a number that is not one, no `verb`) carries the extractor's reason.
fn unreadable_param_problem(
    raw_query: Option<&str>,
    rej: &axum::extract::rejection::QueryRejection,
    state: &AppState,
) -> Response {
    let known = deploy_params(state);
    // An unrecognized parameter is named before any value problem, as on the path that reads the query.
    let keys = query_keys(raw_query);
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    if keys.iter().any(|k| !known.contains(k)) {
        return unknown_param_problem(&keys, &known, "");
    }
    if let Some(r) = invalid_utf8_param(raw_query, &known, "") {
        return r;
    }
    let parameter = unreadable_param(raw_query);
    problem_naming(StatusCode::BAD_REQUEST, "invalid-input", rej.body_text(), "", parameter.as_deref())
}

/// Parse `RESTACT_MAX_ROUTE_BYTES` (#862): unset = 1024; else a plain positive decimal integer.
pub(crate) fn parse_max_route_bytes(v: Option<&std::ffi::OsStr>) -> Result<usize, String> {
    let Some(v) = v else { return Ok(1024) };
    let bad =
        |why: &str| format!("RESTACT_MAX_ROUTE_BYTES{why}; set it to a positive integer (bytes), or unset it for 1024");
    let s = v.to_str().ok_or_else(|| bad(" is not valid UTF-8"))?;
    match s.parse::<usize>() {
        Ok(n) if n > 0 && s.bytes().all(|b| b.is_ascii_digit()) => Ok(n),
        _ => Err(bad(&format!("={s} is not a positive integer"))),
    }
}

/// The declared call entries as supplied: the raw `calls` value split on a literal `,` BEFORE any
/// decoding, then each piece decoded (strict UTF-8, `+` as a space) and trimmed, empty ones dropped
/// (ADR-0043). A `,` inside a route therefore travels as `%2C`. `Err(())` is invalid UTF-8.
fn declared_call_entries(raw_query: Option<&str>) -> Result<Vec<String>, ()> {
    let Some(raw_query) = raw_query else { return Ok(Vec::new()) };
    let mut out = Vec::new();
    for pair in raw_query.split('&') {
        let mut parts = pair.splitn(2, '=');
        let key = parts.next().unwrap_or("").replace('+', " ");
        if percent_encoding::percent_decode_str(&key).decode_utf8_lossy() != "calls" {
            continue;
        }
        for piece in parts.next().unwrap_or("").split(',') {
            let plus_decoded = piece.replace('+', " ");
            let decoded = percent_encoding::percent_decode_str(&plus_decoded).decode_utf8().map_err(|_| ())?;
            let e = decoded.trim();
            if !e.is_empty() {
                out.push(e.to_string());
            }
        }
        break;
    }
    Ok(out)
}

/// The bound on each declared verb schema (`input_schema`/`output_schema`, ADR-0137 D1).
const MAX_VERB_SCHEMA_BYTES: usize = 8192;

/// Decode, bound, parse and profile-check one schema upload param (ADR-0137 D1/D2):
/// UTF-8, then size, then JSON, then `verb_schema::validate_schema`. Empty = none.
fn decode_schema_param(raw_query: Option<&str>, name: &str) -> Result<Option<serde_json::Value>, String> {
    let mut all = strict_decode_all(raw_query, name).map_err(|()| format!("{name} is not valid UTF-8"))?;
    if all.len() > 1 {
        return Err(format!("{name} is given more than once"));
    }
    let Some(text) = all.pop().filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    if text.len() > MAX_VERB_SCHEMA_BYTES {
        return Err(format!("{name} exceeds {MAX_VERB_SCHEMA_BYTES} bytes (got {})", text.len()));
    }
    let v: serde_json::Value =
        crate::strict_json::from_slice(text.as_bytes()).map_err(|e| format!("{name} is not JSON: {e}"))?;
    crate::verb_schema::validate_schema(&v).map_err(|e| format!("{name} is not a valid verb schema: {e}"))?;
    Ok(Some(v))
}

/// ADR-0109 D6(c): is the verb at `route` a reserved lifecycle hook
/// (`onCreate`/`onChange`/`onDelete`, ADR-0035)? The name is the route's leaf
/// (after the last `/` or `:`).
fn route_is_lifecycle_hook(route: &str) -> bool {
    let leaf = route.rsplit(['/', ':']).next().unwrap_or(route);
    crate::wasm_exec::is_lifecycle_hook(leaf)
}

/// Strictly decode a text upload param (`description`, ADR-0102; `input_schema` and
/// `output_schema`, ADR-0137) straight from the raw query
/// string (ADR-0102 D1/S1) — bypassing `Query<UploadParams>`'s lossy UTF-8
/// fallback for this one field (see the NOTE on `UploadParams` above). Applies
/// form-encoding semantics — `+` decodes to a literal space, applied BEFORE
/// percent-unescaping, the same order `form_urlencoded` uses for every other
/// param — then a STRICT UTF-8 decode: `Err(())` means "invalid UTF-8", the
/// caller's cue to refuse the request outright rather than silently substitute
/// U+FFFD. No query string, `description` absent from it, or present with an
/// empty value, all decode to `Ok(None)` — the ADR draws no distinction
/// between "omitted" and "empty" ("Absent/empty = none declared"). The first
/// `<name>=` pair wins if the param repeats; `decode_schema_param` refuses a repeated schema parameter first.
/// The KEY is percent-decoded before it is compared with `name`, as `Query<UploadParams>` decodes
/// the other parameters' keys, so `%64escription=…` is `description`.
fn strict_decode_param(raw_query: Option<&str>, name: &str) -> Result<Option<String>, ()> {
    Ok(strict_decode_all(raw_query, name)?.into_iter().next().filter(|v| !v.is_empty()))
}

/// Every value of `name` in the raw query, strictly decoded as [`strict_decode_param`] does, in
/// order and empty ones included. `Err(())` is invalid UTF-8 in any of them.
fn strict_decode_all(raw_query: Option<&str>, name: &str) -> Result<Vec<String>, ()> {
    let Some(raw_query) = raw_query else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for pair in raw_query.split('&') {
        let mut parts = pair.splitn(2, '=');
        let key = parts.next().unwrap_or("").replace('+', " ");
        if percent_encoding::percent_decode_str(&key).decode_utf8_lossy() != name {
            continue;
        }
        let raw_value = parts.next().unwrap_or("");
        let plus_decoded: String = raw_value.chars().map(|c| if c == '+' { ' ' } else { c }).collect();
        out.push(percent_encoding::percent_decode_str(&plus_decoded).decode_utf8().map_err(|_| ())?.into_owned());
    }
    Ok(out)
}

/// What the HTTP deploy parameters declare: the declaration (without `verify`, which the deployment
/// resolves against the stored record) and what `verify` asks for.
struct HttpParams {
    decl: Option<crate::http_verb::HttpDecl>,
    verify: crate::http_verb::VerifyParam,
}

/// The HTTP deploy parameters (ADR-0161 D4-D6, D22). Without `verb-http-handler` the parameter list
/// has none of them, so the strict check has already refused any; the same holds for `verify` and
/// `verify_secret` without `webhook-verification`.
fn parse_http_declaration(raw_query: Option<&str>, state: &AppState, verb: &str) -> Result<HttpParams, Box<Response>> {
    // Every refusal here is of a value the request carries, or of one it must state.
    let bad = |r: InputRefusal| {
        let parameter = r.cause.name(|_| true);
        Box::new(problem_naming(StatusCode::BAD_REQUEST, "invalid-input", r.detail, verb, parameter))
    };
    let at = |name: &'static str, detail: String| bad(InputRefusal::new(ParamCause::Always(name), detail));
    let none = HttpParams { decl: None, verify: crate::http_verb::VerifyParam::Absent };
    let Some(cfg) = &state.http_verbs else { return Ok(none) };
    let decode = |name: &'static str| {
        strict_decode_all(raw_query, name).map_err(|()| at(name, format!("{name} is not valid UTF-8")))
    };
    let first = |name: &'static str| -> Result<Option<String>, Box<Response>> { Ok(decode(name)?.into_iter().next()) };
    let p = crate::http_verb::DeclParams {
        http: first("http")?,
        request_headers: first("request_headers")?,
        request_query: first("request_query")?,
        http_produces: first("http_produces")?,
        redirects: first("redirects")?,
        produces: first("produces")?,
    };
    let decl = crate::http_verb::declaration(&p, cfg, verb).map_err(bad)?;
    let once = |name: &'static str| -> Result<Option<String>, Box<Response>> {
        let all = decode(name)?;
        if all.len() > 1 {
            return Err(at(name, format!("{name} is given more than once")));
        }
        Ok(all.into_iter().next())
    };
    let verify = if cfg.webhooks.is_some() {
        crate::http_verb::parse_verify(once("verify")?.as_deref(), once("verify_secret")?.as_deref()).map_err(bad)?
    } else {
        crate::http_verb::VerifyParam::Absent
    };
    if matches!(verify, crate::http_verb::VerifyParam::Set { .. }) && decl.is_none() {
        return Err(at("verify", "verify is present without http=true".to_string()));
    }
    Ok(HttpParams { decl, verify })
}

/// A feature-token name: lowercase kebab-case.
fn is_feature_token(t: &str) -> bool {
    !t.is_empty()
        && t.split('-').all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
}

/// The most feature tokens one deployment may require, as with `calls`.
const MAX_REQUIRED_FEATURES: usize = 256;

/// The `requires` deploy parameter (draft, Deployment profile): a comma-separated list of feature
/// tokens the verb needs. An empty value declares none, and a repeated key adds its values. A
/// malformed or oversized list is `400 invalid-input` and the first token the server does not
/// advertise is `501 unsupported-feature`.
fn parse_requires(raw_query: Option<&str>, state: &AppState, verb: &str) -> Result<Vec<String>, Box<Response>> {
    let refuse =
        |status, code: &str, detail: String| Box::new(problem_naming(status, code, detail, verb, Some("requires")));
    let bad = |detail: String| refuse(StatusCode::BAD_REQUEST, "invalid-input", detail);
    let Ok(values) = strict_decode_all(raw_query, "requires") else {
        return Err(bad("requires is not valid UTF-8".to_string()));
    };
    let mut toks: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut seen = 0usize;
    for v in values.iter().filter(|v| !v.is_empty()) {
        for t in v.split(',') {
            seen += 1;
            if seen > MAX_REQUIRED_FEATURES {
                return Err(bad(format!("requires names more than {MAX_REQUIRED_FEATURES} features")));
            }
            if !is_feature_token(t) {
                return Err(bad(
                    "requires must be a comma-separated list of feature-token names (lowercase kebab-case)".to_string(),
                ));
            }
            toks.insert(t.to_string());
        }
    }
    let have = crate::discovery::advertised_features(state);
    if let Some(missing) = toks.iter().find(|t| !have.contains(t.as_str())) {
        return Err(refuse(
            StatusCode::NOT_IMPLEMENTED,
            "unsupported-feature",
            format!("this server does not advertise the required feature '{missing}'"),
        ));
    }
    Ok(toks.into_iter().collect())
}

/// The answer for a request a concurrent change left without a valid preparation: a retryable conflict. The
/// preparation was skipped because the gate was expected to refuse, or it refused the code against an HTTP
/// declaration that has since come or gone. Validation never runs under the lock, so the caller retries.
fn skipped_prepare_error() -> DeployError {
    DeployError::Conflict("the verb changed while the request was being checked; retry".to_string())
}

/// Whether the gate is expected to refuse an anonymous write, so nothing is compiled or prepared for it: the
/// registered verb's `write` policy does not admit the caller, or could not be decided (ADR-0108 D7). A
/// signed-in caller is left to the gate, which keeps a `readers:` object to one read. Never an admission.
fn write_refusal_expected(exec: &dyn crate::executors::Executor, verb: &str, who: &Principal) -> bool {
    if !who.is_anonymous() {
        return false;
    }
    let readers_resolver = crate::executors::ExecutorReaders(exec);
    exec.verb_registration_at(verb)
        .is_some_and(|reg| !reg.policy.allows(policy::Action::Write, who, &readers_resolver).admits())
}

/// What a request that ran validation is debited: the flat deploy cost, or the fuel the
/// validation consumed when that is more (ADR-0123).
pub(crate) fn validation_charge(spent: u64) -> u64 {
    DEPLOY_FUEL.max(spent)
}

/// Charges the validation work a request ran, when it ends, whatever its outcome (restact#541).
/// Created at the start of the request thread's work; on drop it debits
/// `DEPLOY_FUEL.max(fuel the validation consumed)` if preparation reached the compile or the
/// validation run, and nothing if the request was refused before that.
struct ValidationDebit<'a> {
    exec: &'a Arc<dyn crate::executors::Executor>,
    tenant: &'a str,
}

impl<'a> ValidationDebit<'a> {
    fn begin(exec: &'a Arc<dyn crate::executors::Executor>, tenant: &'a str) -> Self {
        crate::wasm_exec::begin_validation_ledger();
        ValidationDebit { exec, tenant }
    }
}

impl Drop for ValidationDebit<'_> {
    fn drop(&mut self) {
        if let Some(spent) = crate::wasm_exec::take_validation_spend() {
            self.exec.quota_debit(self.tenant, validation_charge(spent));
        }
    }
}

/// Folds the validation fuel a closure ran into the deploy's charge when the closure ends, whatever its outcome.
struct LedgerFold<'a>(&'a crate::compile_cache::ChargeHandle);

impl Drop for LedgerFold<'_> {
    fn drop(&mut self) {
        if let Some(spent) = crate::wasm_exec::take_validation_spend() {
            self.0.add_spent(spent);
        }
    }
}

/// The prepared half of a component upload whose compile ran under the scheduler, or the refusal that stands
/// for it. `None`: the authorization gate answers, as for any request that skipped preparation.
fn prepared_from(
    exec: &dyn crate::executors::Executor,
    verb: &str,
    bytes: &[u8],
    opts: &DeployOptions,
    resolved: crate::compile_cache::Resolved,
) -> Option<std::result::Result<crate::wasm_exec::PreparedDeploy, GateOrDeploy>> {
    use crate::compile_cache::sched::{AdmissionKind, BUSY_DETAIL};
    use crate::compile_cache::Resolved;
    Some(match resolved {
        Resolved::Skip | Resolved::Source => return None,
        Resolved::Gone => Err(GateOrDeploy::Busy(BUSY_DETAIL.to_string())),
        Resolved::Free(e) => Err(GateOrDeploy::Deploy(e)),
        Resolved::Component(c) => exec.prepare_deploy_compiled(verb, bytes, opts, *c).map_err(GateOrDeploy::Deploy),
        Resolved::Turned(a) => Err(match a.kind {
            AdmissionKind::QueueFull => {
                GateOrDeploy::Gate { status: StatusCode::TOO_MANY_REQUESTS, code: "quota", detail: a.detail }
            }
            _ => GateOrDeploy::Busy(BUSY_DETAIL.to_string()),
        }),
        Resolved::Failed(f) => Err(match f.class.deploy_status() {
            503 => GateOrDeploy::Busy(BUSY_DETAIL.to_string()),
            504 => GateOrDeploy::Gate {
                status: StatusCode::GATEWAY_TIMEOUT,
                code: "timeout",
                detail: "the compile did not finish before the request deadline".to_string(),
            },
            _ => GateOrDeploy::Deploy(crate::wasm_exec::deploy_error_of(f)),
        }),
    })
}

/// The decision of [`object_binding_gate`]. A pure data value (no side effects,
/// no `Response`) so it is `Send` + buildable off the async reactor inside a
/// `spawn_blocking`.
#[derive(Debug)]
pub(crate) enum GateDecision {
    /// Allowed (exempt, or the object exists and the caller owns it).
    Proceed,
    /// Refused; the caller renders these as an RFC 9457 problem.
    Reject { status: StatusCode, code: &'static str, detail: String },
    /// The object exists, the caller neither owns nor may read it: the refusal is the one
    /// the same request gets for an absent object. The span still records the true reason
    /// (`policy`); the caller renders the refusal like a `Reject`.
    Hidden { status: StatusCode, code: &'static str, detail: String },
}

impl GateDecision {
    /// Whether this refusal is given before what the verb's own rules say: always, but for the `403`. The gate gives that
    /// only to the object's owner and to a caller who may read it, and the verb's refusal would tell anyone else that the
    /// object is there.
    fn precedes_verb_rules(&self) -> bool {
        match self {
            GateDecision::Proceed => false,
            GateDecision::Hidden { .. } => true,
            GateDecision::Reject { status, .. } => *status != StatusCode::FORBIDDEN,
        }
    }

    fn refusal(self) -> Option<(StatusCode, &'static str, String)> {
        match self {
            GateDecision::Proceed => None,
            GateDecision::Reject { status, code, detail } | GateDecision::Hidden { status, code, detail } => {
                Some((status, code, detail))
            }
        }
    }
}

/// Whenever auth is configured, ANY verb deployed at ROOT SCOPE (the unbound
/// service root, or a leading-wildcard route such as `{id}:get`) is operator-only;
/// the reserved names below are the sharpest case. A reserved representation
/// accessor (`get`/`list`/`create`/`update`/`set`/`delete`) or lifecycle hook
/// (`onCreate`/`onChange`/`onDelete`) bound there answers every bare data-plane request that has no more
/// specific accessor (running with the CALLER's authority), or observes every
/// creation's path and creator. The root is exempt from the object-binding ownership gate
/// (there is no object to own), so without this check any authenticated principal
/// could plant one and capture every read and write on the host. Whenever auth is
/// configured, in every binding mode, only an operator subject (a `sub:` entry of
/// `RESTACT_ADMIN_RESET`, never a path-scoped sub-token) may create or replace a verb there;
/// with none configured nobody may. An anonymous-open host (no auth) is unchanged:
/// every caller is the same anonymous principal, so there is no one to protect.
/// The detail names the reason without revealing the operator list.
pub(crate) fn root_scope_gate(
    state: &AppState,
    principal: &Principal,
    delegated: bool,
    route: &str,
) -> Option<GateDecision> {
    root_scope_decision(state.auth_configured(), state.reset_policy.as_deref(), principal, delegated, route)
}

/// Root scope, decided by the registry's OWN parse (`concrete_ancestor`, which
/// drops empty segments): the unbound service root or a leading `{..}` wildcard
/// first segment (`{id}:get`, `{id}/x:onCreate`), which matches every top-level
/// object. Testing the raw string instead let `/:get`, `//:get` and `/{id}:get`
/// alias root scope past the gate (restact#279 review C1); such spellings are
/// also refused outright by [`non_canonical_object_path`].
fn is_root_scope(route: &str) -> bool {
    crate::registry::concrete_ancestor(route).is_none()
}

/// The root-scope operator subjects: the `sub:<id>` entries of the `RESTACT_ADMIN_RESET` list,
/// never the reserved `anonymous` or an empty id. Host-wide authority is held only by a subject named in
/// configuration, so a role, group, scope, claim or `public` entry (which admit
/// `/admin/reset` and nothing else) cannot confer it.
pub(crate) fn root_scope_operator_subjects(reset: &[Subject]) -> impl Iterator<Item = &str> {
    reset.iter().filter_map(|s| match s {
        Subject::Sub(id) if !id.is_empty() && id != "anonymous" => Some(id.as_str()),
        _ => None,
    })
}

/// The boot line that says how many root-scope operators the reset list yields, or `None` on
/// a host with no authentication, where the rule does not apply. Counts only, never subjects.
pub(crate) fn root_scope_operator_line(reset: &[Subject], auth_configured: bool) -> Option<String> {
    if !auth_configured {
        return None;
    }
    let operators = root_scope_operator_subjects(reset).count();
    let other = crate::policy::render_subjects(reset).len() - operators;
    let note = match other {
        0 => String::new(),
        1 => "; 1 other entry admits /admin/reset only".to_string(),
        n => format!("; {n} other entries admit /admin/reset only"),
    };
    Some(format!("root-scope operators: {operators} (the sub: entries of RESTACT_ADMIN_RESET){note}"))
}

/// The operator: a named root-scope operator subject, never a path-scoped sub-token and
/// never a DELEGATED request (restact#285, ADR-0109 D7): a delegated principal carries
/// the grant subject's identity, but host administration is not delegable, so a grant
/// whose subject is the operator confers no operator privilege on its actor.
fn is_operator(operator: Option<&[Subject]>, principal: &Principal, delegated: bool) -> bool {
    !delegated
        && principal.sub_scope.is_none()
        && principal
            .subject
            .as_deref()
            .is_some_and(|me| operator.is_some_and(|subs| root_scope_operator_subjects(subs).any(|id| id == me)))
}

/// The operator's delete of any verb at root scope, on a host with authentication.
fn is_operator_root_delete(
    state: &AppState,
    route: &str,
    prop: &str,
    method: &Method,
    principal: &Principal,
    delegated: bool,
) -> bool {
    matches!((prop, method), ("code", &Method::DELETE)) && operator_root_removal(state, route, principal, delegated)
}

fn root_scope_decision(
    auth_configured: bool,
    operator: Option<&[Subject]>,
    principal: &Principal,
    delegated: bool,
    route: &str,
) -> Option<GateDecision> {
    let (_object_path, verb) = crate::wasm_exec::split_route(route);
    if !auth_configured || !is_root_scope(route) {
        return None;
    }
    if is_operator(operator, principal, delegated) {
        return None;
    }
    let reserved =
        crate::wasm_exec::accessor_required_kind(verb).is_some() || crate::wasm_exec::is_lifecycle_hook(verb);
    let detail = if reserved {
        format!(
            "'{verb}' is a reserved accessor or lifecycle hook bound at root scope (the service \
             root or a leading wildcard): it would answer every request on this host that has \
             no more specific accessor, or observe every creation's path and creator; only the \
             host operator may bind it there (bind it to an object you own instead)"
        )
    } else {
        "a verb bound at root scope (the service root or a leading wildcard) is available on every \
         object of this host; only the host operator may deploy one there (bind it to an object \
         you own instead)"
            .to_string()
    };
    Some(GateDecision::Reject { status: StatusCode::FORBIDDEN, code: "forbidden", detail })
}

/// A declared data property's ACL is resolved registry-wide, so declaring one on ANY
/// verb at root scope would reshape every object's reads and writes. On an auth-on
/// host only a root-scope operator subject may declare properties there.
fn root_props_decision(state: &AppState, principal: &Principal, delegated: bool, route: &str) -> Option<GateDecision> {
    if !state.auth_configured()
        || !is_root_scope(route)
        || is_operator(state.reset_policy.as_deref(), principal, delegated)
    {
        return None;
    }
    Some(GateDecision::Reject {
        status: StatusCode::FORBIDDEN,
        code: "forbidden",
        detail: "data properties may not be declared on a verb bound at root scope (the service \
                 root or a leading wildcard): the declaration would apply to every object on this \
                 host; only the host operator may declare them there"
            .to_string(),
    })
}

/// Coupled-mode object-binding gate (ADR-0030) for ANY verb-defining or
/// verb-mutating operation on `route` — upload (`POST /act/modules`) and the
/// verb-property writes (`PUT/DELETE :verb/{code,policy,props}`), which can each
/// define, replace, or remove a verb on the specific object in the path. In a
/// coupled mode the object owns its verbs, so the verb's deepest concrete-ancestor
/// object must exist (`strict`: refuse), and when it already exists the caller must OWN it AND be allowed to
/// write it (the object's effective `$policy.write` without `creator`, never a path-confined
/// credential). This keeps every verb on an
/// object within the authority of an owner who may still write it, so it cannot be
/// bypassed through a verb-property update.
///
/// A TRULY unbound (service-root) verb (`:verb`, empty object path) binds to root,
/// not a user object, and is exempt here; on an auth host `root_scope_decision`
/// makes it operator-only before this gate runs. A WILDCARD-ROOTED verb (`{id}:verb`,
/// `{id}/x:verb`) binds to *every* entity and owns none — it MUST be refused, or it
/// would inject behavior onto other principals' objects (SEC-1). `implicit` mode is
/// exempt entirely. Existence + ownership come from a single `object_owner` read
/// (one small state file), not an O(N) index scan (PERF-2); an owner then meets one
/// more read for the write decision. Under the
/// anonymous-open default every caller is `anonymous`, so the check is transparent.
///
/// `enforce_ancestor_ownership` (ADR-0089 D4): when `false`, the
/// ANCESTOR-OWNERSHIP branch below (the object exists but the caller doesn't own it)
/// and the owner's write check are skipped — every other branch (the unbound/root exemption, the wildcard-rooted
/// SEC-1 refusal, and the missing-ancestor existence check) is unaffected. The ONLY
/// caller that passes `false` is `property_op`'s `("rollback", POST)` arm: rollback
/// can only rebind a verb's code to a hash triple already recorded in that route's
/// OWN history, named by an unforgeable expected-echo of the target — it can never
/// introduce code the caller doesn't already hold a write grant for, so the reason
/// this gate exists (stopping a caller from introducing new code onto an object it
/// doesn't own) does not apply to it. A write-granted non-owner's worst case is
/// re-activating a prior version of the SAME verb — visible in history, attributed
/// (`deployed_by`), and itself reversible by another rollback — strictly smaller
/// than deployment, which stays ownership-and-write-gated (`enforce_ancestor_ownership:
/// true` everywhere else, including `upload_module` and every other verb-mutating
/// property write). See ADR-0089 D4, "Rollback exemption".
pub(crate) fn object_binding_gate(
    binding: crate::policy::ObjectBinding,
    exec: &dyn crate::executors::Executor,
    principal: &Principal,
    route: &str,
    enforce_ancestor_ownership: bool,
) -> GateDecision {
    if !binding_gate_governs(binding, route) {
        return GateDecision::Proceed;
    }
    // ADR-0100 D4: past this point the gate is actually GOVERNING this
    // request (not one of the two exemptions above, which are a no-op, not a
    // decision) — one `restact.policy` span for the whole gate, `reason:
    // object-binding` for the two REJECT branches this gate itself names,
    // `reason: policy` for the ancestor-ownership refusal (D4's closed enum
    // has no separate "ownership" value; it is an authorization-by-identity
    // denial like any other `policy` reason).
    let span = crate::telemetry::facade::policy_span();
    let _entered = span.enter();
    let decision = object_binding_gate_decide(exec, principal, route, enforce_ancestor_ownership);
    match &decision {
        GateDecision::Proceed => {
            crate::telemetry::facade::record_policy_allow(&span);
        }
        GateDecision::Hidden { .. } => {
            crate::telemetry::facade::record_policy_deny(&span, crate::telemetry::facade::PolicyDenyReason::Policy);
        }
        GateDecision::Reject { code: "object-binding", .. } => {
            crate::telemetry::facade::record_policy_deny(
                &span,
                crate::telemetry::facade::PolicyDenyReason::ObjectBinding,
            );
        }
        GateDecision::Reject { .. } => {
            crate::telemetry::facade::record_policy_deny(&span, crate::telemetry::facade::PolicyDenyReason::Policy);
        }
    }
    decision
}

/// Whether the binding gate decides a write at `route`. A verb on the service root has no object to own.
fn binding_gate_governs(binding: crate::policy::ObjectBinding, route: &str) -> bool {
    binding.is_coupled() && !crate::wasm_exec::split_route(route).0.is_empty()
}

/// Whether the binding gate would let a verb write at `route` through, for a place that does not answer with it: it
/// records no `restact.policy` span.
fn binding_gate_admits(
    binding: crate::policy::ObjectBinding,
    exec: &dyn crate::executors::Executor,
    principal: &Principal,
    route: &str,
) -> bool {
    !binding_gate_governs(binding, route)
        || matches!(object_binding_gate_decide(exec, principal, route, true), GateDecision::Proceed)
}

/// What `strict` answers for a verb on an absent object.
fn absent_object_refusal(obj: &str) -> (StatusCode, &'static str, String) {
    (
        StatusCode::CONFLICT,
        "object-binding",
        format!(
            "object '{obj}' does not exist; create it (PUT /act/{obj}) before \
             deploying a verb on it (strict object-binding)"
        ),
    )
}

/// The gate's answer to a store fault: 503, with a fixed message (the store error is in the log).
fn binding_gate_unavailable() -> GateDecision {
    GateDecision::Reject {
        status: StatusCode::SERVICE_UNAVAILABLE,
        code: "unavailable",
        detail:
            "the object store could not be read, so the caller's authority over the object cannot be checked; retry"
                .to_string(),
    }
}

fn object_binding_gate_decide(
    exec: &dyn crate::executors::Executor,
    principal: &Principal,
    route: &str,
    enforce_ancestor_ownership: bool,
) -> GateDecision {
    let obj = match crate::registry::concrete_ancestor(route) {
        Some(o) => o,
        None => {
            // Non-empty path with no literal prefix => a leading `{id}` wildcard.
            return GateDecision::Reject {
                status: StatusCode::CONFLICT,
                code: "object-binding",
                detail: "a wildcard-rooted verb cannot be defined under a coupled object-binding mode; \
                     bind it to a concrete object"
                    .to_string(),
            };
        }
    };
    // One read answers both existence and ownership. An object stored with no `$owner` has nobody
    // who may define a verb on it, and is answered as an absent one. The 403 does NOT name the
    // owner (avoid an owner/existence oracle under auth — SEC-4).
    //
    // A store fault reading the record is neither: it refuses 503 under `strict`, for the
    // owner and the rollback exemption alike, and never reaches the create (restact#1082).
    let owner = match exec.object_owner(&obj) {
        Ok(o) => o,
        Err(_) => return binding_gate_unavailable(),
    };
    match owner {
        // ADR-0089 D4: rollback is exempt from ancestor
        // ownership and from the write check specifically — see the doc comment above.
        Some(_) if !enforce_ancestor_ownership => GateDecision::Proceed,
        // The owner must also be allowed to write the object (effective `$policy.write` without `creator`,
        // no path-confined credential); a fault is 503, not a denial.
        Some(owner) => {
            let refused = || GateDecision::Reject {
                status: StatusCode::FORBIDDEN,
                code: "forbidden",
                detail: format!("may not define or modify a verb on object '{obj}'"),
            };
            let may_write = || exec.object_verb_write_allowed_checked(&obj, principal);
            match crate::policy::owner_may_bind(&owner, principal, may_write) {
                Err(_) => binding_gate_unavailable(),
                Ok(true) => GateDecision::Proceed,
                Ok(false) if owner.as_str() == principal.label() => refused(),
                // A non-owner who may not read the object is answered as for an absent one. One read decides it: a
                // fault in that read is not "cannot read", which would answer an existing object as an absent one.
                Ok(false) => match exec.object_directly_readable_checked(&obj, principal) {
                    Err(_) => binding_gate_unavailable(),
                    Ok(false) => {
                        let (status, code, detail) = absent_object_refusal(&obj);
                        GateDecision::Hidden { status, code, detail }
                    }
                    Ok(true) => refused(),
                },
            }
        }
        None => {
            let (status, code, detail) = absent_object_refusal(&obj);
            GateDecision::Reject { status, code, detail }
        }
    }
}

/// A `503`, with `Retry-After` when `retry` invites the caller to send the request again.
fn unavailable_problem(detail: String, retry: Retry, route: &str) -> Response {
    let mut resp = problem(StatusCode::SERVICE_UNAVAILABLE, "unavailable", detail, route);
    if retry == Retry::Invited {
        resp.headers_mut().insert(axum::http::header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    resp
}

/// The object-binding gate's refusal of a verb write at `route`, if it refuses.
fn gate_refusal(
    state: &AppState,
    principal: &Principal,
    route: &str,
    enforce_ancestor_ownership: bool,
) -> Option<Response> {
    object_binding_gate(state.object_binding, state.exec.as_ref(), principal, route, enforce_ancestor_ownership)
        .refusal()
        .map(|(status, code, detail)| refusal(status, code, detail, route))
}

/// `refused`, the verb's own refusal of a rollback, or the gate's where the object is absent, the caller may not read
/// it, or that could not be decided: a rollback's gate asks for no ownership (ADR-0089 D4), so it has not asked who may
/// read. A `503` stays, since it decided nothing.
fn rollback_refusal(state: &AppState, principal: &Principal, route: &str, refused: Response) -> Response {
    if !matches!(refused.status(), StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return refused;
    }
    let gate = object_binding_gate(state.object_binding, state.exec.as_ref(), principal, route, true);
    if !gate.precedes_verb_rules() {
        return refused;
    }
    gate.refusal().map_or(refused, |(status, code, detail)| refusal(status, code, detail, route))
}

/// On an auth-on host the operator may remove ANY verb at root scope (a planted accessor, hook or other): removal
/// introduces no code, and it is the only clean-up. It skips the verb's own policy and the object-binding gate, which
/// refuses leading-wildcard routes under a coupled mode.
fn operator_root_removal(state: &AppState, route: &str, principal: &Principal, delegated: bool) -> bool {
    state.auth_configured() && is_root_scope(route) && is_operator(state.reset_policy.as_deref(), principal, delegated)
}

/// Why `DELETE {route}/code` refuses this caller the verb whose policy is `policy`, its declarations aside.
fn removal_refusal(
    state: &AppState,
    route: &str,
    principal: &Principal,
    delegated: bool,
    policy: &Policy,
) -> Option<Response> {
    if operator_root_removal(state, route, principal, delegated) {
        return None;
    }
    gate_refusal(state, principal, route, true)
        .or_else(|| deny(state, policy, policy::Action::Manage, principal, route))
}

/// Whether the `PUT …/props` of `body` only opens closed declarations of a verb the caller can remove: as the
/// root-scope operator, or by deleting the absent object it is bound to. A write gate that
/// refuses such a write would leave the closed declarations no way on.
fn may_open(state: &AppState, route: &str, principal: &Principal, delegated: bool, body: &[u8]) -> bool {
    (operator_root_removal(state, route, principal, delegated) || removed_with_absent_object(state, route, principal))
        && opens_only(state, route, body)
}

/// Whether the object `route` is bound to is missing and its `DELETE` would remove the verb, closed declarations
/// aside.
fn removed_with_absent_object(state: &AppState, route: &str, principal: &Principal) -> bool {
    state.object_binding.is_coupled()
        && crate::registry::concrete_ancestor(route).is_some_and(|o| !delete_skips_cascade(state, &o))
        && state.exec.absent_delete_removes(route, principal)
}

/// Whether an object `DELETE` of `object` is served by something that removes no verb.
fn delete_skips_cascade(state: &AppState, object: &str) -> bool {
    state.accessor_dispatch && state.exec.resolve_kind(&format!("{object}:delete")).is_some()
}

/// Judged on the stored record; a record that cannot be read admits nothing.
fn opens_only(state: &AppState, route: &str, body: &[u8]) -> bool {
    let Ok(written) = parse_props_body(body) else { return false };
    let Ok(Some(stored)) = state.store.deployment(&crate::registry::canonical_route(route)) else { return false };
    crate::wasm_exec::only_opens(&stored.data_properties, &written)
}

/// What a `PUT …/props` gets past a write gate that would refuse it.
enum Opening {
    /// The gate's refusal stands.
    Refused,
    /// `If-Match` names other declarations than the stored ones.
    Stale,
    Admitted,
}

/// [`may_open`] for a write that also names the tag of the stored declarations, since a body read before a name was
/// closed would open that name.
fn opening_write(
    state: &AppState,
    route: &str,
    principal: &Principal,
    delegated: bool,
    headers: &HeaderMap,
    body: &[u8],
) -> Opening {
    if !may_open(state, route, principal, delegated, body) {
        return Opening::Refused;
    }
    let Ok(Some(im)) = parse_if_match(headers) else { return Opening::Refused };
    let Some(stored) = stored_props(state, route) else { return Opening::Refused };
    if im.trim() == "*" {
        Opening::Refused
    } else if if_match_admits(im, Some(&json_facet_etag(&props_json(&stored)))) {
        Opening::Admitted
    } else {
        Opening::Stale
    }
}

/// Whether `principal` reads the declarations of the verb at `route` as the one who may remove it and so may open
/// them: the root-scope operator, or, where a declaration is
/// closed, who may delete the missing object it is bound to.
fn reads_to_remove(
    state: &AppState,
    route: &str,
    principal: &Principal,
    deleg: &Option<crate::delegation::Delegation>,
) -> bool {
    let delegated = deleg.is_some();
    let by_code_delete = || {
        // No caller removes the verb at a native's key.
        state.exec.native_write_conflict(route, NativeWrite::Remove).is_none()
            && operator_root_removal(state, route, principal, delegated)
            && state
                .exec
                .verb_registration_at(route)
                .is_some_and(|r| removal_refusal(state, route, principal, delegated, &r.policy).is_none())
    };
    let by_object_delete = || {
        // A native answers at its key, so the stored record there takes no write.
        state.exec.native_write_conflict(route, NativeWrite::Edit).is_none()
            && removed_with_absent_object(state, route, principal)
            && stored_props(state, route).is_some_and(|props| props.iter().any(|p| p.to_def().closed()))
    };
    // An anonymous caller removes nothing under authentication, also not a verb that `anonymous` owns.
    !state.is_anonymous_under_auth(principal)
        && crate::delegation::deny_change(deleg, &Method::DELETE, route).is_none()
        && (by_code_delete() || by_object_delete())
}

/// The declarations stored at exactly `route`, as `GET …/props` renders them: without a reserved name, which the
/// registry leaves out too, so both give one tag.
fn stored_props(state: &AppState, route: &str) -> Option<Vec<store::PropertyDefRecord>> {
    let rec = state.store.deployment(&crate::registry::canonical_route(route)).ok().flatten()?;
    let defs = rec.data_properties.iter().filter(|p| !crate::wasm_exec::props::is_reserved_property(&p.name));
    Some(defs.map(|p| store::PropertyDefRecord::as_stored(&p.to_def())).collect())
}

/// A gate's refusal; its `503` is a store or lock fault.
fn refusal(status: StatusCode, code: &'static str, detail: String, route: &str) -> Response {
    if status == StatusCode::SERVICE_UNAVAILABLE {
        unavailable_problem(detail, Retry::Invited, route)
    } else {
        problem(status, code, detail, route)
    }
}

/// A failed read of a stored verb or its record: the store's text goes to the log, never to the caller.
fn read_fault_problem(detail: &str, e: &std::io::Error, route: &str) -> Response {
    let route_esc = crate::egress::escape_field(route);
    let error = e.to_string();
    let detail_esc = crate::egress::escape_for_audit(&error);
    tracing::error!(
        target: crate::telemetry::facade::TARGET_MGMT,
        "a management request could not read '{route_esc}' from the store: {detail_esc}"
    );
    unavailable_problem(detail.to_string(), Retry::Invited, route)
}

/// The scheduler's refusals as HTTP answers: busy or a raced write is a retryable 503, a full per-caller queue
/// a 429, a compile past the request's deadline a 504 (ADR-0164 D6).
fn scheduler_refusal(e: DeployError, route: &str) -> Response {
    let (status, code, detail) = match e {
        DeployError::Busy(m) => (StatusCode::SERVICE_UNAVAILABLE, "unavailable", m),
        DeployError::QueueFull(m) => (StatusCode::TOO_MANY_REQUESTS, "quota", m),
        DeployError::CompileTimeout(m) => (StatusCode::GATEWAY_TIMEOUT, "timeout", m),
        other => (StatusCode::SERVICE_UNAVAILABLE, "unavailable", other.to_string()),
    };
    let mut resp = problem(status, code, detail, route);
    if status != StatusCode::GATEWAY_TIMEOUT {
        resp.headers_mut().insert(axum::http::header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    resp
}

/// The answer to a refusal from the deploy checks, for every write that runs them. `store_context` names the refused
/// store write in the log; `parameter` is the query parameter an upload blames, `None` for a `:verb` write.
fn deploy_refusal(e: DeployError, route: &str, store_context: &str, parameter: Option<&str>) -> Response {
    match e {
        DeployError::InvalidComponent(m) => problem(
            StatusCode::BAD_REQUEST,
            "invalid-component",
            format!("{}{m}", crate::wasm_exec::INVALID_COMPONENT_LEAD),
            route,
        ),
        DeployError::DisallowedImport(bad) => problem(
            StatusCode::FORBIDDEN,
            "disallowed-import",
            crate::wasm_exec::forbidden_interface_detail(&bad),
            route,
        ),
        DeployError::Io(m, retry) => store_error_problem(store_context, &m, retry, route),
        DeployError::Conflict(m) => problem(StatusCode::CONFLICT, "conflict", m, route),
        DeployError::UnsupportedLanguage(l) => problem_naming(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported-language",
            format!("no runtime for source language '{l}'"),
            route,
            parameter,
        ),
        DeployError::ValidationTimeout => crate::http_util::validation_timeout_problem(route),
        DeployError::Unavailable(m, retry) => unavailable_problem(m, retry, route),
        e @ (DeployError::Busy(_) | DeployError::QueueFull(_) | DeployError::CompileTimeout(_)) => {
            scheduler_refusal(e, route)
        }
        DeployError::Internal(m) => crate::http_util::validation_internal_problem(route, &m),
        DeployError::InvalidSource(m) => problem(StatusCode::UNPROCESSABLE_ENTITY, "invalid-source", m, route),
        DeployError::InvalidAccessor(m) | DeployError::InvalidInput(InputRefusal { detail: m, .. }) => {
            problem_naming(StatusCode::BAD_REQUEST, "invalid-input", m, route, parameter)
        }
        DeployError::InvalidCallGraph(m) => {
            problem_naming(StatusCode::BAD_REQUEST, "invalid-call-graph", m, route, parameter)
        }
        // ADR-0095 D4: the code a runtime `forbidden-side-effect` carries, at the deploy's `400`.
        DeployError::FunctionEffectfulImport(m) => problem(StatusCode::BAD_REQUEST, "forbidden-side-effect", m, route),
    }
}

/// Outcome of the upload `spawn_blocking`: either a deploy error, or a gate
/// rejection (kept as data so the `Response` is built back on the reactor).
enum GateOrDeploy {
    Gate {
        status: StatusCode,
        code: &'static str,
        detail: String,
    },
    /// A gate's refusal that a parameter of the upload can cause.
    Param {
        status: StatusCode,
        code: &'static str,
        refusal: InputRefusal,
    },
    Deploy(DeployError),
    /// The host is busy compiling: 503 with `Retry-After`.
    Busy(String),
    /// A refusal by the engine or the verb section, rendered by its own code.
    Invoke(InvokeError),
    /// The verb-count read for `RESTACT_QUOTA_VERBS` failed; answered as a store error.
    CountFailed(String),
}

/// ADR-0108 D11: the per-verb critical section. One lock per canonical
/// (path pattern, verb name) key, taken by every `POST /act/modules` to the key
/// (from the `reg.policy` read through the deploy) and by every verb-management
/// write (policy, props, code, delete, rollback: the precondition check through
/// the write), so a policy write and a replacement's keep-policy step serialize
/// (R1) and `If-Match` / create-only are decided in the same step as the write.
///
/// A process-wide `std::sync::Mutex` per key, held only inside
/// `spawn_blocking` closures (both call sites are synchronous bodies): no
/// `.await` is ever reached while the guard is live, one key's guard is never
/// held while taking another, and nothing else in the host takes these locks,
/// so there is no cycle to deadlock on. A tokio mutex would add nothing (the
/// critical section is blocking work) and would need to be held across the
/// blocking join. Keyed by process, not by host instance, so two hosts in one
/// test process contend only on a route string they both use; harmless.
fn verb_key_locks() -> &'static std::sync::Mutex<HashMap<String, Arc<std::sync::Mutex<()>>>> {
    static LOCKS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, Arc<std::sync::Mutex<()>>>>> =
        std::sync::OnceLock::new();
    LOCKS.get_or_init(Default::default)
}

/// The canonical key of a verb route: empty path segments dropped, every `{name}`
/// segment the wildcard `{}` (mirrors `registry::parse_pattern`).
fn canonical_verb_key(route: &str) -> String {
    let (path, verb) = crate::wasm_exec::split_route(route);
    let segs: Vec<&str> = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| if s.starts_with('{') && s.ends_with('}') { "{}" } else { s })
        .collect();
    format!("{}:{verb}", segs.join("/"))
}

/// Run `f` inside the verb's critical section. Blocks the calling (blocking-pool) thread.
/// Per process only: every caller goes through [`verb_section`].
fn with_verb_key<R>(route: &str, f: impl FnOnce() -> R) -> R {
    let key = canonical_verb_key(route);
    let lock = {
        let mut map = verb_key_locks().lock().unwrap_or_else(|e| e.into_inner());
        if map.len() > 4096 {
            // Drop idle entries (no holder or waiter) so the map stays bounded.
            map.retain(|_, l| Arc::strong_count(l) > 1);
        }
        map.entry(key).or_default().clone()
    };
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    f()
}

/// The verb critical section (ADR-0108 D11, ADR-0155), the one entry point for every verb write. Takes the
/// coupled `anchor`'s object lock (if any) and, when the coordinator spans nodes (PostgreSQL),
/// a cluster lock on the verb key, in ONE `with_locks` call (never nested), then the in-process
/// [`with_verb_key`]; inside, on a multi-node coordinator, it re-reads the route from the shared
/// store (`refresh`'s executor, `refresh_held_repairing` under its predicate, no reconcile mutex,
/// restact#1177) so `f` decides on the latest commit (restact#204). `held` are extra keys the caller needs
/// locked in the same call (the coupled anchor, and `props:<segment count>` for a `PUT :props` or a
/// `DELETE :code`, on every backend; never nested). Anything that may wait on the reconcile mutex (the definition
/// refresh) must run BEFORE this call. Any failure to lock or re-read is
/// a 503, nothing written: `InvokeError::Busy` when a retry can clear it, else `InvokeError::Unavailable`.
/// Mem/Fs with no `held` key: no extra lock, no extra read, exactly the per-process section.
pub(crate) fn verb_section<R>(
    coord: &dyn crate::coordinator::Coordinator,
    refresh: Option<(&dyn crate::executors::Executor, crate::executors::MayRepair<'_>)>,
    held: &[&str],
    route: &str,
    f: impl FnOnce() -> R,
) -> Result<R, InvokeError> {
    let multi = coord.spans_nodes();
    let vkey = multi.then(|| format!("verb:{}", canonical_verb_key(route)));
    let keys: Vec<&str> = held.iter().copied().chain(vkey.as_deref()).collect();
    if keys.is_empty() {
        return Ok(with_verb_key(route, f));
    }
    let body = move || -> Result<R, InvokeError> {
        if multi {
            if let Some((e, may_repair)) = refresh {
                e.refresh_held_repairing(route, may_repair).map_err(|e| {
                    tracing::error!(target: crate::telemetry::facade::TARGET_MGMT, "verb write: the route could not be re-read from the store: {e}");
                    crate::wasm_exec::refresh_failure(&e)
                })?;
            }
        }
        Ok(f())
    };
    let (mut body, mut out) = (Some(body), None);
    coord
        .with_locks(&keys, &mut || {
            if let Some(b) = body.take() {
                out = Some(with_verb_key(route, b));
            }
            Ok(())
        })
        .map_err(|e| {
            tracing::error!(target: crate::telemetry::facade::TARGET_MGMT, "verb write: the verb section's lock could not be taken: {e:?}");
            InvokeError::Busy { detail: "the verb section lock is unavailable; retry".to_string(), retry_after_secs: 1 }
        })?;
    let did_not_run = || InvokeError::Busy { detail: "the verb section did not run".to_string(), retry_after_secs: 1 };
    out.unwrap_or_else(|| Err(did_not_run()))
}

/// A strong comparison of an `If-Match` value against the current validator
/// (RFC 9110 §13.1.1): `*` matches, because every caller has already found the verb, a comma list
/// matches when any member is byte-equal, a weak tag never matches. `None` is a verb whose code is
/// lost: it has no validator, so only `*` admits a write.
fn if_match_admits(im: &str, current: Option<&str>) -> bool {
    im.trim() == "*" || current.is_some_and(|c| im.split(',').any(|t| t.trim() == c))
}

/// An `If-Match` that is present but not visible ASCII can never match a tag, so
/// it must fail closed (400), never read as absent and fall through to an
/// unconditional write.
fn parse_if_match(headers: &HeaderMap) -> Result<Option<&str>, ()> {
    match headers.get(IF_MATCH) {
        None => Ok(None),
        Some(v) => v.to_str().map(Some).map_err(|_| ()),
    }
}

const BAD_IF_MATCH_DETAIL: &str = "If-Match is not a visible-ASCII entity-tag list";

fn bad_if_match(route: &str) -> Response {
    problem(StatusCode::BAD_REQUEST, "invalid-input", BAD_IF_MATCH_DETAIL.into(), route)
}

/// The `Restact-Warning` advisory for a `get`/`list` accessor narrower than the
/// object read it fronts. The value is one of four fixed strings; the header is advisory only.
fn insert_accessor_advisory(resp: &mut Response, advisory: Option<crate::executors::AccessorAdvisory>) {
    // Ahead of any member the response already carries, as a `POST` orders them.
    let held = resp.headers().get("restact-warning").and_then(|v| v.to_str().ok()).map(str::to_string);
    insert_warning_members(resp, advisory.map(|a| a.header_member()).into_iter().chain(held.as_deref()));
}

/// Sets `Restact-Warning` to the comma-separated members, or leaves it off when there are none.
/// Every member is a fixed string, so nothing request-derived reaches the header.
fn insert_warning_members<'a>(resp: &mut Response, members: impl Iterator<Item = &'a str>) {
    let joined = members.collect::<Vec<_>>().join(", ");
    if joined.is_empty() {
        return;
    }
    if let Ok(v) = HeaderValue::from_str(&joined) {
        resp.headers_mut().insert("restact-warning", v);
    }
}

/// A JavaScript source above this many bytes is parsed on each call out of the default run fuel;
/// measured to exhaust it at about 185 KB, so the line sits a little under.
const LARGE_JS_SOURCE_BYTES: usize = 163_840;
/// The same for a Python source, measured at about 73 KB.
const LARGE_PY_SOURCE_BYTES: usize = 65_536;

/// The deploy warning for a source big enough that its per-call parse may use up the default run fuel.
/// Absent when the deploy names its own `fuel=`. `default_fuel` is what the verb gets without
/// one: the default, or the inherited verb's for an override, after the `RESTACT_MAX_VERB_FUEL` clamp. The size
/// line scales with it.
fn large_source_warning(media: Option<&str>, len: usize, fuel: Option<u64>, default_fuel: u64) -> Option<String> {
    let (tier, base) = match media {
        Some("text/javascript") => ("JavaScript", LARGE_JS_SOURCE_BYTES),
        Some("text/x-python") => ("Python", LARGE_PY_SOURCE_BYTES),
        _ => return None,
    };
    if fuel.is_some() {
        return None;
    }
    // The parse cost is linear in the size, so the line moves with the fuel in proportion.
    let limit = u128::from(base as u64) * u128::from(default_fuel) / u128::from(crate::wasm_exec::DEFAULT_VERB_FUEL);
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    if len <= limit {
        return None;
    }
    Some(format!(
        "this {tier} source is {len} bytes; a {tier} source over {limit} bytes may use up the default run fuel ({default_fuel}) just being parsed on each call, and answer 429 cpu-budget; deploy it with a higher ?fuel="
    ))
}

/// For a deploy under an accessor name with accessor dispatch on: the `warnings` entry and the
/// `Restact-Warning` member. The name serves the matching data-plane request, and an accessor is
/// not a read or write boundary (ADR-0149); the object's `$policy` is.
fn accessor_name_notice(route: &str) -> Option<(String, &'static str)> {
    let (object, name) = route.rsplit_once(':')?;
    let (serves, member) = match name {
        "get" => ("GET", "accessor-name;verb=get"),
        "list" => ("GET when no get accessor is deployed", "accessor-name;verb=list"),
        "create" => ("POST", "accessor-name;verb=create"),
        "update" => ("PUT, and PATCH when no set accessor is deployed", "accessor-name;verb=update"),
        "set" => ("PATCH", "accessor-name;verb=set"),
        "delete" => ("DELETE", "accessor-name;verb=delete"),
        _ => return None,
    };
    let text = format!(
        "'{name}' is an accessor name: with accessor dispatch on, this verb now serves {serves} on /act/{object}; an accessor is not a read or write boundary, the object's $policy is"
    );
    Some((text, member))
}

/// A 204 carrying only the facet's new `ETag` (no `Content-Type`).
fn no_content_with_etag(etag: &str) -> Response {
    let mut resp = empty_response(StatusCode::NO_CONTENT);
    if let Ok(v) = HeaderValue::from_str(etag) {
        resp.headers_mut().insert(axum::http::header::ETAG, v);
    }
    resp
}

fn precondition_failed(route: &str) -> Response {
    problem(StatusCode::PRECONDITION_FAILED, "precondition-failed", "If-Match precondition failed".into(), route)
}

/// ADR-0108 D8: a quoted sha256 over the exact JSON body the matching `GET` serves.
fn json_facet_etag(v: &serde_json::Value) -> String {
    format!("\"{}\"", store::sha256_hex(&serde_json::to_vec(v).unwrap_or_default()))
}

fn props_json(props: &[store::PropertyDefRecord]) -> serde_json::Value {
    serde_json::json!({ "dataProperties": props })
}

/// Whether `route` resolves to a source-language verb.
fn is_script_verb(exec: &dyn crate::executors::Executor, route: &str) -> bool {
    exec.verb_info(route).is_some_and(|i| {
        !["application/wasm", crate::wasm_exec::NATIVE_SOURCE_MEDIA_TYPE].contains(&i.source_media_type.as_str())
    })
}

/// What `GET …/code` returns by default: bytes, hash and media type of the source for a source-language verb, else
/// of the component. A lost source is `None`: the runner that would run it is not the verb's code.
fn default_code(
    exec: &dyn crate::executors::Executor,
    route: &str,
) -> std::io::Result<Option<(Vec<u8>, String, String)>> {
    if is_script_verb(exec, route) {
        return exec.try_verb_source(route);
    }
    component_code(exec, route)
}

/// The component `route` runs, the shared runner for a source-language verb.
fn component_code(
    exec: &dyn crate::executors::Executor,
    route: &str,
) -> std::io::Result<Option<(Vec<u8>, String, String)>> {
    Ok(exec.try_verb_code(route)?.map(|(b, sha)| (b, sha, "application/wasm".to_string())))
}

/// The code validator `GET …/code` returns by default.
fn current_code_etag(exec: &dyn crate::executors::Executor, route: &str) -> std::io::Result<Option<String>> {
    Ok(default_code(exec, route)?.map(|(_, sha, _)| format!("\"{sha}\"")))
}

/// ADR-0109 D6 c: the delegation a management write is made under -- the grant,
/// its actor, and the grant's subject (the authenticated principal of a delegated
/// request) -- or `None` for a non-delegated credential.
fn delegated_write(
    deleg: &Option<crate::delegation::Delegation>,
    principal: &Principal,
) -> Option<store::DelegatedWrite> {
    deleg.as_ref().map(|d| store::DelegatedWrite {
        grant: d.grant.clone(),
        actor: d.actor.clone(),
        subject: principal.label().to_string(),
    })
}

/// Management plane: upload + register a verb component.
///
/// ADR-0100 B3: `POST /act/modules` is a standalone route (not
/// nested under `handle_act`), so — now that `http.server` is router-wide — it
/// mints its OWN `restact.auth` span here, entered around the whole handler,
/// matching `handle_act`'s pattern exactly (one span per authenticating
/// request; D4).
pub(crate) async fn upload_module(
    state: State<Arc<AppState>>,
    query: Result<Query<UploadParams>, axum::extract::rejection::QueryRejection>,
    // ADR-0102 D1/S1: the raw query string, so `description` can be decoded
    // strictly (see `strict_decode_param`) instead of through
    // `Query<UploadParams>`'s lossy-UTF-8 `serde_urlencoded` path.
    raw_query: RawQuery,
    deadline: Option<axum::Extension<crate::compile_cache::sched::RequestDeadline>>,
    headers: HeaderMap,
    http_util::RequestBody(body): http_util::RequestBody,
) -> Response {
    use tracing::Instrument as _;
    let auth_span = crate::telemetry::facade::auth_span();
    // ADR-0100 D4: `restact.verb.deploy` wraps the rest of the handler
    // and is a CHILD of `restact.auth` — but `authenticate_request` (which
    // records onto `Span::current()`, M9) must run BEFORE `restact.verb.deploy`
    // is entered, not inside it: `.instrument()` makes the instrumented span
    // current only for its own future, so nesting `authenticate_request` under
    // `deploy_span` would make `restact.verb.deploy` — not `restact.auth` —
    // current at the auth call, tripping M9's debug_assert (found live: a full
    // `--lib` run panicked in `record_auth_success` reporting the WRONG span —
    // deploy's, not auth's — as current). Authenticate here, still under
    // `auth_span`, then enter `deploy_span` only for the post-auth work.
    async move {
        // The uploader becomes the verb's owner (anonymous if unauthenticated).
        let (principal, deleg) = match authenticate_request(&state, &headers).await {
            Ok(p) => p,
            Err(resp) => return resp,
        };
        // A parameter the typed extractor cannot read (a number that is not one, invalid UTF-8, no `verb`)
        // is a Problem Details `invalid-input` naming it, after authentication. An anonymous caller on an
        // authenticated host gets the M3 401 first, so no parameter name is echoed to it.
        let mut p = match query {
            Ok(p) => p,
            Err(_) if principal.is_anonymous() && state.auth_configured() => {
                return problem(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized",
                    "authentication required to deploy on this server".into(),
                    "",
                );
            }
            Err(rej) => return unreadable_param_problem(raw_query.0.as_deref(), &rej, &state),
        };
        // `a/:x` names the route `a:x`; the canonical spelling is what every check and the store see.
        p.0.verb = crate::registry::join_verb_alias(&p.0.verb).into_owned();
        let deploy_span = crate::telemetry::facade::verb_deploy_span();
        // `restact.verb.lifecycle` (D5, §6-5): `p.verb` is the caller's own
        // REQUESTED destination — captured before the move into `_inner`,
        // but never used as the metric's route label directly (review B1):
        // an upload that never becomes a successful deploy (401
        // anonymous-on-auth-host, 400, 409, 413, a malformed route, …) has
        // no registered pattern behind it, and `p.verb` at that point is
        // just whatever an unauthenticated caller chose to type. Only once
        // `upload_module_inner` answers with success is `p.verb` actually
        // the deployed pattern (a fresh deploy has nothing else to resolve
        // against); every other outcome records the fixed
        // `UNRESOLVED_ROUTE` sentinel instead.
        let route_pattern = p.verb.clone();
        let caller_kind = crate::telemetry::facade::caller_kind_for(&principal, deleg.as_ref());
        let deadline = deadline.map(|axum::Extension(d)| d);
        let resp = upload_module_inner(state, p, raw_query, deadline, headers, body, principal, deleg)
            .instrument(deploy_span)
            .await;
        let success = resp.status().is_success();
        let route_label = if success { route_pattern.as_str() } else { crate::telemetry::facade::UNRESOLVED_ROUTE };
        crate::telemetry::facade::record_lifecycle(
            crate::telemetry::facade::LifecycleOp::Upload,
            success,
            caller_kind,
            route_label,
        );
        resp
    }
    .instrument(auth_span)
    .await
}

/// The size ceiling on uploaded verb code, for a deploy and a code replacement alike.
fn module_size_refusal(len: usize, route: &str) -> Option<Response> {
    (len > MAX_MODULE_BYTES).then(|| {
        problem(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload-too-large",
            format!("module is {len} bytes; limit is {MAX_MODULE_BYTES}"),
            route,
        )
    })
}

#[allow(clippy::too_many_arguments)]
async fn upload_module_inner(
    State(state): State<Arc<AppState>>,
    Query(p): Query<UploadParams>,
    RawQuery(raw_query): RawQuery,
    request_deadline: Option<crate::compile_cache::sched::RequestDeadline>,
    headers: HeaderMap,
    body: Bytes,
    principal: Principal,
    deleg: Option<crate::delegation::Delegation>,
) -> Response {
    // ADR-0092 D4: verb deployment is never permitted for a sub-token.
    if let Some(resp) = crate::sub_tokens::deny_unscoped(&principal, &p.verb) {
        return resp;
    }
    // ADR-0109 D5: a deployment is a change, refused to a read-only grant before
    // policy or existence is consulted.
    if let Some(resp) = crate::delegation::deny_change(&deleg, &axum::http::Method::POST, &p.verb) {
        return resp;
    }
    // M3: on a server with auth configured, an anonymous caller may not deploy —
    // otherwise it owns the verb as "anonymous" and any other anonymous caller could
    // then seize it (the verb policy's `owner` matcher admits all anonymous).
    if principal.is_anonymous() && state.auth_configured() {
        return problem(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "authentication required to deploy on this server".into(),
            &p.verb,
        );
    }
    let keys = query_keys(raw_query.as_deref());
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    let known = deploy_params(&state);
    if keys.iter().any(|k| !known.contains(k)) {
        return unknown_param_problem(&keys, &known, &p.verb);
    }
    // The typed extractor decodes lossily, so every parameter's value is checked strictly here.
    if let Some(r) = invalid_utf8_param(raw_query.as_deref(), &known, &p.verb) {
        return r;
    }
    // #863: PostgreSQL cannot store U+0000. `%00` is the only spelling of a decoded U+0000 in a query,
    // so one check covers `verb`, `description`, `calls` and any later persisted parameter.
    if let Some(q) = raw_query.as_deref().filter(|q| q.contains("%00")) {
        // Name the parameter, so a deployer sees which one (every key here is already a known one).
        let which =
            q.split('&').find(|pair| pair.contains("%00")).and_then(|pair| pair.split('=').next()).unwrap_or("");
        let parameter = query_keys(Some(which)).pop();
        let detail = format!("upload parameter '{which}' may not contain U+0000");
        return problem_naming(StatusCode::BAD_REQUEST, "invalid-input", detail, "", parameter.as_deref());
    }
    // restact#279 review C1: refuse non-canonical object paths for everyone.
    if let Err(r) = check_canonical_route(&p.verb).and_then(|()| check_new_code_route(&p.verb)) {
        return r.into_upload_response();
    }
    let rules = WriteRules::from_state(&state);
    if let Err(r) = rules.check_route_len(&p.verb) {
        return r.into_upload_response();
    }
    // ADR-0052 sub-decision 2: after the route is parsed and before every other parameter and the body. A
    // root-scope route the caller may not deploy is answered by the root-scope gate instead.
    if let Some(conflict) = state.exec.native_write_conflict(&p.verb, NativeWrite::Define) {
        if root_scope_gate(&state, &principal, deleg.is_some(), &p.verb).is_none() {
            return native_write_refusal(conflict, &p.verb);
        }
    }
    let Ok(call_entries) = declared_call_entries(raw_query.as_deref()) else {
        let detail = "calls is not valid UTF-8".to_string();
        return problem_naming(StatusCode::BAD_REQUEST, "invalid-input", detail, &p.verb, Some("calls"));
    };
    if let Err(r) = rules.check_calls(&call_entries, &p.verb) {
        return r.into_upload_response();
    }
    if let Err(r) = check_produces_len(p.produces.as_deref(), &p.verb) {
        return r.into_upload_response();
    }
    if let Some(r) = module_size_refusal(body.len(), &p.verb) {
        return r;
    }
    let bytes = body.to_vec();
    let source_len = bytes.len();

    let limits = match rules.limits(p.fuel, p.mem_mb, p.wall_ms, &p.verb) {
        Ok(l) => l,
        Err(r) => return r.into_upload_response(),
    };
    let effective_fuel = limits.fuel;
    let allowed_calls: HashSet<String> = call_entries.iter().map(|e| canonical_call_entry(e)).collect();
    let kind = match parse_kind(p.kind.as_deref(), &p.verb) {
        Ok(k) => k,
        Err(r) => return r.into_upload_response(),
    };
    // ADR-0108 D1/D2: a fresh verb is born owner-only for every action. `exec` sets `execute` only.
    let exec_override = match parse_exec(p.exec.as_deref(), &p.verb) {
        Ok(e) => e,
        Err(r) => return r.into_upload_response(),
    };
    let mut policy = Policy::owner_only(principal.label());
    if let Some(s) = &exec_override {
        policy.execute = vec![s.clone()];
    }
    let stated_grants = match rules.grants(
        p.compose.as_deref(),
        p.object.as_deref(),
        p.event.as_deref(),
        p.llm.as_deref(),
        p.webhook.as_deref(),
        &p.verb,
    ) {
        Ok(g) => g,
        Err(r) => return r.into_upload_response(),
    };
    let llm_offered = rules.llm_offered();
    if stated_grants.llm == Some(true) && !llm_offered {
        let detail = crate::write_rules::unimplemented_grant_detail("llm");
        return problem_naming(StatusCode::BAD_REQUEST, "invalid-input", detail, &p.verb, Some("llm"));
    }
    // What a first deploy records; a replacement resolves each omitted flag against the stored record, in the
    // verb's critical section.
    let grants = stated_grants.resolve(None);
    let (grant_compose, grant_data, grant_event, grant_llm) = (grants.compose, grants.data, grants.event, grants.llm);
    // Validate `produces` at the management plane so a bad value fails visibly here.
    if let Some(pr) = &p.produces {
        if let Err(r) = check_produces_media(pr, &p.verb) {
            return r.into_upload_response();
        }
    }
    let content_type = content_media(&headers);
    let Some(source_media_type) = p.lang.as_deref().or(content_type.as_deref()) else {
        let detail = "the upload names no source language: send its Content-Type (application/wasm for a component) \
                      or the lang parameter"
            .to_string();
        return problem(StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported-language", detail, &p.verb);
    };
    // Runs-as-owner (ADR-0044): an explicit setuid-style opt-in by the uploader
    // (who IS the owner at deploy). Only the two canonical tokens are accepted.
    let runs_as_owner = match p.runs_as.as_deref() {
        None | Some("caller") => false,
        Some("owner") => true,
        Some(other) => {
            let detail = format!("runs_as must be 'caller' or 'owner' (got '{other}')");
            return problem_naming(StatusCode::BAD_REQUEST, "invalid-input", detail, &p.verb, Some("runs_as"));
        }
    };
    // The invoker grant (ADR-0084): mirrors `runs_as=owner`'s deploy-time idiom
    // exactly — an explicit opt-in by the uploader (who IS the owner at a fresh
    // deploy). Only the one canonical token is accepted.
    let invoker_grant = match p.invoker.as_deref() {
        None => false,
        Some("1") => true,
        Some(other) => {
            let detail = format!("invoker must be '1' (got '{other}')");
            return problem_naming(StatusCode::BAD_REQUEST, "invalid-input", detail, &p.verb, Some("invoker"));
        }
    };
    // Verb description (ADR-0102 D1, S1 fix-forward): decoded strictly from
    // the raw query string — invalid UTF-8 is REFUSED, never silently
    // replaced with U+FFFD (see `strict_decode_param`'s doc comment for
    // why this can't go through `Query<UploadParams>`). An empty value means
    // absent — `description=` declares none, exactly like an omitted
    // parameter. Over the bound: refuse rather than truncate (the deployer's
    // own text, not the host's to trim); the bound is counted on the
    // strictly-decoded `String`'s own byte length, i.e. after both the `+`
    // and percent decoding steps.
    let description = match strict_decode_param(raw_query.as_deref(), "description") {
        Err(()) => {
            let detail = "description is not valid UTF-8".to_string();
            return problem_naming(StatusCode::BAD_REQUEST, "invalid-input", detail, &p.verb, Some("description"));
        }
        Ok(None) => None,
        Ok(Some(d)) => {
            if let Err(r) = check_description_len(&d, &p.verb) {
                return r.into_upload_response();
            }
            Some(d)
        }
    };

    // `requires`: refused before any deploy side effect, malformed (400) before unadvertised (501).
    let requires = match parse_requires(raw_query.as_deref(), &state, &p.verb) {
        Ok(r) => r,
        Err(resp) => return *resp,
    };

    // HTTP-verb declaration (ADR-0161 D4-D6): refused before any deploy side effect.
    let HttpParams { decl: http, verify: verify_param } =
        match parse_http_declaration(raw_query.as_deref(), &state, &p.verb) {
            Ok(h) => h,
            Err(resp) => return *resp,
        };
    let http_on = http.is_some();
    let http_produces = http.as_ref().map(|h| h.produces.as_slice()).unwrap_or_default();
    if let Err(r) = check_presentation_kind(kind, p.produces.as_deref(), http_produces, &p.verb) {
        return r.into_upload_response();
    }
    let runs_as_stated = p.runs_as.is_some();
    let secrets = state.secret_parts();

    // Declared schemas (ADR-0137): refused before any deploy side effect.
    let mut schemas = crate::registry::VerbSchemas::default();
    for (name, slot) in [("input_schema", &mut schemas.input), ("output_schema", &mut schemas.output)] {
        match decode_schema_param(raw_query.as_deref(), name) {
            Ok(v) => *slot = v.map(std::sync::Arc::new),
            Err(detail) => {
                return problem_naming(StatusCode::BAD_REQUEST, "invalid-input", detail, &p.verb, Some(name))
            }
        }
    }

    // ADR-0108 D10/D15: `If-None-Match: *` (create-only) or `If-Match` (the deployment tag). A refusal is answered
    // only AFTER authorization (D11), so a caller with no authority over an existing verb gets their 403 first. A
    // header that is present but undecodable counts as present, never as absent.
    let mut create_only = false;
    let mut if_match = None;
    let mut bad_precondition: Option<InputRefusal> = None;
    let unnamed = |detail: &str| Some(InputRefusal::new(ParamCause::NONE, detail));
    match (headers.get(IF_NONE_MATCH), parse_if_match(&headers)) {
        (None, Ok(None)) => {}
        (None, Err(())) => bad_precondition = unnamed(BAD_IF_MATCH_DETAIL),
        // `exec` changes the policy, which the tag does not cover.
        (None, Ok(Some(_))) if p.exec.is_some() => {
            let detail =
                "exec does not go with If-Match: the deploymentTag does not cover the policy that exec changes";
            bad_precondition = Some(InputRefusal::new(ParamCause::Sent(&["exec"]), detail));
        }
        (None, Ok(Some(im))) => if_match = Some(im.to_string()),
        (Some(inm), Ok(None)) if inm.to_str().is_ok_and(|v| v.trim() == "*") => create_only = true,
        (Some(_), Ok(None)) => {
            bad_precondition = unnamed("POST /act/modules accepts only 'If-None-Match: *' (create-only)");
        }
        (Some(_), _) => bad_precondition = unnamed("POST /act/modules takes If-Match or If-None-Match, not both"),
    }
    // ADR-0089: the deployer of record is the authenticated uploader (absent
    // for an anonymous deploy, never fabricated).
    let deployed_by = if principal.is_anonymous() { None } else { Some(principal.label().to_string()) };
    let opts = DeployOptions {
        kind,
        limits,
        allowed_calls,
        source_media_type: source_media_type.to_string(),
        policy,
        grant_compose,
        grant_data,
        grant_event,
        grant_llm,
        produces: p.produces.clone(),
        description,
        requires,
        schemas,
        runs_as_owner,
        invoker_grant,
        paused: false,
        deployed_by,
        http,
        // ADR-0109 D6 c: a deployment under delegation stamps (when it leaves
        // the verb elevated) and records its provenance.
        stamp: crate::store::StampCtx {
            via: delegated_write(&deleg, &principal),
            rollback_of: None,
            authored: crate::store::Authored::Deployment,
        },
    };
    // `application/wasm` is a component, deployed directly. Any other media type
    // is SOURCE for a language the host interprets via a shared runtime
    // (ADR-0010 / ADR-0024): deploy_source stores it and binds the runner, or
    // returns UnsupportedLanguage (→ 415) when no runtime is registered.
    // Deploy (and, for source, the compile-only validation parse) is CPU-bound
    // wasm work; run it off the async runtime thread like the invoke/data-plane
    // handlers, so an upload can't stall the runtime (perf-F5).
    let want_wasm = source_media_type == "application/wasm";
    // MOD-D1: meter EVERY deploy against the uploader's quota — a wasm deploy also
    // does validation/compilation over untrusted bytes and consumes durable storage,
    // so without metering a tenant could deploy unlimited verbs (denial-of-wallet /
    // disk exhaustion). An over-quota tenant is refused before that work, and each
    // deploy that ran validation is debited a representative cost (security-F1). With no quota
    // configured this is a no-op (the open default).
    if let Some(hit) = state.exec.quota_exceeded(principal.label()) {
        return invoke_error_to_problem(&p.verb, InvokeError::Quota(hit));
    }
    let slot = match state.principal_inflight.try_acquire(&state, &principal, &p.verb) {
        Ok(s) => s,
        Err(r) => return r,
    };
    // Object-binding gate (ADR-0030) + deploy, all OFF
    // the async reactor in one `spawn_blocking` (PERF-1). The gate is a pure
    // decision (no I/O on the reactor); a `strict`/wildcard/ownership rejection
    // short-circuits before the component is compiled.
    let exec = state.exec.clone();
    let verb = p.verb.clone();
    let who = principal.clone();
    let binding = rules.binding;
    let coordinator = state.coordinator.clone();
    // restact#279: the root-accessor check needs the operator matcher, which lives
    // on `AppState`; capture the decision inputs before the blocking hop.
    let root_gate_auth = state.auth_configured();
    let root_gate_operator = state.reset_policy.clone();
    // ADR-0060 D2: the `exec` upload param is a policy shorthand; a non-owner
    // replacement must refuse it rather than silently ignore it (fail loud).
    let exec_param_present = p.exec.is_some();
    // ADR-0100 D4 "the one non-obvious wiring step" (see `invoke.rs`'s
    // `run_wasm_blocking` doc comment): `spawn_blocking` carries neither the
    // current span nor the dispatch across the thread hop, so
    // `object_binding_gate`'s `restact.policy` span (minted inside this closure)
    // would silently be dropped by a thread-local-only subscriber (the test
    // capture layer) without carrying both explicitly.
    let carry_span = tracing::Span::current();
    let carry_dispatch = tracing::dispatcher::get_default(Clone::clone);
    let advisory_on = state.accessor_dispatch;
    // Only a hook can be skipped, and only where hooks fire and callers sign in.
    let judge_hook = state.lifecycle_hooks && root_gate_auth && route_is_lifecycle_hook(&p.verb);
    // ADR-0164 D4: one charge for the whole deploy, armed by the work it costs the host.
    let charge = {
        let (exec, tenant) = (state.exec.clone(), principal.label().to_string());
        crate::compile_cache::ChargeHandle::new(move |fuel| exec.quota_debit(&tenant, fuel))
    };
    // Asked once for both places that skip work, so a `readers:` rule is read once for them.
    let refusal_expected = Arc::new(std::sync::OnceLock::new());
    // A component upload's compile resolves here, under the scheduler: no wasm permit, no lock. A refusal
    // that needs no compile is decided first and costs nothing.
    let resolved = match state.exec.deploy_compiler() {
        Some(dc) if want_wasm && bad_precondition.is_none() => {
            let free = {
                let (exec, who, verb, opts) = (exec.clone(), who.clone(), verb.clone(), opts.clone());
                let refusal_expected = refusal_expected.clone();
                move || {
                    if *refusal_expected.get_or_init(|| write_refusal_expected(&*exec, &verb, &who)) {
                        return crate::compile_cache::Free::Skip;
                    }
                    match exec.precheck_deploy(&verb, &opts) {
                        Ok(()) => crate::compile_cache::Free::Go,
                        Err(e) => crate::compile_cache::Free::Refuse(e),
                    }
                }
            };
            let by = request_deadline.map(|d| d.0);
            Some(dc.resolve(principal.label(), body.clone(), by, &charge, free).await)
        }
        _ => None,
    };
    let result: std::result::Result<(crate::wasm_exec::DeployInfo, Option<crate::executors::AccessorAdvisory>, DeployExtras), GateOrDeploy> = crate::invoke::run_wasm_blocking(&state.wasm_limiter, move || {
        let _slot = slot;
        // An anonymous deployer has no `deployed_by`, but its warm entry is still the anonymous key's.
        let _load_key = crate::wasm_exec::LoadKeyScope::enter(crate::wasm_exec::load_key_of(&who));
        let mut charge = charge;
        charge.mark_inline();
        tracing::dispatcher::with_default(&carry_dispatch, || {
        let _entered = carry_span.enter();
        // MOD-D1 / restact#541: every deploy that ran validation is charged, whatever its outcome.
        crate::wasm_exec::begin_validation_ledger();
        let _fold = LedgerFold(&charge);
        #[cfg(test)]
        exec.deploy_closure_gate();
        // ADR-0108 D11: every step from the `reg.policy` read to the deploy runs
        // inside the verb's critical section, in both the owner and non-owner branches.
        // A definition is anchored at the object its route hangs from. Under a coupled
        // object-binding mode its deploy takes that object's lock (the one a DELETE of the
        // object holds while it lists the definitions to remove) around the gate
        // and the write, then the verb key: the order is
        // always object lock, then verb key. So a deploy and a DELETE of its anchor
        // serialize, and no other writer takes the anchor between the gate and the write.
        // The slow half of the deploy (compile, validate, import check) runs here, before
        // any lock: it depends only on the uploaded bytes, the declared options and the HTTP
        // declaration a redeploy keeps (read again under the lock), and a large module must
        // not hold an object lock (or a pooled connection) while it compiles. A refusal waits for the gate below, so an unauthorized caller still
        // sees the authorization answer first.
        // A malformed precondition is refused below with no validation run, so nothing is
        // prepared (and nothing charged) for it.
        // An anonymous write the gate below is expected to refuse is answered there with no validation run.
        let readers_resolver = crate::executors::ExecutorReaders(&*exec);
        // `None` is the typed "skipped" state: the gate below answers every request that skips
        // preparation, unless a concurrent change lets it pass (see `skipped_prepare_error`).
        let skip = bad_precondition.is_some()
            || *refusal_expected.get_or_init(|| write_refusal_expected(&*exec, &verb, &who));
        let may_keep = opts.http.is_none() && verify_param == crate::http_verb::VerifyParam::Absent;
        let kept = (may_keep && !skip).then(|| kept_declaration(exec.verb_registration_at(&verb).as_ref())).flatten();
        let judged_as_kept = kept.is_some();
        let prepared = if skip {
            None
        } else {
            // The code is judged against the declaration the deployment leaves. The commit checks it again under the lock.
            let with_kept = kept.map(|http| DeployOptions { http: Some(http), ..opts.clone() });
            let opts = with_kept.as_ref().unwrap_or(&opts);
            match resolved {
                None => Some(exec.prepare_deploy(&verb, &bytes, want_wasm, opts).map_err(GateOrDeploy::Deploy)),
                Some(r) => prepared_from(&*exec, &verb, &bytes, opts, r),
            }
        };
        // As slow as the service an embedder asks, so it too runs before any lock.
        // Not for a caller one of the two gates below refuses: how long the lookup takes would tell them whether a verb
        // is there.
        let refused = || {
            root_scope_decision(root_gate_auth, root_gate_operator.as_deref(), &who, deleg.is_some(), &verb).is_some()
                || !binding_gate_admits(binding, &*exec, &who, &verb)
        };
        let asked = if skip || secrets.embedder.is_none() || refused() {
            None
        } else {
            ask_embedder(&*exec, &who, &verb, &opts, &verify_param, &secrets)
        };
        let run = || {
        // `opts` may need to be overridden below (D2's non-owner branch preserves
        // the existing policy verbatim rather than the fresh default this closure
        // was built with).
        let mut opts = opts;
        // The root-scope refusal depends on the route and the credential alone, so it comes
        // before every check that reads the stored verb.
        if let Some(GateDecision::Reject { status, code, detail }) =
            root_scope_decision(root_gate_auth, root_gate_operator.as_deref(), &who, deleg.is_some(), &verb)
        {
            return Err(GateOrDeploy::Gate { status, code, detail });
        }
        // The gate is asked once, before the stored verb's rules. Only its 403 waits for them, so a caller who may read
        // the object keeps their answer and any other learns nothing from it.
        let gate = object_binding_gate(binding, exec.as_ref(), &who, &verb, true);
        let gate_first = gate.precedes_verb_rules();
        let gate_refusal = match gate.refusal() {
            Some((status, code, detail)) if gate_first => return Err(GateOrDeploy::Gate { status, code, detail }),
            other => other,
        };
        // ADR-0060 D1: a route already registered at this EXACT key (an upload; a native's key was
        // refused above) is a REPLACEMENT — the same operation `PUT :verb/code`
        // performs through a different interface — and must satisfy that
        // registration's own `write` policy. A fresh exact key (no registration)
        // is unaffected: first-deployer-owns, exactly as today. This is an
        // EXACT-key lookup (not the ancestor walk `verb_policy` performs) — see
        // registry::resolve_exact's doc comment for why.
        if let Some(reg) = exec.verb_registration_at(&verb) {
            let may_replace = reg.policy.allows(policy::Action::Write, &who, &readers_resolver);
            if may_replace == policy::Decision::Unknown {
                return Err(GateOrDeploy::Busy(crate::wasm_exec::UNDECIDED_DETAIL.to_string()));
            }
            if !may_replace.admits() {
                return Err(GateOrDeploy::Gate {
                    status: if who.is_anonymous() {
                        StatusCode::UNAUTHORIZED
                    } else {
                        StatusCode::FORBIDDEN
                    },
                    code: if who.is_anonymous() { "unauthorized" } else { "forbidden" },
                    detail: format!("may not replace the verb registered at '{verb}'"),
                });
            }
            // D2: an authorized non-owner replacement is a CODE grant, never an
            // ownership change, a policy reset, or a loan of the owner's
            // execution authority. The owner branch keeps today's semantics
            // unchanged (including anonymous callers replacing an
            // anonymous-owned verb on a no-auth host).
            if !Subject::Owner.matches(&who, &reg.policy.owner) {
                // Only the owner sets, keeps or clears verify (ADR-0161 D22).
                if reg.http.as_ref().is_some_and(|h| h.verify.is_some()) || verify_param != crate::http_verb::VerifyParam::Absent {
                    return Err(GateOrDeploy::Gate {
                        status: StatusCode::FORBIDDEN,
                        code: "forbidden",
                        detail: format!("'{verb}' is verify-gated or would be; only the owner may set, keep or clear verify"),
                    });
                }
                if exec_param_present {
                    return Err(GateOrDeploy::Param {
                        status: StatusCode::BAD_REQUEST,
                        code: "invalid-input",
                        refusal: InputRefusal::new(
                            ParamCause::Sent(&["exec"]),
                            "exec is a policy shorthand; a non-owner redeploy may not \
                             change policy this way (use PUT :verb/policy, which \
                             requires manage authority)",
                        ),
                    });
                }
                if opts.runs_as_owner {
                    return Err(GateOrDeploy::Gate {
                        status: StatusCode::FORBIDDEN,
                        code: "forbidden",
                        detail: "runs_as=owner lends the owner's execution authority; only \
                                 the owner may set it"
                            .to_string(),
                    });
                }
                // ADR-0109 D6(c): a lifecycle hook runs on every data-plane mutation
                // under the owner's authority; replacing its code is owner-only
                // whatever `$policy` grants.
                if route_is_lifecycle_hook(&verb) {
                    return Err(GateOrDeploy::Gate {
                        status: StatusCode::FORBIDDEN,
                        code: "forbidden",
                        detail: format!(
                            "'{verb}' is a lifecycle hook; only the owner may replace its code"
                        ),
                    });
                }
                if reg.runs_as_owner {
                    return Err(GateOrDeploy::Gate {
                        status: StatusCode::FORBIDDEN,
                        code: "forbidden",
                        detail: format!(
                            "'{verb}' runs as its owner; only the owner may replace its code"
                        ),
                    });
                }
                // D2, mirrored for the invoker grant (ADR-0084): granting
                // frame-originator visibility is the reading verb's OWNER's
                // decision (the grant is descriptor-visible precisely so a
                // caller can trust who chose it), so a write-grantee may
                // neither set it on a fresh replacement nor swap the code
                // under a preserved grant.
                if opts.invoker_grant {
                    return Err(GateOrDeploy::Gate {
                        status: StatusCode::FORBIDDEN,
                        code: "forbidden",
                        detail: "invoker exposes the frame originator; only the owner may \
                                 grant it"
                            .to_string(),
                    });
                }
                if reg.invoker_grant {
                    return Err(GateOrDeploy::Gate {
                        status: StatusCode::FORBIDDEN,
                        code: "forbidden",
                        detail: format!(
                            "'{verb}' is granted invoker; only the owner may replace its code"
                        ),
                    });
                }
                // Preserve the existing registration's policy VERBATIM — write
                // access is a code grant, not license to reassign owner/policy.
                opts.policy = reg.policy.clone();
            } else {
                // ADR-0108 D3: an owner replacement KEEPS the registration's
                // policy; `exec`, when given,
                // replaces `execute` and nothing else.
                opts.policy = reg.policy.clone();
                if let Some(s) = &exec_override {
                    opts.policy.execute = vec![s.clone()];
                }
            }
        }
        if let Some((status, code, detail)) = gate_refusal {
            return Err(GateOrDeploy::Gate { status, code, detail });
        }
        // ADR-0108 D10/D11: preconditions are evaluated after authorization and the
        // object-binding gate, inside the critical section, before any write.
        if let Some(refusal) = bad_precondition {
            return Err(GateOrDeploy::Param { status: StatusCode::BAD_REQUEST, code: "invalid-input", refusal });
        }
        if create_only && exec.verb_registration_at(&verb).is_some() {
            return Err(GateOrDeploy::Gate {
                status: StatusCode::PRECONDITION_FAILED,
                code: "precondition-failed",
                detail: format!("a verb already exists at '{verb}' (If-None-Match: *)"),
            });
        }
        // ADR-0108 D15: only the registration at the exact key counts, so `If-Match` never creates. The tag names the
        // code by its hash, so a deploy can repair lost code under it.
        if let Some(im) = &if_match {
            let admitted = match exec.verb_registration_at(&verb).and_then(|_| exec.verb_info(&verb)) {
                None => false,
                Some(vi) => if_match_admits(im, deployment_tag(&vi).as_deref()),
            };
            if !admitted {
                return Err(GateOrDeploy::Gate {
                    status: StatusCode::PRECONDITION_FAILED,
                    code: "precondition-failed",
                    detail: format!(
                        "If-Match does not match a verb defined at '{verb}': read deploymentTag in the 201 of its \
                         deploy or in GET …/meta"
                    ),
                });
            }
        }
        // The HTTP shape this deployment leaves: verify kept, set or cleared against the stored record.
        let prior = exec.verb_registration_at(&verb);
        // ADR-0205: an omitted flag keeps the grant the stored record holds.
        let recorded = stated_grants.resolve(prior.as_ref().map(|r| r.declared));
        (opts.grant_compose, opts.grant_data, opts.grant_event, opts.grant_llm) =
            (recorded.compose, recorded.data, recorded.event, recorded.llm);
        let mut warnings = resolve_verify(
            exec.as_ref(),
            &who,
            &verb,
            &mut opts,
            prior.as_ref(),
            &verify_param,
            runs_as_stated,
            &secrets,
            asked,
        )?;
        let effective_http = opts.http.clone();
        // RESTACT_QUOTA_VERBS: a CREATE (no stored record at this route) for an owner already at the
        // cap is refused before anything is written. A replace is never counted.
        match exec.verb_creation_gate(&verb, &opts.policy.owner) {
            Ok(()) => {}
            Err(crate::quota::VerbCapRefusal::AtCap) => {
                return Err(GateOrDeploy::Invoke(InvokeError::Quota(crate::quota::QuotaHit::verbs())));
            }
            Err(crate::quota::VerbCapRefusal::Store(d)) => return Err(GateOrDeploy::CountFailed(d)),
        }
        let prepared = match prepared {
            // Refused against a declaration that has since come or gone: the refusal may not hold, so the caller retries.
            Some(Err(GateOrDeploy::Deploy(_))) if may_keep && judged_as_kept != kept_declaration(prior.as_ref()).is_some() => {
                return Err(GateOrDeploy::Deploy(skipped_prepare_error()));
            }
            Some(done) => done?,
            None => return Err(GateOrDeploy::Deploy(skipped_prepare_error())),
        };
        // Judged before the commit, so it neither fails nor delays a stored deploy.
        if judge_hook && exec.hook_reader_gap(&verb, &opts.policy.owner) {
            warnings.push(HOOK_UNREADABLE_WARNING.to_string());
        }
        match exec.commit_deploy(&verb, &bytes, prepared, opts) {
            Ok(info) => {
                // Read under the verb's lock, so it is the tag of the record this deploy stored.
                let deployment_tag = exec.verb_info(&verb).as_ref().and_then(deployment_tag);
                Ok((info, DeployExtras { warnings, http: effective_http, grants: recorded, deployment_tag }))
            }
            Err(e) => Err(GateOrDeploy::Deploy(e)),
        }
        };
        let anchor = crate::registry::concrete_ancestor(&verb).filter(|_| binding.is_coupled());
        // Lost code is repaired by the stored record's owner, and never by a create-only write (ADR-0155 D4).
        let may_repair =
            |rec: &crate::store::DeploymentRecord| !create_only && Subject::Owner.matches(&who, &rec.owner);
        let refresh = (&*exec, &may_repair as crate::executors::MayRepair<'_>);
        let deployed = verb_section(&*coordinator, Some(refresh), anchor.as_deref().as_slice(), &verb, run)
            .map_err(GateOrDeploy::Invoke)?;
        let (info, extras) = deployed?;
        // Advisory only, after the write committed and every lock is released.
        let advisory = advisory_on.then(|| exec.accessor_read_advisory(&verb, &who, !root_gate_auth)).flatten();
        Ok((info, advisory, extras))
        })
    })
    .await
    .unwrap_or_else(|j| Err(GateOrDeploy::Deploy(DeployError::Io(crate::http_util::task_failed!(crate::telemetry::facade::TARGET_MGMT, "deploy", j).to_string(), Retry::Invited))));
    // Which parameter a refusal from the executor names, if the request carries it. `http` is at fault only when
    // it turned HTTP on: under `http=false` a kept verify gate keeps the stored declaration.
    let sent = |name: &str| keys.contains(&name) && (name != "http" || http_on);
    let parameter = match &result {
        Err(GateOrDeploy::Deploy(e)) => e.param_cause().name(sent),
        _ => None,
    };
    match result {
        Ok((info, advisory, extras)) => {
            let mut warnings = extras.warnings;
            warnings.extend(untrusted_author_warning(&state, &p.verb));
            warnings.extend(placeholder_call_warnings(&call_entries));
            let created = CreatedVerb {
                verb: &p.verb,
                kind,
                info,
                grants: extras.grants,
                http: extras.http,
                warnings,
                stated_grants,
                overriding: false,
                llm_offered,
                runs_as_owner,
                produces: p.produces.as_deref(),
                language: p.lang.as_deref(),
                source_len,
                stated_fuel: p.fuel,
                effective_fuel,
                deployment_tag: extras.deployment_tag,
            };
            created_response(state.accessor_dispatch, created, advisory)
        }
        Err(GateOrDeploy::Gate { status, code, detail }) => refusal(status, code, detail, &p.verb),
        Err(GateOrDeploy::Param { status, code, refusal }) => {
            let parameter = refusal.cause.name(sent);
            problem_naming(status, code, refusal.detail, &p.verb, parameter)
        }
        // The same mapping every other site uses, so a quota refusal keeps its own `Retry-After`.
        Err(GateOrDeploy::Invoke(e)) => invoke_error_to_problem(&p.verb, e),
        Err(GateOrDeploy::Busy(m)) => unavailable_problem(m, Retry::Invited, &p.verb),
        Err(GateOrDeploy::CountFailed(d)) => {
            store_error_problem("count the owner's verbs", &d, Retry::Invited, &p.verb)
        }
        Err(GateOrDeploy::Deploy(e)) => deploy_refusal(e, &p.verb, "persist the module", parameter),
    }
}

/// What a write that created a definition reports: `POST /act/modules`, and an override by `PUT :verb/code`.
struct CreatedVerb<'a> {
    verb: &'a str,
    kind: VerbKind,
    info: crate::wasm_exec::DeployInfo,
    /// The grants the record holds.
    grants: crate::registry::DeclaredGrants,
    http: Option<crate::http_verb::HttpDecl>,
    /// What the write itself warned about.
    warnings: Vec<String>,
    stated_grants: crate::write_rules::Grants,
    overriding: bool,
    llm_offered: bool,
    runs_as_owner: bool,
    produces: Option<&'a str>,
    language: Option<&'a str>,
    source_len: usize,
    stated_fuel: Option<u64>,
    effective_fuel: u64,
    /// The tag a later `POST` names in `If-Match` (ADR-0108 D15).
    deployment_tag: Option<String>,
}

/// The `warnings` entry for a stored verb that this server refuses to run as a signed-in caller other than its owner,
/// or as any, when somebody else saved the code (ADR-0227 D7).
fn untrusted_author_warning(state: &AppState, route: &str) -> Option<String> {
    let trusted = state.exec.trusted_authors()?;
    let verb = state.exec.verb_info(route)?;
    if !verb.refused_to_others(trusted) {
        return None;
    }
    let text = if verb.code_writer == crate::registry::CodeWriter::NotOwner {
        "this verb runs with its caller's authority, and this server refuses that for every signed-in caller, the \
         verb's owner included, because its owner did not save this code; its owner must save it again"
    } else {
        "this verb runs with its caller's authority, and this server refuses that for signed-in callers other than you; \
         deploy it with runs_as=owner, or without object, compose, event and llm"
    };
    Some(text.to_string())
}

/// The `201` for a created definition: its body, `Location` and `Restact-Warning`.
fn created_response(
    accessor_dispatch: bool,
    created: CreatedVerb<'_>,
    advisory: Option<crate::executors::AccessorAdvisory>,
) -> Response {
    let CreatedVerb {
        verb,
        kind,
        info,
        grants,
        http,
        mut warnings,
        stated_grants,
        overriding,
        llm_offered,
        runs_as_owner,
        produces,
        language,
        source_len,
        stated_fuel,
        effective_fuel,
        deployment_tag,
    } = created;
    // `imports` lists what the verb holds: its declared imports less each gated interface this
    // write withheld (ADR-0205). A script declares the runner's superset.
    let held = info.script_grants.unwrap_or(crate::wasm_exec::ScriptGrants {
        compose: crate::wasm_exec::declares_compose(&info.imports) && grants.compose,
        object: crate::wasm_exec::declares_data(&info.imports) && grants.data,
        event: crate::wasm_exec::effective_event_grant(
            kind,
            crate::wasm_exec::declares_event(&info.imports) && grants.event,
        ),
        llm: crate::wasm_exec::effective_llm_grant(kind, &info.imports, grants.llm),
    });
    let imports: Vec<String> = info
        .imports
        .iter()
        .filter(|i| {
            let base = i.split('@').next().unwrap_or(i);
            base.strip_prefix("rest-act:plugin/").is_none_or(|n| held.holds(n))
        })
        .cloned()
        .collect();
    warnings.extend(withheld_warnings(stated_grants, &info.imports, held, kind, llm_offered, overriding));
    // The receiver's writes land under the shared anonymous account when it runs as the caller (ADR-0161 D20).
    let imports_object = imports.iter().any(|i| crate::wasm_exec::is_interface(i, "rest-act:plugin/object"));
    if http.as_ref().is_some_and(|h| h.verify.is_some()) && !runs_as_owner && imports_object {
        warnings.push("this receiver's writes count against the shared anonymous storage".to_string());
    }
    if kind == crate::wasm_exec::VerbKind::Function {
        if let Some(h) = http.as_ref().filter(|h| !h.request_query_any) {
            let html = |m: &str| crate::http_util::media_base(m) == "text/html";
            if produces.into_iter().chain(h.produces.iter().map(String::as_str)).any(html) {
                warnings.push("this function produces text/html and its request_query holds no '*': a shared link that gains a query parameter (a tracking or cache-busting one) is refused with 400; add '*' to request_query to accept and drop such parameters".to_string());
            }
        }
    }
    warnings.extend(large_source_warning(language, source_len, stated_fuel, effective_fuel));
    let name_notice = accessor_dispatch.then(|| accessor_name_notice(verb)).flatten();
    if let Some((text, _)) = &name_notice {
        warnings.push(text.clone());
    }
    let mut body = serde_json::json!({
        "verb": verb,
        "kind": kind.as_str(),
        "sha256": info.sha256,
        "imports": imports,
        "warnings": warnings,
    });
    if let (Some(h), Some(o)) = (&http, body.as_object_mut()) {
        o.insert("http".to_string(), serde_json::to_value(h).unwrap_or_default());
    }
    if let Some(tag) = deployment_tag {
        body["deploymentTag"] = serde_json::Value::String(tag);
    }
    let mut resp = json_response(StatusCode::CREATED, body);
    // MIN-8: a `201` carries a `Location` for the created verb (RFC 9110 §10.2.2) — its invocation path
    // (the definition path for a `{id}` verb).
    if let Ok(loc) = HeaderValue::from_str(&format!("/act/{verb}")) {
        resp.headers_mut().insert(axum::http::header::LOCATION, loc);
    }
    insert_warning_members(
        &mut resp,
        advisory.map(|a| a.header_member()).into_iter().chain(name_notice.map(|(_, m)| m)),
    );
    resp
}

/// One warning for each capability the verb declares and does not hold because its flag was omitted (ADR-0205).
/// A function can hold neither `event` nor `llm`, and a host without `llm-connector` has no `llm` to withhold.
fn withheld_warnings(
    stated: crate::write_rules::Grants,
    declared: &[String],
    held: crate::wasm_exec::ScriptGrants,
    kind: VerbKind,
    llm_offered: bool,
    overriding: bool,
) -> Vec<String> {
    let action = kind == VerbKind::Action;
    [
        ("compose", stated.compose, crate::wasm_exec::declares_compose(declared), held.compose, true),
        ("object", stated.data, crate::wasm_exec::declares_data(declared), held.object, true),
        ("event", stated.event, crate::wasm_exec::declares_event(declared), held.event, action),
        ("llm", stated.llm, crate::wasm_exec::declares_llm(declared), held.llm, action && llm_offered),
    ]
    .into_iter()
    .filter(|(_, stated, declared, held, grantable)| stated.is_none() && *declared && !*held && *grantable)
    .map(|(name, ..)| {
        if overriding {
            format!("{name} is withheld: the verb declares it, and saving code over an inherited verb does not grant it; deploy with POST /act/modules and {name}=allow")
        } else {
            format!("{name} is withheld: the verb declares it and no {name} flag was sent; deploy with {name}=allow to grant it")
        }
    })
    .collect()
}

/// The deploy warning for a lifecycle hook that is skipped for other callers' objects (ADR-0035).
pub(crate) const HOOK_UNREADABLE_WARNING: &str = "this hook is skipped for an object its owner may not read: an object at this pattern without a $policy is readable only by its own owner; set $policy.read on the object, or \"inherit\": [\"read\"] on a folder above it";

/// What a deploy reports beyond the stored hash: its warnings and the declaration it left (ADR-0161 D5).
struct DeployExtras {
    warnings: Vec<String>,
    /// The grants the deployment recorded, after an omitted flag kept the stored one (ADR-0205).
    grants: crate::registry::DeclaredGrants,
    http: Option<crate::http_verb::HttpDecl>,
    deployment_tag: Option<String>,
}

/// The HTTP declaration a deployment that states neither `http=true` nor `verify` keeps: a verify-gated verb's (ADR-0161 D4).
fn kept_declaration(prior: Option<&crate::executors::ExactRegistration>) -> Option<crate::http_verb::HttpDecl> {
    prior.and_then(|r| r.http.clone()).filter(|h| h.verify.is_some())
}

/// Ask an embedder's lookup about the `verify` this deployment is expected to leave, judged without a lock:
/// [`resolve_verify`] decides under it and uses the answer only for the same question. `None` where there is nothing to
/// ask, or where the deployer is not the owner and is refused there.
fn ask_embedder(
    exec: &dyn crate::executors::Executor,
    who: &Principal,
    verb: &str,
    opts: &DeployOptions,
    param: &crate::http_verb::VerifyParam,
    secrets: &crate::secret_lookup::SecretParts,
) -> Option<crate::http_verb::verify_deploy::Asked> {
    use crate::http_verb::{VerifyDecl, VerifyParam};
    secrets.embedder.as_ref()?;
    let prior = exec.verb_registration_at(verb);
    let owner = prior.as_ref().map_or(&opts.policy.owner, |r| &r.policy.owner);
    if !Subject::Owner.matches(who, owner) {
        return None;
    }
    let verify = match param {
        VerifyParam::Set { scheme, secret } if opts.http.is_some() => {
            VerifyDecl { scheme: scheme.clone(), secret: secret.clone(), accepted_by: who.label().to_string() }
        }
        VerifyParam::Absent => prior.as_ref()?.http.as_ref()?.verify.clone()?,
        _ => return None,
    };
    let (route, owner) = (crate::registry::canonical_route(verb), owner.clone());
    let read = |_: &str, _: &Principal| Ok(None);
    Some(crate::http_verb::verify_deploy::Asked::ask(&secrets.source(&read), verify, route, owner, who))
}

/// Resolve `verify` against the stored record and check the result (ADR-0161 D4, D22): a verb
/// that is verify-gated keeps its gate unless the deployment says `verify=none`, the record's
/// invariants hold, and the secret reference passes its checks. Returns the warnings.
#[allow(clippy::too_many_arguments)]
fn resolve_verify(
    exec: &dyn crate::executors::Executor,
    who: &Principal,
    verb: &str,
    opts: &mut DeployOptions,
    prior: Option<&crate::executors::ExactRegistration>,
    param: &crate::http_verb::VerifyParam,
    runs_as_stated: bool,
    secrets: &crate::secret_lookup::SecretParts,
    asked: Option<crate::http_verb::verify_deploy::Asked>,
) -> Result<Vec<String>, GateOrDeploy> {
    use crate::http_verb::{VerifyDecl, VerifyParam};
    let invalid = |refusal| GateOrDeploy::Param { status: StatusCode::BAD_REQUEST, code: "invalid-input", refusal };
    let prior_http = prior.and_then(|r| r.http.clone());
    let prior_verify = prior_http.as_ref().and_then(|h| h.verify.clone());
    let anonymous_runs = opts.policy.execute.iter().any(|s| matches!(s, Subject::Public));
    let mut warnings = Vec::new();
    match param {
        VerifyParam::Absent => {
            if let Some(mut kept) = prior_verify {
                kept.accepted_by = who.label().to_string();
                let mut d = match opts.http.take() {
                    Some(stated) => stated,
                    None => {
                        crate::http_verb::check_own_produces(opts.produces.as_deref()).map_err(invalid)?;
                        kept_declaration(prior).unwrap_or_default()
                    }
                };
                d.verify = Some(kept);
                opts.http = Some(d);
            }
        }
        VerifyParam::Clear => {
            if prior_verify.is_some() && prior.is_some_and(|r| r.runs_as_owner) && !runs_as_stated {
                let cause = ParamCause::Sent(&["verify"]);
                return Err(invalid(InputRefusal::new(cause, crate::http_verb::CLEAR_OWNER_RUN_DETAIL)));
            }
            if prior_verify.is_some() && opts.runs_as_owner && anonymous_runs {
                warnings.push("verify=none leaves no signature check on a verb that runs as its owner and admits anonymous callers: anyone can run it as the owner".to_string());
            }
            // The gate, its reference and the declaration end together; the deployment states `http` again or drops it.
        }
        VerifyParam::Set { scheme, secret } => {
            if let Some(d) = opts.http.as_mut() {
                d.verify = Some(VerifyDecl {
                    scheme: scheme.clone(),
                    secret: secret.clone(),
                    accepted_by: who.label().to_string(),
                });
            }
        }
    }
    if prior_http.is_some() && opts.http.is_none() {
        warnings.push(
            "this deployment removes the http declaration the verb had, so it is no longer an HTTP verb".to_string(),
        );
    }
    crate::http_verb::check_record(
        verb,
        matches!(opts.kind, VerbKind::Action),
        opts.http.as_ref(),
        &opts.requires,
        &opts.policy.execute,
        &opts.policy.owner,
        false,
    )
    .map_err(invalid)?;
    if let Some(v) = opts.http.as_ref().and_then(|h| h.verify.as_ref()) {
        let route = crate::registry::canonical_route(verb);
        let read = |name: &str, who: &Principal| exec.secrets().secret_for_use(name, who);
        let owner = &opts.policy.owner;
        let checked = if secrets.embedder.is_some() {
            crate::http_verb::verify_deploy::Asked::answer(asked, v, &route, owner)
        } else {
            crate::http_verb::verify_deploy::check_secret(&secrets.source(&read), v, &route, owner, who)
        };
        warnings.extend(checked.map_err(|r| match r.status {
            // No parameter is at fault, and a gate's `503` invites the retry.
            StatusCode::SERVICE_UNAVAILABLE => GateOrDeploy::Gate { status: r.status, code: r.code, detail: r.detail },
            status => GateOrDeploy::Param { status, code: r.code, refusal: InputRefusal::new(r.cause, r.detail) },
        })?);
    }
    Ok(warnings)
}

const NATIVE_KEY_DETAIL: &str = "the verb at this route is provided by the server and cannot be written";
const NATIVE_SHADOW_DETAIL: &str = "a server-provided verb covers this route";

/// The fixed refusal text for a native-verb conflict, shared by the HTTP plane and the seeder. It names no route.
pub(crate) fn native_conflict_detail(conflict: NativeConflict) -> &'static str {
    match conflict {
        NativeConflict::Key => NATIVE_KEY_DETAIL,
        NativeConflict::Shadow => NATIVE_SHADOW_DETAIL,
    }
}

/// ADR-0052 sub-decision 2: a write at a native verb's own route is refused 403 whatever the native's `shadow`,
/// as is a definition that would win over a `Shadow::Deny` native. The fixed details name no native route. The
/// callers have already refused an anonymous caller on an auth host.
fn native_write_refusal(conflict: NativeConflict, route: &str) -> Response {
    problem(StatusCode::FORBIDDEN, "forbidden", native_conflict_detail(conflict).into(), route)
}

/// The kind of native-verb conflict a verb-property write can have, or `None` for a method and property that
/// write no definition.
fn native_write_kind(prop: &str, method: &Method) -> Option<NativeWrite> {
    match (prop, method) {
        ("code", &Method::PUT) | ("rollback", &Method::POST) => Some(NativeWrite::Define),
        ("policy", &Method::PUT) => Some(NativeWrite::Policy),
        ("code", &Method::DELETE) => Some(NativeWrite::Remove),
        ("props", &Method::PUT) => Some(NativeWrite::Edit),
        _ => None,
    }
}

/// The refusal for a verb-property write at a native route. It runs in `handle_act` before any in-flight slot,
/// compile, permit or store read, so it spends no quota; it reads the route and the registry only. It yields
/// to the gates that depend on the route and the credential alone (spelling, length, root scope), which answer
/// the request themselves. `None` when no native conflicts.
pub(crate) fn native_property_refusal(
    state: &AppState,
    principal: &Principal,
    delegated: bool,
    route: &str,
    prop: &str,
    method: &Method,
) -> Option<Response> {
    let kind = native_write_kind(prop, method)?;
    let conflict = state.exec.native_write_conflict(route, kind)?;
    if non_canonical_object_path(route)
        || (matches!(prop, "code" | "policy")
            && *method == Method::PUT
            && crate::write_rules::check_route_len(state.max_route_bytes, route).is_err())
        || (prop == "code" && *method == Method::PUT && hidden_route(route))
        || (kind == NativeWrite::Define && root_scope_gate(state, principal, delegated, route).is_some())
    {
        return None;
    }
    Some(native_write_refusal(conflict, route))
}

/// Whether the server would accept a replacement of `route`'s code from this credential, where the code
/// that failed had hash `code_sha` and ran on `lent` authority or not (ADR-0214). Every doubt answers no, but
/// the character rule for new code (ADR-0234) is not asked: it says nothing about who may see the failure.
/// Reads the store, so it runs on a blocking thread.
pub(crate) fn may_replace_code(
    state: &AppState,
    principal: &Principal,
    delegation: &Option<crate::delegation::Delegation>,
    route: &str,
    code_sha: &str,
    lent: bool,
) -> bool {
    may_replace_code_in(state, principal, delegation, route, code_sha, lent, &mut Default::default())
}

/// [`may_replace_code`] for one of several failures read together: `refreshed` holds the routes whose
/// definitions this read has already re-read, with whether that worked, so each is re-read at most once.
pub(crate) fn may_replace_code_in(
    state: &AppState,
    principal: &Principal,
    delegation: &Option<crate::delegation::Delegation>,
    route: &str,
    code_sha: &str,
    lent: bool,
    refreshed: &mut std::collections::HashMap<String, bool>,
) -> bool {
    // A longer route does not cross from a worker, so it is withheld in-process too.
    if route.is_empty() || route.len() > crate::failure::ROUTE_MAX_BYTES || code_sha.is_empty() {
        return false;
    }
    // What a `PUT :verb/code` from this credential meets before it reaches the verb, and the lent rule's
    // refusal of a delegate: none of it reads the store.
    let delegated = delegation.is_some();
    if (lent && delegated)
        || crate::sub_tokens::deny_unscoped(principal, route).is_some()
        || crate::delegation::deny_change(delegation, &Method::PUT, route).is_some()
        || state.is_anonymous_under_auth(principal)
        || state.exec.native_write_conflict(route, NativeWrite::Define).is_some()
        || root_scope_gate(state, principal, delegated, route).is_some()
    {
        return false;
    }
    // Replaced code may have another writer.
    let same_code = || {
        matches!(
            state.store.deployment(route),
            Ok(Some(record)) if record.source_sha256.as_deref().unwrap_or(&record.sha256) == code_sha
        )
    };
    let spans = state.coordinator.spans_nodes();
    // Read before the refresh, so a deleted or replaced verb costs none.
    if spans && !same_code() {
        return false;
    }
    let mut refresh =
        || *refreshed.entry(route.to_string()).or_insert_with(|| state.exec.refresh_definitions(route).is_ok());
    // A node that never loaded the verb reads it from the store, as a write there would.
    let unloaded = spans && state.exec.verb_registration_at(route).is_none();
    if unloaded && !refresh() {
        return false;
    }
    let admitted = || {
        let Some(policy) = state.exec.verb_policy(route) else { return false };
        // Lent authority read what its owner may read, which a `write` grant does not give (ADR-0196).
        if lent && !crate::policy::Subject::Owner.matches(principal, &policy.owner) {
            return false;
        }
        state.exec.verb_info(route).is_some()
            && code_write_refusal(state, &policy, principal, route, "replace its code").is_none()
            && binding_gate_admits(state.object_binding, state.exec.as_ref(), principal, route)
    };
    if !admitted() {
        return false;
    }
    // After the policy test: a verb replaced before that test may have admitted its new writer.
    if !spans {
        return same_code();
    }
    // Another node may have narrowed the policy or replaced the code; only an admitted caller costs these reads.
    refresh() && admitted() && same_code()
}

/// The verb-property management plane (Milestone F-1): code (GET/PUT/DELETE),
/// policy (GET/PUT), meta and access (GET); `HEAD` rides each `GET`. Each access is governed by the verb's policy.
#[allow(clippy::too_many_arguments)]
pub(crate) fn property_op(
    state: &Arc<AppState>,
    route: &str,
    prop: &str,
    method: &Method,
    principal: &Principal,
    deleg: &Option<crate::delegation::Delegation>,
    headers: &HeaderMap,
    body: Bytes,
    planned: Option<crate::wasm_exec::PreparedReplace>,
) -> Response {
    // ADR-0100 D4 (facade.rs's doc comments on `verb_property_span`/
    // `verb_rollback_span`): `restact.verb.property` wraps every non-rollback
    // property access (reads and writes alike); the `("rollback", POST)` arm
    // gets its own `restact.verb.rollback` span instead, matching the tree
    // D4 diagrams.
    let span = if prop == "rollback" && *method == Method::POST {
        crate::telemetry::facade::verb_rollback_span()
    } else {
        crate::telemetry::facade::verb_property_span()
    };
    let _entered = span.enter();
    let lifecycle_op = crate::telemetry::facade::property_lifecycle_op(prop, method);
    // Any validation this request runs (code replace, rollback, a policy write that re-validates
    // the source) is charged to the caller when it ends, whatever the outcome (restact#541).
    let _debit = ValidationDebit::begin(&state.exec, principal.label());
    // ADR-0100 review B1: resolve the route's registered PATTERN — never
    // `route` itself, which is the caller's CONCRETE path (`server/dispatch.rs`'s
    // `handle_act` builds it as `format!("{obj}:{verb}")` from the raw URL) —
    // before the op runs. A DELETE :code that succeeds makes a post-op
    // `verb_info` lookup return `None`, so the resolution must happen here,
    // ahead of `property_op_inner`, not after it. An op on an undeployed
    // route (404) resolves to nothing and gets the fixed `UNRESOLVED_ROUTE`
    // sentinel — never the caller's raw text.
    let route_pattern = lifecycle_op.map(|_| {
        state
            .exec
            .verb_info(route)
            .map(|i| i.route)
            .unwrap_or_else(|| crate::telemetry::facade::UNRESOLVED_ROUTE.to_string())
    });
    let mut resp = property_op_inner(state, route, prop, method, principal, deleg, headers, body, planned);
    // After the verb-key and anchor locks are released: the advisory reads several objects.
    let advised = match prop {
        "policy" => resp.status() == StatusCode::NO_CONTENT,
        "code" => resp.status() == StatusCode::CREATED,
        _ => false,
    };
    if advised && *method == Method::PUT && state.accessor_dispatch {
        let adv = state.exec.accessor_read_advisory(route, principal, !state.auth_configured());
        insert_accessor_advisory(&mut resp, adv);
    }
    if let Some(op) = lifecycle_op {
        crate::telemetry::facade::record_lifecycle(
            op,
            resp.status().is_success(),
            crate::telemetry::facade::caller_kind_for(principal, deleg.as_ref()),
            route_pattern.as_deref().unwrap_or(crate::telemetry::facade::UNRESOLVED_ROUTE),
        );
    }
    resp
}

/// ADR-0108 D11: every verb-MUTATING property write runs inside the verb's
/// critical section; reads take no lock. The key is the request's OWN route,
/// never the defining route: every write lands on the request's exact key (at a path
/// where the verb is only inherited, a code write creates the saver's own definition
/// there and no other write stores anything), which is the key a `POST /act/modules` to
/// that path locks, so only the exact key serializes the two. A write there only
/// READS the inherited definition, so it needs no lock on it.
#[allow(clippy::too_many_arguments)]
fn property_op_inner(
    state: &Arc<AppState>,
    route: &str,
    prop: &str,
    method: &Method,
    principal: &Principal,
    deleg: &Option<crate::delegation::Delegation>,
    headers: &HeaderMap,
    body: Bytes,
    planned: Option<crate::wasm_exec::PreparedReplace>,
) -> Response {
    let mutates = matches!(
        (prop, method),
        ("code", &Method::PUT)
            | ("code", &Method::DELETE)
            | ("policy", &Method::PUT)
            | ("props", &Method::PUT)
            | ("rollback", &Method::POST)
    );
    if !mutates {
        return property_op_locked(state, route, prop, method, principal, deleg, headers, body, None, false);
    }
    // A props write and a verb removal hold no wasm permit: each shares the reset gate from before its first read to
    // its end (ADR-0047). Without a share a reset is waiting or running, and the write is refused where it would
    // store, so the refusals before that point answer as always.
    let shares = matches!((prop, method), ("props", &Method::PUT) | ("code", &Method::DELETE));
    let share = shares.then(|| state.reset_gate.try_share()).flatten();
    let reset_waits = shares && share.is_none();
    // Under a coupled object-binding mode the write first takes the lock of the object
    // the verb is anchored at (the one a DELETE of that object holds while it removes
    // the definitions anchored there), then the verb key: the same order as a deploy,
    // so the two cannot deadlock. The verb is resolved inside both, so a write that loses
    // to the DELETE finds the verb gone and is answered as for an absent one. (On a
    // multi-node host a peer's deletion of the exact key during the wait is a 503
    // instead, see `run` below.)
    let anchor = crate::registry::concrete_ancestor(route).filter(|_| state.object_binding.is_coupled());
    // Multi-node: the exact key, when stored, is the most specific definition (nothing else is
    // consulted); otherwise every definition that could resolve is re-read from the store. The
    // refresh may wait on the reconcile mutex, so it runs before every cluster lock (restact#1167).
    let mut exact_stored = false;
    if state.coordinator.spans_nodes() {
        let unavailable = |e: std::io::Error| {
            tracing::error!(target: crate::telemetry::facade::TARGET_MGMT, "verb write: the defining route could not be re-read from the store: {e}");
            invoke_error_to_problem(route, crate::wasm_exec::refresh_failure(&e))
        };
        match state.store.deployment(&crate::registry::canonical_route(route)) {
            Err(e) => return unavailable(e),
            Ok(Some(_)) => exact_stored = true,
            Ok(None) => {
                if let Err(e) = state.exec.refresh_definitions(route) {
                    return unavailable(e);
                }
            }
        }
    }
    // The compile of a code replacement runs here, before any lock but AFTER the refresh above (its
    // write gate reads the refreshed registry): it depends only on the uploaded bytes and the
    // registration, and must not hold the object lock (or a pooled connection). The locked half
    // uses it only if the registration is unchanged.
    let hint = commit_hint(state, route, prop, method, principal, deleg.is_some(), headers, &body, planned);
    // A definition a peer creates or changes during the lock wait is not seen (single-node parity;
    // only the exact key's deletion is, by the check below).
    let run = || {
        // A peer deleted the exact key while this write waited for the lock. The fallback definition
        // (an ancestor or wildcard) was not re-read under the lock, so deciding on it could use a stale
        // copy: fail closed with a 503 rather than answer as for an absent verb.
        if exact_stored && state.exec.verb_registration_at(route).is_none() {
            // A write the reset refuses re-read nothing above, so a missing entry says nothing about a delete.
            if reset_waits {
                return crate::admin::reset_refusal(route);
            }
            return unavailable_problem("the verb was deleted while the write waited, and the definition that now applies could not be refreshed; retry".to_string(), Retry::Invited, route);
        }
        property_op_locked(state, route, prop, method, principal, deleg, headers, body.clone(), hint, reset_waits)
    };
    // A props declaration is checked against every verb whose pattern overlaps its own, and overlapping
    // patterns have as many segments, so declarations serialize on `props:<segment count>`, on every
    // backend (ADR-0220; one `with_locks` call, never nested). A code delete takes it too, so two removals
    // cannot each count on the other's verb to keep a closed rule.
    let props_key = matches!((prop, method), ("props", &Method::PUT) | ("code", &Method::DELETE)).then(|| {
        let k = canonical_verb_key(route);
        let object = crate::wasm_exec::split_route(&k).0;
        format!("props:{}", crate::registry::split_segments(object).len())
    });
    let held: Vec<&str> = anchor.as_deref().into_iter().chain(props_key.as_deref()).collect();
    // Lost code is repaired by the stored record's owner, or by the operator's root delete (ADR-0155 D4).
    let may_repair = |rec: &crate::store::DeploymentRecord| {
        let repairs = matches!((prop, method), ("code", &Method::PUT | &Method::DELETE) | ("rollback", &Method::POST));
        (repairs && Subject::Owner.matches(principal, &rec.owner))
            || is_operator_root_delete(state, route, prop, method, principal, deleg.is_some())
    };
    // A write the reset refuses re-reads nothing: that re-read takes no reconcile lock, so it could load a verb
    // into the registry the reset has cleared (ADR-0047).
    let refresh = (!reset_waits).then_some((&*state.exec, &may_repair as crate::executors::MayRepair<'_>));
    match verb_section(&*state.coordinator, refresh, &held, route, run) {
        Ok(mut r) => match r.extensions_mut().remove::<Refusal>() {
            Some(Refusal(refused)) => {
                let detail = props_refusal_detail(state, principal, &refused);
                problem(StatusCode::CONFLICT, "conflict", detail, route)
            }
            None => r,
        },
        Err(e) => invoke_error_to_problem(route, e),
    }
}

/// A refused `props` write, carried out of the locked section to be described.
#[derive(Clone)]
struct Refusal(Arc<Vec<RefusedName>>);

/// The executor's [`CodeTarget`], refusing what it cannot decide: resolving past a record that did not load
/// would authorize overwriting it.
#[allow(clippy::result_large_err)]
fn code_write_target(state: &AppState, route: &str) -> Result<CodeTarget, Response> {
    match state.exec.code_target(route) {
        Ok(Some(target)) => Ok(target),
        Ok(None) => Err(unavailable_problem(
            "the verb stored at this path and the one loaded for it differ; retry".to_string(),
            Retry::Invited,
            route,
        )),
        Err(e) => {
            tracing::error!(target: crate::telemetry::facade::TARGET_MGMT, "verb write: the stored record could not be read: {e}");
            Err(invoke_error_to_problem(route, crate::wasm_exec::refresh_failure(&e)))
        }
    }
}

/// The source language a `PUT :verb/code` body is in; `None` for a component (ADR-0010).
fn code_source_media(headers: &HeaderMap) -> Option<String> {
    content_media(headers).filter(|media| media != "application/wasm")
}

/// The base media type of a request's `Content-Type`; `None` when absent or blank.
fn content_media(headers: &HeaderMap) -> Option<String> {
    let media = crate::http_util::media_base(header_str(headers, CONTENT_TYPE)?);
    (!media.is_empty()).then_some(media)
}

/// What an override takes from its caller.
fn override_write(
    state: &AppState,
    principal: &Principal,
    media: Option<&str>,
    via: Option<store::DelegatedWrite>,
) -> crate::wasm_exec::OverrideWrite {
    crate::wasm_exec::OverrideWrite {
        owner: principal.label().to_string(),
        media_type: media.map(str::to_string),
        ceiling: WriteRules::from_state(state).ceiling(),
        deployed_by: (!principal.is_anonymous()).then(|| principal.label().to_string()),
        via,
    }
}

/// What an override asks of the inherited verb: `read` on it, and nothing about it that the saver's own
/// definition could not be given.
#[allow(clippy::result_large_err)]
fn override_refusal(
    state: &AppState,
    route: &str,
    from: &crate::wasm_exec::InheritedDefinition,
    principal: &Principal,
) -> Option<Response> {
    if let Some(r) = deny(state, from.policy(), policy::Action::Read, principal, route) {
        return Some(r);
    }
    let why = from.special_authority()?;
    Some(problem(
        StatusCode::CONFLICT,
        "conflict",
        format!("the verb inherited at '{route}' {why}, which saving code cannot give a new definition; create it with POST /act/modules"),
        route,
    ))
}

/// `If-None-Match` cannot make a `PUT :verb/code` create-only, so it is refused, not ignored.
fn create_only_refusal(headers: &HeaderMap, route: &str) -> Option<Response> {
    headers.contains_key(IF_NONE_MATCH).then(|| {
        problem(
            StatusCode::BAD_REQUEST,
            "invalid-input",
            "PUT :verb/code takes no If-None-Match; to create only, use POST /act/modules with If-None-Match: *"
                .to_string(),
            route,
        )
    })
}

/// `PUT :verb/code` where the verb is only inherited: the saver's own definition, behind a create's
/// checks. `from` is the one definition checked and copied.
#[allow(clippy::too_many_arguments)]
fn save_override(
    state: &Arc<AppState>,
    route: &str,
    from: &crate::wasm_exec::InheritedDefinition,
    principal: &Principal,
    headers: &HeaderMap,
    body: &Bytes,
    via: Option<store::DelegatedWrite>,
    hint: Option<crate::wasm_exec::PreparedReplace>,
) -> Response {
    if let Some(r) = override_refusal(state, route, from, principal) {
        return r;
    }
    if let Some(r) = create_only_refusal(headers, route) {
        return r;
    }
    if let Some(r) = module_size_refusal(body.len(), route) {
        return r;
    }
    if let Some(r) = verb_cap_refusal(state, route, principal.label()) {
        return r;
    }
    if let Some(hit) = state.exec.quota_exceeded(principal.label()) {
        return invoke_error_to_problem(route, InvokeError::Quota(hit));
    }
    // Compared with the inherited code, which is what a `GET` of this address returns.
    match parse_if_match(headers) {
        Err(()) => return bad_if_match(route),
        Ok(None) => {}
        Ok(Some(im)) => match current_code_etag(&*state.exec, route) {
            Ok(cur) if if_match_admits(im, cur.as_deref()) => {}
            Ok(_) => return precondition_failed(route),
            Err(e) => return read_fault_problem(crate::wasm_exec::STORE_FAULT_DETAIL, &e, route),
        },
    }
    let media = code_source_media(headers);
    let copy = override_write(state, principal, media.as_deref(), via);
    let saved = {
        let _load_key = crate::wasm_exec::LoadKeyScope::enter(crate::wasm_exec::load_key_of(principal));
        state.exec.commit_override(from, &copy, body, hint)
    };
    let saved = match saved {
        Ok(saved) => saved,
        Err(e) => return deploy_refusal(e, route, "persist the module", None),
    };
    let etag = format!("\"{}\"", saved.info.sha256);
    let created = CreatedVerb {
        verb: route,
        kind: saved.kind,
        info: saved.info,
        grants: saved.grants,
        http: saved.http,
        warnings: untrusted_author_warning(state, route).into_iter().collect(),
        stated_grants: Default::default(),
        overriding: true,
        llm_offered: WriteRules::from_state(state).llm_offered(),
        runs_as_owner: false,
        produces: saved.produces.as_deref(),
        language: media.as_deref(),
        source_len: body.len(),
        stated_fuel: None,
        effective_fuel: saved.fuel,
        // Read under the verb's lock, so it is the tag of the definition this write stored.
        deployment_tag: state.exec.verb_info(route).as_ref().and_then(deployment_tag),
    };
    // `property_op` adds the accessor advisory, once the locks are released.
    let mut resp = created_response(state.accessor_dispatch, created, None);
    if let Ok(v) = HeaderValue::from_str(&etag) {
        resp.headers_mut().insert(axum::http::header::ETAG, v);
    }
    resp
}

/// The hint the locked half runs with. A write planned under the scheduler carries its own; one that carries
/// nothing keeps the pre-lock preparation for source code. When a child compiles, the commit never compiles a
/// component itself, so a write with no carried result answers the race instead (ADR-0164 D4).
#[allow(clippy::too_many_arguments)]
fn commit_hint(
    state: &Arc<AppState>,
    route: &str,
    prop: &str,
    method: &Method,
    principal: &Principal,
    delegated: bool,
    headers: &HeaderMap,
    body: &Bytes,
    planned: Option<crate::wasm_exec::PreparedReplace>,
) -> Option<crate::wasm_exec::PreparedReplace> {
    if state.exec.deploy_compiler().is_none() {
        return replace_hint(state, route, prop, method, principal, delegated, headers, body);
    }
    if !is_validating_write(prop, method) {
        return None;
    }
    // A rollback the plan found no component for names a source entry or a sha outside the history: the
    // locked half answers that itself (a source target validates there, anything else is the 409).
    if prop == "rollback" && planned.is_none() {
        return Some(crate::wasm_exec::PreparedReplace::unplanned());
    }
    planned
        .or_else(|| replace_hint(state, route, prop, method, principal, delegated, headers, body))
        .or_else(|| Some(crate::wasm_exec::PreparedReplace::no_plan()))
}

/// The three verb-property writes that validate their code: a code replace, a rollback and a policy write.
pub(crate) fn is_validating_write(prop: &str, method: &Method) -> bool {
    matches!((prop, method), ("code", &Method::PUT) | ("policy", &Method::PUT) | ("rollback", &Method::POST))
}

/// ADR-0164 D4: the plan and the compile of a code replace, rollback or policy write on a Wasm verb, before any
/// wasm permit and any lock. One blocking hop runs the multi-node refresh, the cheap gates in `replace_hint`'s
/// order and the cache lookup; then the compile queues under the caller's key like a deploy's. `None`: the
/// write is not compiled here (a host that compiles in-process, or code that is source).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn plan_property_write(
    state: &Arc<AppState>,
    route: &str,
    prop: &str,
    method: &Method,
    principal: &Principal,
    deleg: &Option<crate::delegation::Delegation>,
    headers: &HeaderMap,
    body: &Bytes,
    deadline: Option<crate::compile_cache::sched::RequestDeadline>,
    charge: &crate::compile_cache::ChargeHandle,
) -> Option<crate::wasm_exec::PreparedReplace> {
    use crate::compile_cache::Resolved;
    use crate::wasm_exec::PreparedReplace;
    let dc = state.exec.deploy_compiler()?;
    if !is_validating_write(prop, method) {
        return None;
    }
    let put_code = prop == "code";
    if put_code && code_source_media(headers).is_some() {
        return None;
    }
    let free = {
        let (st, route, prop, principal, headers, body) =
            (state.clone(), route.to_string(), prop.to_string(), principal.clone(), headers.clone(), body.clone());
        let delegated = deleg.is_some();
        move || plan_gates(&st, &route, &prop, &principal, delegated, &headers, &body)
    };
    let bytes = if put_code { body.clone() } else { Bytes::new() };
    let left = deadline.map(|d| d.0);
    let (resolved, digest) = dc.resolve_digest(principal.label(), bytes, left, charge, free).await;
    let sha = digest.map(|d| d.iter().map(|b| format!("{b:02x}")).collect::<String>()).unwrap_or_default();
    let carried = |outcome| Some(PreparedReplace::compiled(sha.clone(), outcome));
    match resolved {
        Resolved::Component(c) => carried(Ok(*c)),
        Resolved::Failed(f) => carried(Err(match f.class.deploy_status() {
            503 => DeployError::Busy(crate::compile_cache::sched::BUSY_DETAIL.to_string()),
            504 => DeployError::CompileTimeout("the compile did not finish before the request deadline".to_string()),
            _ => crate::wasm_exec::deploy_error_of(f),
        })),
        Resolved::Turned(a) => carried(Err(match a.kind {
            crate::compile_cache::sched::AdmissionKind::QueueFull => DeployError::QueueFull(a.detail),
            _ => DeployError::Busy(crate::compile_cache::sched::BUSY_DETAIL.to_string()),
        })),
        Resolved::Gone => Some(PreparedReplace::recheck(sha.clone())),
        Resolved::Skip | Resolved::Free(_) => Some(PreparedReplace::no_plan()),
        Resolved::Source => None,
    }
}

/// The plan hop's gates: `replace_hint`'s, in its order, then what a write of this kind adds. A refusal here
/// yields no plan, so nothing compiles for a caller the locked half would refuse.
#[allow(clippy::too_many_arguments)]
fn plan_gates(
    state: &Arc<AppState>,
    route: &str,
    prop: &str,
    principal: &Principal,
    delegated: bool,
    headers: &HeaderMap,
    body: &Bytes,
) -> crate::compile_cache::Free {
    use crate::compile_cache::{Free, StoredDigest};
    // Multi-node: the exact key, when stored and loaded, is the most specific definition; otherwise every
    // definition that could resolve is re-read. The refresh may wait on the reconcile mutex, so it runs before
    // any lock; a failure is the locked half's to answer.
    if state.coordinator.spans_nodes() {
        match state.store.deployment(&crate::registry::canonical_route(route)) {
            Err(_) => return Free::Skip,
            Ok(Some(_)) if state.exec.verb_registration_at(route).is_some() => {}
            Ok(_) => {
                if state.exec.refresh_definitions(route).is_err() {
                    return Free::Skip;
                }
            }
        }
    }
    let put_code = prop == "code";
    let policy_write = prop == "policy";
    if non_canonical_object_path(route)
        || ((put_code || policy_write) && crate::write_rules::check_route_len(state.max_route_bytes, route).is_err())
        || (put_code && hidden_route(route))
        || (principal.is_anonymous() && state.auth_configured())
        || (put_code && body.len() > MAX_MODULE_BYTES)
        || parse_if_match(headers).is_err()
        || (!policy_write && root_scope_gate(state, principal, delegated, route).is_some())
        || state
            .exec
            .native_write_conflict(route, if policy_write { NativeWrite::Policy } else { NativeWrite::Define })
            .is_some()
        || state.exec.quota_exceeded(principal.label()).is_some()
    {
        return Free::Skip;
    }
    if put_code {
        return match code_write_gate(state, route, principal, headers) {
            Some(_) => Free::Go,
            None => Free::Skip,
        };
    }
    let Some(policy) = state.exec.verb_policy(route) else { return Free::Skip };
    let action = if policy_write { policy::Action::Manage } else { policy::Action::Write };
    if deny(state, &policy, action, principal, route).is_some() {
        return Free::Skip;
    }
    let reader = |d: StoredDigest| -> crate::compile_cache::StoredReader {
        let exec = state.exec.clone();
        Box::new(move || exec.read_stored_blob(&d))
    };
    if policy_write {
        if state.exec.verb_registration_at(route).is_none() || parse_policy_body(body, &policy).is_err() {
            return Free::Skip;
        }
        return match state.exec.plan_policy_digest(route) {
            Some(d) => Free::Stored(d, reader(d)),
            None => Free::Source,
        };
    }
    let Ok(target) = parse_rollback_body(body) else { return Free::Skip };
    match state.exec.plan_rollback_digest(
        route,
        &target.sha256,
        target.source_sha256.as_deref(),
        target.source_media_type.as_deref(),
    ) {
        Ok(Some(d)) => Free::Stored(d, reader(d)),
        Ok(None) => Free::Source,
        // A store fault is the locked half's to answer; guessing "no entry" here would plan nothing.
        Err(_) => Free::Skip,
    }
}

/// The lock-free half of a code replacement (`PUT :verb/code`, `POST :verb/rollback`): compile
/// the new code before the caller's locks are taken. Computed only for a request that clears the
/// cheap gates (size, root scope, write authority or an override's own, quota), so a refused one cannot
/// make the host compile; the locked half runs every gate again and uses the result only if the verb's
/// registration still matches.
#[allow(clippy::too_many_arguments)]
fn replace_hint(
    state: &Arc<AppState>,
    route: &str,
    prop: &str,
    method: &Method,
    principal: &Principal,
    delegated: bool,
    headers: &HeaderMap,
    body: &Bytes,
) -> Option<crate::wasm_exec::PreparedReplace> {
    let put_code = matches!((prop, method), ("code", &Method::PUT));
    if !put_code && !matches!((prop, method), ("rollback", &Method::POST)) {
        return None;
    }
    if non_canonical_object_path(route)
        || (put_code && crate::write_rules::check_route_len(state.max_route_bytes, route).is_err())
        || (put_code && hidden_route(route))
        || (principal.is_anonymous() && state.auth_configured())
        || (put_code && body.len() > MAX_MODULE_BYTES)
        || parse_if_match(headers).is_err()
        || root_scope_gate(state, principal, delegated, route).is_some()
        || state.exec.native_write_conflict(route, NativeWrite::Define).is_some()
        || state.exec.quota_exceeded(principal.label()).is_some()
    {
        return None;
    }
    if put_code {
        let media = code_source_media(headers);
        return match code_write_gate(state, route, principal, headers)? {
            CodeTarget::Override(from) => {
                state.exec.prepare_override(&from, &override_write(state, principal, media.as_deref(), None), body)
            }
            _ => state.exec.prepare_replace(route, body, media.as_deref()),
        };
    }
    let policy = state.exec.verb_policy(route)?;
    if deny(state, &policy, policy::Action::Write, principal, route).is_some() {
        return None;
    }
    let target = parse_rollback_body(body).ok()?;
    state.exec.prepare_rollback(
        route,
        &target.sha256,
        target.source_sha256.as_deref(),
        target.source_media_type.as_deref(),
    )
}

/// The case a `PUT :verb/code` is in, for a caller who clears that case's gates; `None` compiles nothing.
fn code_write_gate(state: &AppState, route: &str, principal: &Principal, headers: &HeaderMap) -> Option<CodeTarget> {
    let kind = code_write_target(state, route).ok()?;
    let admitted = !headers.contains_key(IF_NONE_MATCH)
        && match &kind {
            CodeTarget::Edit => state
                .exec
                .verb_policy(route)
                .is_some_and(|p| deny(state, &p, policy::Action::Write, principal, route).is_none()),
            CodeTarget::Override(from) => override_refusal(state, route, from, principal).is_none(),
            CodeTarget::Nothing => false,
        };
    admitted.then_some(kind)
}

/// RESTACT_QUOTA_VERBS on the verb-property plane, for the one write there that creates a record: an override
/// by `PUT :verb/code`, counted against `owner`, its caller. Refused `429 quota` at the cap.
/// Whether the write creates is decided from the STORED record, never the registry; a failing count
/// answers the store-error response.
fn verb_cap_refusal(state: &Arc<AppState>, route: &str, owner: &str) -> Option<Response> {
    match state.exec.verb_creation_gate(route, owner) {
        Ok(()) => None,
        Err(crate::quota::VerbCapRefusal::AtCap) => {
            Some(invoke_error_to_problem(route, InvokeError::Quota(crate::quota::QuotaHit::verbs())))
        }
        Err(crate::quota::VerbCapRefusal::Store(d)) => {
            Some(store_error_problem("count the owner's verbs", &d, Retry::Invited, route))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn property_op_locked(
    state: &Arc<AppState>,
    route: &str,
    prop: &str,
    method: &Method,
    principal: &Principal,
    deleg: &Option<crate::delegation::Delegation>,
    headers: &HeaderMap,
    body: Bytes,
    hint: Option<crate::wasm_exec::PreparedReplace>,
    reset_waits: bool,
) -> Response {
    // restact#279 review C1: a non-canonical object path is refused for everyone,
    // before any lookup, so no spelling can alias another's registration.
    if let Err(r) = check_canonical_route(route) {
        return r.into_response();
    }
    // New code only: a stored verb on such a route keeps its policy, props, rollback and delete (ADR-0234).
    if matches!((prop, method), ("code", &Method::PUT)) {
        if let Err(r) = check_new_code_route(route) {
            return r.into_upload_response();
        }
    }
    // PUT :code may create a registration at the concrete route; a policy write re-stores one.
    if matches!((prop, method), ("code", &Method::PUT) | ("policy", &Method::PUT)) {
        if let Err(r) = crate::write_rules::check_route_len(state.max_route_bytes, route) {
            return r.into_response();
        }
    }
    // Creating or REPLACING code at the root (`PUT :verb/code`, a rollback) is a
    // root deploy: operator-only on an auth host. Decided before the existence
    // lookup so a not-yet-deployed root verb is refused, not 404. DELETE and
    // policy writes are not code introduction and stay as they were.
    if matches!((prop, method), ("code", &Method::PUT) | ("rollback", &Method::POST)) {
        if let Some(GateDecision::Reject { status, code, detail }) =
            root_scope_gate(state, principal, deleg.is_some(), route)
        {
            return problem(status, code, detail, route);
        }
    }
    // Declaring data properties at root scope reshapes every object's reads and writes, so
    // it is refused the same way, before the existence lookup.
    if matches!((prop, method), ("props", &Method::PUT)) {
        if let Some(GateDecision::Reject { status, code, detail }) =
            root_props_decision(state, principal, deleg.is_some(), route)
        {
            return problem(status, code, detail, route);
        }
    }
    // The verb must exist; its policy governs property access.
    // Taken before the first look-up: a verb one of them does not find is not said to be absent during a reset or
    // a rebuild. The writes that look again hold a permit or a share a reset waits for.
    let note = crate::invoke::lookup_note(state);
    let absent = |detail: &str| {
        crate::invoke::miss_response(state, note, route)
            .unwrap_or_else(|| problem(StatusCode::NOT_FOUND, "not-found", detail.into(), route))
    };
    let code_write = match (prop, method) {
        ("code", &Method::PUT) => match code_write_target(state, route) {
            Ok(kind) => Some(kind),
            Err(r) => return r,
        },
        _ => None,
    };
    let found = {
        match &code_write {
            Some(CodeTarget::Override(from)) => Some(from.policy().clone()),
            Some(CodeTarget::Nothing) => None,
            _ => state.exec.verb_policy(route),
        }
    };
    let policy = match found {
        Some(p) => p,
        None => {
            let detail = if code_write.is_some() {
                format!("no verb is defined or inherited at '{route}'; create one with POST /act/modules")
            } else {
                format!("no verb deployed at '{route}'")
            };
            return absent(&detail);
        }
    };
    // A props write that only opens closed declarations is admitted where removing the verb is.
    let opening = || opening_write(state, route, principal, deleg.is_some(), headers, &body);
    // What a gate that refuses the write answers instead.
    let gated = |refused: Response| match opening() {
        Opening::Admitted => None,
        Opening::Stale => Some(precondition_failed(route)),
        Opening::Refused => Some(refused),
    };
    // A verb-MUTATING property write (PUT :code/:policy/:props, DELETE :code)
    // defines, replaces, or removes a verb on the specific object in the path — so
    // in a coupled object-binding mode it must clear the same object-ownership gate
    // as a fresh deploy (ADR-0030), in addition to the verb's own write policy
    // below. Without this, `PUT :verb/code` could create or modify a verb on
    // an object the caller doesn't own, bypassing the deploy gate. Only the real
    // mutating (prop, method) pairs are gated — reads and non-existent method/prop
    // combos fall through to their read/404/405 path with no side effect (SEC-5).
    // A missing object is refused, never created.
    // `rollback` (ADR-0089 D4) rebinds a verb's code exactly like `PUT :verb/code`
    // does — through `deploy`/`deploy_source`, `registry.insert`, and
    // `notify_registry_change` — so it MUST join this list (D4's own text: "an
    // unregistered verb-mutating (prop, method) pair silently skips that gate,
    // which is the known footgun and gets its own test" — see
    // `object_binding_gate_ancestor_ownership_exemption_is_scoped_to_rollback` and
    // `rollback_object_binding_ownership_exempt_for_write_grantee`, which pin what
    // membership still buys rollback). `history` (GET) is a read
    // and deliberately excluded, exactly like `code`/`policy`/`meta` GET above it.
    //
    // ADR-0089 D4: rollback stays in this list — it still
    // clears the wildcard-rooted (SEC-1) refusal and the missing-ancestor
    // existence check below — but is EXEMPT from the gate's ancestor-OWNERSHIP
    // branch specifically, since it can only rebind code to a hash triple already
    // recorded in this route's own history, named by an unforgeable expected-echo:
    // it can never introduce code the caller isn't already write-granted for. See
    // `object_binding_gate`'s own doc comment for the full rationale.
    let is_verb_mutation = matches!(
        (prop, method),
        ("code", &Method::PUT)
            | ("code", &Method::DELETE)
            | ("policy", &Method::PUT)
            | ("props", &Method::PUT)
            | ("rollback", &Method::POST)
    );
    // `DELETE …/code` applies the gate in its own arm, with the verb's `manage` check (`removal_refusal`).
    if is_verb_mutation && !matches!((prop, method), ("code", &Method::DELETE)) {
        if let Some(r) = gate_refusal(state, principal, route, prop != "rollback") {
            let refused = if matches!((prop, method), ("props", &Method::PUT)) { gated(r) } else { Some(r) };
            if let Some(r) = refused {
                return r;
            }
        }
    }
    let read_verb = format!("{route}/{prop}"); // for restact_verb context
                                               // ADR-0089: the deployer of record for a code-mutating call on this plane
                                               // (`code` PUT, `policy` PUT, `rollback` POST) is the authenticated caller —
                                               // absent for anonymous (never fabricated). Computed once; `deploy`/
                                               // `deploy_source` discard it on a call that doesn't change the effective
                                               // hash triple (see `DeploymentRecord::apply_history`).
    let deployed_by = if principal.is_anonymous() { None } else { Some(principal.label().to_string()) };
    // ADR-0109 D6 c: the delegation this write is made under, if any.
    let via = delegated_write(deleg, principal);

    match (prop, method) {
        ("code", &Method::GET) => {
            if let Some(r) = deny(state, &policy, policy::Action::Read, principal, route) {
                return r;
            }
            // Content negotiation (ADR-0010): a source-language verb returns its
            // SOURCE by default (and for `text/javascript` / `*/*`); an explicit
            // `Accept: application/wasm` returns the executable (the shared
            // runner). A wasm verb only has the wasm representation.
            let wants_wasm = header_str(headers, ACCEPT).unwrap_or("*/*").contains("application/wasm");
            // A script verb has two representations and `Accept` picks one, so every answer varies on it.
            let negotiated = is_script_verb(&*state.exec, route);
            let varying = |mut r: Response| {
                if negotiated {
                    r.headers_mut().append(axum::http::header::VARY, HeaderValue::from_static("Accept"));
                }
                r
            };
            let found =
                if wants_wasm { component_code(&*state.exec, route) } else { default_code(&*state.exec, route) };
            let (bytes, sha, ctype) = match found {
                Ok(Some(found)) => found,
                Ok(None) => {
                    let what = if negotiated && !wants_wasm { "no source stored" } else { "no code stored" };
                    return varying(absent(what));
                }
                Err(e) => return read_fault_problem(crate::wasm_exec::STORE_FAULT_DETAIL, &e, route),
            };
            let etag = format!("\"{sha}\"");
            // Conditional GET (F-2): If-None-Match → 304.
            if let Some(inm) = header_str(headers, IF_NONE_MATCH) {
                if inm == "*" || inm.split(',').any(|t| t.trim() == etag) {
                    return varying(etag_response(StatusCode::NOT_MODIFIED, &etag, &ctype, Vec::new()));
                }
            }
            let mut resp = varying(etag_response(StatusCode::OK, &etag, &ctype, bytes));
            // Stored source is caller-supplied bytes served from the host origin: same hardening as verb output.
            crate::http_util::harden_verb_output_headers(resp.headers_mut(), &ctype);
            // MIN-10: when the code is INHERITED (resolved from an ancestor, not
            // defined on this exact route), identify the defining object with
            // `Content-Location` (draft §verb-properties: GET of an inherited
            // definition SHOULD name the defining object).
            if let Some(def) = state.exec.resolve_defining_route(route) {
                if def != route {
                    if let Ok(hv) = HeaderValue::from_str(&format!("/act/{def}/code")) {
                        resp.headers_mut().insert(axum::http::header::CONTENT_LOCATION, hv);
                    }
                }
            }
            resp
        }
        ("code", &Method::PUT) => {
            if let Some(CodeTarget::Override(from)) = &code_write {
                return save_override(state, route, from, principal, headers, &body, via, hint);
            }
            if let Some(r) = code_write_refusal(state, &policy, principal, route, "replace its code") {
                return r;
            }
            if let Some(r) = create_only_refusal(headers, route) {
                return r;
            }
            if let Some(r) = module_size_refusal(body.len(), route) {
                return r;
            }
            // Content negotiation (ADR-0010): `application/wasm` (or no type) is a
            // component, replaced directly; any other media type is SOURCE for a
            // host runtime (ADR-0024) — `replace_source`, which 415s if the
            // language is unregistered.
            let media = code_source_media(headers);
            // The over-quota refusal comes before the `If-Match` answer: a replacement the
            // caller is already charged for must not be answerable as a free 412 probe.
            if let Some(hit) = state.exec.quota_exceeded(principal.label()) {
                return invoke_error_to_problem(route, InvokeError::Quota(hit));
            }
            // Optimistic concurrency: If-Match compares the tag `GET …/code` serves
            // for the stored code, whatever kind is being uploaded over it.
            if let Some(im) = match parse_if_match(headers) {
                Ok(v) => v,
                Err(()) => return bad_if_match(route),
            } {
                let cur = match current_code_etag(&*state.exec, route) {
                    Ok(cur) => cur,
                    Err(e) => return read_fault_problem(crate::wasm_exec::STORE_FAULT_DETAIL, &e, route),
                };
                if !if_match_admits(im, cur.as_deref()) {
                    return problem(
                        // MOD-E1: pair the 412 with `precondition-failed` (consistent
                        // with the data plane), not `conflict` — which maps to 409 and
                        // mispaired the code with the status.
                        StatusCode::PRECONDITION_FAILED,
                        "precondition-failed",
                        "If-Match precondition failed".into(),
                        route,
                    );
                }
            }
            // Meter the code-replace path against the uploader's quota, like the POST
            // upload (security-F1 / MOD-D1): BOTH a wasm replace (`replace_code`
            // re-compiles the component + writes a new content-addressed blob) and a
            // source replace (`replace_source` re-validates/re-parses) do unbounded
            // work, so refuse an over-quota tenant before the work; the request's validation is debited when it ends —
            // otherwise repeated `PUT :verb/code` is an unmetered denial-of-wallet /
            // disk-exhaustion channel parallel to `POST /act/modules`.
            // The in-flight wasm permit for this validation is held by the caller
            // (`server/dispatch.rs`, taken before the verb lock like POST /act/modules).
            let put_result = {
                let _load_key = crate::wasm_exec::LoadKeyScope::enter(crate::wasm_exec::load_key_of(principal));
                match media.as_deref() {
                    None => state.exec.replace_code(route, &body, deployed_by.clone(), via.clone(), hint),
                    Some(media) => {
                        state.exec.replace_source(route, &body, media, deployed_by.clone(), via.clone(), hint)
                    }
                }
            };
            match put_result {
                Some(Ok(info)) => {
                    let etag = format!("\"{}\"", info.sha256);
                    etag_response(StatusCode::NO_CONTENT, &etag, "application/wasm", Vec::new())
                }
                Some(Err(e)) => deploy_refusal(e, route, "persist the module", None),
                None => problem(
                    StatusCode::NOT_FOUND,
                    "not-found",
                    "verb does not exist; create it via POST /act/modules".into(),
                    route,
                ),
            }
        }
        ("code", &Method::DELETE) => {
            // ADR-0060 D3: deletion is registration-lifecycle, not content —
            // leaving it under `write` would leave the delete-then-recreate
            // seizure open (a grantee deletes, then re-`POST`s as a fresh key and
            // becomes the new owner), making D1 pointless against a patient
            // attacker. Owner-only (`manage`).
            if let Some(r) = removal_refusal(state, route, principal, deleg.is_some(), &policy) {
                return r;
            }
            if let Some(im) = match parse_if_match(headers) {
                Ok(v) => v,
                Err(()) => return bad_if_match(route),
            } {
                match current_code_etag(&*state.exec, route) {
                    Ok(current) if if_match_admits(im, current.as_deref()) => {}
                    Ok(_) => return precondition_failed(route),
                    Err(e) => return read_fault_problem(crate::wasm_exec::STORE_FAULT_DETAIL, &e, route),
                }
            }
            if reset_waits {
                return crate::admin::reset_refusal(route);
            }
            match state.exec.remove(route) {
                Some(Ok(())) => empty_response(StatusCode::NO_CONTENT),
                Some(Err(DeployError::Conflict(m))) => problem(StatusCode::CONFLICT, "conflict", m, route),
                Some(Err(DeployError::Unavailable(m, retry))) => unavailable_problem(m, retry, route),
                Some(Err(DeployError::Io(e, retry))) => store_error_problem("remove the verb", &e, retry, route),
                Some(Err(e)) => store_error_problem("remove the verb", &e.to_string(), Retry::Withheld, route),
                None => problem(StatusCode::NOT_FOUND, "not-found", "verb not found".into(), route),
            }
        }
        ("policy", &Method::GET) => {
            if let Some(r) = deny(state, &policy, policy::Action::Read, principal, route) {
                return r;
            }
            let v = policy_json(&policy, &state.exec.invoker_via(route));
            let etag = json_facet_etag(&v);
            etag_response(StatusCode::OK, &etag, "application/json", serde_json::to_vec(&v).unwrap_or_default())
        }
        ("policy", &Method::PUT) => {
            // ADR-0060 D3: policy replacement is `manage` (owner-only) — aligns
            // the host with its own registry (the `policy` property row already
            // reads `read, manage`) and closes the owner-reassignment /
            // owner-lockout hole a `write`-grantee would otherwise have via the
            // body's `owner` field (`parse_policy_body` below, which since ADR-0111 D1
            // refuses any owner change outright).
            if let Some(r) = deny(state, &policy, policy::Action::Manage, principal, route) {
                return r;
            }
            // Only saving code or a deployment creates a definition: a copy made here would carry the owner's
            // authority to another path (ADR-0215 D9).
            if state.exec.verb_registration_at(route).is_none() {
                // Read only here, to tell a record that did not load from none.
                if let Err(r) = code_write_target(state, route) {
                    return r;
                }
                let detail = format!("no verb is defined at '{route}'; define it there first, with PUT …/code or POST /act/modules, then set its policy");
                return problem(StatusCode::NOT_FOUND, "not-found", detail, route);
            }
            if let Some(im) = match parse_if_match(headers) {
                Ok(v) => v,
                Err(()) => return bad_if_match(route),
            } {
                let current = policy_json(&policy, &state.exec.invoker_via(route));
                if !if_match_admits(im, Some(&json_facet_etag(&current))) {
                    return precondition_failed(route);
                }
            }
            let (np, via_list) = match parse_policy_body(&body, &policy) {
                Ok(p) => p,
                Err(PolicyBodyError::Invalid(m)) => return problem(StatusCode::BAD_REQUEST, "invalid-input", m, route),
                // ADR-0111 D1: ownership is fixed; nothing in the body applies.
                Err(PolicyBodyError::OwnerChange) => {
                    return problem(
                        StatusCode::FORBIDDEN,
                        "forbidden",
                        format!("the owner of '{route}' cannot be changed (ownership is fixed)"),
                        route,
                    )
                }
            };
            // A policy write re-validates the stored code or source, so it is metered like a
            // deploy: refused before that work when the tenant is over quota (restact#541).
            if let Some(hit) = state.exec.quota_exceeded(principal.label()) {
                return invoke_error_to_problem(route, InvokeError::Quota(hit));
            }
            // The re-validation warms under the caller's key, like a deploy's.
            let policy_result = {
                let _load_key = crate::wasm_exec::LoadKeyScope::enter(crate::wasm_exec::load_key_of(principal));
                state.exec.set_policy_hinted(route, np.clone(), via_list, deployed_by.clone(), via.clone(), hint)
            };
            match policy_result {
                Some(Ok(())) => {
                    // Read back, so the tag equals the next GET's.
                    let stored = state.exec.verb_policy(route).unwrap_or(np);
                    no_content_with_etag(&json_facet_etag(&policy_json(&stored, &state.exec.invoker_via(route))))
                }
                Some(Err(e)) => deploy_refusal(e, route, "update the policy", None),
                None => problem(StatusCode::NOT_FOUND, "not-found", "verb not found".into(), route),
            }
        }
        ("meta", &Method::GET) => {
            if let Some(r) = deny(state, &policy, policy::Action::Read, principal, route) {
                return r;
            }
            match state.exec.verb_info(route) {
                // One body for every reader allowed to read it (ADR-0206).
                Some(info) => json_response(StatusCode::OK, verb_meta_json(&info, deployment_tag(&info))),
                None => absent("verb not found"),
            }
        }
        ("access", &Method::GET) => match state.exec.verb_info(route) {
            Some(info) => verb_access(state, &info, principal, deleg, route),
            None => absent("verb not found"),
        },
        // Declared data properties (ADR-0020). GET returns the declarations; PUT
        // replaces them with a { "dataProperties": [...] } object (a bare array is refused).
        ("props", &Method::GET) => {
            let refused = deny(state, &policy, policy::Action::Read, principal, route);
            // Who may remove the verb also reads what an opening write repeats.
            let remover = refused.is_some() && reads_to_remove(state, route, principal, deleg);
            if let Some(r) = refused.filter(|_| !remover) {
                return r;
            }
            // From the record where the opening write compares its tag with the record.
            let props = if remover { stored_props(state, route) } else { state.exec.verb_props(route) };
            match props {
                Some(props) => {
                    let v = props_json(&props);
                    let etag = json_facet_etag(&v);
                    etag_response(StatusCode::OK, &etag, "application/json", serde_json::to_vec(&v).unwrap_or_default())
                }
                None => absent("verb not found"),
            }
        }
        ("props", &Method::PUT) => {
            if let Some(r) = deny(state, &policy, policy::Action::Write, principal, route).and_then(gated) {
                return r;
            }
            let current = || state.exec.verb_props(route);
            if let Some(im) = match parse_if_match(headers) {
                Ok(v) => v,
                Err(()) => return bad_if_match(route),
            } {
                let cur = current().map(|p| json_facet_etag(&props_json(&p)));
                if !cur.as_deref().is_some_and(|c| if_match_admits(im, Some(c))) {
                    // No declarations to compare with may be no verb to compare with.
                    let missed = cur.is_none().then(|| crate::invoke::miss_response(state, note, route)).flatten();
                    return missed.unwrap_or_else(|| precondition_failed(route));
                }
            }
            let props = match parse_props_body(&body) {
                Ok(p) => p,
                Err(m) => return problem(StatusCode::BAD_REQUEST, "invalid-input", m, route),
            };
            if reset_waits {
                return crate::admin::reset_refusal(route);
            }
            match state.exec.set_properties(route, props, deployed_by.clone(), via.clone()) {
                Some(Ok(PropsWrite::Saved(overlaps))) => {
                    // The new validator is read back from the store, so it equals the
                    // next GET's even if the host normalizes the declarations.
                    let tag = current().map(|p| json_facet_etag(&props_json(&p))).unwrap_or_default();
                    let mut resp = no_content_with_etag(&tag);
                    if !overlaps.is_empty() {
                        log_property_overlap(route, &overlaps);
                        insert_warning_members(&mut resp, std::iter::once("property-overlap"));
                    }
                    resp
                }
                Some(Ok(PropsWrite::Refused(refused))) => {
                    // Described by `property_op_inner` once the locks are released: it reads policies.
                    let mut resp = StatusCode::CONFLICT.into_response();
                    resp.extensions_mut().insert(Refusal(Arc::new(refused)));
                    resp
                }
                Some(Ok(PropsWrite::Closed(detail))) => problem(StatusCode::CONFLICT, "conflict", detail, route),
                Some(Err(DeployError::Unavailable(m, retry))) => unavailable_problem(m, retry, route),
                Some(Err(DeployError::Io(e, retry))) => store_error_problem("update the properties", &e, retry, route),
                // Any other refusal is of the stored record itself, which a retry does not change.
                Some(Err(e)) => store_error_problem("update the properties", &e.to_string(), Retry::Withheld, route),
                None => problem(StatusCode::NOT_FOUND, "not-found", "verb not found".into(), route),
            }
        }
        // Deployment history (ADR-0089 D3): the current hash triple + owner +
        // attribution stamps + the bounded newest-first ring of superseded
        // deployments. Never blob bytes. Gated on `write` (401/403 split) —
        // history exposes principal subjects and code-evolution metadata
        // (deployment-plane facts): anyone entitled to replace the code may
        // see its lineage, execute-only principals may not.
        ("history", &Method::GET) => {
            if let Some(r) = deny(state, &policy, policy::Action::Write, principal, route) {
                return r;
            }
            match state.exec.try_verb_history(route) {
                Ok(Some(rec)) => match listed_property_overlaps(state, principal, &rec) {
                    Ok((overlaps, truncated)) => {
                        let mut body = deployment_history_json(&rec);
                        if !overlaps.is_empty() {
                            body["propertyOverlaps"] = overlaps.into();
                        }
                        if truncated {
                            body["propertyOverlapsTruncated"] = true.into();
                        }
                        json_response(StatusCode::OK, body)
                    }
                    Err(e) => {
                        read_fault_problem("the verb declarations could not be read from the store; retry", &e, route)
                    }
                },
                Ok(None) => absent("verb not found"),
                Err(e) => read_fault_problem("the verb's record could not be read from the store; retry", &e, route),
            }
        }
        // Rollback (ADR-0089 D4/D5): rebind code to a prior ring entry named by
        // an expected-echo of its full hash triple. `write`-gated, with the
        // SAME runs-as-owner / invoker-grant refusal `PUT :verb/code` enforces
        // (D5 mirrors ADR-0060 D1+D2 in full) — never changes owner or policy,
        // accepts no policy-shaping parameters, rebinds code and nothing else.
        ("rollback", &Method::POST) => {
            if let Some(r) = code_write_refusal(state, &policy, principal, route, "roll back its code") {
                return rollback_refusal(state, principal, route, r);
            }
            // ADR-0108 D9: `If-Match` is the CURRENT head's code validator (the version
            // this rollback supersedes), independent of the body's expected echo.
            if let Some(im) = match parse_if_match(headers) {
                Ok(v) => v,
                Err(()) => return bad_if_match(route),
            } {
                match current_code_etag(&*state.exec, route) {
                    Ok(current) if if_match_admits(im, current.as_deref()) => {}
                    Ok(_) => return precondition_failed(route),
                    Err(e) => return read_fault_problem(crate::wasm_exec::STORE_FAULT_DETAIL, &e, route),
                }
            }
            let target = match parse_rollback_body(&body) {
                Ok(t) => t,
                Err(m) => return problem(StatusCode::BAD_REQUEST, "invalid-input", m, route),
            };
            // Meter like any deploy (MOD-D1 / ADR-0089 D4): a rollback re-runs
            // deploy()/deploy_source(), doing the same validation/compile work.
            if let Some(hit) = state.exec.quota_exceeded(principal.label()) {
                return invoke_error_to_problem(route, InvokeError::Quota(hit));
            }
            let rollback_result = {
                let _load_key = crate::wasm_exec::LoadKeyScope::enter(crate::wasm_exec::load_key_of(principal));
                state.exec.rollback(
                    route,
                    &target.sha256,
                    target.source_sha256.as_deref(),
                    target.source_media_type.as_deref(),
                    deployed_by.clone(),
                    via.clone(),
                    hint,
                )
            };
            match rollback_result {
                Some(Ok(info)) => {
                    let etag = format!("\"{}\"", info.sha256);
                    etag_response(StatusCode::NO_CONTENT, &etag, "application/wasm", Vec::new())
                }
                Some(Err(e)) => deploy_refusal(e, route, "roll back", None),
                None => problem(StatusCode::NOT_FOUND, "not-found", "verb not found".into(), route),
            }
        }
        ("code" | "policy" | "meta" | "access" | "props" | "history" | "rollback", _) => problem(
            StatusCode::METHOD_NOT_ALLOWED,
            "method-not-allowed",
            format!("method not allowed on property '{prop}'"),
            &read_verb,
        ),
        _ => problem(
            StatusCode::NOT_FOUND,
            "not-found",
            format!("no such verb property '{prop}' (try code, policy, meta, access, props)"),
            &read_verb,
        ),
    }
}

/// M-1: every `DeployError::Io` (a durable-store write
/// refusal) becomes an HTTP 503 `unavailable`, but the network body must
/// never repeat the refusal's own text — `read_manifest_or_refuse`'s message
/// (`store.rs`) can carry an absolute data-dir path and an operator
/// remediation ("restore … from a backup"), both written for the operator
/// reading a log, not a caller reading a response body; and "refusing to
/// load" is also the wrong verb for a write. The full detail still reaches
/// the operator, as one `tracing::error!` line on `TARGET_MGMT` (this
/// module's own diagnostic target, not `TARGET_STORE` — `route` is the
/// DEPLOYER's own chosen route, the same "caller-chosen, not guest-authored
/// output" text `TARGET_MGMT`'s doc comment already carries elsewhere in this
/// file, rule 8), and the body stays generic, write-worded, and path-free.
/// `route`/`detail` are escaped the same way that sibling site is (raw
/// control bytes, ADR-0100 D10: escape every deployer-chosen value) before they reach the log
/// line. `context` is a short verb phrase ("update the policy", "remove the
/// verb", …) for that log line only — the caller-facing body is the SAME
/// fixed string on every call site, so no context text can leak into it by
/// accident.
pub(crate) fn store_error_problem(context: &str, detail: &str, retry: Retry, route: &str) -> Response {
    let route_esc = crate::egress::escape_field(route);
    let detail_esc = crate::egress::escape_for_audit(detail);
    tracing::error!(
        target: crate::telemetry::facade::TARGET_MGMT,
        "the durable store refused to {context} for '{route_esc}': {detail_esc}"
    );
    unavailable_problem("the durable store refused the write (see server log)".into(), retry, route)
}

/// Policy gate: None to proceed, or a ready 401/403 response, or a 503 where the policy could not be decided.
#[allow(clippy::result_large_err)]
fn deny(state: &AppState, policy: &Policy, action: policy::Action, p: &Principal, route: &str) -> Option<Response> {
    let readers_resolver = crate::executors::ExecutorReaders(state.exec.as_ref());
    refusal_of(policy.allows(action, p, &readers_resolver), p, route)
}

/// The answer to a caller `decision` does not admit; `None` when it does.
fn refusal_of(decision: policy::Decision, p: &Principal, route: &str) -> Option<Response> {
    match decision {
        policy::Decision::Admits => None,
        policy::Decision::Unknown => {
            Some(unavailable_problem(crate::wasm_exec::UNDECIDED_DETAIL.into(), Retry::Invited, route))
        }
        policy::Decision::Refuses if p.is_anonymous() => {
            Some(problem(StatusCode::UNAUTHORIZED, "unauthorized", "authentication required".into(), route))
        }
        policy::Decision::Refuses => {
            Some(problem(StatusCode::FORBIDDEN, "forbidden", format!("may not access '{route}'"), route))
        }
    }
}

/// Why `route`'s code is its owner's alone to change, or `None` when a `write` grantee may change it too
/// ([`crate::wasm_exec::owner_only_reasons`]).
fn owner_only_code(exec: &dyn crate::executors::Executor, route: &str) -> Option<&'static str> {
    let info = exec.verb_info(route);
    let info = info.as_ref();
    crate::wasm_exec::owner_only_reasons(
        route_is_lifecycle_hook(route),
        info.is_some_and(|i| i.runs_as_owner),
        info.is_some_and(|i| i.http.as_ref().is_some_and(|h| h.verify.is_some())),
        info.is_some_and(|i| i.invoker_grant),
    )
    .first()
    .copied()
}

/// Why `principal` may not replace or roll back `route`'s code: its `write` policy, then the owner-only rules.
/// `act` names the change in the refusal. [`may_replace_code`] answers from this too, so the two cannot drift.
#[allow(clippy::result_large_err)]
fn code_write_refusal(
    state: &AppState,
    policy: &Policy,
    principal: &Principal,
    route: &str,
    act: &str,
) -> Option<Response> {
    if let Some(r) = deny(state, policy, policy::Action::Write, principal, route) {
        return Some(r);
    }
    if crate::policy::Subject::Owner.matches(principal, &policy.owner) {
        return None;
    }
    let why = owner_only_code(state.exec.as_ref(), route)?;
    Some(problem(StatusCode::FORBIDDEN, "forbidden", format!("'{route}' {why}; only the owner may {act}"), route))
}

/// OPTIONS: report the methods supported at a verb or verb-property path.
pub(crate) fn options_for(state: &Arc<AppState>, route: &str, property: Option<&str>) -> Response {
    match property {
        Some(p) if verb_property_methods(p).is_none() => {
            problem(StatusCode::NOT_FOUND, "not-found", "no such verb property".into(), route)
        }
        _ => {
            let note = crate::invoke::lookup_note(state);
            match verb_allowed_methods(state, route, property) {
                Some(methods) => options_response(&methods),
                None => crate::invoke::miss_response(state, note, route).unwrap_or_else(|| {
                    problem(StatusCode::NOT_FOUND, "not-found", format!("no verb deployed at '{route}'"), route)
                }),
            }
        }
    }
}

/// The methods a verb-property path supports; `None` for an unknown property.
fn verb_property_methods(property: &str) -> Option<Vec<&'static str>> {
    Some(match property {
        // `HEAD` rides each `GET` (dispatch maps it before the handler), so it is listed wherever `GET` is (ADR-0206).
        "code" => vec!["GET", "HEAD", "PUT", "DELETE", "OPTIONS"],
        "policy" => vec!["GET", "HEAD", "PUT", "OPTIONS"],
        "meta" => vec!["GET", "HEAD", "OPTIONS"],
        "access" => vec!["GET", "HEAD", "OPTIONS"],
        // MOD-E4: `props` (declared data properties) is a GET/PUT property like the
        // others; OPTIONS must discover it rather than 404 while PUT/GET succeed.
        "props" => vec!["GET", "HEAD", "PUT", "OPTIONS"],
        // ADR-0089: `history` is read-only; `rollback` is POST-only (an action,
        // not a representation with GET/PUT/DELETE verbs).
        "history" => vec!["GET", "HEAD", "OPTIONS"],
        "rollback" => vec!["POST", "OPTIONS"],
        _ => return None,
    })
}

/// The single source of the methods a verb path (`property` `None`) or verb-property
/// path supports: `OPTIONS` reports it and every `405` there carries it as `Allow`
/// (RFC 9110 15.5.6). `None` when the property is unknown or the verb is not deployed.
pub(crate) fn verb_allowed_methods(
    state: &Arc<AppState>,
    route: &str,
    property: Option<&str>,
) -> Option<Vec<&'static str>> {
    match property {
        Some(p) => verb_property_methods(p),
        // A function serves `HEAD` wherever it serves `GET`, as the properties above do.
        None => state.exec.resolve_kind(route).map(|kind| match kind {
            VerbKind::Function => vec!["GET", "HEAD", "OPTIONS"],
            VerbKind::Action => vec!["POST", "OPTIONS"],
        }),
    }
}

/// Attach `Allow` to a `405` that lacks one, from [`verb_allowed_methods`], so the
/// header on the error is exactly what `OPTIONS` reports for the same path. A
/// method on a verb that is not deployed is a `404`, the answer `OPTIONS` gives
/// for it: there is no resource to list methods for.
pub(crate) fn with_allow_on_405(
    state: &Arc<AppState>,
    route: &str,
    property: Option<&str>,
    mut resp: Response,
) -> Response {
    if resp.status() == StatusCode::METHOD_NOT_ALLOWED && !resp.headers().contains_key(axum::http::header::ALLOW) {
        let note = crate::invoke::lookup_note(state);
        match verb_allowed_methods(state, route, property) {
            Some(methods) => {
                if let Ok(hv) = axum::http::HeaderValue::from_str(&methods.join(", ")) {
                    resp.headers_mut().insert(axum::http::header::ALLOW, hv);
                }
            }
            None if property.is_none() => {
                return crate::invoke::miss_response(state, note, route)
                    .unwrap_or_else(|| problem(StatusCode::NOT_FOUND, "not-found", "verb not found".into(), route));
            }
            None => {}
        }
    }
    resp
}

/// Render one policy action's matcher list: a single matcher as a bare string
/// (the common case, backward-compatible with the pre-list wire form), a
/// multi-matcher list as an array. `render_subjects` drops any `Subject::Never`
/// (a corrupt-record-only sentinel with no re-PUT-able token).
fn render_action(list: &[Subject]) -> serde_json::Value {
    let tokens = render_subjects(list);
    match tokens.as_slice() {
        [one] => serde_json::Value::String(one.clone()),
        many => serde_json::Value::Array(many.iter().map(|t| t.clone().into()).collect()),
    }
}

/// Render a verb policy: each action is its OR-list of canonical matchers, and `invokerVia` (ADR-0084) when
/// it lists an account.
fn policy_json(p: &Policy, invoker_via: &[String]) -> serde_json::Value {
    let mut v = serde_json::json!({
        "owner": p.owner,
        "read": render_action(&p.read),
        "execute": render_action(&p.execute),
        "write": render_action(&p.write),
    });
    if !invoker_via.is_empty() {
        v["invokerVia"] = serde_json::json!(invoker_via);
    }
    v
}

/// Bounds on a matcher list: verb policy, property ACLs and object `$policy`. The body size is already capped;
/// these keep one list sane.
pub(crate) const MAX_MATCHERS_PER_ACTION: usize = 64;
pub(crate) const MAX_MATCHER_LEN: usize = 512;

/// Parse one action: a single matcher string OR an array of matcher strings, into
/// an OR-list. Fails CLOSED — an unrecognized matcher (`"Owner"`, `"private"`,
/// `claim:` without `=`) is a 400, and an empty list is rejected (it would deny
/// everyone, including the owner — almost certainly a mistake).
fn parse_action(v: &serde_json::Value, key: &str, default: &[Subject]) -> Result<Vec<Subject>, String> {
    let raw = match v.get(key) {
        None => return Ok(default.to_vec()), // absent → keep current
        Some(x) => x,
    };
    let tokens: Vec<String> = match raw {
        serde_json::Value::String(s) => vec![s.clone()],
        serde_json::Value::Array(a) => a
            .iter()
            .map(|x| x.as_str().map(String::from).ok_or_else(|| format!("'{key}' matchers must be strings")))
            .collect::<Result<_, _>>()?,
        _ => return Err(format!("'{key}' must be a matcher string or an array of matcher strings")),
    };
    if tokens.is_empty() {
        return Err(format!("'{key}' must list at least one matcher (an empty list denies everyone)"));
    }
    if tokens.len() > MAX_MATCHERS_PER_ACTION {
        return Err(format!("'{key}' has {} matchers; the limit is {MAX_MATCHERS_PER_ACTION}", tokens.len()));
    }
    if let Some(t) = tokens.iter().find(|t| t.len() > MAX_MATCHER_LEN) {
        return Err(format!("'{key}' matcher is {} bytes; the limit is {MAX_MATCHER_LEN}", t.len()));
    }
    tokens
        .iter()
        .map(|t| {
            if policy::is_creator_word(t) {
                return Err(format!("'{key}' does not take 'creator'; use 'owner'"));
            }
            match Subject::try_parse_verb(t) {
                // A per-instance `prop:` matcher needs a concrete object's
                // attribute map to resolve; verb policy has none (a verb may be
                // unbound or pattern-bound), so it is rejected here rather than
                // stored as an always-deny (ADR-0042).
                Some(Subject::Prop(_)) => Err(format!(
                    "'{t}' is not valid for '{key}': prop: matchers apply only to property ACLs and object $policy"
                )),
                Some(s) => Ok(s),
                None => Err(format!(
                    "invalid matcher '{t}' for '{key}' (expected public|owner|sub:|role:|group:|scope:|claim:k=v|readers:<path>)"
                )),
            }
        })
        .collect()
}

/// Why a verb-policy body was refused (ADR-0111 D1).
enum PolicyBodyError {
    /// `400` `invalid-input`.
    Invalid(String),
    /// `403` `forbidden`: the `owner` member names a different owner.
    OwnerChange,
}

/// Parse a verb-policy body; missing action keys keep the current values.
/// `owner` (ADR-0111 D1): absent keeps it, an exactly-equal string is a no-op,
/// a different string is `OwnerChange`, any other JSON type is invalid.
/// The second value is the `invokerVia` list the body sets, `None` when it has none.
fn parse_policy_body(body: &[u8], current: &Policy) -> Result<(Policy, Option<Vec<String>>), PolicyBodyError> {
    let v: serde_json::Value = crate::strict_json::from_slice(body)
        .map_err(|e| PolicyBodyError::Invalid(format!("invalid policy JSON: {e}")))?;
    // restact#221: an unknown top-level member is refused, never silently
    // dropped (a `deny` list or a typo would otherwise be stored as nothing).
    let Some(obj) = v.as_object() else {
        return Err(PolicyBodyError::Invalid("a policy body must be a JSON object".into()));
    };
    if let Some(k) = obj.keys().find(|k| !matches!(k.as_str(), "owner" | "read" | "execute" | "write" | "invokerVia")) {
        let esc: String = k.chars().flat_map(char::escape_default).take(64).collect();
        return Err(PolicyBodyError::Invalid(format!(
            "unknown policy member '{esc}'; the members are owner, read, execute, write and invokerVia"
        )));
    }
    match v.get("owner") {
        None => {}
        Some(serde_json::Value::String(o)) if *o == current.owner => {}
        Some(serde_json::Value::String(_)) => return Err(PolicyBodyError::OwnerChange),
        Some(_) => {
            return Err(PolicyBodyError::Invalid("'owner' must be a string".into()));
        }
    }
    let invoker_via = v
        .get("invokerVia")
        .map(parse_invoker_via_member)
        .transpose()
        .map_err(|e| PolicyBodyError::Invalid(e.into()))?;
    let policy = Policy {
        owner: current.owner.clone(),
        read: parse_action(&v, "read", &current.read).map_err(PolicyBodyError::Invalid)?,
        execute: parse_action(&v, "execute", &current.execute).map_err(PolicyBodyError::Invalid)?,
        write: parse_action(&v, "write", &current.write).map_err(PolicyBodyError::Invalid)?,
    };
    Ok((policy, invoker_via))
}

/// The `invokerVia` member: one matcher or an array of them.
fn parse_invoker_via_member(v: &serde_json::Value) -> Result<Vec<String>, &'static str> {
    let tokens = match v {
        serde_json::Value::String(s) => Some(vec![s.clone()]),
        serde_json::Value::Array(a) => a.iter().map(|x| x.as_str().map(str::to_string)).collect(),
        _ => None,
    };
    policy::parse_invoker_via(&tokens.ok_or(policy::INVOKER_VIA_ERROR)?)
}

/// Bounds on `PUT …/props` declarations (#1134, same style as #917): bytes per `name`, bytes per
/// `type`, and declarations per body.
const MAX_PROP_NAME_BYTES: usize = 256;
const MAX_PROP_TYPE_BYTES: usize = 256;
const MAX_DECLARED_PROPS: usize = 256;
/// #1204: a `default`'s size after normalization, measured as `store::value_size` (as toward `MAX_OBJECT_BYTES`).
const MAX_PROP_DEFAULT_BYTES: usize = 64 * 1024;
/// The largest `maxBytes` a declaration may name: a whole object's cap (ADR-0238).
const MAX_PROP_MAX_BYTES: u64 = 1024 * 1024;

/// Parse the body of a `PUT …/props`: a JSON object whose only member is `dataProperties`, the
/// array of declarations (the Objects draft's wire shape). A bare array is refused, not read.
pub(crate) fn parse_props_body(body: &[u8]) -> Result<Vec<store::PropertyDefRecord>, String> {
    let v: serde_json::Value = crate::strict_json::from_slice(body).map_err(|e| format!("invalid JSON: {e}"))?;
    // #1206: an unknown member is refused, never silently dropped (`scop`, an `acl` action `manage`).
    // Checked on the raw JSON; the record structs stay lenient so stored records still load.
    let esc = |k: &str| k.chars().flat_map(char::escape_default).take(64).collect::<String>();
    const SHAPE: &str = "the body is an object {\"dataProperties\": [declarations]}";
    let obj = v.as_object().ok_or_else(|| format!("invalid props body: {SHAPE}"))?;
    if let Some(k) = obj.keys().find(|k| *k != "dataProperties") {
        return Err(format!("unknown member '{}'; {SHAPE}", esc(k)));
    }
    let arr = match obj.get("dataProperties") {
        Some(a) if a.is_array() => a,
        Some(_) => return Err(format!("dataProperties must be an array of declarations; {SHAPE}")),
        None => return Err(format!("missing dataProperties; {SHAPE}")),
    };
    let cap = crate::strict_json::MAX_DECLARATION_PARSED_BYTES;
    if crate::strict_json::parsed_size(arr) > cap {
        return Err(format!(
            "dataProperties would take more than {cap} bytes (2 MiB) once parsed, the limit for one verb's declarations"
        ));
    }
    // The declarations with each `maxBytes` as the integer serde reads: `200.0` is `200`, and `null` is no number.
    let mut decls = arr.clone();
    for d in decls.as_array_mut().into_iter().flatten() {
        // serde also reads a record from an array, by position, which would skip the member checks below.
        let Some(d) = d.as_object_mut() else {
            return Err("a declaration in dataProperties must be an object, for example {\"name\": \"title\"}".into());
        };
        let name = d.get("name").and_then(|n| n.as_str()).unwrap_or("");
        let name = esc(&name[..name.floor_char_boundary(MAX_PROP_NAME_BYTES)]);
        if let Some(k) = d.keys().find(|k| {
            !matches!(k.as_str(), "name" | "scope" | "final" | "type" | "default" | "maxBytes" | "inherit" | "acl")
        }) {
            return Err(format!(
                "property '{name}': unknown member '{}'; the members are name, scope, final, type, default, maxBytes, inherit and acl",
                esc(k)
            ));
        }
        if let Some(v) = d.get_mut("maxBytes") {
            let n = v.as_f64().filter(|n| n.fract() == 0.0 && (1.0..=MAX_PROP_MAX_BYTES as f64).contains(n));
            let Some(n) = n else {
                return Err(format!("property '{name}': maxBytes must be an integer from 1 to {MAX_PROP_MAX_BYTES}"));
            };
            *v = serde_json::Value::from(n as u64);
        }
        if let Some(acl) = d.get("acl") {
            let Some(acl) = acl.as_object() else {
                return Err(format!("property '{name}': acl must be an object with the members read and write"));
            };
            if let Some(k) = acl.keys().find(|k| !matches!(k.as_str(), "read" | "write")) {
                return Err(format!(
                    "property '{name}': unknown acl member '{}'; the members are read and write",
                    esc(k)
                ));
            }
        }
    }
    let mut props: Vec<store::PropertyDefRecord> = serde_json::from_value(decls).map_err(|e| {
        // serde quotes a value of the wrong type whole (escaped).
        let e: String = e.to_string().chars().take(200).collect();
        format!("invalid data properties: {e}")
    })?;
    // #1134: bound what every discovery surface repeats; refuse, never truncate.
    if props.len() > MAX_DECLARED_PROPS {
        return Err(format!("props exceed {MAX_DECLARED_PROPS} declarations (got {})", props.len()));
    }
    for (p, raw) in props.iter().zip(arr.as_array().into_iter().flatten()) {
        if p.name.len() > MAX_PROP_NAME_BYTES {
            return Err(format!("property name exceeds {MAX_PROP_NAME_BYTES} bytes (got {})", p.name.len()));
        }
        if let Some(t) = p.ty.as_deref().filter(|t| t.len() > MAX_PROP_TYPE_BYTES) {
            return Err(format!("property type exceeds {MAX_PROP_TYPE_BYTES} bytes (got {})", t.len()));
        }
        // #1204: `scope` is exactly instance|shared (stored records are not migrated; loading is unchanged).
        if !matches!(p.scope.as_str(), "instance" | "shared") {
            let esc: String = p.scope.chars().flat_map(char::escape_default).take(64).collect();
            return Err(format!("property '{}': scope must be \"instance\" or \"shared\" (got '{esc}')", p.name));
        }
        for (key, list) in [("read", &p.acl.read), ("write", &p.acl.write)] {
            if list.len() > MAX_MATCHERS_PER_ACTION {
                return Err(format!(
                    "property '{}': acl.{key} has {} matchers; the limit is {MAX_MATCHERS_PER_ACTION}",
                    p.name,
                    list.len()
                ));
            }
            if let Some(m) = list.iter().find(|m| m.len() > MAX_MATCHER_LEN) {
                return Err(format!(
                    "property '{}': acl.{key} matcher is {} bytes; the limit is {MAX_MATCHER_LEN}",
                    p.name,
                    m.len()
                ));
            }
            // A list left out takes the default; one that is sent names at least one matcher.
            if list.is_empty() && raw.get("acl").and_then(|acl| acl.get(key)).is_some() {
                return Err(format!(
                    "property '{}': acl.{key} must list at least one matcher (leave it out for the default)",
                    p.name
                ));
            }
            for m in list {
                // ADR-0108 D7: `readers:` is verb-policy only.
                if m.trim().starts_with("readers:") {
                    return Err(format!(
                        "property '{}': readers: matchers apply only to verb policy, not property ACLs",
                        p.name
                    ));
                }
                if policy::is_creator_word(m) {
                    return Err(format!("property '{}': 'acl.{key}' does not take 'creator'; use 'owner'", p.name));
                }
                let known = Subject::try_parse(m);
                if known.as_ref().is_some_and(Subject::has_blank_name) {
                    return Err(format!(
                        "property '{}': matcher '{}' for 'acl.{key}' has an empty name",
                        p.name,
                        esc(m)
                    ));
                }
                if known.is_none() {
                    return Err(format!(
                        "property '{}': invalid matcher '{}' for 'acl.{key}' (expected public|owner|sub:|role:|group:|scope:|claim:k=v|prop:<name>)",
                        p.name,
                        esc(m)
                    ));
                }
            }
        }
    }
    // ADR-0136 D7: a `default` may be any JSON value but null, under the same number rule as a stored one.
    for p in &mut props {
        if let Some(d) = p.default.take() {
            let d = crate::canonical_json::normalize_value(d)
                .map_err(|e| format!("property '{}': default: {e}", p.name))?;
            let n = store::value_size(&d);
            if n > MAX_PROP_DEFAULT_BYTES {
                return Err(format!("property '{}': default exceeds {MAX_PROP_DEFAULT_BYTES} bytes (got {n})", p.name));
            }
            if let Some(max) = p.max_bytes.filter(|max| n > max.get() as usize) {
                return Err(format!("property '{}': default exceeds its maxBytes of {max} (got {n})", p.name));
            }
            p.default = Some(d);
        }
    }
    // `inherit` (ADR-0031) is value inheritance up the concrete-object ancestry; it
    // is meaningful only for `instance` scope. A `shared` property already has one
    // value on its definition object, so `inherit` on it is contradictory — reject
    // it deterministically rather than silently ignore.
    for p in &props {
        // `$`-prefixed names are reserved (ADR-0111 / restact#254 F5): a declared `final`
        // `$owner` would make the owner's own restatement of it a 409.
        if crate::wasm_exec::props::is_reserved_property(&p.name) {
            return Err(format!("property '{}' is reserved: names beginning '$' or '@' cannot be declared", p.name));
        }
        if p.inherit && p.scope == "shared" {
            return Err(format!(
                "property '{}' declares inherit on a shared scope; inherit applies only to instance scope",
                p.name
            ));
        }
    }
    Ok(props)
}

/// An expected-echo of a `DeploymentHistoryEntry`'s full hash triple (ADR-0089
/// D4) — the body of `POST :verb/rollback`.
struct RollbackTarget {
    sha256: String,
    source_sha256: Option<String>,
    source_media_type: Option<String>,
}

/// Parse the body of `POST :verb/rollback`: `{"sha256": "...", "sourceSha256"?:
/// "...", "sourceMediaType"?: "..."}`. `sha256` is required; the source fields
/// are optional but, per D4, must be supplied together for a source-language
/// rollback target — `rollback` itself does the actual triple match (a caller
/// that omits one of the pair simply gets a 409 stale-echo refusal, not a
/// silent partial match).
fn parse_rollback_body(body: &[u8]) -> Result<RollbackTarget, String> {
    let v: serde_json::Value =
        crate::strict_json::from_slice(body).map_err(|e| format!("invalid rollback JSON: {e}"))?;
    let sha256 = v
        .get("sha256")
        .and_then(|x| x.as_str())
        .ok_or_else(|| "rollback body must include \"sha256\" (the target's full hash triple)".to_string())?
        .to_string();
    let source_sha256 = v.get("sourceSha256").and_then(|x| x.as_str()).map(String::from);
    let source_media_type = v.get("sourceMediaType").and_then(|x| x.as_str()).map(String::from);
    Ok(RollbackTarget { sha256, source_sha256, source_media_type })
}

/// The `GET :verb/history` response body (ADR-0089 D3): the current hash
/// triple + `owner` + `deployedBy` + both timestamp stamps + the entries
/// array. Every `Option` field is honest-absent — the KEY is omitted, never
/// present as `null` (the house convention this plane already follows, e.g.
/// `verb_descriptor_json`'s `if let Some(produces) = … { desc["produces"]
/// = … }` — `serde_json::json!` on a bare `Option<T>` would instead render
/// `null`, which is why the optional fields below are inserted conditionally
/// rather than passed straight into the `json!` literal).
fn deployment_history_json(rec: &store::DeploymentRecord) -> serde_json::Value {
    let mut v = serde_json::json!({
        "route": rec.route,
        "kind": rec.kind,
        "sha256": rec.sha256,
        "owner": rec.owner,
        "history": rec.history.iter().map(history_entry_json).collect::<Vec<_>>(),
    });
    if let Some(src) = &rec.source_sha256 {
        v["sourceSha256"] = serde_json::Value::String(src.clone());
        v["sourceMediaType"] = serde_json::Value::String(rec.source_media_type.clone());
    }
    if let Some(by) = &rec.deployed_by {
        v["deployedBy"] = serde_json::Value::String(by.clone());
    }
    // ADR-0109 D9: the actor of the delegated credential that deployed the
    // current code, beside `deployedBy` (the subject). Never a grant id.
    if let Some(via) = &rec.delegation.prov.via {
        v["deployedVia"] = serde_json::Value::String(via.clone());
    }
    if let Some(t) = rec.first_deployed_at_unix {
        v["firstDeployedAtUnix"] = serde_json::Value::Number(t.into());
    }
    if let Some(t) = rec.code_deployed_at_unix {
        v["codeDeployedAtUnix"] = serde_json::Value::Number(t.into());
    }
    v
}

/// Whether this caller's own `GET` of a property of the verb at `route` would be admitted: only then is
/// the route named to them (ADR-0220). A delegation never narrows a `GET`.
fn may_read_verb(state: &AppState, principal: &Principal, policy: &Policy, route: &str) -> bool {
    crate::sub_tokens::deny_unscoped(principal, route)
        .or_else(|| deny(state, policy, policy::Action::Read, principal, route))
        .is_none()
}

/// `GET :verb/access` (ADR-0201 D8): what an invocation at `route` runs and what this caller may do with it. It
/// answers whoever may read `meta` or is listed the verb; anyone else gets `meta`'s refusal. The decisions record
/// no outcome (D6).
fn verb_access(
    state: &AppState,
    vi: &VerbInfo,
    principal: &Principal,
    deleg: &Option<crate::delegation::Delegation>,
    route: &str,
) -> Response {
    let exec_readers = crate::executors::ExecutorReaders(state.exec.as_ref());
    let readers_resolver = crate::discovery::RequestReaders::new(&exec_readers);
    let trusted = state.exec.trusted_authors();
    let author = vi.author_facts();
    let read = vi.policy.allows(policy::Action::Read, principal, &readers_resolver);
    let admitted = match read {
        policy::Decision::Refuses => {
            let advertised = state.exec.advertised_features();
            let advertised = advertised.as_deref();
            crate::discovery::listing(
                &vi.requires,
                &vi.policy,
                advertised,
                principal,
                &readers_resolver,
                trusted,
                &author,
            )
        }
        decided => decided,
    };
    if let Some(r) = refusal_of(admitted, principal, route) {
        return r;
    }
    // The checks an invocation of the root makes: the execute policy, the trusted authors (a signed delivery never
    // meets them) and, for an action, the read-only grant.
    let execute = match vi.policy.allows(policy::Action::Execute, principal, &readers_resolver) {
        policy::Decision::Unknown => {
            return unavailable_problem(crate::wasm_exec::UNDECIDED_DETAIL.into(), Retry::Invited, route)
        }
        decided => {
            decided.admits()
                && (author.verifies || crate::policy::trusted_author_admits(trusted, principal, &author))
                && !(vi.kind == VerbKind::Action
                    && crate::delegation::deny_change(deleg, &Method::POST, route).is_some())
        }
    };
    let mut resp = json_response(
        StatusCode::OK,
        serde_json::json!({
            "route": vi.route,
            "kind": vi.kind.as_str(),
            "runsAs": if vi.runs_as_owner { "owner" } else { "caller" },
            "invoker": vi.invoker_grant,
            "read": read.admits(),
            "execute": execute,
        }),
    );
    // The answer depends on the credential and its grant, which no entity tag covers.
    resp.headers_mut().insert(axum::http::header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/// The most entries `propertyOverlaps` holds.
const MAX_LISTED_OVERLAPS: usize = 256;

/// The `propertyOverlaps` member of `:verb/history`: the first [`MAX_LISTED_OVERLAPS`] entries by name,
/// kind and route, and whether any were left out. The entries whose route the caller is not told come
/// last in their name and kind, as one.
fn listed_property_overlaps(
    state: &AppState,
    principal: &Principal,
    rec: &store::DeploymentRecord,
) -> std::io::Result<(Vec<serde_json::Value>, bool)> {
    let mut readable = std::collections::HashMap::new();
    // Ordered, and cut back to the cap as it grows, so it never holds more than one entry past it.
    let mut first = std::collections::BTreeSet::new();
    let mut truncated = false;
    state.exec.visit_property_overlaps(rec, &mut |o| {
        let shown =
            *readable.entry(o.route.clone()).or_insert_with(|| may_read_verb(state, principal, &o.policy, &o.route));
        first.insert((o.name, o.kind, !shown, shown.then_some(o.route)));
        if first.len() > MAX_LISTED_OVERLAPS {
            first.pop_last();
            truncated = true;
        }
    })?;
    let entries = first.into_iter().map(|(name, kind, _, route)| {
        let mut v = serde_json::json!({ "name": name, "kind": kind.as_str() });
        if let Some(route) = route {
            v["route"] = (*route).into();
        }
        v
    });
    Ok((entries.collect(), truncated))
}

/// The most bytes of names and of routes a refused `props` write's `detail` lists before counting the rest.
const REFUSAL_NAMES_BYTES: usize = 4096;
const REFUSAL_ROUTES_BYTES: usize = 1024;

/// `items` joined by commas up to `budget` bytes, the rest counted. The first is always shown.
fn bounded_list(items: impl Iterator<Item = String>, budget: usize) -> String {
    let (mut out, mut more) = (String::new(), 0usize);
    for item in items {
        if more > 0 || (!out.is_empty() && out.len() + item.len() > budget) {
            more += 1;
            continue;
        }
        if !out.is_empty() {
            out.push_str(", ");
        }
        out.push_str(&item);
    }
    if more > 0 {
        out.push_str(&format!(" and {more} more"));
    }
    out
}

/// Why a `props` write was refused: every refused name, and the other verbs the caller may read.
fn props_refusal_detail(state: &AppState, principal: &Principal, refused: &[RefusedName]) -> String {
    let names = refused.iter().map(|r| {
        let shared = if r.shared { " (declared `shared`)" } else { "" };
        format!("'{}'{shared}", r.name)
    });
    let mut detail = format!(
        "nothing was stored: a rule of the owner of an object above, or another rule of the same name, already \
         covers {}",
        bounded_list(names, REFUSAL_NAMES_BYTES)
    );
    let others: std::collections::BTreeMap<&str, &Policy> =
        refused.iter().flat_map(|r| &r.covered_by).map(|o| (&*o.route, &*o.policy)).collect();
    let readable = others
        .into_iter()
        .filter(|(route, policy)| may_read_verb(state, principal, policy, route))
        .map(|(route, _)| route.to_string());
    let routes = bounded_list(readable, REFUSAL_ROUTES_BYTES);
    if !routes.is_empty() {
        detail.push_str(&format!("; declared by {routes}"));
    }
    detail
}

/// The most routes and names one overlap line lists before counting the rest.
const LOGGED_OVERLAP_ROUTES: usize = 8;
const LOGGED_OVERLAP_NAMES: usize = 16;

/// The operator's one line for a stored `props` write whose rules overlap other verbs'.
fn log_property_overlap(route: &str, overlaps: &[DeclarationOverlap]) {
    let first = |all: std::collections::BTreeSet<&str>, most: usize| {
        let more = all.len().saturating_sub(most);
        let mut line = all.into_iter().take(most).collect::<Vec<_>>().join(",");
        if more > 0 {
            line.push_str(&format!(",+{more}"));
        }
        line
    };
    let others = first(overlaps.iter().map(|o| &*o.route).collect(), LOGGED_OVERLAP_ROUTES);
    let names = first(overlaps.iter().map(|o| o.name.as_str()).collect(), LOGGED_OVERLAP_NAMES);
    let route_esc = crate::egress::escape_field(&crate::registry::canonical_route(route)).into_owned();
    let others_esc = crate::egress::escape_field(&others);
    let names_esc = crate::egress::escape_for_audit(&names);
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_MGMT,
        "property-overlap: route={route_esc} others={others_esc} properties={names_esc}"
    );
}

/// One `history[]` entry of the `GET :verb/history` response — see
/// `deployment_history_json`'s doc comment for the omit-vs-null convention.
fn history_entry_json(e: &store::DeploymentHistoryEntry) -> serde_json::Value {
    let mut v = serde_json::json!({
        "sha256": e.sha256,
        "kind": e.kind,
        "supersededAtUnix": e.superseded_at_unix,
    });
    if let Some(src) = &e.source_sha256 {
        v["sourceSha256"] = serde_json::Value::String(src.clone());
    }
    if let Some(mt) = &e.source_media_type {
        v["sourceMediaType"] = serde_json::Value::String(mt.clone());
    }
    if let Some(by) = &e.deployed_by {
        v["deployedBy"] = serde_json::Value::String(by.clone());
    }
    if let Some(via) = &e.delegation.via {
        v["deployedVia"] = serde_json::Value::String(via.clone());
    }
    if let Some(t) = e.code_deployed_at_unix {
        v["codeDeployedAtUnix"] = serde_json::Value::Number(t.into());
    }
    v
}

#[cfg(test)]
mod parse_props_tests {
    use super::{decode_schema_param, parse_props_body};

    const KEY: &str = "$serde_json::private::RawValue";

    /// The member name serde_json reserves is refused in a declared default and in a verb schema, both of which
    /// are stored in the deployment record and read back as a `Value`.
    #[test]
    fn the_raw_value_member_name_is_refused_in_a_default_and_in_a_schema() {
        let body = format!(r#"{{"dataProperties":[{{"name":"p","default":{{"q":{{"{KEY}":"x"}}}}}}]}}"#);
        let err = parse_props_body(body.as_bytes()).expect_err("a default holding the name");
        assert!(err.contains(KEY), "{err}");
        for name in ["input_schema", "output_schema"] {
            let schema = format!(r#"{{"type":"object","properties":{{"{KEY}":{{"type":"string"}}}}}}"#);
            let enc: String = schema
                .bytes()
                .map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") })
                .collect();
            let err = decode_schema_param(Some(&format!("{name}={enc}")), name).expect_err("a schema holding the name");
            assert!(err.contains(KEY), "{name}: {err}");
            let dup = r#"{"type":"object","properties":{"a":{"type":"string"},"a":{"type":"number"}}}"#;
            let enc: String = dup
                .bytes()
                .map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") })
                .collect();
            let err = decode_schema_param(Some(&format!("{name}={enc}")), name)
                .expect_err("a schema repeating a member name");
            assert!(err.contains("duplicate member name"), "{name}: {err}");
            let ok = r#"{"type":"object","properties":{"a":{"type":"string"}}}"#;
            let enc: String = ok
                .bytes()
                .map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") })
                .collect();
            assert!(decode_schema_param(Some(&format!("{name}={enc}")), name).expect("control").is_some(), "{name}");
        }
    }

    /// A schema number is reflected as the binary64 an I-JSON reader gets (restact#265): the host
    /// parses a long significand without a one-ULP drift.
    #[test]
    fn a_schema_number_is_parsed_exactly_to_binary64() {
        for (text, want) in [
            ("3.4028234663852886e38", 3.4028234663852886e38_f64),
            ("1e300", 1e300_f64),
            ("0.1", 0.1_f64),
            ("2.2250738585072011e-308", 2.225_073_858_507_201e-308_f64),
            ("9007199254740993", 9007199254740992.0_f64),
        ] {
            let raw: String = format!(r#"{{"maximum":{text}}}"#).bytes().map(|b| format!("%{b:02X}")).collect();
            let v = decode_schema_param(Some(&format!("input_schema={raw}")), "input_schema")
                .expect("accepted")
                .expect("declared");
            assert_eq!(v["maximum"].as_f64(), Some(want), "{text}");
        }
    }

    /// restact#254 F5: a `$`-prefixed name is reserved, never a declarable property. Declaring a
    /// `final` `$owner` would make the owner's own restatement of it a 409.
    #[test]
    fn a_dollar_prefixed_name_is_refused() {
        for body in [
            &br#"{"dataProperties":[{"name":"$owner"}]}"#[..],
            &br#"{"dataProperties":[{"name":"ok"},{"name":"$policy","final":true}]}"#[..],
            &br#"{"dataProperties":[{"name":"$x"}]}"#[..],
        ] {
            let err = parse_props_body(body).expect_err(&String::from_utf8_lossy(body));
            assert!(err.contains('$'), "name the offender: {err}");
        }
    }

    /// The body is a JSON object whose only member is `dataProperties`, an array of declarations;
    /// a bare array, any other member, a missing or non-array `dataProperties` is refused.
    #[test]
    fn only_the_object_form_is_accepted() {
        for body in [
            &br#"[{"name":"x"}]"#[..],
            &br#"[]"#[..],
            &br#"{}"#[..],
            &br#"{"dataProperties":[],"extra":1}"#[..],
            &br#"{"properties":[{"name":"x"}]}"#[..],
            &br#"{"dataProperties":{"name":"x"}}"#[..],
            &br#"{"dataProperties":null}"#[..],
            &br#"{"dataProperties":"x"}"#[..],
            &br#"null"#[..],
            &br#"{"dataProperties":[{"scope":"shared"}]}"#[..],
            &br#"{"dataProperties":[{}]}"#[..],
            &br#"{"dataProperties":[{"name":"ok"},"x"]}"#[..],
        ] {
            assert!(parse_props_body(body).is_err(), "{}", String::from_utf8_lossy(body));
        }
        assert_eq!(parse_props_body(br#"{"dataProperties":[]}"#).expect("empty list").len(), 0);
        assert_eq!(parse_props_body(br#"{"dataProperties":[{"name":"x"}]}"#).expect("one").len(), 1);
    }

    /// The record structs derive `Deserialize`, which also reads a struct from an array by position, so
    /// a declaration or `acl` that is not an object has to be refused on the raw JSON.
    #[test]
    fn an_array_in_place_of_an_object_is_refused() {
        for (body, named) in [
            (r#"{"dataProperties":[{"name":"p","acl":[["sub:alice"],["sub:alice"]]}]}"#, true),
            (r#"{"dataProperties":[{"name":"p","acl":[]}]}"#, true),
            (r#"{"dataProperties":[["q","instance",true]]}"#, false),
            (r#"{"dataProperties":[{"name":"ok"},["q"]]}"#, false),
        ] {
            let err = parse_props_body(body.as_bytes()).expect_err(body);
            assert!(err.contains("object"), "{body}: say an object is expected: {err}");
            if named {
                assert!(err.contains("property 'p'") && err.contains("acl"), "{body}: {err}");
            }
        }
    }

    #[test]
    fn a_scalar_in_place_of_an_object_is_refused_naming_the_shape() {
        for decl in [r#""x""#, "1", "true", "null"] {
            let body = format!(r#"{{"dataProperties":[{decl}]}}"#);
            let err = parse_props_body(body.as_bytes()).expect_err(&body);
            assert!(err.contains("object"), "{body}: say an object is expected: {err}");
        }
        for acl in [r#""public""#, "1", "true", "null"] {
            let body = format!(r#"{{"dataProperties":[{{"name":"p","acl":{acl}}}]}}"#);
            let err = parse_props_body(body.as_bytes()).expect_err(&body);
            assert!(err.contains("property 'p'") && err.contains("acl") && err.contains("object"), "{body}: {err}");
        }
    }

    /// serde quotes a value of the wrong type whole, so the detail is cut.
    #[test]
    fn a_value_of_the_wrong_type_is_not_echoed_whole() {
        for member in ["final", "inherit"] {
            let body = format!(r#"{{"dataProperties":[{{"name":"p","{member}":"\n{}"}}]}}"#, "x".repeat(100_000));
            let err = parse_props_body(body.as_bytes()).expect_err(member);
            assert!(err.starts_with("invalid data properties: ") && err.len() < 300, "[{member}] {} bytes", err.len());
            assert!(!err.contains(char::is_control), "[{member}] a control character is escaped");
        }
    }

    /// The name is the caller's text, so the refusal echoes it escaped and cut.
    #[test]
    fn a_non_object_acl_refusal_escapes_and_cuts_the_name() {
        let body = format!(r#"{{"dataProperties":[{{"name":"a\n\t{}","acl":[]}}]}}"#, "x".repeat(200));
        let err = parse_props_body(body.as_bytes()).expect_err("an array acl");
        assert!(err.contains(r"property 'a\n\t"), "{err}");
        assert!(!err.contains(char::is_control), "{err:?}");
        assert!(!err.contains(&"x".repeat(65)) && err.len() < 300, "the name is not cut: {} bytes", err.len());
    }

    #[test]
    fn the_object_forms_of_a_declaration_and_its_acl_parse() {
        let got = parse_props_body(
            br#"{"dataProperties":[{"name":"a"},{"name":"b","acl":{}},{"name":"c","acl":{"read":["sub:alice"]}},{"name":"d","final":true,"default":[1,[2]],"acl":{"write":["owner"]}}]}"#,
        )
        .expect("object forms");
        assert_eq!(got.len(), 4);
        for p in &got[..2] {
            assert!(p.acl.read.is_empty() && p.acl.write.is_empty(), "{}", p.name);
        }
        assert_eq!(got[2].acl.read, ["sub:alice"]);
        assert_eq!(got[3].acl.write, ["owner"]);
        assert_eq!(got[3].default, Some(serde_json::json!([1, [2]])));
    }

    fn props_with_acl(acl: serde_json::Value) -> Result<Vec<crate::store::PropertyDefRecord>, String> {
        let body = serde_json::json!({"dataProperties": [{"name": "p", "acl": acl}]});
        parse_props_body(body.to_string().as_bytes())
    }

    #[test]
    fn an_unknown_matcher_or_one_with_no_name_is_refused() {
        // (the matcher, how the refusal quotes it)
        let cases = [
            ("rol:admin", "rol:admin"),
            ("Owner", "Owner"),
            ("claim:x", "claim:x"),
            ("prop:$x", "prop:$x"),
            ("prop:", "prop:"),
            ("", ""),
            ("sub:", "sub:"),
            ("role:", "role:"),
            ("group:", "group:"),
            ("scope:", "scope:"),
            ("claim:=v", "claim:=v"),
            ("claim:   =v", "claim:"),
            ("sub:   ", "sub:"),
            ("role:  ", "role:"),
            ("group: ", "group:"),
            ("scope: ", "scope:"),
            ("rol\n:x", r"rol\n:x"),
        ];
        let mut failed = Vec::new();
        for key in ["read", "write"] {
            for (matcher, named) in cases {
                let mut acl = serde_json::Map::new();
                acl.insert(key.to_string(), serde_json::json!(["public", matcher]));
                let action = format!("acl.{key}");
                match props_with_acl(acl.into()) {
                    Ok(_) => failed.push(format!("{action} {matcher:?}: accepted")),
                    Err(e) => {
                        let ok = e.contains("'p'")
                            && e.contains(&action)
                            && e.contains(named)
                            && !e.contains(char::is_control);
                        if !ok {
                            failed.push(format!("{action} {matcher:?}: {e:?}"));
                        }
                    }
                }
            }
        }
        assert!(failed.is_empty(), "{} failed:\n{}", failed.len(), failed.join("\n"));
    }

    #[test]
    fn a_matcher_with_no_name_is_refused_for_that_reason() {
        for matcher in ["sub:", "role:  ", "group:", "scope:", "claim:=v"] {
            let err = props_with_acl(serde_json::json!({"read": [matcher]})).expect_err(matcher);
            assert!(err.contains("empty name"), "{matcher:?}: {err}");
        }
        let err = props_with_acl(serde_json::json!({"read": ["rol:"]})).expect_err("an unknown kind");
        assert!(err.contains("invalid matcher") && !err.contains("empty name"), "{err}");
    }

    #[test]
    fn an_empty_acl_list_is_refused() {
        for key in ["read", "write"] {
            let mut acl = serde_json::Map::new();
            acl.insert(key.to_string(), serde_json::json!([]));
            let err = props_with_acl(acl.into()).expect_err(key);
            assert!(err.contains("'p'") && err.contains(&format!("acl.{key}")), "{key}: {err}");
        }
    }

    #[test]
    fn every_known_matcher_form_is_accepted() {
        let known = ["public", "owner", "sub:a", "role:r", "group:g", "scope:s", "claim:k=v", "claim:k=", "prop:for"];
        let got = props_with_acl(serde_json::json!({"read": known, "write": known})).expect("known matchers");
        assert_eq!(got[0].acl.read, known);
        assert_eq!(got[0].acl.write, known);
    }

    #[test]
    fn ordinary_names_still_parse() {
        let got = parse_props_body(br#"{"dataProperties":[{"name":"count","scope":"shared"},{"name":"a$b"}]}"#)
            .expect("parse");
        assert_eq!(got.len(), 2);
    }
}

#[cfg(test)]
mod store_error_tests {
    use super::*;
    use crate::telemetry::test_capture::CaptureLayer;
    use crate::tests::http_tests::mk_state;
    use crate::wasm_exec::WasmtimeExecutor;
    use axum::http::HeaderMap;
    use std::fs;
    use tracing_subscriber::layer::SubscriberExt;

    fn tiny_component() -> Vec<u8> {
        crate::tests::link_at_deploy_tests::verb_component("")
    }

    fn deploy_opts() -> crate::wasm_exec::DeployOptions {
        crate::wasm_exec::DeployOptions {
            http: None,
            kind: crate::wasm_exec::VerbKind::Action,
            limits: crate::wasm_exec::Limits::default(),
            allowed_calls: std::collections::HashSet::new(),
            source_media_type: "application/wasm".to_string(),
            policy: Policy::default_for("anonymous"),
            grant_compose: false,
            grant_data: false,
            grant_event: false,
            grant_llm: false,
            produces: None,
            description: None,
            requires: Vec::new(),
            schemas: Default::default(),
            runs_as_owner: false,
            invoker_grant: false,
            paused: false,
            deployed_by: None,
            stamp: Default::default(),
        }
    }

    /// M-1, both halves in one test: (a) the HTTP body a
    /// refused `DELETE :verb/code` returns is generic, write-worded, and
    /// path-free (no absolute data-dir path, no "restore … from a backup"
    /// remediation text — the review's own executed-body example showed both
    /// leaking verbatim); (b) the FULL detail (path, serde error category,
    /// line/column) still reaches the operator, as one `tracing::error!`
    /// event on `TARGET_MGMT`/ERROR — so fixing (a) doesn't just delete the
    /// operator's only signal.
    #[tokio::test]
    async fn refused_undeploy_gives_a_generic_body_and_logs_the_full_detail() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn crate::store::Store> =
            Arc::new(crate::store::FsStore::open(dir.path()).expect("open FsStore"));
        let exec = WasmtimeExecutor::new(store).expect("executor");
        exec.deploy("thing:poke", &tiny_component(), deploy_opts()).expect("deploy");
        let state = mk_state(Arc::new(exec) as Arc<dyn crate::executors::Executor>, None, Default::default());

        let manifest_path = dir.path().join("deployments.json");
        fs::write(&manifest_path, "not json at all").expect("corrupt the manifest");

        let layer = CaptureLayer::new();
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));

        let resp = property_op(
            &state,
            "thing:poke",
            "code",
            &Method::DELETE,
            &Principal::anonymous(),
            &None,
            &HeaderMap::new(),
            Bytes::new(),
            None,
        );
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let detail = json["detail"].as_str().unwrap_or_default();
        assert_eq!(
            detail, "the durable store refused the write (see server log)",
            "the HTTP body must be the fixed generic message, never the tripwire's own text"
        );
        assert!(
            !detail.contains(&dir.path().display().to_string()),
            "the HTTP body must never contain the absolute data-dir path"
        );
        assert!(
            !detail.to_lowercase().contains("backup"),
            "the HTTP body must never contain the operator remediation text"
        );
        assert_eq!(json["restact_code"].as_str(), Some("unavailable"));

        let events = layer.events();
        let logged = events
            .iter()
            .find(|e| e.target == "restact.mgmt" && e.level == "ERROR")
            .unwrap_or_else(|| panic!("no restact.mgmt ERROR event captured: {events:?}"));
        let msg = logged.fields.get("message").cloned().unwrap_or_default();
        assert!(
            msg.contains(&dir.path().display().to_string()),
            "the operator-facing log line must still name the data-dir path: {msg}"
        );
        assert!(
            msg.to_lowercase().contains("backup"),
            "the operator-facing log line must still carry the remediation text: {msg}"
        );
        assert!(msg.contains("thing:poke"), "the log line must name the route: {msg}");
    }
}

/// restact#279 fix round 1 (review m1): pin the root-scope predicate DIRECTLY.
/// The sub-token clause of the operator test is unreachable over HTTP today
/// (sub-tokens are refused earlier in `authenticate`/the management handlers), so
/// a mutation dropping it (`principal.sub_scope.is_none()` -> `true`) leaves every
/// HTTP test green. A path-scoped sub-token whose subject matches the operator
/// matcher must still be refused: it is a confined, read-only credential, never
/// the operator. If `root_scope_decision`'s signature is reshaped, keep this
/// contract: (auth on, operator matcher matches the subject, sub_scope present)
/// => refused at root scope.
#[cfg(test)]
mod root_scope_predicate_tests {
    use super::*;
    use crate::auth::SubScope;

    fn operator() -> Vec<Subject> {
        crate::policy::parse_subjects(&["sub:ops".to_string()])
    }

    fn principal(sub: &str, scope: Option<SubScope>) -> Principal {
        Principal { subject: Some(sub.to_string()), sub_scope: scope, ..Principal::default() }
    }

    fn is_refused(d: Option<GateDecision>) -> bool {
        matches!(d, Some(GateDecision::Reject { status, .. }) if status == StatusCode::FORBIDDEN)
    }

    #[test]
    fn a_sub_token_whose_subject_matches_the_operator_is_still_refused_at_root_scope() {
        let op = operator();
        let sub = principal("ops", Some(SubScope { prefix: "ws/1".into(), read_only: true }));
        for route in [":get", ":onCreate", "{id}:get", "{id}/x:onCreate"] {
            assert!(
                is_refused(root_scope_decision(true, Some(&op), &sub, false, route)),
                "sub-token carrying the operator's subject must be refused at '{route}'"
            );
        }
    }

    #[test]
    fn positive_control_the_same_subject_without_a_sub_scope_is_the_operator() {
        let op = operator();
        let plain = principal("ops", None);
        for route in [":get", ":onCreate", "{id}:get", "{id}/x:onCreate"] {
            assert!(
                root_scope_decision(true, Some(&op), &plain, false, route).is_none(),
                "the operator proper must pass at '{route}'"
            );
        }
        assert!(is_refused(root_scope_decision(true, Some(&op), &principal("carol", None), false, ":get")));
    }

    /// restact#285: the operator's subject on a DELEGATED request is not the operator.
    #[test]
    fn a_delegated_request_whose_subject_matches_the_operator_is_refused_at_root_scope() {
        let op = operator();
        let plain = principal("ops", None);
        for route in [":get", ":onCreate", "{id}:get", "{id}/x:onCreate"] {
            assert!(is_refused(root_scope_decision(true, Some(&op), &plain, true, route)), "'{route}'");
        }
        assert!(!is_operator(Some(&op), &plain, true));
        assert!(is_operator(Some(&op), &plain, false));
    }

    /// An empty or `anonymous` id is no operator even when a list is built without the boot
    /// parser (an embedder, a test).
    #[test]
    fn an_empty_or_anonymous_sub_id_names_no_operator() {
        let list = vec![Subject::Sub(String::new()), Subject::Sub("anonymous".into()), Subject::Sub("ops".into())];
        assert_eq!(root_scope_operator_subjects(&list).collect::<Vec<_>>(), ["ops"]);
        let only_empty = vec![Subject::Sub(String::new())];
        assert_eq!(root_scope_operator_subjects(&only_empty).count(), 0);
        assert!(!is_operator(Some(&only_empty), &principal("", None), false));
        assert!(!is_operator(Some(&only_empty), &principal("ops", None), false));
    }

    /// The boot line counts the `sub:` entries (never `sub:anonymous`), notes the rest, names no
    /// subject, and is absent on a host with no authentication.
    #[test]
    fn the_boot_line_counts_operators_only_where_authentication_applies() {
        let list =
            |toks: &[&str]| crate::policy::parse_subjects(&toks.iter().map(|t| t.to_string()).collect::<Vec<_>>());
        let line =
            root_scope_operator_line(&list(&["sub:ops", "sub:anonymous", "role:admin", "public"]), true).expect("line");
        assert_eq!(
            line,
            "root-scope operators: 1 (the sub: entries of RESTACT_ADMIN_RESET); 3 other entries admit /admin/reset only"
        );
        assert!(!line.contains("sub:ops") && !line.contains("role:admin"), "{line}");
        assert_eq!(
            root_scope_operator_line(&list(&["sub:a", "sub:b"]), true).as_deref(),
            Some("root-scope operators: 2 (the sub: entries of RESTACT_ADMIN_RESET)")
        );
        assert_eq!(
            root_scope_operator_line(&list(&["role:admin"]), true).as_deref(),
            Some("root-scope operators: 0 (the sub: entries of RESTACT_ADMIN_RESET); 1 other entry admits /admin/reset only")
        );
        assert_eq!(root_scope_operator_line(&list(&["sub:ops"]), false), None);
    }
}

#[cfg(test)]
mod skipped_prepare_tests {
    use super::*;

    /// A skipped preparation that the gate lets through is a clean 409, not a store failure.
    #[test]
    fn a_skipped_preparation_that_passes_the_gate_is_a_retryable_conflict() {
        assert!(matches!(skipped_prepare_error(), DeployError::Conflict(_)));
    }
}

#[cfg(test)]
mod large_source_scale_tests {
    use super::*;

    const JS: Option<&str> = Some("text/javascript");
    const DEFAULT: u64 = crate::wasm_exec::DEFAULT_VERB_FUEL;

    /// The size line holds at the default fuel and shrinks in proportion under a lower operator ceiling.
    #[test]
    fn the_size_line_scales_with_the_effective_default_fuel() {
        assert!(large_source_warning(JS, LARGE_JS_SOURCE_BYTES, None, DEFAULT).is_none());
        let at_default = large_source_warning(JS, LARGE_JS_SOURCE_BYTES + 1, None, DEFAULT).expect("warns");
        assert!(at_default.contains("200000000"), "{at_default}");
        let half = DEFAULT / 2;
        assert!(large_source_warning(JS, LARGE_JS_SOURCE_BYTES / 2, None, half).is_none());
        let w = large_source_warning(JS, LARGE_JS_SOURCE_BYTES / 2 + 1, None, half).expect("warns at half");
        assert!(w.contains(&format!("over {} bytes", LARGE_JS_SOURCE_BYTES / 2)) && w.contains("100000000"), "{w}");
        assert!(large_source_warning(JS, usize::MAX, Some(1), half).is_none(), "an explicit fuel= is quiet");
    }
}
