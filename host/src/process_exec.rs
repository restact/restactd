//! Process-isolation `Executor` backend (ADR-0019).
//!
//! Runs each invocation in a fresh worker SUBPROCESS — a separate OS address
//! space — that opens the same durable store, loads the verbs, and runs the
//! whole composition tree locally. The parent keeps the management/state plane
//! (deploy, the registry, quotas) in-process and delegates only execution to
//! the worker, so a sandbox escape or a Spectre side channel in a verb cannot
//! reach the host or another request's worker. Requires a durable data dir
//! (`RESTACT_DATA_DIR`), since the worker reaches the verbs through the store.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::http_verb::webhook::account::CostAccount;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde::{Deserialize, Serialize};

use crate::auth::Principal;
use crate::executors::Executor;
use crate::failure::Failure;
pub(crate) use crate::failure::WireFailure;
use crate::phase_timing::{self, Side};
use crate::policy::{Action, Decision, Policy};
use crate::registry::{DeployedVerb, VerbInfo};
use crate::site_checks::parent::{Asked, ParentSite};
use crate::wasm_exec::{DeployError, DeployInfo, DeployOptions, InvokeError, VerbKind, WasmtimeExecutor};

/// The request a parent sends a worker over stdin (small: the worker reaches the
/// verb components through the shared store, not over IPC).
#[derive(Serialize, Deserialize)]
pub struct WireRequest {
    pub root: String,
    pub input_b64: String,
    pub principal: Option<String>,
    pub required: Option<String>,
    // Full principal, so per-property ACL matchers (role:/scope:/claim:) behave
    // identically under process isolation (ADR-0020).
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default)]
    pub groups: Vec<String>,
    #[serde(default)]
    pub claims: std::collections::BTreeMap<String, String>,
    /// ADR-0109 D6 a: the delegation record of the root frame -- the actor whose
    /// grant bounds the work, or absent. The worker puts it on its root frame
    /// exactly as the in-process executor does. Never a grant id (the stamp and
    /// registration checks read the shared store themselves). An older payload
    /// without it is an undelegated request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    /// ADR-0187: the call tree's write scope as its canonical text, or absent. The worker re-parses it onto its root
    /// frame; text it cannot read runs nothing. An older payload without it is an unscoped request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_scope: Option<String>,
    /// ADR-0196 D1: the request is a schedule or subscription firing, whose registrant lends its authority to the
    /// target and everything below it. The worker puts it on its root frame as the in-process executor does.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub firing: bool,
    /// ADR-0197: the owner the firing's registration pinned for its target at create. Absent for any other request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firing_target_owner: Option<String>,
    /// A `GET` of a bare object path, which `:get` rules cover too (ADR-0221 D3). Sent only to a server with site
    /// checks.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bare_read: bool,
    /// An operator's own write with no choice made (ADR-0031): the worker's root frame asks.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub operator_unchosen: bool,
    /// ADR-0180 D3: K_b, the per-boot key a worker opens artifact entries under, base64. Absent with no compile
    /// cache, so the worker asks for nothing. Never the cache key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_key_b64: Option<zeroize::Zeroizing<String>>,
    /// ADR-0180 D4: the most an `artifact` answer can hold (the largest entry, its overhead and the JSON head);
    /// the worker refuses an answer over it. 0: no artifact server.
    #[serde(default)]
    pub artifact_answer_cap: usize,
    /// ADR-0168 D7: the parent's loaded-component bound; the worker builds its cache with it, unchecked.
    /// A payload without it means the default, never 0.
    #[serde(default = "default_loaded_bound")]
    pub loaded_components_max_bytes: u64,
    /// ADR-0173 D8: the identity key, base64. It travels on stdin only, and the worker never
    /// reads it from the store or its environment. Absent when the host discloses real identities (the worker has no use for it) or holds none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_key_b64: Option<zeroize::Zeroizing<String>>,
    /// ADR-0173 D8: the host discloses real identities. Absent is false, so a request without the identity
    /// fields makes the worker trap `subject()` rather than disclose.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub identity_disclose_real: bool,
    /// ADR-0173 D5: the claim names a verb may read while identities are pairwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub identity_claims: Vec<String>,
    /// What each lifecycle-hook registrant may still spend under the parent's caps. The worker
    /// holds no caps, so it refuses a registrant's hook once that registrant's usage in this
    /// invocation reaches the remainder. Absent when no fuel or calls cap is configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_allowance: Option<Vec<crate::quota::HookAllowance>>,
    /// Unix-epoch milliseconds by which the worker must have stopped running wasm: the parent's
    /// kill time less a margin ([`wasm_deadline_margin_ms`]). Absent: no worker-side clamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_unix_ms: Option<u64>,
    /// The feature tokens the parent advertises, so the worker refuses a verb that requires one
    /// outside the set exactly as the parent would. Absent counts as none (fail closed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertised_features: Option<Vec<String>>,
    /// The blob-pin scope (`<node-instance>/w<n>`) the worker pins under. The parent releases it after
    /// reaping the worker, whatever the exit. Internal to this IPC; an older payload without it makes
    /// the worker use its own process scope.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub blob_scope: String,
    /// The parent's event epoch, which the worker's `pending` replay-floor marks carry (ADR-0158 D11).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_epoch: Option<String>,
    /// Whether the parent's bus keeps history past the process, so a worker's delete records its boundary even
    /// with events disabled (ADR-0156). A value on the request, not an environment variable.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub parent_persists_history: bool,
    /// The parent's resolved connector prefix (ADR-0094): the worker's environment holds no egress setting, and
    /// without the prefix a verb's create under it would skip the born-governed check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress_connector_prefix: Option<String>,
    /// Present for an HTTP entry (ADR-0161 D10): what the worker's root frame sees and the pin of the
    /// record the parent resolved. Absent for every other request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_entry: Option<WireHttpEntry>,
    /// The spawning parent's pid. The worker asks the kernel to kill it with the parent and then checks this
    /// is still its parent, which closes the window where the parent died before the request was read. Absent
    /// (0) never matches, so such a worker exits.
    #[serde(default)]
    pub parent_pid: u32,
    /// ADR-0177: the boot's confinement decision, resolved once. The worker applies the plan before it builds
    /// anything else, and refuses a request that carries no decision.
    #[serde(default)]
    pub confinement: crate::confine::WireConfinement,
    /// The parent's refused names, as this call's tree holds them (ADR-0225 D6). The worker reads no list of its own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused_subjects: Vec<String>,
}

fn default_loaded_bound() -> u64 {
    crate::wasm_exec::component_charge::default_bound()
}

/// The only value of `WireHttpEntry.mark` the worker honours.
pub(crate) const VERIFIED_MARK: &str = "verified";

/// The explicit hand-over for an HTTP entry (ADR-0161 D13): the worker takes these from here, never
/// from its environment, and the parent never reads them back from a reply.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WireHttpEntry {
    pub method: String,
    /// The kind of entry: `http` for a route request, `accessor` for an accessor a data-plane request dispatched to.
    pub kind: String,
    /// The verified webhook mark ([`VERIFIED_MARK`]), set only by the parent after a delivery passed every
    /// verify step; the worker's entry gate reads it from here and nowhere else (ADR-0161 D18).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<String>,
    /// The account the entry bills instead of the caller's own, so the worker rebuilds the same typed account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_account: Option<CostAccount>,
    /// SHA-256 of the whole resolved deployment record (see [`deployment_pin`]); absent when the
    /// route has no stored record (a native verb).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<String>,
    /// The operator's listed redirect origins, which the worker's frame checks a `Location` against.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redirect_origins: Vec<String>,
    /// The request's path and query for a route entry, with its query masked: a relative `Location` resolves against
    /// it in the worker.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target: String,
    /// The header field pairs the parent extracted for a route entry (ADR-0161 D12, D13). The worker
    /// does not filter them again: the pin guarantees it runs the record the parent resolved.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<(String, String)>,
    /// The query pairs the verb declared, as the parent admitted them, for a route or accessor entry. Never the
    /// raw query: an undeclared value does not enter the worker.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub query: Vec<(String, String)>,
}

/// The request target as a worker gets it: the query is masked byte for byte, so no undeclared value enters a
/// worker (ADR-0207) and the header size checks still count its length. The parent resolves the served
/// `Location` against its own unmasked target.
fn masked_query(target: &str) -> String {
    let Some((path, query)) = target.split_once('?') else { return target.to_string() };
    // A byte the URL parser would percent-encode is masked by one it also encodes.
    let mask = |b: u8| if b.is_ascii_graphic() && !matches!(b, b'"' | b'<' | b'>' | b'\'') { 'x' } else { '"' };
    format!("{path}?{}", query.bytes().map(mask).collect::<String>())
}

/// The response a worker's root frame assembled, which the parent checks again against its own record
/// (ADR-0161 D13).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WireHttp {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub content_type: Option<String>,
    /// The verb's own `Location` text. The parent resolves and checks it itself, so the worker's resolved value
    /// is never what is served (ADR-0161 D11).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
}

/// The detail of a pin mismatch; the parent serves its own copy, never one a worker sends.
const SUPERSEDED_DETAIL: &str = "the verb's deployment changed while this request was starting; retry";

/// A stored deployment record and its pin: the SHA-256 of its canonical JSON (keys sorted at every level),
/// `input_schema` and `output_schema` included.
pub(crate) struct Pinned {
    pub rec: crate::store::DeploymentRecord,
    pub digest: String,
}

// Local writer: the shared RFC 8785 one refuses integers past 2^53-1 and `DeploymentRecord.fuel` is a u64; the
// pin's only contract is the same bytes on both sides.
fn canonical_json(v: &serde_json::Value, out: &mut String) {
    match v {
        serde_json::Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::Value::String(k.clone()).to_string());
                out.push(':');
                canonical_json(&m[k], out);
            }
            out.push('}');
        }
        serde_json::Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical_json(x, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// The record `route` resolves to on `exec`'s store, with its pin; `None` for a route with no stored record.
/// Parent and worker each call this, so a redeploy between the two resolutions shows as two digests.
pub(crate) fn deployment_pin(exec: &WasmtimeExecutor, route: &str) -> Result<Option<Pinned>, InvokeError> {
    let Some(def) = exec.resolve_defining_route(route) else { return Ok(None) };
    // The caller gets the host's fixed store-fault answer; the io error text goes to the log only.
    let rec = exec.store().deployment(&def).map_err(|e| crate::wasm_exec::store_fault_def_key(&def, "read", &e))?;
    let Some(rec) = rec else { return Ok(None) };
    // A record that cannot be serialized fails the pin closed: a constant digest would make both sides agree on anything.
    let v = serde_json::to_value(&rec)
        .map_err(|_| InvokeError::Unavailable("the verb's deployment could not be read".to_string()))?;
    let mut canon = String::new();
    canonical_json(&v, &mut canon);
    let digest = crate::store::sha256_hex(canon.as_bytes());
    Ok(Some(Pinned { rec, digest }))
}

/// Whether the request on this thread is a `GET` of a bare object path.
fn bare_read(http: Option<&HttpRun>) -> bool {
    http.is_some_and(|r| r.bare_read) || crate::request::current().is_some_and(|r| r.bare_read)
}

/// Whether the request on this thread is an operator's own write with no choice made (ADR-0031).
fn operator_unchosen(http: Option<&HttpRun>) -> bool {
    http.is_some_and(|r| r.operator_unchosen) || crate::request::current().is_some_and(|r| r.operator_unchosen)
}

/// What the parent holds for an HTTP entry across the worker run: the hand-over it sent, the rules of the
/// record it pinned, and, once the reply is checked, the response it will serve.
pub(crate) struct HttpRun {
    pub wire: WireHttpEntry,
    rules: Option<crate::http_verb::frame::FrameRules>,
    /// The pinned record's effective `produces`: what the edge serves when the verb sets no content type.
    pub produces: Option<String>,
    /// Who sent the webhook delivery the entry serves, and whether it is an accessor's bare-object `GET`.
    sender: Option<std::sync::Arc<Principal>>,
    bare_read: bool,
    /// The entry is an operator's own write that needs a choice where the verb's code is not vouched for.
    operator_unchosen: bool,
    /// The refusal of extraction, or of a policy that could not be decided, answered once the quota check has passed.
    refusal: Option<InvokeError>,
    /// The path and query a relative `Location` resolves against: the unmasked form of the worker's.
    target: String,
    pub answer: Option<WireHttp>,
}

impl HttpRun {
    /// The declared header fields are selected only for a caller the pinned record's execute policy
    /// admits and only when `required` matches the record's kind, so a `501` or `400` is never answered
    /// where the run would answer `401`, `403` or `405`. The parent's gate and the worker's check read the
    /// one pinned record. A refusal, a policy that could not be decided among them, is held in `refusal` for
    /// the caller to answer after the quota check, the order the in-process backend uses.
    pub(crate) fn new(
        exec: &WasmtimeExecutor,
        route: &str,
        entry: &crate::http_verb::frame::HttpEntry,
        required: Option<VerbKind>,
        principal: &Principal,
    ) -> Result<Self, InvokeError> {
        let pinned = deployment_pin(exec, route)?;
        // `ExecutorReaders` is the ReadersResolver, so a `readers:` matcher resolves here as in the run's own gate.
        let exec_readers = crate::executors::ExecutorReaders(exec);
        let readers = crate::request::RequestScopedReaders(&exec_readers);
        let may_execute = pinned.as_ref().map(|p| p.rec.policy().allows(Action::Execute, principal, &readers));
        let selected = match pinned.as_ref().and_then(|p| Some((p, p.rec.http.as_ref()?))) {
            Some((p, decl)) if required.is_none_or(|k| p.rec.kind == k) => match may_execute {
                Some(Decision::Admits) => entry.extracted(decl, p.rec.kind),
                // The worker's own check may admit, and would run without the declared fields.
                Some(Decision::Unknown) => Err(crate::wasm_exec::undecided_error()),
                Some(Decision::Refuses) | None => Ok(entry.unextracted()),
            },
            _ => Ok(entry.unextracted()),
        };
        let (entry, refusal) = match selected {
            Ok(e) => (e, None),
            Err(r) => (entry.unextracted(), Some(r)),
        };
        let rules = pinned.as_ref().and_then(|p| {
            let h = p.rec.http.as_ref()?;
            Some(crate::wasm_exec::record_frame_rules(p.rec.kind, &p.rec.route, p.rec.effective_produces(), h))
        });
        let produces = pinned.as_ref().and_then(|p| p.rec.effective_produces());
        Ok(Self {
            sender: entry.sender().cloned(),
            bare_read: entry.is_bare_read(),
            operator_unchosen: entry.is_operator_unchosen(),
            wire: WireHttpEntry {
                method: entry.method().to_string(),
                kind: entry.wire_kind().to_string(),
                mark: entry.verified().then(|| VERIFIED_MARK.to_string()),
                cost_account: entry.account().cloned(),
                pin: pinned.map(|p| p.digest),
                redirect_origins: crate::request::current().map(|r| r.redirect_origins().to_vec()).unwrap_or_default(),
                fields: entry.fields().to_vec(),
                query: entry.query().to_vec(),
                target: masked_query(entry.target()),
            },
            target: if rules.is_some() { entry.frame_target(route) } else { String::new() },
            rules,
            produces,
            refusal,
            answer: None,
        })
    }

    /// The response the parent will serve for a reply: the worker's own, accepted only when D11's checks
    /// pass against the parent's record. `Err` is a worker-integrity breach.
    fn accept(&self, http: Option<&WireHttp>, body_len: usize) -> Result<WireHttp, String> {
        let Some(rules) = &self.rules else {
            // A verb deployed without `http=true` has no response to assemble: the status is the default.
            return Ok(WireHttp { status: 200, headers: Vec::new(), content_type: None, location: None });
        };
        let Some(h) = http else { return Err("the worker returned no response for an HTTP verb".to_string()) };
        accept_response(rules, &self.target, h, body_len)
    }
}

/// `h` as the parent serves it, checked against the record's `rules` with a relative `Location` resolved against
/// `target`, or why it may not be served.
pub(crate) fn accept_response(
    rules: &crate::http_verb::frame::FrameRules,
    target: &str,
    h: &WireHttp,
    body_len: usize,
) -> Result<WireHttp, String> {
    let declared: Vec<&str> = rules.declared_types.iter().map(String::as_str).collect();
    let listed: Vec<&str> = rules.listed_origins.iter().map(String::as_str).collect();
    let r = crate::http_verb::response::ResponseRules {
        kind: rules.kind,
        accessor: rules.verb_name.as_deref(),
        grant: rules.grant,
        listed_origins: &listed,
        declared_types: &declared,
    };
    // The parent resolves the verb's own `Location` text against its own target and serves its own result, so a
    // worker's resolved value decides nothing.
    let mut fields = h.headers.clone();
    if let Some(text) = &h.location {
        for (_, v) in fields.iter_mut().filter(|(n, _)| n.eq_ignore_ascii_case("location")) {
            *v = text.clone();
        }
    }
    let resp = crate::http_verb::response::AssembledResponse {
        status: h.status,
        headers: &fields,
        content_type: h.content_type.as_deref(),
        body_len,
    };
    let base = crate::http_verb::response::LocationBase::Target(target);
    match crate::http_verb::response::check_response_with(&r, &resp, base) {
        Ok(sent) => {
            Ok(WireHttp { status: h.status, headers: sent, content_type: h.content_type.clone(), location: None })
        }
        Err(e) => Err(e.detail),
    }
}

/// The wire twin of `restact.invoke.outcome`'s closed
/// [`crate::telemetry::facade::InvokeOutcome`] enum, for
/// `WireResponse.outcome`: the worker's own native classification of its
/// failure, sent as a typed tag rather than a bare string. An unrecognized
/// or foreign tag (worker and parent are the same binary, so this would mean
/// a decode bug or a version skew, never trusted blindly either way)
/// deserializes to `Unknown` instead of failing the whole `WireResponse`
/// decode — `Unknown` carries no data and [`Self::to_invoke_outcome`] maps
/// it to `None`, exactly like an absent tag, so the caller's existing
/// fallback (always `WorkerFailed`) covers it without a separate branch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WireOutcomeTag {
    Ok,
    VerbError,
    PolicyDenied,
    FuelExhausted,
    Timeout,
    Memory,
    WorkerFailed,
    PreconditionFailed,
    /// Anything the sender's `Serialize` impl would never produce today —
    /// an old/foreign binary's tag, or plain corruption — is not a decode
    /// error, it is this variant.
    #[serde(other)]
    Unknown,
}

impl WireOutcomeTag {
    pub(crate) fn from_invoke_outcome(o: crate::telemetry::facade::InvokeOutcome) -> Self {
        use crate::telemetry::facade::InvokeOutcome as IO;
        match o {
            IO::Ok => WireOutcomeTag::Ok,
            IO::VerbError => WireOutcomeTag::VerbError,
            IO::PolicyDenied => WireOutcomeTag::PolicyDenied,
            IO::FuelExhausted => WireOutcomeTag::FuelExhausted,
            IO::Timeout => WireOutcomeTag::Timeout,
            IO::Memory => WireOutcomeTag::Memory,
            IO::WorkerFailed => WireOutcomeTag::WorkerFailed,
            IO::PreconditionFailed => WireOutcomeTag::PreconditionFailed,
        }
    }

    pub(crate) fn to_invoke_outcome(self) -> Option<crate::telemetry::facade::InvokeOutcome> {
        use crate::telemetry::facade::InvokeOutcome as IO;
        match self {
            WireOutcomeTag::Ok => Some(IO::Ok),
            WireOutcomeTag::VerbError => Some(IO::VerbError),
            WireOutcomeTag::PolicyDenied => Some(IO::PolicyDenied),
            WireOutcomeTag::FuelExhausted => Some(IO::FuelExhausted),
            WireOutcomeTag::Timeout => Some(IO::Timeout),
            WireOutcomeTag::Memory => Some(IO::Memory),
            WireOutcomeTag::WorkerFailed => Some(IO::WorkerFailed),
            WireOutcomeTag::PreconditionFailed => Some(IO::PreconditionFailed),
            WireOutcomeTag::Unknown => None,
        }
    }
}

/// The worker's reply over stdout: the output, or a pre-mapped error. Carries
/// the fuel the whole composition tree consumed so the parent — which owns the
/// quota ledger — can debit the tenant (the worker's own quota state is
/// ephemeral). Reported on both success and error, since a trap can still burn
/// fuel before failing.
#[derive(Serialize, Deserialize)]
pub struct WireResponse {
    pub ok: bool,
    pub output_b64: Option<String>,
    pub status: Option<u16>,
    pub code: Option<String>,
    pub detail: Option<String>,
    #[serde(default)]
    pub consumed_fuel: u64,
    /// Present only for a measured tree. The worker saw the actual definitions, including composed
    /// calls the parent never resolves. Missing evidence never authorizes a report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) fuel_audience: Option<crate::request::FuelAudience>,
    /// Events the worker published during the invocation, forwarded so the PARENT
    /// can republish them to the real SSE bus (the worker's bus is ephemeral;
    /// ADR-0030). Each is `(topic, name, data, by_verb, read_set, ephemeral)`; the parent assigns the seq. `by_verb`
    /// is set by the worker's own host code for events a verb published, never read from the guest; `read_set` is a
    /// delete's encoded pre-delete read set; `ephemeral` marks a `publish-ephemeral`.
    #[serde(default)]
    pub events: Vec<crate::events::CapturedEvent>,
    /// The objects the worker's commit stamped `pending` (ADR-0158 D11), at most `MAX_PENDING_MARKS`, for the
    /// parent to replace by compare-and-set. Built by the worker's host code, never from the guest or events.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_marks: Vec<String>,
    /// The worker's OWN `restact.invoke.outcome` classification of
    /// `code`/`detail` above — computed in-process, on the fully-typed
    /// `InvokeError`, via the SAME `facade::invoke_outcome` the parent uses,
    /// before the failure is ever flattened to a string. Typed as
    /// [`WireOutcomeTag`], never derived from the `code` a GUEST could
    /// choose to steer — the parent records THIS value directly instead of
    /// re-guessing one from `code`. `None` on success (there is nothing to
    /// classify); an unrecognized tag decodes to `Some(WireOutcomeTag::
    /// Unknown)` rather than failing decode, and the parent treats that the
    /// same as absent.
    #[serde(default)]
    pub outcome: Option<WireOutcomeTag>,
    /// Lifecycle-hook compute the worker ran: one `(registrant, fuel)` entry per hook, for the
    /// parent to debit on its ledger. Carried in the response, never on any other stream.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hook_usage: Vec<(String, u64)>,
    /// `(route pattern, component hash, import)` for each stored component the worker's own link
    /// step refused during the request. Set only from the host's typed link results, never from a
    /// verb's returned code or any text, so the parent can remember the component.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unlinkable: Vec<(String, String, String)>,
    /// The effective `produces` of the definition the worker ran, or none when it has none or
    /// the worker reached no run (both are served as octet-stream). The parent serves the
    /// response with this type, never a later lookup's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ran_produces: Option<String>,
    /// The response the worker's root HTTP frame assembled (ADR-0161 D13). For an HTTP outcome the parent
    /// reads the status and fields from here after checking them, never from `status` above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http: Option<WireHttp>,
    /// The worker found its record differs from the pin: it ran nothing and committed nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub superseded: bool,
    /// The worker's commit failed in a way that leaves what landed unknown (ADR-0161 D21). A worker that
    /// sets it falsely gains nothing a crash would not: the edge keeps its claim.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unknown_outcome: bool,
    /// The root frame answered with a declared property's refusal, which a keyed call stores (ADR-0020).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub property_refused: bool,
    /// The worker refused the request because it could not start on the store, or could not read stored code or
    /// the deployment list (ADR-0016). Set only by the worker host's own start, restore and fence checks, never
    /// from a verb's reply or an error text; the parent answers with its own detail and `Retry-After`, as it does
    /// for `superseded`. The verb never ran, so nothing was committed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_fault: Option<StoreFaultKind>,
    /// Seconds for `Retry-After` when the call ended in the host's own [`InvokeError::Busy`]. Set only from the
    /// worker host's typed error, never from a verb's code or text, so no verb can add the header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy_retry_after: Option<u64>,
    /// The failed frame, when a verb failed to run. Set by the worker's host code from its typed error,
    /// and checked again by the parent (ADR-0214).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<WireFailure>,
}

impl WireResponse {
    /// The reply of a worker that ran nothing over a store fault; the parent answers in its own words.
    pub(crate) fn store_fault(kind: StoreFaultKind) -> Self {
        WireResponse { store_fault: Some(kind), ..Self::ran_nothing() }
    }

    /// The reply of a worker that ran nothing and answers the call with this error.
    pub(crate) fn refused(status: u16, code: String, detail: String) -> Self {
        WireResponse { status: Some(status), code: Some(code), detail: Some(detail), ..Self::ran_nothing() }
    }

    fn ran_nothing() -> Self {
        WireResponse {
            ok: false,
            output_b64: None,
            status: None,
            code: None,
            detail: None,
            consumed_fuel: 0,
            fuel_audience: None,
            events: Vec::new(),
            pending_marks: Vec::new(),
            outcome: None,
            hook_usage: Vec::new(),
            unlinkable: Vec::new(),
            ran_produces: None,
            http: None,
            superseded: false,
            unknown_outcome: false,
            property_refused: false,
            store_fault: None,
            busy_retry_after: None,
            failure: None,
        }
    }
}

/// Why a worker refused a request over the store (see [`WireResponse::store_fault`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StoreFaultKind {
    /// A read failed: retryable.
    ReadError,
    /// The code blob is absent: needs an operator.
    Missing,
    /// The deployments could not be listed: retryable, and about no one verb.
    ListError,
    /// A preparation's scoped read failed.
    ObjectRead,
    /// That read met a damaged object index.
    ObjectIndex,
    /// That read could not resolve the governing policy.
    PolicyUnresolved,
    /// The host is being reset: retryable.
    Resetting,
}

impl StoreFaultKind {
    /// The parent's own answer to what a worker reported, in the words the engine uses.
    pub(crate) fn refusal(self) -> InvokeError {
        use crate::registry::CodeFault;
        use crate::wasm_exec::store_fault_answer;
        let read = |e: std::io::Error| store_fault_answer("read", &e);
        match self {
            Self::ReadError => crate::wasm_exec::code_fault_error(CodeFault::ReadError),
            Self::Missing => crate::wasm_exec::code_fault_error(CodeFault::Missing),
            Self::ListError => crate::wasm_exec::list_fault_error(),
            Self::ObjectRead => read(std::io::Error::other("")),
            Self::ObjectIndex => read(crate::store::object_index_error(std::io::ErrorKind::Other, String::new())),
            Self::PolicyUnresolved => InvokeError::Unavailable(crate::wasm_exec::POLICY_UNRESOLVED_DETAIL.to_string()),
            Self::Resetting => InvokeError::from(crate::registry::Unready::Rebuilding),
        }
    }

    /// The kind whose refusal is `e`, when a scoped read can end that way.
    pub(crate) fn of_read_fault(e: &InvokeError) -> Option<Self> {
        let all = [Self::ListError, Self::ObjectRead, Self::ObjectIndex, Self::PolicyUnresolved, Self::Resetting];
        all.into_iter().find(|kind| match (kind.refusal(), e) {
            (InvokeError::Busy { detail, .. }, InvokeError::Busy { detail: other, .. }) => detail == *other,
            (InvokeError::Unavailable(detail), InvokeError::Unavailable(other)) => detail == *other,
            _ => false,
        })
    }
}

impl From<crate::registry::CodeFault> for StoreFaultKind {
    fn from(f: crate::registry::CodeFault) -> Self {
        match f {
            crate::registry::CodeFault::ReadError => Self::ReadError,
            crate::registry::CodeFault::Missing => Self::Missing,
        }
    }
}

/// How long before the parent's kill the worker must stop running wasm: 5% of the kill timeout,
/// at least 100 ms (an epoch tick plus writing the response and exiting) and at most 1 s, and
/// never more than half the timeout so a short timeout still leaves wasm time to run.
fn wasm_deadline_margin_ms(timeout_ms: u64) -> u64 {
    (timeout_ms / 20).clamp(100, 1_000).min(timeout_ms / 2)
}

/// A worker killed within its commit grace of a grant: the batch may be torn on a filesystem store (ADR-0185), so the
/// operator hears of it. Silent when no grant was given or the kill came well after it.
fn log_commit_overrun(worker_pid: u32, kill_at: &crate::frames::ExchangeDeadline) {
    if kill_at.commit_in_flight(Instant::now()) {
        tracing::error!(
            target: crate::telemetry::facade::TARGET_WORKER,
            "worker-commit-overrun: a worker was killed past its commit grace; its write set may be partly written and the outcome is unknown; worker={worker_pid}"
        );
    }
}

/// The worker's wasm deadline as unix-epoch milliseconds, measured from now.
fn wasm_deadline_unix_ms(timeout_ms: u64) -> u64 {
    let now =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    now.saturating_add(timeout_ms - wasm_deadline_margin_ms(timeout_ms))
}

/// The identity key a worker request carries: none when the host discloses real identities (ADR-0173 D8).
fn identity_key_wire(ic: &crate::identity::IdentityConfig) -> Option<zeroize::Zeroizing<String>> {
    ic.key.as_ref().filter(|_| !ic.disclose_real).map(|k| zeroize::Zeroizing::new(b64(&k[..])))
}

pub fn b64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}
pub fn unb64(s: &str) -> Vec<u8> {
    STANDARD.decode(s).unwrap_or_default()
}

/// Default hard wall-clock cap on a worker subprocess. The in-worker epoch
/// thread bounds runaway *wasm*, so this only has to backstop a worker wedged
/// OUTSIDE wasm (a store lock, slow disk, a stalled pipe). Generous, since a
/// composition tree's per-hop wall-clock budgets add up. Override with
/// `RESTACT_WORKER_TIMEOUT_MS`.
const DEFAULT_WORKER_TIMEOUT_MS: u64 = 30_000;
/// `RESTACT_WORKER_TIMEOUT_MS`, or the default when unset, unparsable or zero.
pub(crate) fn worker_timeout_ms_from_env() -> u64 {
    std::env::var("RESTACT_WORKER_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&ms| ms > 0)
        .unwrap_or(DEFAULT_WORKER_TIMEOUT_MS)
}
/// What a worker takes from the operator's environment (ADR-0019, ADR-0119). It starts empty, so a
/// variable nobody listed (a cloud credential, a new `*_TOKEN`) never reaches verb code's process.
/// Everything else a worker needs, `worker_command` hands over resolved.
const WORKER_INHERITED: &[&str] = &[
    // Log filter and format; the worker's stderr is the operator's log.
    "RESTACT_LOG",
    "RESTACT_LOG_FORMAT",
    "RUST_LOG",
    "RUST_BACKTRACE",
    "TZ",
    // Engine behaviour the worker builds from its own environment and that must match the parent's.
    "RESTACT_CONSISTENCY",
    "RESTACT_LIFECYCLE_HOOKS",
    "RESTACT_DISABLE_EVENTS",
    "RESTACT_EVENT_PUBLISH_DEFAULT",
    "RESTACT_POLICY_INHERITANCE",
    "RESTACT_GOVERNED_CREATION",
    // The worker runs the creation gate itself (ADR-0085 D8).
    "RESTACT_CREATION_ALLOW",
    // The worker judges every frame's author (ADR-0227 D8).
    "RESTACT_TRUSTED_AUTHORS",
    "RESTACT_MAX_VERB_MEMORY_MB",
    "RESTACT_MAX_BLOB_BYTES",
    // The native verbs `configure_host` registers when a worker re-runs it; a non-secret switch.
    "RESTACT_DEMO_NATIVE",
    // Per-invocation limits the worker's own limiter and event bus read.
    "RESTACT_GUEST_LOG_BURST",
    "RESTACT_GUEST_LOG_CEILING_PER_SEC",
    "RESTACT_GUEST_LOG_MAX_BYTES",
    "RESTACT_GUEST_LOG_RATE_PER_SEC",
    "RESTACT_EVENT_MAX_DATA_BYTES",
    "RESTACT_EVENT_RING_MAX_BYTES",
    "RESTACT_EVENT_TOTAL_MAX_BYTES",
    // The benchmark's per-phase timing lines on stderr (`phase_timing.rs`); a worker writes its own.
    "RESTACT_WORKER_PHASE_TIMING",
    // Debug builds only: the confinement suites make a worker's plan unavailable, and read its self-description.
    #[cfg(debug_assertions)]
    "RESTACT_TEST_CONFINEMENT_UNAVAILABLE",
    #[cfg(debug_assertions)]
    "RESTACT_TEST_WORKER_PROBE",
    // Debug builds only: parks a worker's atomic batch after its first key, so a test can outlast the kill deadline.
    #[cfg(debug_assertions)]
    "RESTACT_TEST_FS_BATCH_PAUSE_DIR",
    // Debug builds only: the object path whose state write fails inside a worker's atomic batch (#1793).
    #[cfg(debug_assertions)]
    "RESTACT_TEST_FS_BATCH_FAIL_AT",
];

/// A PostgreSQL parent's worker opens its own connection, so it also takes the URL, the pool and timeout
/// knobs and the libpq variables sqlx reads when the URL leaves a setting out. Named one by one: a prefix
/// would pass any future `RESTACT_PG_*` name, a secret-shaped one included. `PGPASSFILE` is also handed over
/// resolved when the parent relies on `~/.pgpass` (`worker_command_from`).
const WORKER_INHERITED_PG: &[&str] = &[
    "RESTACT_DATABASE_URL",
    "RESTACT_PG_ACQUIRE_TIMEOUT_MS",
    "RESTACT_PG_ALLOW_PLAINTEXT",
    "RESTACT_PG_CONNECT_ATTEMPTS",
    "RESTACT_PG_CONNECT_TIMEOUT_SECS",
    "RESTACT_PG_EVENT_LOG_CAP",
    "RESTACT_PG_EVENT_LOG_MAX_BYTES",
    "RESTACT_PG_LOCK_POOL_SIZE",
    "RESTACT_PG_OP_TIMEOUT_MS",
    "RESTACT_PG_POOL_SIZE",
    "RESTACT_PG_PRUNE_INTERVAL_SECS",
    "RESTACT_PG_RESYNC_INTERVAL_SECS",
    "RESTACT_PG_RETENTION_SECS",
    "RESTACT_PG_RUNTIME_THREADS",
    "RESTACT_PG_STATEMENT_TIMEOUT_MS",
    "PGHOST",
    "PGHOSTADDR",
    "PGPORT",
    "PGUSER",
    "PGDATABASE",
    "PGPASSWORD",
    "PGPASSFILE",
    "PGSSLMODE",
    "PGSSLROOTCERT",
    "PGSSLCERT",
    "PGSSLKEY",
    "PGAPPNAME",
    "PGOPTIONS",
];

/// Names no allowlist may ever name: each is one the worker must not act on (the parent decides it) or must
/// never see. The allowlist tests pin it, so a later edit cannot let one through.
#[cfg(test)]
const WORKER_NEVER: &[&str] = &[
    "RESTACT_ISOLATION",
    "RESTACT_QUOTA_FUEL",
    "RESTACT_QUOTA_CALLS",
    "RESTACT_JWT_SECRET",
    // Telemetry export is the parent's; the worker builds no exporter (ADR-0100 D2, D9).
    "OTEL_EXPORTER_OTLP_ENDPOINT",
    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
    "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
    "OTEL_EXPORTER_OTLP_HEADERS",
    "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
    "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
    "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
    "OTEL_SDK_DISABLED",
    "TRACEPARENT",
    // The parent alone holds the compile cache root, key and limits (ADR-0180 D3, D5); the loaded-component
    // bound travels in the stdin request (ADR-0168 D7).
    "RESTACT_COMPILE_CACHE_DIR",
    "RESTACT_COMPILE_CACHE_KEY_FILE",
    "RESTACT_COMPILE_CACHE_MAX_BYTES",
    "RESTACT_LOADED_COMPONENTS_MAX_BYTES",
    "RESTACT_COMPILE_MAX_MEMORY_MB",
    "RESTACT_COMPILE_CPU_SECONDS",
    "RESTACT_COMPILE_CONCURRENCY",
    "RESTACT_COMPILE_ALLOW_UNENFORCED",
    // PostgreSQL TLS verifies against bundled roots, so a worker reads no trust store and Landlock grants none.
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

#[cfg(test)]
fn inheritable(name: &std::ffi::OsStr) -> bool {
    !crate::tests::test_support::is_scrubbed(&name.to_string_lossy())
}

#[cfg(not(test))]
fn inheritable(_: &std::ffi::OsStr) -> bool {
    true
}

/// Which of the process's variables a worker inherits. `pg_parent` is whether the parent runs the
/// PostgreSQL backend. Pure, so the selection is tested on synthetic names.
fn worker_inherited_vars(
    vars: impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    pg_parent: bool,
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    vars.filter(|(k, _)| {
        let Some(k) = k.to_str() else { return false };
        WORKER_INHERITED.contains(&k) || (pg_parent && WORKER_INHERITED_PG.contains(&k))
    })
    .collect()
}

/// The largest request frame a worker reads: the verb input at the host's body limit, base64 encoded, and a
/// fixed allowance for the rest of the envelope (principal, claims, hook allowances, an HTTP entry). Both sides
/// compute it from this constant, so a request over it is refused before a worker spawns and an oversize
/// header is refused by a worker before it allocates for it. The envelope allowance is fixed so the cap stays
/// bounded: a non-HTTP embedder input whose encoded request goes past it is refused under isolation (500
/// `internal`) though it runs in process.
pub(crate) const WORKER_REQUEST_CAP: usize = (crate::MAX_REQUEST_BODY_BYTES / 3 + 1) * 4 + 16 * 1024 * 1024;

/// Retires the parent's cached parse of shared on-disk state the moment a worker
/// subprocess is gone (ADR-0077 item 2). A worker opens its own `Store` over
/// the SAME data dir, so anything it wrote must become visible to the parent
/// (review OPS-1) — and process exit is the parent's *provable* signal that such a
/// write COMPLETED, where the file-metadata fingerprint the first attempt reached
/// for could only guess.
///
/// It is a guard rather than a bare call so that every post-spawn exit fires it:
/// the happy path, the four early-return I/O failures, the timeout kill, and a
/// panic. [`fire`](Self::fire) is called explicitly right after the wait loop —
/// before the worker's events are republished and before its response is returned
/// — so no client-observable effect of a worker's write can precede the
/// invalidation. Dropping without having fired fires it then.
///
/// The same point releases the worker's blob pins (#722): bytes it wrote through and never committed are
/// reclaimed on every exit, including a kill that left no report. It also removes the temp files the
/// worker left, once it is gone.
///
/// Firing also calls [`Store::fold_if_due`](crate::store::Store::fold_if_due), which may block.
struct ReapGuard<'a> {
    store: &'a dyn crate::store::Store,
    fired: bool,
    blob_scope: &'a str,
    worker_pid: u32,
    /// Set when the worker exited on its own with success: its writes all finished, so it left no
    /// temp file and the scan for temp files is skipped.
    clean_exit: bool,
}

impl ReapGuard<'_> {
    fn fire(&mut self) {
        if !self.fired {
            self.fired = true;
            self.store.note_foreign_write();
            self.store.fold_if_due();
            if let Err(e) = self.store.release_blob_pins(self.blob_scope, None) {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_STORE,
                    "worker blob pin release failed for {}: {e}",
                    self.blob_scope
                );
            }
            // A worker killed inside a store write leaves its temp file, which no pin or reference names.
            // Only an exit that could have cut a write short pays for the directory scan.
            if self.clean_exit {
                return;
            }
            if let Err(e) = self.store.discard_writer_temp(self.worker_pid) {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_STORE,
                    "worker temp file removal failed for pid {}: {e}",
                    self.worker_pid
                );
            }
        }
    }
}

impl Drop for ReapGuard<'_> {
    fn drop(&mut self) {
        self.fire();
    }
}

pub struct ProcessExecutor {
    inner: WasmtimeExecutor,
    /// The durable data dir handed to the worker as `RESTACT_DATA_DIR`. `None` when the
    /// parent runs the PostgreSQL backend (ADR-0050 Phase 8): the worker reaches the
    /// verbs through the shared database (inheriting `RESTACT_DATABASE_URL`), so it
    /// needs no filesystem store.
    data_dir: Option<String>,
    exe: PathBuf,
    /// This host's slice of the compile-cache root, kept so its liveness lock lasts the host's life; `None` when
    /// it has no compile pool or no cache.
    _instance: Option<crate::compile_cache::instance::Instance>,
    worker_timeout_ms: u64,
    /// The most worker stdout the parent reads (see [`worker_stdout_limit`]).
    stdout_limit: usize,
    /// The most lifecycle-event bytes one reply may carry.
    lifecycle_limit: usize,
    /// The loaded-component bound this parent resolved at boot; every worker request carries it.
    loaded_bound: u64,
    /// What every worker does with its confinement plan (ADR-0177); decided once at boot.
    confinement: crate::confine::WireConfinement,
    /// Serves a worker's `artifact` queries (ADR-0180); `None` without a compile child and a disk cache.
    artifact: Option<crate::compile_cache::artifact::ArtifactServer>,
    /// The parent's engine fingerprint as 64 lowercase hex, which an `artifact` query must name.
    engine_fp_hex: String,
    /// The fingerprint-mismatch warning is logged once per executor.
    warned_fp_mismatch: std::sync::atomic::AtomicBool,
    /// Variables this executor's workers are handed, so a test sets them for one executor and not for the test
    /// process.
    #[cfg(test)]
    worker_env: Vec<(&'static str, String)>,
    /// Every worker pid this executor spawned, so a test can signal its own worker: a non-dumpable worker's
    /// `/proc/<pid>/environ` is unreadable, so nothing else tells it apart from a concurrent test's.
    #[cfg(test)]
    spawned_pids: std::sync::Arc<std::sync::Mutex<Vec<u32>>>,
}

/// [`worker_stdout_limit`] at this process's settings. A worker reads the same three variables as its parent, all on
/// its allowlist, so both get the same number.
pub(crate) fn reply_limit() -> usize {
    worker_stdout_limit(
        crate::wasm_exec::max_verb_memory_bytes(),
        crate::events::ring_max_bytes(),
        crate::events::total_max_bytes(),
    )
}

/// The most a legitimate worker reply can hold: the output (at most the verb memory ceiling, base64
/// encoded), the guest's events (at most one invocation's total, each byte JSON-escaped at worst six-fold), the
/// host's lifecycle events, the bounded error code, detail and failed frame, and a fixed allowance for the rest
/// of the envelope.
fn worker_stdout_limit(max_verb_memory_bytes: usize, event_total_bytes: usize, lifecycle_bytes: usize) -> usize {
    (max_verb_memory_bytes / 3)
        .saturating_add(1)
        .saturating_mul(4)
        .saturating_add(event_total_bytes.saturating_mul(6))
        // The parent's lifecycle budget as encoded bytes, plus a comma per event, each over 28 bytes long, so the
        // largest output still leaves a worker room for it.
        .saturating_add(lifecycle_bytes)
        .saturating_add(lifecycle_bytes / 28)
        .saturating_add((WORKER_CODE_MAX_BYTES + WORKER_DETAIL_MAX_BYTES).saturating_mul(6))
        .saturating_add(crate::failure::WIRE_FAILURE_MAX_BYTES.saturating_mul(6))
        // ADR-0235: up to 64 KiB of routes and hashes, JSON escaped, plus 256 pairs of delimiters.
        .saturating_add(64 * 1024 * 6 + 256 * 6)
        .saturating_add(1024 * 1024)
}

/// The reply as sent. Only one over `limit` bytes has its host lifecycle events reduced, by the excess;
/// one that cannot fit even with every boundary bare stays over the limit.
pub(crate) fn fit_reply(reply: &mut WireResponse, limit: usize) -> serde_json::Result<Vec<u8>> {
    let json = serde_json::to_vec(reply)?;
    let over = json.len().saturating_sub(limit);
    if over == 0 {
        return Ok(json);
    }
    drop(json);
    let held = reply.events.iter().filter(|e| !e.3).try_fold(0, |n, e| json_len(e).map(|len| n + len))?;
    reply.events = bound_lifecycle_events(std::mem::take(&mut reply.events), held.saturating_sub(over));
    serde_json::to_vec(reply)
}

/// The length of `v` as JSON, counted without building it.
fn json_len(v: &impl serde::Serialize) -> serde_json::Result<usize> {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0 += b.len();
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut n = Count(0);
    serde_json::to_writer(&mut n, v).map(|()| n.0)
}

/// Holds the host's lifecycle events to `budget` bytes of JSON, in capture order. Every deletion boundary stays, bare
/// if need be, so the parent can still signal its gap (ADR-0159); other lifecycle events that do not fit are left out.
pub(crate) fn bound_lifecycle_events(
    mut events: Vec<crate::events::CapturedEvent>,
    budget: usize,
) -> Vec<crate::events::CapturedEvent> {
    use crate::events::CapturedEvent;
    let boundary = |e: &CapturedEvent| !e.3 && e.1 == "onDelete";
    let len = |e: &CapturedEvent| json_len(e).unwrap_or(usize::MAX);
    let bare_len = |e: &CapturedEvent| json_len(&(&e.0, &e.1, "", e.3, None::<&str>)).unwrap_or(usize::MAX);
    // Every bare boundary's room is taken first, so an earlier event cannot use a later boundary's.
    let reserved = events.iter().filter(|e| boundary(e)).map(bare_len).fold(0, usize::saturating_add);
    let mut spare = budget.saturating_sub(reserved);
    let (mut reduced, mut left_out) = (0usize, 0usize);
    events.retain_mut(|e| {
        if e.3 {
            return true;
        }
        let is_boundary = boundary(e);
        let cost = len(e).saturating_sub(if is_boundary { bare_len(e) } else { 0 });
        if cost <= spare {
            spare -= cost;
            true
        } else if is_boundary {
            e.2 = String::new();
            e.4 = None;
            reduced += 1;
            true
        } else {
            left_out += 1;
            false
        }
    });
    if reduced > 0 || left_out > 0 {
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_EVENTS,
            "warning: a worker reply was over its limit: {reduced} deletions lost their read set, {left_out} other events were left out"
        );
    }
    events
}

impl ProcessExecutor {
    pub fn new(mut inner: WasmtimeExecutor, data_dir: Option<String>) -> std::io::Result<Self> {
        // ADR-0164 D4: with a compile pool and a cache root, the parent's compiles take their slots through lock
        // files under this host's own instance directory.
        let instance = match (inner.compile_cache_root(), inner.compile_limits()) {
            (Some(root), Some((cpu_seconds, slots))) => {
                let instance = crate::compile_cache::instance::Instance::create(&root)?;
                let files = crate::compile_cache::slots::SlotFiles::new(instance.slots_dir().to_path_buf(), slots);
                inner.set_compile_scheduler(crate::compile_cache::sched::Scheduler::with_slot_files(
                    slots,
                    cpu_seconds,
                    files,
                ));
                Some(instance)
            }
            _ => None,
        };
        // Built after the scheduler above, so the accessor compiles in the pool the parent's own loads use.
        let artifact = inner
            .artifact_compiler()
            .map(crate::compile_cache::artifact::ArtifactServer::try_new)
            .transpose()
            .map_err(|e| std::io::Error::other(format!("artifact accessor: {e}")))?;
        let engine_fp_hex = inner.engine_fingerprint().as_bytes().iter().map(|b| format!("{b:02x}")).collect();
        inner.set_warm_on_deploy(false);
        let loaded_bound = inner.loaded_bound();
        let worker_timeout_ms = worker_timeout_ms_from_env();
        let stdout_limit = reply_limit();
        // In-crate harnesses build a ProcessExecutor over a bare data directory, so they get a seed
        // here. Production never seeds here: `open_server` creates the seed at boot and workers only load it.
        #[cfg(test)]
        if let Some(dir) = &data_dir {
            crate::coordinator::FileLockCoordinator::ensure_stripe_seed(std::path::Path::new(dir))?;
        }
        Ok(Self {
            inner,
            data_dir,
            exe: crate::boot::running_exe()?,
            _instance: instance,
            worker_timeout_ms,
            stdout_limit,
            lifecycle_limit: crate::events::total_max_bytes(),
            loaded_bound,
            confinement: crate::confine::WireConfinement::Undecided,
            artifact,
            engine_fp_hex,
            warned_fp_mismatch: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            worker_env: Vec::new(),
            #[cfg(test)]
            spawned_pids: std::sync::Arc::default(),
        })
    }

    /// The plan each worker applies to itself, or `None` to run workers unconfined (mode `off`, or `best-effort`
    /// on a kernel that cannot apply it). Boot decides; a worker never re-decides. Until this is called the executor
    /// hands over no decision and its workers refuse, so a forgotten call fails closed.
    pub(crate) fn set_confinement(&mut self, plan: Option<crate::confine::ConfinePlan>) {
        self.confinement = plan.map_or(crate::confine::WireConfinement::Skip, crate::confine::WireConfinement::Apply);
    }

    /// Pin `sha` in the parent's compile cache the way a registered script runner is.
    #[cfg(test)]
    pub(crate) fn pin_runner(&self, sha: &str) {
        self.inner.pin_runner(sha);
    }

    /// The scheduler the parent's own compiles queue in, to hold a slot or read the ring.
    #[cfg(test)]
    pub(crate) fn compile_scheduler(&self) -> Option<std::sync::Arc<crate::compile_cache::sched::Scheduler>> {
        self.inner.compile_scheduler()
    }

    /// The executor a booted isolating host serves with. Without an artifact server a worker could load no
    /// component (ADR-0180 D5), so a host that cannot build one refuses rather than answer `internal` to every
    /// verb. [`Self::new`] stays lenient for harnesses whose workers never load a component.
    pub(crate) fn for_boot(inner: WasmtimeExecutor, data_dir: Option<String>) -> Result<Self, crate::BootError> {
        let pe = Self::new(inner, data_dir)?;
        if pe.artifact.is_none() {
            let text = "RESTACT_ISOLATION=process needs a usable compile cache and compile child: a worker loads components only from the parent";
            tracing::error!(target: crate::telemetry::facade::TARGET_BOOT, "fatal: {text}");
            return Err(crate::BootError::refused(text));
        }
        Ok(pe)
    }

    /// Point the worker-spawn at a specific executable. Test-only: a test cannot
    /// use `current_exe()` (that is the libtest harness, which would re-run the
    /// suite), so it redirects the spawn at the real built `restactd` binary.
    #[cfg(test)]
    pub(crate) fn set_exe(&mut self, exe: PathBuf) {
        self.exe = exe;
    }

    /// Test-only: give an executor built over a bare `WasmtimeExecutor` the compile child a booted host
    /// always has, so a real worker has a parent to load components from (ADR-0180 D5). A fixture without a
    /// compile cache or the built binary is misbuilt, so it panics rather than run a worker that loads nothing.
    #[cfg(test)]
    pub(crate) fn with_test_compile_child(&mut self) {
        if self.inner.compile_limits().is_some() {
            return;
        }
        assert!(self.inner.compile_cache_root().is_some(), "a fixture that runs workers needs a compile cache");
        let real = crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary");
        let child = crate::compile_child::ChildConfig::new(real)
            .memory_mb(512)
            .cpu_seconds(60)
            .deadline(std::time::Duration::from_secs(120));
        self.inner.set_compile_mode(crate::compile_child::CompileMode::Child(child));
        self.inner.set_compile_scheduler(crate::compile_cache::sched::Scheduler::new(2, 60));
        self.artifact = self
            .inner
            .artifact_compiler()
            .map(|c| crate::compile_cache::artifact::ArtifactServer::try_new(c).expect("artifact server"));
    }

    /// The artifact server's own counters, `None` when this executor serves none.
    #[cfg(test)]
    pub(crate) fn artifact_stats(&self) -> Option<crate::compile_cache::artifact::ArtifactStats> {
        self.artifact.as_ref().map(|a| a.stats())
    }

    #[cfg(test)]
    pub(crate) fn set_stdout_limit(&mut self, limit: usize) {
        self.stdout_limit = limit;
    }

    #[cfg(test)]
    pub(crate) fn set_lifecycle_limit(&mut self, limit: usize) {
        self.lifecycle_limit = limit;
    }

    #[cfg(test)]
    pub(crate) fn set_worker_env(&mut self, name: &'static str, value: usize) {
        self.set_worker_var(name, value.to_string());
    }

    #[cfg(test)]
    pub(crate) fn set_worker_var(&mut self, name: &'static str, value: String) {
        self.worker_env.push((name, value));
    }

    /// Override the worker kill deadline (test-only), so a timeout can be forced.
    #[cfg(test)]
    pub(crate) fn set_worker_timeout_ms(&mut self, ms: u64) {
        self.worker_timeout_ms = ms;
    }

    /// The pids of the workers this executor spawned, in spawn order (test-only).
    #[cfg(test)]
    pub(crate) fn spawned_pids(&self) -> std::sync::Arc<std::sync::Mutex<Vec<u32>>> {
        self.spawned_pids.clone()
    }

    /// Spawn a worker, run the verb tree in it, and return `(result, fuel
    /// consumed)`. The worker is killed if it outlives `worker_timeout_ms`.
    /// ADR-0100 D4: wraps [`Self::run_in_worker_inner`] in the `restact.worker`
    /// span, recording `restact.worker.exit` on the way out — the inner
    /// method is the pre-B.5 body, unchanged, plus a third return value
    /// classifying HOW it left.
    fn run_in_worker(
        &self,
        route: &str,
        dv: &DeployedVerb,
        required: Option<VerbKind>,
        principal: &Principal,
        input: Vec<u8>,
        http: Option<&mut HttpRun>,
    ) -> (Result<Vec<u8>, InvokeError>, u64, Option<crate::telemetry::facade::InvokeOutcome>) {
        let span = crate::telemetry::facade::worker_span();
        let _entered = span.enter();
        let metric_start = std::time::Instant::now();
        let (result, consumed, exit, wire_outcome) =
            self.run_in_worker_inner(route, dv, required, principal, input, http);
        crate::telemetry::facade::record_worker_exit(&span, exit);
        crate::telemetry::facade::record_worker_spawn_duration(exit, metric_start.elapsed().as_secs_f64());
        (result, consumed, wire_outcome)
    }

    /// The fully-built worker command, before spawn: `RESTACT_WORKER=1`, an environment rebuilt from the
    /// allowlist and the resolved hand-overs, piped stdio. The cache key is never put in it (ADR-0119 D3).
    pub(crate) fn worker_command(&self) -> Command {
        // Test builds also drop what the lib tests mutate on their own environment (restact#1030), so a
        // test-spawned worker sees only what it is handed.
        self.worker_command_from(std::env::vars_os().filter(|(k, _)| inheritable(k)))
    }

    /// [`worker_command`](Self::worker_command) over an explicit parent environment, so a test names the
    /// variables the parent holds instead of mutating its own.
    fn worker_command_from(&self, vars: impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)>) -> Command {
        self.worker_command_with(vars, crate::boot::passwd_home)
    }

    /// [`worker_command_from`](Self::worker_command_from) with the home directory lookup injected, so a test
    /// names the home sqlx would find instead of depending on the machine's.
    fn worker_command_with(
        &self,
        vars: impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
        home: impl Fn() -> Option<std::path::PathBuf>,
    ) -> Command {
        let vars: Vec<_> = vars.collect();
        // The parent's debugging opt-out, read from the same environment the worker's is built from.
        let keep_dumpable = vars
            .iter()
            .find(|(k, _)| k == crate::boot::PARENT_DUMPABLE)
            .and_then(|(_, v)| crate::boot::parse_switch(crate::boot::PARENT_DUMPABLE, &v.to_string_lossy()).ok())
            .unwrap_or(false);
        // A PostgreSQL parent without a password in its URL or environment lets sqlx read `~/.pgpass` in the home
        // directory `std::env::home_dir` finds; the worker holds no `HOME`, so it is handed that path as
        // `PGPASSFILE`, the file its confinement grants.
        let passfile = if self.data_dir.is_none() {
            // Presence is sqlx's `var(..).ok()`, so an empty value stays `Some("")`.
            let held =
                |name: &str| vars.iter().find(|(k, _)| k == name).and_then(|(_, v)| v.to_str()).map(str::to_string);
            held("RESTACT_DATABASE_URL")
                .filter(|u| !u.is_empty())
                .and_then(|url| crate::boot::pg_default_passfile(&url, &held, &home))
        } else {
            None
        };
        let mut cmd = Command::new(&self.exe);
        // A worker holds no variable the allowlist does not name.
        cmd.env_clear();
        for (k, v) in worker_inherited_vars(vars.into_iter(), self.data_dir.is_none()) {
            cmd.env(k, v);
        }
        if let Some(path) = passfile {
            cmd.env("PGPASSFILE", path);
        }
        // The WASI and table caps are handed over resolved, like the object cap below.
        for (k, v) in self.inner.wasi_limits().as_env() {
            cmd.env(k, v);
        }
        #[cfg(test)]
        if self.inner.atomic_invocation() {
            cmd.env("RESTACT_CONSISTENCY", "atomic-invocation");
        }
        #[cfg(test)]
        for (name, value) in &self.worker_env {
            cmd.env(name, value);
        }
        cmd.env("RESTACT_WORKER", "1")
            // ADR-0109 D12: the worker cannot see the signing secret, so it is told the parent's computed
            // liveness and never re-derives it from the switch alone. The `RESTACT_WORKER` re-exec returns
            // before `serve()`, so it never revokes.
            .env("RESTACT_DELEGATION", if self.inner.delegation_live() { "on" } else { "off" })
            // The ancestor-creation guard: the worker has neither the signing secret nor the resolved
            // binding mode to derive it.
            .env("RESTACT_ANCESTRY_GUARD", self.inner.ancestry_guard().as_env())
            // A verb's delete reads the binding mode; `AncestryGuard` cannot carry it (it collapses to `off` on an
            // unauthenticated strict host), so the resolved mode itself is handed over.
            .env("RESTACT_OBJECT_BINDING", self.inner.object_binding().as_str())
            // The object and storage caps (ADR-0152 D6) are the parent's resolved values (`off` or a number);
            // a worker without them refuses to start.
            .env("RESTACT_QUOTA_OBJECTS", crate::quota::cap_as_env(self.inner.store().object_cap()))
            .env("RESTACT_QUOTA_STORAGE_BYTES", crate::quota::cap_as_env(self.inner.store().storage_cap()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        // A worker is non-dumpable unless the parent's own debugging opt-out says otherwise; a value the parent
        // happens to hold for the name is never trusted, so this is the only source.
        cmd.env_remove(crate::boot::WORKER_DUMPABLE);
        if keep_dumpable {
            cmd.env(crate::boot::WORKER_DUMPABLE, "1");
        }
        // The store is the parent's decision: a filesystem parent hands over its directory and, the URL not
        // being on its allowlist, never the URL (or `worker_store_location` would open PostgreSQL instead).
        // A PostgreSQL parent's worker takes the URL from the allowlist above.
        if let Some(dir) = &self.data_dir {
            cmd.env("RESTACT_DATA_DIR", dir);
        }
        // ADR-0100 C.8 (D9): the graft-aware `TRACEPARENT` carrier, the only one a worker ever sees. Inert as
        // a trace hop: the child builds no exporter, so this is for stderr correlation only.
        if let Some(tp) = crate::telemetry::outbound_traceparent() {
            cmd.env("TRACEPARENT", tp);
        }
        cmd
    }

    /// The request a worker is handed; the bound it carries is this parent's resolved one, never an environment read.
    fn wire_request(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &Principal,
        input: &[u8],
        http: Option<&HttpRun>,
        blob_scope: &str,
    ) -> WireRequest {
        let hook_allowance = self.inner.hook_allowances();
        let egress_connector_prefix = self.inner.worker_hand_over();
        WireRequest {
            root: route.to_string(),
            input_b64: b64(input),
            principal: principal.subject.clone(),
            required: required.map(|k| k.as_str().to_string()),
            scopes: principal.scopes.clone(),
            roles: principal.roles.clone(),
            groups: principal.groups.clone(),
            claims: principal.claims.clone(),
            actor: crate::delegation::invoke_actor(),
            write_scope: crate::write_scope::invoke_write_scope().map(|s| s.wire_text()),
            firing: crate::delegation::in_firing(),
            firing_target_owner: crate::delegation::firing_target_owner(),
            bare_read: self.inner.site_checks().is_some() && bare_read(http),
            operator_unchosen: operator_unchosen(http),
            artifact_key_b64: self.artifact.as_ref().map(|a| {
                use base64::Engine as _;
                zeroize::Zeroizing::new(base64::engine::general_purpose::STANDARD.encode(a.boot_key().as_bytes()))
            }),
            artifact_answer_cap: self.artifact.as_ref().map_or(0, |a| a.answer_cap()),
            loaded_components_max_bytes: self.loaded_bound,
            identity_key_b64: identity_key_wire(self.inner.identity()),
            identity_disclose_real: self.inner.identity().disclose_real,
            identity_claims: self.inner.identity().claims.clone(),
            hook_allowance,
            deadline_unix_ms: Some(wasm_deadline_unix_ms(self.worker_timeout_ms)),
            advertised_features: self.inner.advertised_features().map(|a| a.iter().cloned().collect()),
            blob_scope: blob_scope.to_string(),
            replay_epoch: self.inner.event_bus().floor_basis().map(|b| b.0),
            parent_persists_history: self.inner.event_bus().persists_history(),
            egress_connector_prefix,
            http_entry: http.map(|r| r.wire.clone()),
            parent_pid: std::process::id(),
            confinement: self.confinement.clone(),
            refused_subjects: crate::refused_subjects::of_tree().names().map(str::to_string).collect(),
        }
    }

    /// Replaces the `pending` marks a worker named before it stored them, for a run with no usable reply to list them
    /// (ADR-0158 D11). Called once the worker is gone; residual risk 4 there lists what can still leave a mark. The first
    /// fault ends it, since each further name could wait as long again.
    fn replace_named_marks(&self, exchange: &crate::frames::ExchangeDeadline) {
        let mut names = exchange.take_marks().into_iter();
        while let Some(path) = names.next() {
            if self.inner.replace_pending_replay_floor(&path) {
                continue;
            }
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_EVENTS,
                "warning: a store fault ended the replacement of a lost worker's replay-floor marks; objects left: {}",
                names.len() + 1
            );
            return;
        }
    }

    /// The answer to a worker's `artifact` query (ADR-0180 D2, D3). A malformed query is a protocol fault
    /// (`ok:false`), decided before anything is compiled. The class and ring key are the parent's own: a worker
    /// cannot ask for a first load's priority twice, nor queue under another principal. Blocks on a compile, so
    /// the exchange's calling thread (which may block) runs it.
    fn answer_artifact(
        &self,
        id: u64,
        body: &serde_json::Value,
        principal: &Principal,
        asked: &mut std::collections::HashSet<String>,
        deadline_at: Instant,
        worker_pid: u32,
    ) -> crate::frames::Answer {
        let mut phase = phase_timing::parent(worker_pid, "artifact_answer");
        let loaded = std::cell::Cell::new(false);
        let answer = self.answer_artifact_inner(id, body, principal, asked, deadline_at, &loaded);
        // `miss` read the blob to compile; `hit` answered an entry without reading it (a cached one, or another
        // request's compile); `error` answered a failure or an absent blob.
        if phase.is_on() {
            let entry = matches!(&answer, crate::frames::Answer::Ok { fields, .. } if fields["outcome"] == "entry");
            let cache = if loaded.get() {
                "miss"
            } else if entry {
                "hit"
            } else {
                "error"
            };
            phase.note(format_args!("cache={cache}"));
        }
        answer
    }

    fn answer_artifact_inner(
        &self,
        id: u64,
        body: &serde_json::Value,
        principal: &Principal,
        asked: &mut std::collections::HashSet<String>,
        deadline_at: Instant,
        loaded: &std::cell::Cell<bool>,
    ) -> crate::frames::Answer {
        use crate::compile_cache::artifact::{Answer as Got, AskClass};
        use crate::frames::Answer;
        let fault = || Answer::Err { id, code: "internal".to_string() };
        let Some(server) = &self.artifact else { return fault() };
        let member =
            |name: &str| body.get(name).and_then(|v| v.as_str()).filter(|s| crate::compile_cache::bound::is_hex64(s));
        let (Some(sha), Some(fp)) = (member("sha"), member("fp")) else { return fault() };
        let Some(left_ms) = body.get("left_ms").and_then(serde_json::Value::as_u64) else { return fault() };
        if fp != self.engine_fp_hex {
            // Once per executor: a worker of another engine would otherwise log on every ask.
            if !self.warned_fp_mismatch.swap(true, std::sync::atomic::Ordering::Relaxed) {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_WORKER,
                    "artifact query: the worker's engine fingerprint {} is not the parent's {}",
                    &fp[..16],
                    &self.engine_fp_hex[..16]
                );
            }
            return fault();
        }
        let failed = |f: &crate::compile_cache::lazy::LazyFailure| {
            let mut fields = serde_json::json!({
                "outcome": "failed",
                "class": crate::compile_cache::lazy::class_name(f.class),
                "detail": f.detail,
                "retry_after": f.retry_after,
            });
            // A refusal for the compiled form's charge says so: the worker answers it as an in-process load does.
            if f.charge {
                fields["charge"] = true.into();
            }
            Answer::Ok { id, fields, tail: std::sync::Arc::from(Vec::new()) }
        };
        // A charge refusal this executor remembers answers without a compile child, as an in-process load does.
        if let Some(f) = self.inner.remembered_charge(sha) {
            return failed(&f);
        }
        let class = if asked.insert(sha.to_string()) { AskClass::First } else { AskClass::Reload };
        let deadline = crate::wasm_exec::request_deadline().map_or(deadline_at, |d| d.min(deadline_at));
        // The worker is untrusted: its time left can only bring the deadline closer.
        let deadline = Instant::now().checked_add(Duration::from_millis(left_ms)).map_or(deadline, |d| d.min(deadline));
        let store = self.inner.store();
        // A component past the upload cap is never held: the store bounds the read itself, and logs it. Any other
        // store error answers missing, so the warn is the operator's only sight of it.
        let load = |s: &str| {
            loaded.set(true);
            crate::store::read_blob(&**store, s, crate::store::BlobClass::Component).inspect_err(|e| {
                if crate::store::blob_oversize_len(e).is_none() {
                    tracing::warn!(target: crate::telemetry::facade::TARGET_WORKER, "artifact accessor: a stored blob could not be read: {e}");
                }
            })
        };
        let got = server.answer(sha, class, &crate::wasm_exec::ring_key_of(principal), Some(deadline), &load);
        match got {
            Got::Entry(bytes) => Answer::Ok { id, fields: serde_json::json!({"outcome": "entry"}), tail: bytes },
            Got::Failed(f) => {
                if f.charge {
                    self.inner.remember_charge(sha, &f);
                }
                failed(&f)
            }
            Got::Missing => Answer::Ok {
                id,
                fields: serde_json::json!({"outcome": "missing"}),
                tail: std::sync::Arc::from(Vec::new()),
            },
        }
    }

    /// The parent's end of the site checks for a call of `route`, whose record here is `dv`; `None` on a host that
    /// registers none.
    fn parent_site<'a>(
        &'a self,
        route: &str,
        dv: &DeployedVerb,
        principal: &Principal,
        http: Option<&HttpRun>,
    ) -> Option<ParentSite<'a>> {
        let registry = self.inner.site_checks()?;
        let (kind, preparable) = Asked::of_record(dv, http.is_some_and(|r| r.rules.is_some()));
        let asked = Asked {
            kind,
            preparable,
            route: route.to_string(),
            bare_read: bare_read(http),
            principal: principal.clone(),
            sender: http.and_then(|r| r.sender.clone()),
            http: http.and_then(|r| r.rules.clone().map(|rules| (rules, r.target.clone()))),
        };
        Some(ParentSite::new(registry, &self.inner, asked))
    }

    fn run_in_worker_inner(
        &self,
        route: &str,
        dv: &DeployedVerb,
        required: Option<VerbKind>,
        principal: &Principal,
        input: Vec<u8>,
        http: Option<&mut HttpRun>,
    ) -> (
        Result<Vec<u8>, InvokeError>,
        u64,
        crate::telemetry::facade::WorkerExit,
        // The worker's OWN native classification of
        // its failure (`WireResponse.outcome`), `None` for every HOST-side
        // failure this function classifies itself (serialize/spawn/stdin/
        // stdout/wait/reader/timeout/decode) — those never reached a worker
        // that could classify anything, so the caller falls back to its own
        // classification for them, exactly as before this field existed.
        Option<crate::telemetry::facade::InvokeOutcome>,
    ) {
        use crate::telemetry::facade::WorkerExit;
        let prepare = phase_timing::stamp();
        static WORKER_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let blob_scope = format!(
            "{}/w{}",
            crate::store::process_blob_scope(),
            WORKER_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let mut site = self.parent_site(route, dv, principal, http.as_deref());
        let req = self.wire_request(route, required, principal, &input, http.as_deref(), &blob_scope);
        let hook_allowance_present = req.hook_allowance.is_some();
        let spawn_owners: std::collections::HashSet<String> =
            req.hook_allowance.iter().flatten().map(|a| a.owner.clone()).collect();
        // The serialized request carries the cache and identity keys, so it is held wiped-on-drop. It is sized
        // exactly first (a counting pass), so writing it never reallocates and leaves a stale,
        // unwiped copy of the key behind in a freed buffer.
        let req_json = {
            let sized = json_len(&req).map(|n| {
                let mut buf = zeroize::Zeroizing::new(Vec::with_capacity(n));
                (serde_json::to_writer(&mut *buf, &req), buf)
            });
            match sized {
                Ok((Ok(()), buf)) => buf,
                Ok((Err(e), _)) | Err(e) => {
                    return (
                        Err(not_started(format!("serialize worker request: {e}"))),
                        0,
                        WorkerExit::SpawnFailed,
                        None,
                    )
                }
            }
        };
        // A request the worker would refuse for its size never spawns one.
        if req_json.len() > WORKER_REQUEST_CAP {
            return (
                Err(host_err(format!("worker request is over the {WORKER_REQUEST_CAP} bytes a worker reads"))),
                0,
                WorkerExit::SpawnFailed,
                None,
            );
        }
        // A server with site checks sends the worker their scopes ahead of the request (ADR-0229).
        let (request_type, scopes) = match &site {
            None => (crate::frames::FrameType::Request, Vec::new()),
            Some(site) => match site.checked_request(&req_json) {
                Ok(head) => (crate::frames::FrameType::CheckedRequest, head),
                Err(e) => {
                    return (Err(not_started(format!("encode the site scopes: {e}"))), 0, WorkerExit::SpawnFailed, None)
                }
            },
        };
        // Taken before the worker exists: a topic deleted after this point may be one the worker wrote to
        // before or after the delete, and only the parent can tell its republish apart (ADR-0156 D8).
        let spawn_mark = self.inner.event_bus().deletion_mark();
        let s0 = self.inner.event_bus().dispatch_mark();
        let prepared = prepare.map(|s| s.stop());
        let command_phase = phase_timing::stamp();
        let mut cmd = self.worker_command();
        let command_built = command_phase.map(|s| s.stop());
        let spawn_phase = phase_timing::stamp();
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return (Err(not_started(format!("spawn worker: {e}"))), 0, WorkerExit::SpawnFailed, None),
        };
        let spawned = spawn_phase.map(|s| s.stop());
        let worker_pid = child.id();
        if let (Some(p), Some(c), Some(s)) = (&prepared, &command_built, &spawned) {
            p.emit(Side::Parent, worker_pid, "prepare", "");
            c.emit(Side::Parent, worker_pid, "command", "");
            s.emit(Side::Parent, worker_pid, "spawn", "");
        }
        let write_phase = phase_timing::stamp();
        #[cfg(test)]
        self.spawned_pids.lock().unwrap().push(child.id());
        // From here on a worker process EXISTS and may write the shared store, so
        // every exit from this function must retire the parent's cached parse of it
        // (ADR-0077 item 2). The guard covers the early I/O failures and the
        // timeout kill below; the happy path fires it explicitly, earlier.
        let mut reap = ReapGuard {
            store: self.inner.store().as_ref(),
            fired: false,
            blob_scope: &blob_scope,
            worker_pid: child.id(),
            clean_exit: false,
        };

        // One deadline covers the request write, every answer and the reply. It is taken as soon as the worker
        // exists, so a worker that never reads its request is cut at the same time as one that never replies.
        let start = Instant::now();
        let deadline_at = start + Duration::from_millis(self.worker_timeout_ms);

        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return (Err(not_started("worker stdio unavailable".into())), 0, WorkerExit::SpawnFailed, None);
        };

        // The request goes out as one `request` or `checked request` frame on a helper thread, so a worker that never
        // reads it cannot hold this thread past the deadline when a large input fills the pipe. stdin stays open for
        // the worker's queries; the thread hands it back. The buffer is wiped when the thread drops it.
        let (wtx, wrx) =
            std::sync::mpsc::sync_channel::<(std::process::ChildStdin, Result<(), crate::frames::FrameError>)>(1);
        let writer = std::thread::Builder::new().name("worker-request".into()).spawn(move || {
            let mut stdin = stdin;
            let res = crate::frames::write_frame_parts(&mut stdin, request_type, &[&scopes[..], &req_json[..]]);
            drop(req_json);
            let _ = wtx.send((stdin, res));
        });
        if let Err(e) = writer {
            let _ = child.kill();
            let _ = child.wait();
            return (Err(not_started(format!("spawn request writer: {e}"))), 0, WorkerExit::SpawnFailed, None);
        }
        let stdin = match wrx.recv_timeout(deadline_at.saturating_duration_since(Instant::now())) {
            Ok((stdin, res)) => {
                if let Err(e) = res {
                    // The child exists, so a failed write (a worker that exited before it read) is not a
                    // spawn failure: the class comes from what the exchange below finds.
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_WORKER,
                        "write worker request: {e} (worker spawned; classifying from its exit)"
                    );
                }
                if let Some(s) = &write_phase {
                    s.emit(Side::Parent, worker_pid, "request_write", "");
                }
                stdin
            }
            Err(_) => {
                // Killing the worker closes the pipe, which ends the blocked write.
                let _ = child.kill();
                let _ = child.wait();
                reap.fire();
                crate::request::mark_unknown_outcome();
                return (Err(InvokeError::Timeout), 0, WorkerExit::Timeout, None);
            }
        };

        // A pairwise query ends the exchange (BadAnswer: its answer is over the cap of 0). An artifact query is
        // served only when the parent holds an artifact server, and otherwise ends it the same way.
        let limit = self.stdout_limit;
        let limits = crate::frames::ExchangeLimits {
            reply_cap: limit,
            pairwise_answer_cap: 0,
            artifact_answer_cap: self.artifact.as_ref().map_or(0, |a| a.answer_cap()),
        };
        // The shas this exchange has asked for: a repeat is a reload, whatever the worker says.
        let mut asked = std::collections::HashSet::new();
        let exchange_phase = phase_timing::stamp();
        // A granted `commit` request moves the kill later, within a cap (ADR-0185); every kill below reads it.
        let kill_at = crate::frames::ExchangeDeadline::with_commit_grace(
            deadline_at,
            crate::frames::COMMIT_GRACE,
            crate::frames::COMMIT_GRACE_CAP,
        );
        let mut ask_site = site.as_mut().map(|site| move |ty, payload, kill_at| site.answer(ty, payload, kill_at));
        let ask_site = ask_site.as_mut().map(|ask| ask as &mut crate::frames::SiteAsk<'_>);
        let query = |q: crate::frames::Query| match q.kind {
            crate::frames::QueryKind::Artifact => {
                self.answer_artifact(q.id, &q.body, principal, &mut asked, deadline_at, worker_pid)
            }
            crate::frames::QueryKind::Pairwise => crate::frames::Answer::Err { id: q.id, code: "internal".to_string() },
        };
        let exchange =
            crate::frames::serve_exchange_with_site(stdout, stdin, kill_at.clone(), &limits, query, ask_site);
        if let Some(s) = &exchange_phase {
            s.emit(Side::Parent, worker_pid, "exchange", "");
        }

        // How the worker left, for the exit class: a signal-killed child (`WorkerExit::Killed`) is told apart
        // from a clean exit with a bad reply (`WorkerExit::DecodeFailed`) only by the OS exit status.
        let mut exit_status: Option<std::process::ExitStatus> = None;
        let mut timed_out = false;
        let out = match exchange {
            Ok(payload) => {
                // The reply is complete. The worker may still be tearing down, so wait for it to exit within the
                // deadline: a kill that lands now still finds the whole reply, which is used.
                let exit_wait = phase_timing::parent(worker_pid, "exit_wait");
                match crate::child_wait::wait_until(&mut child, || kill_at.at()) {
                    Ok(Some(status)) => exit_status = Some(status),
                    Ok(None) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        timed_out = true;
                    }
                    Err(e) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        reap.fire();
                        self.replace_named_marks(&kill_at);
                        crate::request::mark_unknown_outcome();
                        return (Err(no_reply(format!("worker wait: {e}"))), 0, WorkerExit::SpawnFailed, None);
                    }
                }
                drop(exit_wait);
                payload
            }
            Err(e) => {
                use crate::frames::{ExchangeError, FrameError};
                // A worker that closed its stdout without a reply (it crashed, or its answer was lost after it
                // committed) is waited for until the deadline, so a worker that is still running is not cut
                // before it finishes; anything else is a protocol fault and is killed now.
                let eof = matches!(&e, ExchangeError::Frame(FrameError::Io(io)) if io.kind() == std::io::ErrorKind::UnexpectedEof);
                let mut cut_at_deadline = false;
                let until = || if eof { kill_at.at() } else { Instant::now() };
                match crate::child_wait::wait_until(&mut child, until) {
                    Ok(Some(status)) => exit_status = Some(status),
                    Ok(None) => {
                        cut_at_deadline = eof;
                        let _ = child.kill();
                        let _ = child.wait();
                        if eof {
                            log_commit_overrun(worker_pid, &kill_at);
                        }
                    }
                    Err(_) => {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                }
                // A worker that had ended by itself before a hook's time ran out failed; the call is not late.
                let ended_in_hook = site.as_ref().is_some_and(|s| s.cut_in_hook()) && exit_status.is_some();
                // The worker is gone: retire the parent's cached object-index parse BEFORE anything a client
                // could observe depends on it.
                reap.fire();
                // Read before the marks are waited for, so the charge holds the figures read before the kill (ADR-0180).
                let forfeited = kill_at.forfeited();
                self.replace_named_marks(&kill_at);
                crate::request::mark_unknown_outcome();
                if matches!(e, ExchangeError::Deadline) && !ended_in_hook {
                    log_commit_overrun(worker_pid, &kill_at);
                }
                return match e {
                    // The forfeits read before the kill ride in the fuel slot; `charged_fuel` adds them to the limit.
                    ExchangeError::Deadline if !ended_in_hook => {
                        (Err(InvokeError::Timeout), forfeited, WorkerExit::Timeout, None)
                    }
                    _ if cut_at_deadline => (Err(InvokeError::Timeout), forfeited, WorkerExit::Timeout, None),
                    // A reply frame over the limit is refused from its header, so the hook usage in it is never
                    // read: the registrants of hooks it ran are not charged for them. The root verb is charged
                    // its whole fuel limit (see `charged_fuel`).
                    ExchangeError::Frame(FrameError::TooLarge { ty: crate::frames::FrameType::Reply, .. }) => {
                        (Err(over_limit_err(limit)), 0, WorkerExit::DecodeFailed, None)
                    }
                    other => {
                        #[cfg(unix)]
                        let killed_by_signal = exit_status
                            .map(|s| std::os::unix::process::ExitStatusExt::signal(&s).is_some())
                            .unwrap_or(false);
                        #[cfg(not(unix))]
                        let killed_by_signal = false;
                        let exit = if killed_by_signal { WorkerExit::Killed } else { WorkerExit::DecodeFailed };
                        (Err(no_reply(format!("worker exchange: {other}; stderr was inherited"))), 0, exit, None)
                    }
                };
            }
        };

        // The worker is gone: retire the parent's cached object-index parse BEFORE
        // anything a client could observe (the events republished below, the
        // response returned after) can depend on it.
        reap.clean_exit = !timed_out && exit_status.is_some_and(|s| s.success());
        {
            let _reap = phase_timing::parent(worker_pid, "reap");
            reap.fire();
        }
        let _settle = phase_timing::parent(worker_pid, "settle");

        // A worker killed at the deadline may already have written its whole response; that
        // response, with its fuel and hook usage, is used. Only a kill with nothing complete
        // to decode is a timeout.
        if timed_out && serde_json::from_slice::<WireResponse>(&out).is_err() {
            let forfeited = kill_at.forfeited();
            self.replace_named_marks(&kill_at);
            crate::request::mark_unknown_outcome();
            return (Err(InvokeError::Timeout), forfeited, WorkerExit::Timeout, None);
        }
        let resp: WireResponse = match serde_json::from_slice(&out) {
            Ok(r) => r,
            Err(e) => {
                #[cfg(unix)]
                let killed_by_signal =
                    exit_status.map(|s| std::os::unix::process::ExitStatusExt::signal(&s).is_some()).unwrap_or(false);
                #[cfg(not(unix))]
                let killed_by_signal = false;
                self.replace_named_marks(&kill_at);
                crate::request::mark_unknown_outcome();
                let exit = if killed_by_signal { WorkerExit::Killed } else { WorkerExit::DecodeFailed };
                return (Err(no_reply(format!("decode worker response: {e}; stderr was inherited"))), 0, exit, None);
            }
        };
        if resp.unknown_outcome {
            crate::request::mark_unknown_outcome();
        }
        if resp.property_refused {
            crate::request::mark_property_refusal();
        }
        // The worker could not read the store and ran nothing. The answer, detail and `Retry-After` are the
        // parent's own, the ones the in-process executor gives for the same fault.
        if let Some(kind) = resp.store_fault {
            return (Err(kind.refusal()), 0, WorkerExit::Ok, None);
        }
        // The worker ran nothing: its record differed from the pin. The detail is the parent's own.
        if resp.superseded && http.is_some() {
            return (Err(InvokeError::Superseded(SUPERSEDED_DETAIL.to_string())), 0, WorkerExit::Ok, None);
        }
        let consumed = resp.consumed_fuel;
        for (pattern, sha, import) in &resp.unlinkable {
            self.inner.note_worker_unlinkable(pattern, sha, import);
        }
        // Charge each hook the worker ran to its registrant. The worker is host code, but the
        // entries are still checked: only a registrant of a hook deployed when the worker was
        // spawned, or deployed now, is debited (a hook undeployed mid-run is still charged).
        // Without a cap there is nothing to debit and nothing to check.
        if hook_allowance_present && !resp.hook_usage.is_empty() {
            let mut current: Option<std::collections::HashSet<String>> = None;
            let mut ignored = 0usize;
            for (owner, fuel) in &resp.hook_usage {
                if spawn_owners.contains(owner)
                    || current.get_or_insert_with(|| self.inner.hook_owners()).contains(owner)
                {
                    self.inner.quota_debit(owner, *fuel);
                } else {
                    ignored += 1;
                }
            }
            if ignored > 0 {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_WORKER,
                    "worker hook usage ignored: n={ignored} entries name no hook registrant"
                );
            }
        }
        // Republish the worker's events to the PARENT's bus so SSE subscribers see
        // them under process isolation (ADR-0030); the parent assigns the real seq.
        // An HTTP outcome is the worker's answer checked against the parent's own record; a breach is
        // answered 500, and the events publish only when the checked status is below 400 (ADR-0161 D10, D13).
        let ok_body: Option<Vec<u8>> = resp.ok.then(|| unb64(resp.output_b64.as_deref().unwrap_or_default()));
        let mut breach: Option<String> = None;
        let mut events_allowed = true;
        // An HTTP run serves the pinned record's effective type, never the worker's word for it.
        let http_produces = http.as_ref().map(|r| r.produces.clone());
        let mut http = http;
        if let (Some(run), Some(body)) = (http.as_deref_mut(), ok_body.as_ref()) {
            match run.accept(resp.http.as_ref(), body.len()) {
                Ok(a) => {
                    events_allowed = a.status < 400;
                    run.answer = Some(a);
                }
                Err(detail) => {
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_WEBHOOK_AUDIT,
                        "webhook-audit: reason=worker-integrity route={}",
                        crate::egress::escape_field(route)
                    );
                    // The worker may have committed, so the edge accepts its claim rather than releasing it.
                    crate::request::mark_unknown_outcome();
                    events_allowed = false;
                    breach = Some(detail);
                }
            }
        }
        // Held to the hooks' verdict before anything of the reply is published or returned (ADR-0229).
        let mut unjudged: Option<InvokeError> = None;
        let mut judged_type: Option<String> = None;
        if let (Some(site), Some(body), None) = (&site, &ok_body, &breach) {
            let checked = match http.as_deref().filter(|r| r.rules.is_some()).and_then(|r| r.answer.as_ref()) {
                Some(a) => {
                    let media = a.content_type.clone().or_else(|| http_produces.clone().flatten());
                    site.check_reply(body, media.as_deref(), Some((a.status, &a.headers)))
                }
                None => {
                    let media = http_produces.clone().unwrap_or_else(|| resp.ran_produces.clone());
                    site.check_reply(body, media.as_deref(), None)
                }
            };
            match checked {
                Ok(t) => judged_type = t,
                Err(e) => {
                    // The worker may have committed, so the edge accepts its claim rather than releasing it.
                    crate::request::mark_unknown_outcome();
                    events_allowed = false;
                    if let Some(run) = &mut http {
                        run.answer = None;
                    }
                    unjudged = Some(e);
                }
            }
        }
        // A reply whose events are not allowed still carries the host's own `onDelete` boundaries: the worker's
        // delete may have committed, and a missing boundary lets a re-creation replay the earlier owner's history (ADR-0143 D2).
        // Those are recorded with an empty read set and one gap; every other event is dropped.
        let boundaries: Vec<crate::events::CapturedEvent>;
        let worker_events: &[crate::events::CapturedEvent] = if events_allowed {
            &resp.events
        } else {
            boundaries = resp
                .events
                .iter()
                .filter(|e| !e.3 && e.1 == "onDelete" && crate::is_addressable_object_path(&e.0))
                .cloned()
                .collect();
            &boundaries
        };
        let bus = self.inner.event_bus();
        let mut forwarded = 0usize;
        let mut lifecycle = 0usize;
        // One verdict per topic before any publish (ADR-0156 D8, ADR-0158 D7). The deletion term carries the
        // PostgreSQL log's answer; each publish below decides it again under the lock that allocates its seq (the
        // rings' lock in-process, the log's ledger lock with a transport).
        let verdicts = {
            // A topic that is not an object path gets no verdict: the loop drops its events.
            let mut topics: Vec<String> = worker_events
                .iter()
                .filter(|e| crate::wasm_exec::has_addressable_shape(&e.0))
                .map(|e| e.0.clone())
                .collect();
            topics.sort();
            topics.dedup();
            self.inner.late_verdicts(&topics, spawn_mark, s0)
        };
        let mut dropped_deleted = 0usize;
        let mut gapped: std::collections::HashSet<&str> = std::collections::HashSet::new();
        // The delete's gap goes to the delete's readers only, so it must not stand in for the plain gap a
        // re-created object's withheld events owe the topic's current readers.
        let mut delete_gapped: std::collections::HashSet<&str> = std::collections::HashSet::new();
        // Per topic, the seq of the `onDelete` this reply recorded: a later event of the run is measured against
        // it, not the spawn mark, so an object the verb deleted and re-created keeps its `onCreate`.
        let mut own_delete: std::collections::HashMap<&str, Option<u64>> = std::collections::HashMap::new();
        for crate::events::CapturedEvent(topic, name, data, by_verb, read_set, ephemeral) in worker_events {
            // The host's own `onDelete` is the deletion boundary (ADR-0143 D2, ADR-0156 D8): it is always
            // recorded, because the object is already gone and a missing boundary lets a re-creation replay the
            // earlier owner's history. A budget or a read set that would withhold it narrows the set to admit no
            // one instead (ADR-0159).
            if !*by_verb && name == "onDelete" && crate::is_addressable_object_path(topic) {
                let set_len = read_set.as_deref().map_or(0, str::len);
                lifecycle = lifecycle.saturating_add(topic.len() + name.len() + data.len() + set_len);
                // No floor verdict here: the carried set, taken under the delete lock, alone says who is told
                // (ADR-0158 D7).
                let in_budget = data.len() <= crate::events::max_event_data_bytes().saturating_add(topic.len())
                    && lifecycle <= self.lifecycle_limit;
                // A set that is absent, oversized or undecodable admits no one (ADR-0159); the worker is not
                // trusted to have bounded or encoded it.
                let decoded = read_set
                    .as_deref()
                    .filter(|s| s.len() <= crate::events::max_event_data_bytes())
                    .and_then(crate::policy::PreDeleteRead::decode)
                    .map(std::sync::Arc::new)
                    // A reply the parent does not trust to speak for the run has no say over who is told.
                    .filter(|_| events_allowed);
                let narrowed = !in_budget || decoded.is_none();
                let set = match &decoded {
                    Some(d) if !narrowed => d.clone(),
                    _ => std::sync::Arc::new(crate::policy::PreDeleteRead::deny_all()),
                };
                // An empty body is one the worker left out to fit its reply.
                let payload = if !data.is_empty()
                    && data.len() <= crate::events::max_event_data_bytes().saturating_add(topic.len())
                {
                    data.clone()
                } else {
                    serde_json::json!({ "event": "onDelete", "object": topic }).to_string()
                };
                let seq = bus.publish_worker_delete(topic, &payload, set);
                own_delete.insert(topic.as_str(), (seq != 0).then_some(seq));
                // The object is gone, so the gap's readers are those the delete's own read set admits: with no set, none.
                if narrowed && delete_gapped.insert(topic.as_str()) {
                    bus.signal_topic_gap_to(topic, decoded);
                }
                continue;
            }
            // The worker is not trusted to have checked the topic either: `@host/…` is the server's own (ADR-0048). The
            // length is judged below, for a verb's event only.
            if !crate::wasm_exec::has_addressable_shape(topic) {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_EVENTS,
                    "warning: dropping a worker event whose topic is not an object path (topic {})",
                    crate::egress::escape_field(topic)
                );
                continue;
            }
            let mark = match own_delete.get(topic.as_str()).copied() {
                Some(Some(seq)) => seq,
                // The run's own boundary on this topic went unrecorded (a transport append that failed), so
                // nothing after it is published.
                Some(None) => continue,
                None => spawn_mark,
            };
            match verdicts.get(topic) {
                // A topic deleted while the worker ran: whatever it wrote there may predate the delete.
                Some(crate::replay_floor::LateVerdict::Deleted) => {
                    dropped_deleted += 1;
                    continue;
                }
                // Nothing of an ephemeral event is ever replayed, so one dropped owes no gap.
                Some(crate::replay_floor::LateVerdict::Withheld) => {
                    if !ephemeral && gapped.insert(topic.as_str()) {
                        bus.signal_topic_gap(topic);
                    }
                    continue;
                }
                Some(crate::replay_floor::LateVerdict::Deliver) => {}
                // Every topic has a verdict; a missing one withholds rather than delivers.
                None => {
                    if !ephemeral && gapped.insert(topic.as_str()) {
                        bus.signal_topic_gap(topic);
                    }
                    continue;
                }
            }
            // ADR-0120 D2: a worker is not trusted to have validated the name.
            if !crate::events::event_name_is_valid(name) {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_EVENTS,
                    "warning: dropping a worker event with an invalid name (topic {})",
                    crate::egress::escape_field(topic)
                );
                continue;
            }
            // Only a verb's `publish-ephemeral` on an object's topic carries the mark (ADR-0233 D9).
            if *ephemeral && (!*by_verb || !crate::is_addressable_object_path(topic)) {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_EVENTS,
                    "warning: dropping an ephemeral worker event that no verb could have published (topic {})",
                    crate::egress::escape_field(topic)
                );
                continue;
            }
            // The host's own events (the lifecycle announcements of an object write) are not what the
            // caps and the total bound: the in-process path never charges them either. The flag is set
            // by the worker's host code from the call that published, so a guest cannot claim it.
            if !*by_verb {
                // The other unmarked publishes a worker makes are the object write's `onCreate` and `onChange`,
                // built by the host: the payload carries the path once, and a reply's lifecycle events together
                // stay within the across-topic budget. An `onDelete` was handled above.
                let set_len = read_set.as_deref().map_or(0, str::len);
                lifecycle = lifecycle.saturating_add(topic.len() + name.len() + data.len() + set_len);
                let ok = matches!(name.as_str(), "onCreate" | "onChange")
                    && data.len() <= crate::events::max_event_data_bytes().saturating_add(topic.len())
                    && lifecycle <= self.lifecycle_limit;
                if !ok {
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_EVENTS,
                        "warning: dropping an unmarked worker event that is not a bounded lifecycle event (topic {})",
                        crate::egress::escape_field(topic)
                    );
                    continue;
                }
                if !bus.publish_unless_deleted_since(topic, name, data, mark) {
                    dropped_deleted += 1;
                }
                continue;
            }
            // A verb cannot publish the server's own names; the worker refuses them, the parent re-checks.
            if crate::events::RESERVED_EVENT_NAMES.contains(&name.as_str()) {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_EVENTS,
                    "warning: dropping a worker event with a reserved name (topic {})",
                    crate::egress::escape_field(topic)
                );
                continue;
            }
            // Nor on its topic-length check.
            if topic.len() > crate::events::MAX_TOPIC_BYTES {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_EVENTS,
                    "warning: dropping a worker event on a topic over the length cap"
                );
                continue;
            }
            // The worker checked the per-event cap already; the parent does not rely on it.
            let cap = if *ephemeral {
                crate::events::max_ephemeral_data_bytes()
            } else {
                crate::events::max_event_data_bytes()
            };
            if data.len() > cap {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_EVENTS,
                    "warning: dropping a worker event over the event data cap (topic {})",
                    crate::egress::escape_field(topic)
                );
                continue;
            }
            // Nor does it rely on the worker's per-invocation total.
            forwarded = forwarded.saturating_add(topic.len() + name.len() + data.len());
            if forwarded > crate::events::ring_max_bytes() {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_EVENTS,
                    "warning: dropping a worker event past the per-invocation event total (topic {})",
                    crate::egress::escape_field(topic)
                );
                continue;
            }
            let sent = if *ephemeral {
                bus.publish_ephemeral(topic, name, data, Some(mark))
            } else {
                bus.publish_unless_deleted_since(topic, name, data, mark)
            };
            if !sent {
                dropped_deleted += 1;
            }
        }
        if dropped_deleted > 0 {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_EVENTS,
                "warning: dropped {dropped_deleted} worker events on topics deleted while the worker ran"
            );
        }
        // ADR-0158 D11: a worker's commit of a property a `prop:` read matcher names stored `pending`, because
        // it cannot read this bus's counter. Date exactly the objects it reports. The mark is read after the
        // commit, so it bounds every event accepted before it; the run's own events on those topics, its
        // `onDelete` aside, were already dropped above.
        for path in resp.pending_marks.iter().take(crate::events::MAX_PENDING_MARKS) {
            self.inner.replace_pending_replay_floor(path);
        }
        // The type the response is served with is the effective one of the definition the worker RAN.
        if let Some(ctx) = crate::request::current() {
            let ran = http_produces.unwrap_or_else(|| resp.ran_produces.clone());
            ctx.record_ran_produces(judged_type.or(ran));
        }
        if let Some(e) = unjudged {
            (Err(e), consumed, WorkerExit::Ok, None)
        } else if let Some(detail) = breach {
            (
                Err(InvokeError::Refused { code: "invalid-verb-response".to_string(), detail }),
                consumed,
                WorkerExit::Ok,
                None,
            )
        } else if let Some(body) = ok_body {
            if let (Some(audience), Some(ctx)) = (resp.fuel_audience, crate::request::current()) {
                let _ = ctx.measured_fuel.set(crate::request::MeasuredFuel { units: consumed, audience });
            }
            (Ok(body), consumed, WorkerExit::Ok, None)
        } else {
            // The worker's OWN native classification, decoded from its typed
            // wire tag (`WireOutcomeTag`). A worker that produced a
            // DECODABLE `WireResponse` (we are past the decode-failure arm
            // above — the process spoke the protocol) but sent no
            // recognized `outcome` tag is NOT given a second chance to steer
            // the outcome via `code`/`detail` (those can carry a
            // guest-chosen string, e.g. `Guest{code:"forbidden"}` flattened
            // by `invoke_error_parts` — re-deriving from `code` here would
            // reopen exactly the steering hole this classification closes).
            // Ruling: a worker that answered `ok:false` without tagging its
            // own failure is itself a worker failure — always
            // `WorkerFailed`, regardless of `code`. This is `Some(..)`
            // unconditionally, so the `invoke()` call site's
            // `unwrap_or_else` fallback (which still classifies genuine
            // HOST-side failures — spawn/decode/timeout, all of which pass
            // `None` here explicitly, never reaching this arm — from
            // `result` directly) is never reached for this arm.
            let wire_outcome = Some(
                resp.outcome
                    .and_then(WireOutcomeTag::to_invoke_outcome)
                    .unwrap_or(crate::telemetry::facade::InvokeOutcome::WorkerFailed),
            );
            // Only the worker's own code cuts these, so the parent cuts them again.
            let code = truncate_to(resp.code.unwrap_or_else(|| "internal".to_string()), WORKER_CODE_MAX_BYTES);
            // ADR-0214: only the typed value rebuilds a failed verb, so later code sees what it sees
            // in-process. A reply that refused or cut short the run has none.
            let failure = resp
                .failure
                .filter(|_| !resp.superseded && resp.outcome != Some(WireOutcomeTag::Timeout))
                .and_then(|wire| Failure::from_wire(wire, &code));
            let err = match failure {
                Some(failure) => InvokeError::VerbFailed(Box::new(failure)),
                None => {
                    let detail = truncate_to(resp.detail.unwrap_or_default(), WORKER_DETAIL_MAX_BYTES);
                    let detail = crate::failure::worker_detail(&code, detail, self.inner.census_ceiling());
                    match busy_from_wire(resp.busy_retry_after, &code) {
                        Some(retry_after_secs) => InvokeError::Busy { detail, retry_after_secs },
                        None => {
                            InvokeError::Remote { status: resp.status.unwrap_or(500), code, detail, over_limit: false }
                        }
                    }
                }
            };
            (Err(err), consumed, WorkerExit::Ok, wire_outcome)
        }
    }
}

/// The longest `Retry-After` a worker's reply may ask for: the host's own compile refusals name at most a minute.
const BUSY_RETRY_MAX_SECS: u64 = 60;

/// The retry time a worker sends with its host's own [`InvokeError::Busy`] (ADR-0164 D4).
pub(crate) fn busy_to_wire(e: &InvokeError) -> Option<u64> {
    match e {
        InvokeError::Busy { retry_after_secs, .. } => Some(*retry_after_secs),
        _ => None,
    }
}

/// The retry time the parent serves for it, or none when the reply's code is not a busy host's.
fn busy_from_wire(secs: Option<u64>, code: &str) -> Option<u64> {
    secs.filter(|_| code == "unavailable").map(|s| s.clamp(1, BUSY_RETRY_MAX_SECS))
}

/// What a worker run is charged: what it measured, or the root verb's whole fuel limit when the parent
/// had to kill it or refused its reply, since neither reports usage. A kill adds the forfeits its trapped frames
/// reported (`measured` then holds only that sum); a normal reply's measure already includes them.
fn charged_fuel(result: &Result<Vec<u8>, InvokeError>, measured: u64, limit: Option<u64>) -> u64 {
    match (result, limit) {
        (Err(InvokeError::Timeout), Some(l)) => l.saturating_add(measured),
        (Err(InvokeError::Remote { over_limit: true, .. }), Some(l)) => l,
        _ => measured,
    }
}

/// The most of an error's `code` and `detail` a worker puts on the wire.
pub(crate) const WORKER_CODE_MAX_BYTES: usize = 256;
pub(crate) const WORKER_DETAIL_MAX_BYTES: usize = 4096;

/// Cut `s` to at most `max` bytes at a character boundary.
pub(crate) fn truncate_to(mut s: String, max: usize) -> String {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
    s
}

fn host_err(detail: String) -> InvokeError {
    InvokeError::Remote { status: 500, code: "internal".to_string(), detail, over_limit: false }
}

/// What a caller reads when no worker ran the call, or one gave no reply the parent could use.
const WORKER_NOT_STARTED_DETAIL: &str = "the host could not start a worker for this call";
const WORKER_NO_REPLY_DETAIL: &str = "the worker running this call gave no usable reply; the call may have run";

/// `why` holds the operating system's words, so it goes to the operator's log alone.
fn not_started(why: String) -> InvokeError {
    let why = crate::failure::log_safe(&why);
    tracing::error!(target: crate::telemetry::facade::TARGET_WORKER, "{why}");
    host_err(WORKER_NOT_STARTED_DETAIL.to_string())
}

/// `why` may quote the worker, which runs guest code, so its line is never exported (ADR-0100 rule 8).
fn no_reply(why: String) -> InvokeError {
    let why = crate::failure::log_safe(&why);
    tracing::error!(target: crate::telemetry::facade::TARGET_GUEST_WASM, "{why}");
    host_err(WORKER_NO_REPLY_DETAIL.to_string())
}

/// A worker reply the parent refused to read in full. The marker is set here and nowhere a worker's
/// bytes can reach, so the charge in `charged_fuel` never depends on a code or a detail string.
fn over_limit_err(limit: usize) -> InvokeError {
    InvokeError::Remote {
        status: 500,
        code: "internal".to_string(),
        detail: format!("worker reply is over the {limit} bytes the host accepts"),
        over_limit: true,
    }
}

impl Executor for ProcessExecutor {
    fn identity_disclosed(&self) -> bool {
        self.inner.identity_disclosed()
    }
    // The parent's own registry and data plane are the inner executor's, so its refusal is the parent's.
    fn restore_refusal(&self) -> Option<InvokeError> {
        self.inner.restore_refusal()
    }
    // Every look-up reads that registry too.
    fn lookup_note(&self) -> u64 {
        self.inner.lookup_note()
    }
    fn miss_refusal(&self, note: u64) -> Option<InvokeError> {
        self.inner.miss_refusal(note)
    }
    // State + management plane stay in the parent process.
    #[cfg(test)]
    fn deploy(&self, route: &str, wasm: &[u8], opts: DeployOptions) -> Result<DeployInfo, DeployError> {
        self.inner.deploy(route, wasm, opts)
    }
    #[cfg(test)]
    fn deploy_source(&self, route: &str, source: &[u8], opts: DeployOptions) -> Result<DeployInfo, DeployError> {
        self.inner.deploy_source(route, source, opts)
    }
    fn prepare_source_trusted(
        &self,
        route: &str,
        source: &[u8],
        opts: &DeployOptions,
    ) -> Result<crate::wasm_exec::PreparedDeploy, DeployError> {
        self.inner.prepare_source_trusted(route, source, opts)
    }
    fn withdraw_script_runtime(&self, media_type: &str) {
        self.inner.withdraw_script_runtime(media_type)
    }
    fn prepare_deploy(
        &self,
        route: &str,
        bytes: &[u8],
        want_wasm: bool,
        opts: &DeployOptions,
    ) -> Result<crate::wasm_exec::PreparedDeploy, DeployError> {
        self.inner.prepare_deploy(route, bytes, want_wasm, opts)
    }
    fn deploy_compiler(&self) -> Option<crate::compile_cache::DeployCompiler> {
        self.inner.deploy_compiler()
    }
    fn precheck_deploy(&self, route: &str, opts: &DeployOptions) -> Result<(), DeployError> {
        self.inner.precheck_deploy(route, opts)
    }
    fn prepare_deploy_compiled(
        &self,
        route: &str,
        bytes: &[u8],
        opts: &DeployOptions,
        component: crate::compile_cache::Loaded,
    ) -> Result<crate::wasm_exec::PreparedDeploy, DeployError> {
        self.inner.prepare_deploy_compiled(route, bytes, opts, component)
    }
    #[cfg(test)]
    fn deploy_closure_gate(&self) {
        self.inner.deploy_closure_gate()
    }
    fn commit_deploy(
        &self,
        route: &str,
        bytes: &[u8],
        prepared: crate::wasm_exec::PreparedDeploy,
        opts: DeployOptions,
    ) -> Result<DeployInfo, DeployError> {
        self.inner.commit_deploy(route, bytes, prepared, opts)
    }
    fn register_script_runtime(
        &self,
        media_type: &str,
        wasm: &[u8],
    ) -> Result<String, crate::wasm_exec::RunnerRegisterError> {
        self.inner.register_script_runtime(media_type, wasm)
    }
    fn descriptors(&self) -> Vec<VerbInfo> {
        self.inner.descriptors()
    }
    fn script_languages(&self) -> Vec<String> {
        self.inner.script_languages()
    }
    fn object_delete_supported(&self) -> bool {
        self.inner.object_delete_supported()
    }
    fn resolve_kind(&self, route: &str) -> Option<VerbKind> {
        self.inner.resolve_kind(route)
    }
    fn resolve_defining_route(&self, route: &str) -> Option<String> {
        self.inner.resolve_defining_route(route)
    }
    // The parent holds the registry and the quota ledger, so no worker round trip is made.
    fn query_refusal(
        &self,
        route: &str,
        required: VerbKind,
        principal: &Principal,
        account: &CostAccount,
        q: &crate::query_params::ParsedQuery,
    ) -> Option<InvokeError> {
        self.inner.query_refusal(route, required, principal, account, q)
    }
    fn verb_policy(&self, route: &str) -> Option<Policy> {
        self.inner.verb_policy(route)
    }
    fn invoker_via(&self, route: &str) -> Vec<String> {
        self.inner.invoker_via(route)
    }
    fn verb_registration_at(&self, route: &str) -> Option<crate::executors::ExactRegistration> {
        self.inner.verb_registration_at(route)
    }
    fn absent_delete_removes(&self, route: &str, principal: &Principal) -> bool {
        self.inner.absent_delete_removes(route, principal)
    }
    fn native_write_conflict(
        &self,
        route: &str,
        write: crate::registry::NativeWrite,
    ) -> Option<crate::registry::NativeConflict> {
        self.inner.native_write_conflict(route, write)
    }
    fn try_verb_code(&self, route: &str) -> std::io::Result<Option<(Vec<u8>, String)>> {
        self.inner.try_verb_code(route)
    }
    fn try_verb_source(&self, route: &str) -> std::io::Result<Option<(Vec<u8>, String, String)>> {
        self.inner.try_verb_source(route)
    }
    fn try_verb_history(&self, route: &str) -> std::io::Result<Option<crate::store::DeploymentRecord>> {
        self.inner.try_verb_history(route)
    }
    fn verb_info(&self, route: &str) -> Option<VerbInfo> {
        self.inner.verb_info(route)
    }
    fn set_advertised_features(&self, features: std::sync::Arc<std::collections::BTreeSet<String>>) {
        self.inner.set_advertised_features(features)
    }
    fn advertised_features(&self) -> Option<std::sync::Arc<std::collections::BTreeSet<String>>> {
        self.inner.advertised_features()
    }
    fn trusted_authors(&self) -> Option<&crate::policy::TrustedAuthors> {
        self.inner.trusted_authors()
    }
    fn replace_code(
        &self,
        route: &str,
        wasm: &[u8],
        deployed_by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
        hint: Option<crate::wasm_exec::PreparedReplace>,
    ) -> Option<Result<DeployInfo, DeployError>> {
        self.inner.replace_code(route, wasm, deployed_by, via, hint)
    }
    fn replace_source(
        &self,
        route: &str,
        source: &[u8],
        media_type: &str,
        deployed_by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
        hint: Option<crate::wasm_exec::PreparedReplace>,
    ) -> Option<Result<DeployInfo, DeployError>> {
        self.inner.replace_source(route, source, media_type, deployed_by, via, hint)
    }
    fn code_target(&self, route: &str) -> std::io::Result<Option<crate::wasm_exec::CodeTarget>> {
        self.inner.code_target(route)
    }
    fn prepare_override(
        &self,
        from: &crate::wasm_exec::InheritedDefinition,
        copy: &crate::wasm_exec::OverrideWrite,
        bytes: &[u8],
    ) -> Option<crate::wasm_exec::PreparedReplace> {
        self.inner.prepare_override(from, copy, bytes)
    }
    fn commit_override(
        &self,
        from: &crate::wasm_exec::InheritedDefinition,
        copy: &crate::wasm_exec::OverrideWrite,
        bytes: &[u8],
        hint: Option<crate::wasm_exec::PreparedReplace>,
    ) -> Result<crate::wasm_exec::Overridden, DeployError> {
        self.inner.commit_override(from, copy, bytes, hint)
    }
    fn prepare_replace(
        &self,
        route: &str,
        bytes: &[u8],
        media_type: Option<&str>,
    ) -> Option<crate::wasm_exec::PreparedReplace> {
        self.inner.prepare_replace(route, bytes, media_type)
    }
    fn prepare_rollback(
        &self,
        route: &str,
        target_sha256: &str,
        target_source_sha256: Option<&str>,
        target_source_media_type: Option<&str>,
    ) -> Option<crate::wasm_exec::PreparedReplace> {
        self.inner.prepare_rollback(route, target_sha256, target_source_sha256, target_source_media_type)
    }
    fn set_policy(
        &self,
        route: &str,
        policy: Policy,
        deployed_by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
    ) -> Option<Result<(), DeployError>> {
        self.inner.set_policy(route, policy, deployed_by, via)
    }
    fn set_policy_hinted(
        &self,
        route: &str,
        policy: Policy,
        invoker_via: Option<Vec<String>>,
        deployed_by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
        hint: Option<crate::wasm_exec::PreparedReplace>,
    ) -> Option<Result<(), DeployError>> {
        self.inner.set_policy_hinted(route, policy, invoker_via, deployed_by, via, hint)
    }
    fn compile_scheduler(&self) -> Option<std::sync::Arc<crate::compile_cache::sched::Scheduler>> {
        self.inner.compile_scheduler()
    }
    fn plan_policy_digest(&self, route: &str) -> Option<crate::compile_cache::StoredDigest> {
        self.inner.plan_policy_digest(route)
    }
    fn plan_rollback_digest(
        &self,
        route: &str,
        target_sha256: &str,
        target_source_sha256: Option<&str>,
        target_source_media_type: Option<&str>,
    ) -> Result<Option<crate::compile_cache::StoredDigest>, DeployError> {
        self.inner.plan_rollback_digest(route, target_sha256, target_source_sha256, target_source_media_type)
    }
    fn read_stored_blob(&self, digest: &crate::compile_cache::StoredDigest) -> Option<Vec<u8>> {
        self.inner.read_stored_blob(digest)
    }
    fn verb_props(&self, route: &str) -> Option<Vec<crate::store::PropertyDefRecord>> {
        self.inner.verb_props(route)
    }
    fn set_properties(
        &self,
        route: &str,
        props: Vec<crate::store::PropertyDefRecord>,
        writer: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
    ) -> Option<Result<crate::executors::PropsWrite, DeployError>> {
        self.inner.set_properties(route, props, writer, via)
    }
    fn visit_property_overlaps(
        &self,
        rec: &crate::store::DeploymentRecord,
        visit: &mut dyn FnMut(crate::executors::DeclarationOverlap),
    ) -> std::io::Result<()> {
        self.inner.visit_property_overlaps(rec, visit)
    }
    fn reown(
        &self,
        route: &str,
        from: &str,
        to: &str,
    ) -> Option<Result<crate::executors::ReownVerbOutcome, DeployError>> {
        self.inner.reown(route, from, to)
    }
    fn rollback(
        &self,
        route: &str,
        target_sha256: &str,
        target_source_sha256: Option<&str>,
        target_source_media_type: Option<&str>,
        deployed_by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
        hint: Option<crate::wasm_exec::PreparedReplace>,
    ) -> Option<Result<DeployInfo, DeployError>> {
        self.inner.rollback(
            route,
            target_sha256,
            target_source_sha256,
            target_source_media_type,
            deployed_by,
            via,
            hint,
        )
    }
    fn remove(&self, route: &str) -> Option<Result<(), DeployError>> {
        self.inner.remove(route)
    }
    fn reload_route(&self, route: &str) {
        // The registry lives in the parent (the worker re-reads the store per
        // invocation), so cross-node reload targets `inner` (ADR-0050).
        self.inner.reload_route(route)
    }
    fn refresh_held(&self, route: &str) -> std::io::Result<()> {
        self.inner.refresh_held(route)
    }
    fn refresh_held_repairing(&self, route: &str, may_repair: crate::executors::MayRepair<'_>) -> std::io::Result<()> {
        self.inner.refresh_held_repairing(route, may_repair)
    }
    fn refresh_definitions(&self, route: &str) -> std::io::Result<()> {
        self.inner.refresh_definitions(route)
    }
    fn reload_all(&self) {
        self.inner.reload_all()
    }
    fn reset(&self) -> Result<(), InvokeError> {
        // Parent-side state only: workers are spawned per invocation and open a
        // fresh `FsStore` over the (now wiped + re-bootstrapped) data dir, so
        // they observe the reset with no extra coordination.
        self.inner.reset()
    }
    fn checkpoint(&self, dest: &std::path::Path) -> std::io::Result<()> {
        // The durable store lives in the parent (workers open their own handle
        // per invocation), so the parent-side copy IS the checkpoint.
        self.inner.checkpoint(dest)
    }
    // The object data plane is parent-side state (the registry + store live in
    // the parent), so it delegates to `inner` rather than a worker.
    #[cfg(test)]
    fn object_get(&self, object_path: &str, principal: &Principal) -> Option<crate::store::Attrs> {
        self.inner.object_get(object_path, principal)
    }
    fn object_get_checked(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<crate::store::Attrs>, InvokeError> {
        self.inner.object_get_checked(object_path, principal)
    }
    fn object_get_repr(
        &self,
        object_path: &str,
        principal: &Principal,
        pre: Option<&crate::Preconditions>,
    ) -> crate::executors::ObjectRepr {
        // Data plane runs in the parent (shared store) — delegate to the in-process
        // executor for the single-read representation.
        self.inner.object_get_repr(object_path, principal, pre)
    }
    fn object_put(
        &self,
        object_path: &str,
        principal: &Principal,
        incoming: crate::store::Attrs,
        pre: Option<crate::Preconditions>,
    ) -> Result<bool, InvokeError> {
        // The trait methods, so an isolating host makes the same entry check as the in-process one.
        Executor::object_put(&self.inner, object_path, principal, incoming, pre)
    }
    fn object_put_origin(
        &self,
        object_path: &str,
        principal: &Principal,
        incoming: crate::store::Attrs,
        removals: std::collections::BTreeSet<String>,
        pre: Option<crate::Preconditions>,
        origin: crate::ancestry_guard::CreateOrigin,
    ) -> Result<bool, InvokeError> {
        Executor::object_put_origin(&self.inner, object_path, principal, incoming, removals, pre, origin)
    }
    // Parent-side state (ADR-0087): the backend is only on the parent's executor.
    fn secrets(&self) -> &crate::wasm_exec::ExecCtx {
        self.inner.secrets()
    }
    #[allow(clippy::too_many_arguments)]
    fn query_objects(
        &self,
        prefix: &str,
        order_by: Option<&str>,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: usize,
        token: Option<&str>,
        principal: &Principal,
    ) -> Result<(Vec<crate::store::QueryObject>, Option<String>), crate::PageTokenError> {
        // The data plane runs in the PARENT (shared store), so delegate directly to
        // the in-process executor — no worker round-trip (ADR-0050 Phase 8).
        self.inner.query_objects(prefix, order_by, descending, predicate, limit, token, principal)
    }
    fn list_page(
        &self,
        prefix: &str,
        filter: Option<(&str, &str)>,
        mask: &std::collections::BTreeSet<String>,
        limit: usize,
        token: Option<&str>,
        principal: &Principal,
        deadline: Option<std::time::Instant>,
    ) -> Result<(Vec<crate::store::ListedObject>, Option<String>), crate::PageTokenError> {
        self.inner.list_page(prefix, filter, mask, limit, token, principal, deadline)
    }
    fn object_put_blob_origin(
        &self,
        object_path: &str,
        principal: &Principal,
        content_type: &str,
        bytes: Vec<u8>,
        pre: Option<crate::Preconditions>,
        origin: crate::ancestry_guard::CreateOrigin,
    ) -> std::result::Result<bool, InvokeError> {
        Executor::object_put_blob_origin(&self.inner, object_path, principal, content_type, bytes, pre, origin)
    }
    fn object_get_blob_checked(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<(String, Vec<u8>)>, InvokeError> {
        self.inner.object_get_blob_checked(object_path, principal)
    }
    fn quota_egress_exceeded(&self, tenant: &str) -> Option<crate::quota::QuotaHit> {
        // Quota accounting over the parent's own ledger — never a worker
        // round-trip, exactly like the storage dimension.
        self.inner.quota_egress_exceeded(tenant)
    }
    fn quota_debit_egress(&self, tenant: &str, bytes: u64, wall_ms: u64) {
        self.inner.quota_debit_egress(tenant, bytes, wall_ms)
    }
    fn object_get_for_use(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<(crate::store::Attrs, Vec<crate::wasm_exec::Withheld>)>, InvokeError> {
        self.inner.object_get_for_use(object_path, principal)
    }
    fn object_own_policy_raw(&self, object_path: &str) -> std::result::Result<Option<String>, InvokeError> {
        // A stored-attribute read over already-committed shared-store state, not
        // verb execution — safe to answer in-process, exactly like
        // `object_directly_readable_checked` below.
        self.inner.object_own_policy_raw(object_path)
    }
    fn object_directly_readable_checked(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<bool, InvokeError> {
        // A policy check over already-committed shared-store state, not verb
        // execution — safe to answer in-process, exactly like `object_get_blob_checked`.
        self.inner.object_directly_readable_checked(object_path, principal)
    }
    fn object_verb_write_allowed_checked(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<bool, InvokeError> {
        self.inner.object_verb_write_allowed_checked(object_path, principal)
    }
    fn object_governance_fault(&self, object_path: &str) -> bool {
        self.inner.object_governance_fault(object_path)
    }
    #[cfg(test)]
    fn replay_floor(&self, topic: &str) -> std::result::Result<u64, InvokeError> {
        // A stored-state read over committed shared-store state, not verb execution.
        self.inner.replay_floor(topic)
    }
    fn judged_topic_read(
        &self,
        topic: &str,
        reader: Option<&Principal>,
        dated: bool,
        first: &mut dyn FnMut(),
    ) -> std::result::Result<crate::executors::TopicRead, InvokeError> {
        self.inner.judged_topic_read(topic, reader, dated, first)
    }
    fn readers_can_read(&self, object_path: &str, principal: &Principal) -> crate::policy::Decision {
        self.inner.readers_can_read(object_path, principal)
    }
    fn object_owner(&self, object_path: &str) -> std::result::Result<Option<String>, InvokeError> {
        self.inner.object_owner(object_path)
    }
    fn object_policy(
        &self,
        object_path: &str,
        principal: &Principal,
        raw: bool,
    ) -> std::result::Result<Option<crate::executors::PolicyReadback>, InvokeError> {
        self.inner.object_policy(object_path, principal, raw)
    }
    fn object_access(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<crate::executors::ObjectAccess>, InvokeError> {
        self.inner.object_access(object_path, principal)
    }
    fn object_provenance(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<serde_json::Value>, InvokeError> {
        self.inner.object_provenance(object_path, principal)
    }
    fn accessor_read_advisory(
        &self,
        route: &str,
        caller: &Principal,
        anonymous_only: bool,
    ) -> Option<crate::executors::AccessorAdvisory> {
        self.inner.accessor_read_advisory(route, caller, anonymous_only)
    }
    fn hook_reader_gap(&self, route: &str, owner: &str) -> bool {
        self.inner.hook_reader_gap(route, owner)
    }
    fn object_delete(
        &self,
        object_path: &str,
        principal: &Principal,
        cascade: bool,
        pre: Option<&crate::Preconditions>,
    ) -> Result<(), InvokeError> {
        Executor::object_delete(&self.inner, object_path, principal, cascade, pre)
    }
    fn verb_creation_gate(&self, route: &str, owner: &str) -> Result<(), crate::quota::VerbCapRefusal> {
        self.inner.verb_creation_gate(route, owner)
    }
    fn quota_exceeded(&self, tenant: &str) -> Option<crate::quota::QuotaHit> {
        self.inner.quota_exceeded(tenant)
    }
    fn quota_debit(&self, tenant: &str, fuel: u64) {
        self.inner.quota_debit(tenant, fuel)
    }

    // Execution is delegated to an isolated worker process.
    fn invoke(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &Principal,
        input: Vec<u8>,
    ) -> Result<Vec<u8>, InvokeError> {
        self.invoke_keyed(route, required, principal, input, &CostAccount::principal(principal.label()), None)
    }

    // The entry's account keys the parent-side quota; the worker runs the same tree as `invoke`.
    fn invoke_http(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &Principal,
        input: Vec<u8>,
        entry: crate::http_verb::frame::HttpEntry,
    ) -> Result<crate::http_verb::frame::HttpOutcome, InvokeError> {
        let account = entry.cost_account(principal.label());
        let mut run = HttpRun::new(&self.inner, route, &entry, required, principal)?;
        let body = self.invoke_keyed(route, required, principal, input, &account, Some(&mut run))?;
        // The response is what the parent checked, never what the worker's reply claims.
        let a = run.answer.take().unwrap_or(WireHttp {
            status: 200,
            headers: Vec::new(),
            content_type: None,
            location: None,
        });
        Ok(crate::http_verb::frame::HttpOutcome {
            status: a.status,
            headers: a.headers,
            content_type: a.content_type,
            body,
        })
    }
}

impl ProcessExecutor {
    /// `Executor::invoke` with the parent-side quota keyed on `account`.
    fn invoke_keyed(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &Principal,
        input: Vec<u8>,
        account: &CostAccount,
        mut http: Option<&mut HttpRun>,
    ) -> Result<Vec<u8>, InvokeError> {
        // The in-process order (ADR-0138 D7): the registry's own refusal, the route, the method, the quota.
        if let Some(e) = self.inner.restore_refusal() {
            return Err(e);
        }
        // An absent route has no span, and no worker is spawned for it.
        let (dv, route_pattern) = self.inner.resolve_call(route)?;
        // ADR-0100 D4: `WasmtimeExecutor::invoke`'s `restact.policy` pre-check and `restact.invoke` span, which
        // this seam takes under process isolation. Observability only: the worker enforces the policy.
        let policy_span = crate::telemetry::facade::policy_span();
        let caller_kind = crate::telemetry::facade::caller_kind_in_request(principal);
        let mut may_execute = false;
        let span = {
            let _policy_entered = policy_span.enter();
            let exec_readers = crate::executors::ExecutorReaders(&self.inner);
            let readers_resolver = crate::request::RequestScopedReaders(&exec_readers);
            if dv.policy.allows(Action::Execute, principal, &readers_resolver).admits() {
                may_execute = true;
                crate::telemetry::facade::record_policy_allow(&policy_span);
            } else {
                crate::telemetry::facade::record_policy_deny(
                    &policy_span,
                    crate::telemetry::facade::PolicyDenyReason::Policy,
                );
            }
            crate::telemetry::facade::invoke_span(
                &route_pattern,
                dv.kind.as_str(),
                crate::telemetry::facade::verb_tier(&dv.source_media_type),
                0,
                caller_kind,
            )
        };
        let _entered = span.enter();
        let metric_start = std::time::Instant::now();
        let verb_kind = dv.kind.as_str();
        let verb_tier = crate::telemetry::facade::verb_tier(&dv.source_media_type);
        let record_outcome = |outcome: crate::telemetry::facade::InvokeOutcome| {
            crate::telemetry::facade::record_invoke_outcome(&span, outcome);
            crate::telemetry::facade::record_invoke_duration_metric(
                &route_pattern,
                verb_kind,
                verb_tier,
                outcome,
                caller_kind,
                metric_start.elapsed().as_secs_f64(),
            );
        };
        let refuse = |e: InvokeError| {
            let result = Err(e);
            record_outcome(crate::telemetry::facade::invoke_outcome(&result));
            result
        };
        if required.is_some_and(|k| k != dv.kind) {
            return refuse(InvokeError::MethodMismatch(dv.kind));
        }
        // Quota stays parent-side: fail-closed before dispatch.
        if let Some(mut hit) = self.inner.quota_exceeded_account(account) {
            hit.pre_run = true;
            return refuse(InvokeError::Quota(hit));
        }
        // A declared header the request got wrong, or a policy that could not be decided, is answered after
        // the quota check.
        if let Some(refusal) = http.as_deref_mut().and_then(|h| h.refusal.take()) {
            return refuse(refusal);
        }
        // The worker reports the fuel its tree consumed; debit it here so the
        // per-tenant compute (denial-of-wallet) cap is enforced under process
        // isolation, not just the call-count cap (SEC-H2 / ADR-0019).
        // A stored verb already known not to link is answered here, without a worker, once the
        // caller is allowed to execute it (the worker applies the policy first, too).
        let known = if may_execute { self.inner.known_unlinkable(route, required) } else { None };
        let (result, consumed_fuel, wire_outcome) = match known {
            Some(e) => (Err(e), 0, None),
            None => self.run_in_worker(route, &dv, required, principal, input, http),
        };
        // ADR-0138 D7: the parent never takes a worker's word over its own registry, which resolved the route.
        // A call racing a deploy gets the fail-closed `not-found`, keyed on the code alone.
        let result = match result {
            Err(InvokeError::Remote { code, detail, .. }) if crate::wasm_exec::is_not_deployed_code(&code) => {
                Err(InvokeError::Remote { status: 404, code: "not-found".into(), detail, over_limit: false })
            }
            other => other,
        };
        // A kill reports no usage: charge the root limit plus the forfeits read before it (ADR-0180). The span and
        // fuel metric record `consumed_fuel`, which on a kill is that forfeit sum, as in-process.
        let charged_fuel = charged_fuel(&result, consumed_fuel, Some(dv.limits.fuel));
        self.inner.quota_debit_account(account, charged_fuel);
        // restact#976: the worker's own wall-limit stop (its typed outcome tag, not a code a guest could
        // choose) is the same `Timeout` the in-process executor answers. The charge above stays what
        // the worker measured.
        let result = match result {
            Err(InvokeError::Remote { .. })
                if matches!(wire_outcome, Some(crate::telemetry::facade::InvokeOutcome::Timeout)) =>
            {
                Err(InvokeError::Timeout)
            }
            other => other,
        };
        // The worker's classification was made on the typed error, before it became a `code` a guest could
        // choose. Only host-side failures that reached no worker are re-derived here.
        record_outcome(wire_outcome.unwrap_or_else(|| crate::telemetry::facade::invoke_outcome(&result)));
        crate::telemetry::facade::record_invoke_fuel(&span, consumed_fuel);
        crate::telemetry::facade::record_invoke_fuel_metric(&route_pattern, verb_kind, consumed_fuel);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{FsStore, Store};
    use crate::tests::BlobUnbounded;
    use crate::wasm_exec::Limits;
    use std::collections::{BTreeMap, HashSet};
    use std::sync::Arc;

    /// An HTTP run for an action verb with no redirect grant, whose root frame answered a request to `target`.
    fn http_run(target: &str) -> HttpRun {
        HttpRun {
            wire: WireHttpEntry {
                method: "POST".to_string(),
                kind: "http".to_string(),
                mark: None,
                cost_account: None,
                pin: None,
                redirect_origins: Vec::new(),
                target: target.to_string(),
                fields: Vec::new(),
                query: Vec::new(),
            },
            rules: Some(crate::http_verb::frame::FrameRules {
                kind: VerbKind::Action,
                verb_name: Some("place".to_string()),
                grant: crate::http_verb::response::RedirectGrant::None,
                listed_origins: Vec::new(),
                declared_types: Vec::new(),
                request_headers: Vec::new(),
                request_query: Vec::new(),
            }),
            produces: None,
            refusal: None,
            target: target.to_string(),
            answer: None,
            sender: None,
            bare_read: false,
            operator_unchosen: false,
        }
    }

    fn created(resolved: &str, text: Option<String>) -> WireHttp {
        WireHttp {
            status: 201,
            headers: vec![("location".to_string(), resolved.to_string())],
            content_type: None,
            location: text,
        }
    }

    /// The worker checks header sizes against a masked target (ADR-0207), so a reference resolved against it must be
    /// as long as one resolved against the request's own, or the two checks disagree at the limit.
    #[test]
    fn a_masked_query_resolves_to_the_same_length_as_the_requests_own() {
        use crate::http_verb::response::{check_location_at, RedirectGrant};
        for query in ["q='''", "q=\x7f", "q=é€𝄞", "q=[]{}|", "q=%2", "q=a b\"<>", ""] {
            let target = format!("/act/c:place?{query}");
            let len = |t: &str| check_location_at("#f", RedirectGrant::None, &[], t).unwrap().len();
            let masked = masked_query(&target);
            assert_eq!(len(&masked), len(&target), "{query:?} masked as {masked}");
        }
    }

    #[test]
    fn the_parent_serves_its_own_resolution_of_a_workers_location_text() {
        let run = http_run("/act/a/c:place");
        let served = run.accept(Some(&created("/evil", Some("x".to_string()))), 0).unwrap();
        assert_eq!(served.headers, vec![("location".to_string(), "/act/a/x".to_string())]);
        assert_eq!(served.location, None, "the served response never carries the worker's text");
    }

    #[test]
    fn a_worker_location_that_resolves_to_a_double_slash_path_is_a_breach() {
        let run = http_run("/act/c:place");
        // From /act/c:place, `..//x` resolves to `//x`, a network-path reference the parent must not send.
        let e = run.accept(Some(&created("/ok", Some("..//x".to_string()))), 0).unwrap_err();
        assert!(e.contains("//"), "{e}");
        // A resolved value sent without its text is judged as text, so a forged one is refused too.
        assert!(run.accept(Some(&created("//evil.example/", None)), 0).is_err());
    }

    #[test]
    fn a_worker_location_text_over_the_bound_is_a_breach() {
        let run = http_run("/act/c:place");
        let at = format!("a{}", "b".repeat(2047));
        assert!(run.accept(Some(&created("/ok", Some(at))), 0).is_ok());
        let over = "b".repeat(2049);
        let e = run.accept(Some(&created("/ok", Some(over))), 0).unwrap_err();
        assert!(e.contains("2048"), "{e}");
    }

    #[test]
    fn wire_request_round_trips_cases() {
        fn wire_request_round_trips_full_principal_incl_groups() {
            // The worker reconstructs the principal from WireRequest; every matcher
            // input (scopes/roles/groups/claims) must survive the JSON hop so policy
            // matchers behave identically under process isolation (ADR-0032).
            let mut claims = BTreeMap::new();
            claims.insert("dept".to_string(), "eng".to_string());
            let req = WireRequest {
                root: "obj:verb".to_string(),
                input_b64: b64(b"hi"),
                principal: Some("alice".to_string()),
                required: Some("action".to_string()),
                scopes: vec!["read".to_string(), "write".to_string()],
                roles: vec!["editor".to_string()],
                groups: vec!["platform".to_string(), "oncall".to_string()],
                claims,
                actor: None,
                write_scope: None,
                firing: false,
                firing_target_owner: None,
                bare_read: false,
                operator_unchosen: false,
                artifact_key_b64: None,
                artifact_answer_cap: 0,
                identity_key_b64: None,
                identity_disclose_real: false,
                identity_claims: Vec::new(),
                loaded_components_max_bytes: default_loaded_bound(),
                hook_allowance: None,
                deadline_unix_ms: None,
                advertised_features: None,
                blob_scope: String::new(),
                replay_epoch: None,
                parent_persists_history: false,
                egress_connector_prefix: Some("connectors/".to_string()),
                http_entry: None,
                parent_pid: 0,
                confinement: Default::default(),
                refused_subjects: vec!["sam".to_string()],
            };
            let json = serde_json::to_string(&req).unwrap();
            let back: WireRequest = serde_json::from_str(&json).unwrap();
            assert_eq!(back.egress_connector_prefix.as_deref(), Some("connectors/"));
            assert_eq!(back.groups, vec!["platform".to_string(), "oncall".to_string()]);
            assert_eq!(back.roles, vec!["editor".to_string()]);
            assert_eq!(back.scopes, vec!["read".to_string(), "write".to_string()]);
            assert_eq!(back.claims.get("dept").map(String::as_str), Some("eng"));
            // An older wire payload without `groups` defaults to empty (serde default).
            let legacy = r#"{"root":"o:v","input_b64":"","principal":null,"required":null,
                "scopes":[],"roles":[],"claims":{}}"#;
            let back: WireRequest = serde_json::from_str(legacy).unwrap();
            assert!(back.groups.is_empty());
            assert!(back.egress_connector_prefix.is_none());
        }
        /// ADR-0187: the call tree's write scope rides the request as its canonical text, and a request without one
        /// stays byte-identical to what the parent sent before the feature.
        fn the_worker_request_carries_the_write_scope_when_there_is_one() {
            let bare =
                r#"{"root":"o:v","input_b64":"","principal":null,"required":null,"scopes":[],"roles":[],"claims":{}}"#;
            let req: WireRequest = serde_json::from_str(bare).unwrap();
            assert_eq!(req.write_scope, None, "an older or unscoped payload has no scope");
            assert!(
                serde_json::to_value(&req).unwrap().get("write_scope").is_none(),
                "an unscoped request names no member"
            );

            let scoped = r#"{"root":"o:v","input_b64":"","principal":null,"required":null,"scopes":[],"roles":[],"claims":{},"write_scope":"\"ws/1\", \"ws/2\""}"#;
            let req: WireRequest = serde_json::from_str(scoped).unwrap();
            assert_eq!(req.write_scope.as_deref(), Some(r#""ws/1", "ws/2""#));
            let again: WireRequest = serde_json::from_value(serde_json::to_value(&req).unwrap()).unwrap();
            assert_eq!(again.write_scope, req.write_scope, "the text survives a round trip");
        }
        /// The parent fills the member from the scope the invoke on this thread carries, beside the actor.
        fn the_parent_fills_the_wire_scope_from_the_invoke_it_is_running() {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
            let inner = WasmtimeExecutor::new(store).unwrap();
            let pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
            let wire =
                |pe: &ProcessExecutor| pe.wire_request("o:v", None, &Principal::anonymous(), b"", None, "").write_scope;
            assert_eq!(wire(&pe), None, "no scope on the thread, none on the wire");
            let ws = Arc::new(crate::write_scope::WriteScope::parse_value(r#""ws/1", "ws/2""#).unwrap());
            assert_eq!(
                crate::write_scope::with_invoke_write_scope(Some(ws), || wire(&pe)).as_deref(),
                Some(r#""ws/1", "ws/2""#)
            );
            let none = Arc::new(crate::write_scope::WriteScope::parse_value("none").unwrap());
            assert_eq!(crate::write_scope::with_invoke_write_scope(Some(none), || wire(&pe)).as_deref(), Some("none"));
            assert_eq!(wire(&pe), None, "the scope does not outlive the invoke");
        }
        /// ADR-0196 D1: a schedule or subscription firing rides the request as a mark, and any other request stays
        /// byte-identical to what the parent sent before the rule.
        fn the_worker_request_carries_the_firing_mark_only_for_a_firing() {
            let bare =
                r#"{"root":"o:v","input_b64":"","principal":null,"required":null,"scopes":[],"roles":[],"claims":{}}"#;
            let req: WireRequest = serde_json::from_str(bare).unwrap();
            assert!(!req.firing, "an older or ordinary payload is not a firing");
            assert!(serde_json::to_value(&req).unwrap().get("firing").is_none(), "an ordinary request names no member");

            let fired = r#"{"root":"o:v","input_b64":"","principal":null,"required":null,"scopes":[],"roles":[],"claims":{},"firing":true}"#;
            let req: WireRequest = serde_json::from_str(fired).unwrap();
            assert!(req.firing);
            let again: WireRequest = serde_json::from_value(serde_json::to_value(&req).unwrap()).unwrap();
            assert!(again.firing, "the mark survives a round trip");
        }
        /// The parent fills the member from the firing the invoke on this thread belongs to.
        fn the_parent_marks_the_wire_request_inside_a_firing_only() {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
            let inner = WasmtimeExecutor::new(store).unwrap();
            let pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
            let wire =
                |pe: &ProcessExecutor| pe.wire_request("o:v", None, &Principal::anonymous(), b"", None, "").firing;
            assert!(!wire(&pe), "no firing on the thread, none on the wire");
            assert!(crate::delegation::with_firing(true, || wire(&pe)), "inside a firing the request says so");
            assert!(!wire(&pe), "the mark does not outlive the invoke");
        }
        /// ADR-0197: the owner a firing's registration pinned for its target rides the request, and an ordinary request
        /// stays byte-identical to what the parent sent before the rule.
        fn the_worker_request_carries_the_firing_pin_only_when_one_is_set() {
            let bare =
                r#"{"root":"o:v","input_b64":"","principal":null,"required":null,"scopes":[],"roles":[],"claims":{}}"#;
            let req: WireRequest = serde_json::from_str(bare).unwrap();
            assert_eq!(req.firing_target_owner, None, "an older or ordinary payload carries no pin");
            assert!(
                serde_json::to_value(&req).unwrap().get("firing_target_owner").is_none(),
                "an ordinary request names no member"
            );

            let pinned = r#"{"root":"o:v","input_b64":"","principal":null,"required":null,"scopes":[],"roles":[],"claims":{},"firing":true,"firing_target_owner":"zed"}"#;
            let req: WireRequest = serde_json::from_str(pinned).unwrap();
            let again: WireRequest = serde_json::from_value(serde_json::to_value(&req).unwrap()).unwrap();
            assert_eq!(again.firing_target_owner.as_deref(), Some("zed"), "the pin survives a round trip");
        }
        /// The parent fills the member from the pin the firing on this thread carries, and from nothing else.
        fn the_parent_fills_the_wire_firing_pin_from_the_invoke_it_is_running() {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
            let inner = WasmtimeExecutor::new(store).unwrap();
            let pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
            let wire = |pe: &ProcessExecutor| {
                pe.wire_request("o:v", None, &Principal::anonymous(), b"", None, "").firing_target_owner
            };
            assert_eq!(wire(&pe), None, "no pin on the thread, none on the wire");
            let got = crate::delegation::with_firing(true, || {
                crate::delegation::with_firing_target_owner(Some("zed".into()), || wire(&pe))
            });
            assert_eq!(got.as_deref(), Some("zed"));
            assert_eq!(wire(&pe), None, "the pin does not outlive the invoke");
        }
        /// The parent's resolved connector prefix is what a worker adopts: its own environment holds no such setting, so
        /// what it derived there must be replaced, not merged.
        fn a_worker_adopts_the_parents_resolved_prefix() {
            let tmp = tempfile::tempdir().unwrap();
            let store = Arc::new(FsStore::open(tmp.path()).unwrap());
            let mut parent = WasmtimeExecutor::new(store.clone()).unwrap();
            assert_eq!(parent.worker_hand_over(), None, "an unconfigured host hands over nothing");
            parent.set_egress_connector_prefix(Some("connectors/".to_string()));
            let handed = parent.worker_hand_over();
            assert_eq!(handed.as_deref(), Some("connectors/"));

            let mut worker = WasmtimeExecutor::new(store).unwrap();
            worker.set_egress_connector_prefix(Some("from-env/".to_string()));
            worker.adopt_worker_hand_over(handed);
            assert_eq!(worker.worker_hand_over().as_deref(), Some("connectors/"));
            worker.adopt_worker_hand_over(None);
            assert_eq!(worker.worker_hand_over(), None, "an absent hand-over clears what the worker derived");
        }
        crate::tests::test_support::run_cases!(
            wire_request_round_trips_full_principal_incl_groups,
            the_worker_request_carries_the_write_scope_when_there_is_one,
            the_parent_fills_the_wire_scope_from_the_invoke_it_is_running,
            the_worker_request_carries_the_firing_mark_only_for_a_firing,
            the_parent_marks_the_wire_request_inside_a_firing_only,
            the_worker_request_carries_the_firing_pin_only_when_one_is_set,
            the_parent_fills_the_wire_firing_pin_from_the_invoke_it_is_running,
            a_worker_adopts_the_parents_resolved_prefix,
        );
    }

    fn demo_bytes() -> Option<Vec<u8>> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()?
            .join("examples/demo/target/wasm32-wasip1/release/demo.wasm");
        std::fs::read(p).ok()
    }

    /// A second, distinct component — for `verb_history`/`rollback` delegation
    /// coverage (ADR-0089), which need two different code bodies at one route.
    fn wc_bytes() -> Option<Vec<u8>> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()?
            .join("examples/word-count/target/wasm32-wasip1/release/word_count.wasm");
        std::fs::read(p).ok()
    }

    fn opts() -> DeployOptions {
        DeployOptions {
            http: None,
            kind: VerbKind::Action,
            limits: Limits::default(),
            allowed_calls: HashSet::new(),
            source_media_type: "application/wasm".to_string(),
            policy: Policy::default_for("anonymous"),
            grant_compose: true,
            grant_data: true,
            grant_event: true,
            grant_llm: true,
            produces: Some("text/plain".to_string()),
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

    // ---- ADR-0119 D3 + D8, ADR-0180: the compile cache and the worker boundary ----------
    //
    // The request carries no cache root, key or compile hand-over; a worker gets components from the parent.

    fn cc_tiny_cfg(dir: &std::path::Path) -> crate::compile_cache::CompileCacheConfig {
        let root = dir.join("cc");
        let root = root.to_str().unwrap().to_string();
        crate::compile_cache::CompileCacheConfig::resolve(move |k| {
            (k == "RESTACT_COMPILE_CACHE_DIR").then(|| root.clone())
        })
        .expect("resolve")
        .expect("enabled")
    }

    fn cc_process_executor(
        data: &std::path::Path,
        cfg: &crate::compile_cache::CompileCacheConfig,
    ) -> Option<ProcessExecutor> {
        let host = host_binary()?;
        let store = Arc::new(FsStore::open(crate::store::fs_store_root(data)).unwrap());
        let inner = WasmtimeExecutor::new_with_compile_cache(store, Some(cfg.clone())).unwrap();
        let mut pe = ProcessExecutor::new(inner, Some(data.to_str().unwrap().to_string())).unwrap();
        pe.set_confinement(None);
        pe.with_test_compile_child();
        pe.set_exe(host);
        Some(pe)
    }

    fn cc_entry(root: &std::path::Path, bytes: &[u8]) -> PathBuf {
        use sha2::{Digest, Sha256};
        let hex: String = Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect();
        let fp: Vec<PathBuf> =
            std::fs::read_dir(root.join("v1")).expect("v1").map(|e| e.unwrap().path()).filter(|p| p.is_dir()).collect();
        assert_eq!(fp.len(), 1, "one fingerprint directory, parent and worker agree: {fp:?}");
        fp[0].join(format!("{hex}.cwasm"))
    }

    const LOADED_BOUND_WIRE: &str = "loaded_components_max_bytes";
    const LOADED_BOUND_DEFAULT: u64 = 512 * 1024 * 1024;

    #[test]
    fn wire_outcome_tag_unknown_cases() {
        /// `WireOutcomeTag` is `WireResponse.outcome`'s serde enum — a tag this
        /// binary never sends (an old/foreign binary's, or plain corruption)
        /// must decode successfully to `Unknown` rather than fail the whole
        /// `WireResponse` decode, and `Unknown` must map onto the SAME
        /// `WorkerFailed` fallback an absent tag gets.
        fn wire_outcome_tag_unknown_string_decodes_to_the_fallback() {
            let json = r#"{"ok":false,"output_b64":null,"status":500,"code":"internal",
                "detail":"d","outcome":"a-tag-this-binary-never-sends"}"#;
            let resp: WireResponse = serde_json::from_str(json).expect(
                "an unrecognized outcome tag must decode via #[serde(other)], never fail the whole \
                 WireResponse",
            );
            assert_eq!(resp.outcome, Some(WireOutcomeTag::Unknown));
            assert_eq!(
                resp.outcome.and_then(WireOutcomeTag::to_invoke_outcome),
                None,
                "Unknown must fall through exactly like an absent tag"
            );

            // Every KNOWN tag still round-trips through real JSON, not just the
            // direct enum conversion — this is the actual wire mechanism `run_worker`
            // and its parent-side reader depend on.
            for (tag_str, expected) in [
                ("ok", crate::telemetry::facade::InvokeOutcome::Ok),
                ("verb-error", crate::telemetry::facade::InvokeOutcome::VerbError),
                ("policy-denied", crate::telemetry::facade::InvokeOutcome::PolicyDenied),
                ("fuel-exhausted", crate::telemetry::facade::InvokeOutcome::FuelExhausted),
                ("timeout", crate::telemetry::facade::InvokeOutcome::Timeout),
                ("memory", crate::telemetry::facade::InvokeOutcome::Memory),
                ("worker-failed", crate::telemetry::facade::InvokeOutcome::WorkerFailed),
                ("precondition-failed", crate::telemetry::facade::InvokeOutcome::PreconditionFailed),
            ] {
                let json = format!(
                    r#"{{"ok":false,"output_b64":null,"status":500,"code":null,"detail":null,
                    "outcome":"{tag_str}"}}"#
                );
                let resp: WireResponse = serde_json::from_str(&json).unwrap();
                assert_eq!(
                    resp.outcome.and_then(WireOutcomeTag::to_invoke_outcome),
                    Some(expected),
                    "wire tag {tag_str:?} must round-trip to {expected:?}"
                );
            }

            // An absent `outcome` field (the success case) defaults to `None`,
            // not an error and not `Unknown`.
            let success_json = r#"{"ok":true,"output_b64":"aGk=","status":null,"code":null,
                "detail":null}"#;
            let resp: WireResponse = serde_json::from_str(success_json).unwrap();
            assert_eq!(resp.outcome, None);
        }
        fn the_wire_request_has_no_compile_cache_member() {
            // A worker holds no compile-cache key, root or compile hand-off (the parent answers its component
            // queries), so none of those members may exist on the wire, whatever a payload carries.
            let json = r#"{"root":"o:v","input_b64":"","principal":null,"required":null,
                "scopes":[],"roles":[],"claims":{},
                "compile_cache_root":"/some/cache/root","compile_cache_key_b64":"a2V5LWJ5dGVz",
                "compile_cache_max_bytes":123456,"compile_cache_pins":["ab"],"compile_cache_read_only":true,
                "compile":{"exe":"/usr/bin/restactd","memory_mb":256,"cpu_seconds":60,"artifact_cap":1048576,"slots":2}}"#;
            let req: WireRequest = serde_json::from_str(json).unwrap();
            let again = serde_json::to_value(&req).unwrap();
            for member in [
                "compile_cache_root",
                "compile_cache_key_b64",
                "compile_cache_max_bytes",
                "compile_cache_pins",
                "compile_cache_read_only",
                "compile",
            ] {
                assert!(again.get(member).is_none(), "the worker request must not carry `{member}`: {again}");
            }
        }
        /// ADR-0180 D5: a booted isolating host whose executor cannot serve artifacts refuses, and one that can does not.
        fn a_booted_host_without_an_artifact_server_refuses() {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
            let bare = WasmtimeExecutor::new(store).unwrap();
            let err = ProcessExecutor::for_boot(bare, Some(dir.path().to_str().unwrap().to_string()))
                .err()
                .expect("a bare executor has no artifact server");
            assert!(err.to_string().contains("compile cache and compile child"), "{err}");
            let Some(host) = host_binary() else {
                eprintln!("  (skip) restactd binary not built");
                return;
            };
            let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
            let mut inner = WasmtimeExecutor::new_with_compile_cache(store, Some(cc_tiny_cfg(dir.path()))).unwrap();
            inner.set_compile_mode(crate::compile_child::CompileMode::Child(
                crate::compile_child::ChildConfig::new(host).memory_mb(512).cpu_seconds(60),
            ));
            inner.set_compile_scheduler(crate::compile_cache::sched::Scheduler::new(1, 60));
            ProcessExecutor::for_boot(inner, Some(dir.path().to_str().unwrap().to_string()))
                .expect("control: a compile cache and child serve artifacts");
        }
        /// ADR-0168 D7: the worker's loaded-component bound rides the request, and a payload without the field
        /// means the default, never 0 (a 0 would make a worker keep nothing).
        fn the_worker_request_carries_the_loaded_component_bound() {
            let json = r#"{"root":"o:v","input_b64":"","principal":null,"required":null,"scopes":[],"roles":[],"claims":{},
                "loaded_components_max_bytes":123456789}"#;
            let v = serde_json::to_value(serde_json::from_str::<WireRequest>(json).unwrap()).unwrap();
            assert_eq!(v[LOADED_BOUND_WIRE], 123456789, "the bound survives a decode and re-encode: {v}");
            let back = serde_json::to_value(serde_json::from_value::<WireRequest>(v).unwrap()).unwrap();
            assert_eq!(back[LOADED_BOUND_WIRE], 123456789, "and a second trip");

            let bare =
                r#"{"root":"o:v","input_b64":"","principal":null,"required":null,"scopes":[],"roles":[],"claims":{}}"#;
            let v = serde_json::to_value(serde_json::from_str::<WireRequest>(bare).unwrap()).unwrap();
            assert_eq!(v[LOADED_BOUND_WIRE], LOADED_BOUND_DEFAULT, "no field means 512 MiB, not 0: {v}");
        }
        crate::tests::test_support::run_cases!(
            wire_outcome_tag_unknown_string_decodes_to_the_fallback,
            the_wire_request_has_no_compile_cache_member,
            a_booted_host_without_an_artifact_server_refuses,
            the_worker_request_carries_the_loaded_component_bound,
        );
    }

    #[test]
    fn the_parent_fills_cases() {
        /// The parent fills the wire field from its own resolved bound, not the default.
        fn the_parent_fills_the_wire_bound_from_its_resolved_bound() {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
            let inner = WasmtimeExecutor::new_with_loaded_bound(store, None, 123_456_789).unwrap();
            let pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
            let req = pe.wire_request("o:v", None, &Principal::anonymous(), b"", None, "");
            let v = serde_json::to_value(&req).unwrap();
            assert_eq!(
                v[LOADED_BOUND_WIRE], 123_456_789,
                "the request a worker is handed carries the parent's bound: {v}"
            );
        }
        /// The worker reads its bound from the request only: a parent that holds the variable does not hand it over.
        fn the_spawned_worker_environment_does_not_contain_the_loaded_component_variable() {
            // Both parents (`data_dir: None` is the PostgreSQL one), each with an allowlisted control that must pass.
            for postgres_parent in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
                let inner = WasmtimeExecutor::new(store).unwrap();
                let pe =
                    ProcessExecutor::new(inner, (!postgres_parent).then(|| dir.path().to_str().unwrap().to_string()))
                        .unwrap();
                let held = [("RESTACT_LOADED_COMPONENTS_MAX_BYTES", "1"), ("RESTACT_LOG", "debug")]
                    .map(|(k, v)| (std::ffi::OsString::from(k), std::ffi::OsString::from(v)));
                let cmd = pe.worker_command_from(held.into_iter());
                let env_of = |name: &str| {
                    cmd.get_envs().find(|(k, _)| *k == name).and_then(|(_, v)| v.map(std::ffi::OsStr::to_os_string))
                };
                assert_eq!(
                    env_of("RESTACT_LOG").as_deref(),
                    Some(std::ffi::OsStr::new("debug")),
                    "postgres_parent={postgres_parent}: the allowlisted control is handed over"
                );
                let var = env_of("RESTACT_LOADED_COMPONENTS_MAX_BYTES");
                assert!(
                    var.is_none(),
                    "postgres_parent={postgres_parent}: the worker command hands the variable over: {var:?}"
                );
            }
        }
        /// ADR-0168 D7: the isolation parent runs data-plane hook trees and loads them through its bounded cache under
        /// the writer's key, but never warms its cache with a deploy (it runs an upload only when a write fires it).
        /// Runs on every store `backends()` offers, PostgreSQL included when `RESTACT_DATABASE_URL` is set.
        fn x2_the_parents_cache_holds_a_hook_only_after_a_write_fires_it_under_the_writers_key() {
            use crate::tests::compile_deploy_tests::wat_unique;
            use crate::wasm_exec::loaded_cache_tests::{charge_of, probe};
            let who = |s: &str| Principal {
                subject: Some(s.to_string()),
                scopes: vec![],
                roles: vec![],
                groups: vec![],
                claims: Default::default(),
                sub_scope: None,
                seeding: Default::default(),
            };
            let hook_opts = || crate::wasm_exec::DeployOptions {
                deployed_by: Some("bob".to_string()),
                grant_data: true,
                ..crate::tests::wasi_wall_tests::wait_opts()
            };
            for (leg, hooks_on) in [("hooks on", true), ("RESTACT_LIFECYCLE_HOOKS=off", false)] {
                for b in crate::tests::grants_tests::backends() {
                    let what = format!("[{} / {leg}]", b.name);
                    let dir = tempfile::tempdir().unwrap();
                    let cfg = cc_tiny_cfg(dir.path());
                    let mut inner = WasmtimeExecutor::new_with_compile_cache(b.store.clone(), Some(cfg)).unwrap();
                    inner.set_hooks_enabled(hooks_on);
                    let pinned = probe::pinned_bytes(&inner);
                    let pe = ProcessExecutor::new(inner, None).unwrap();

                    let root = format!("x2{}", crate::tests::grants_tests::uniq("o").replace('-', ""));
                    let mut hooks = Vec::new();
                    for (i, kind) in ["onCreate", "onChange"].iter().enumerate() {
                        let bytes = wat_unique(900 + i);
                        pe.deploy(&format!("{root}:{kind}"), &bytes, hook_opts())
                            .unwrap_or_else(|e| panic!("{what} deploy {kind}: {e:?}"));
                        hooks.push(bytes);
                    }
                    assert_eq!(
                        probe::retained_bytes(&pe.inner),
                        0,
                        "{what}: deploys alone leave nothing retained in the parent"
                    );
                    assert_eq!(probe::pinned_bytes(&pe.inner), pinned, "{what}: and pin only what the runners pinned");

                    let before = pe.inner.compile_cache_stats();
                    for n in 0..2 {
                        // bob's hooks run only on an object bob may read.
                        let open = r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#;
                        let attrs = std::collections::BTreeMap::from([
                            ("n".to_string(), serde_json::json!(n)),
                            ("$policy".to_string(), serde_json::json!(open)),
                        ]);
                        pe.object_put(&format!("{root}/o1"), &who("carol"), attrs, None)
                            .unwrap_or_else(|e| panic!("{what} carol's put {n}: {e:?}"));
                    }
                    let after = pe.inner.compile_cache_stats();
                    if !hooks_on {
                        assert_eq!(probe::retained_bytes(&pe.inner), 0, "{what}: with hooks off no write loads a hook");
                        assert_eq!(
                            (after.hits, after.misses),
                            (before.hits, before.misses),
                            "{what}: nor opens one from disk"
                        );
                        continue;
                    }
                    let fired: Vec<&Vec<u8>> =
                        hooks.iter().filter(|h| probe::contains(&pe.inner, &crate::store::sha256_hex(h))).collect();
                    assert!(!fired.is_empty(), "{what}: no hook ran, so the write did not reach the load under test");
                    let mut charge = 0;
                    for h in &fired {
                        assert_eq!(
                            probe::key_of(&pe.inner, &crate::store::sha256_hex(h)).as_deref(),
                            Some("principal:carol"),
                            "{what}: the writer pays, not the registrant"
                        );
                        charge += charge_of(&pe.inner, h);
                    }
                    assert_eq!(
                        probe::retained_bytes(&pe.inner),
                        charge,
                        "{what}: the parent retains exactly the fired hooks' charge"
                    );
                    assert_eq!(after.misses, before.misses, "{what}: the load was an open, not a compile");
                    assert_eq!(
                        after.hits - before.hits,
                        fired.len() as u64,
                        "{what}: one disk open per hook that fired"
                    );
                }
            }
        }
        /// restact#386: the base64 key the parent builds for each worker request is a secret, so it is held in
        /// `Zeroizing` and wiped when the request drops. Pinned on the type: this stops compiling if the field goes
        /// back to a plain `String`.
        fn the_worker_wire_key_is_held_in_a_zeroizing_string() {
            fn takes_zeroizing(_: &Option<zeroize::Zeroizing<String>>) {}
            let json = r#"{"root":"o:v","input_b64":"","principal":null,"required":null,
                "scopes":[],"roles":[],"claims":{},
                "artifact_key_b64":"a2V5LWJ5dGVz","artifact_answer_cap":1024}"#;
            let req: WireRequest = serde_json::from_str(json).unwrap();
            takes_zeroizing(&req.artifact_key_b64);
            assert_eq!(req.artifact_key_b64.as_ref().map(|k| k.as_str()), Some("a2V5LWJ5dGVz"));
        }
        crate::tests::test_support::run_cases!(
            the_parent_fills_the_wire_bound_from_its_resolved_bound,
            the_spawned_worker_environment_does_not_contain_the_loaded_component_variable,
            x2_the_parents_cache_holds_a_hook_only_after_a_write_fires_it_under_the_writers_key,
            the_worker_wire_key_is_held_in_a_zeroizing_string,
        );
    }

    // ---- the worker's store is the PARENT's decision -----------------------------------
    //
    // A parent on the filesystem/in-memory store hands its worker `RESTACT_DATA_DIR`. The worker
    // `Command` must not carry `RESTACT_DATABASE_URL` unless the parent itself is the PostgreSQL
    // backend (`data_dir == None`, ADR-0050 Phase 8), where inheriting it is the whole point.

    fn database_url_in(cmd: &Command) -> Option<String> {
        cmd.get_envs()
            .find(|(k, _)| *k == "RESTACT_DATABASE_URL")
            .and_then(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
    }

    #[test]
    fn the_spawned_worker_environment_cases() {
        fn the_spawned_worker_environment_carries_no_key_material() {
            use base64::Engine as _;
            let dir = tempfile::tempdir().unwrap();
            let cfg = cc_tiny_cfg(dir.path());
            let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
            let inner = WasmtimeExecutor::new_with_compile_cache(store, Some(cfg.clone())).unwrap();
            let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
            pe.set_confinement(None);
            // The default key is the 32 bytes in <root>/key.
            let key = std::fs::read(cfg.root().join("key")).unwrap();
            assert_eq!(key.len(), 32);
            let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
            let needles: Vec<Vec<u8>> = vec![
                key.clone(),
                hex.into_bytes(),
                base64::engine::general_purpose::STANDARD.encode(&key).into_bytes(),
                base64::engine::general_purpose::STANDARD_NO_PAD.encode(&key).into_bytes(),
                base64::engine::general_purpose::URL_SAFE.encode(&key).into_bytes(),
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&key).into_bytes(),
            ];
            let cmd = pe.worker_command();
            let mut saw_worker_flag = false;
            for (k, v) in cmd.get_envs() {
                if k == "RESTACT_WORKER" {
                    saw_worker_flag = true;
                }
                let Some(v) = v else { continue };
                let vb = v.as_encoded_bytes();
                for n in &needles {
                    assert!(!vb.windows(n.len()).any(|w| w == n.as_slice()), "env {k:?} carries the cache key");
                }
            }
            assert!(saw_worker_flag, "the hook returned the real worker command (RESTACT_WORKER=1)");
            // The worker never reads the key FILE either: no pointer to one in its environment.
            let kf = cmd.get_envs().find(|(k, _)| *k == "RESTACT_COMPILE_CACHE_KEY_FILE");
            assert!(
                kf.is_none_or(|(_, v)| v.is_none()),
                "RESTACT_COMPILE_CACHE_KEY_FILE must not be set for the worker"
            );
        }
        /// restact#478: the worker is re-exec'd with NO argv (the CLI parse must stay a no-op for
        /// it; any argument would be a usage error exit 2 in the worker). Pins that contract.
        fn the_worker_is_spawned_with_no_arguments() {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
            let inner = WasmtimeExecutor::new_with_compile_cache(store, None).unwrap();
            let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
            pe.set_confinement(None);
            assert_eq!(pe.worker_command().get_args().count(), 0, "worker takes no argv (restact#478)");
        }
        fn a_postgres_parents_worker_is_handed_no_data_dir() {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
            let inner = WasmtimeExecutor::new(store).unwrap();
            // `data_dir: None` is how the parent says "I run the PostgreSQL backend"; its worker takes the URL
            // from the allowlist (`the_allowlist_selects_by_name_and_by_backend`) and so must not be told a directory.
            let mut pe = ProcessExecutor::new(inner, None).unwrap();
            pe.set_confinement(None);
            let cmd = pe.worker_command();
            assert!(
                !cmd.get_envs().any(|(k, _)| k == "RESTACT_DATA_DIR"),
                "a PostgreSQL parent's worker reaches the verbs through the shared database, not a directory"
            );
        }
        fn a_workers_invoke_leaves_a_good_entry_alone_and_the_parent_replaces_a_tampered_one() {
            let Some(demo) = demo_bytes() else {
                crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "demo.wasm");
                return;
            };
            let dir = tempfile::tempdir().unwrap();
            let cfg = cc_tiny_cfg(dir.path());
            let Some(pe) = cc_process_executor(dir.path(), &cfg) else {
                require_llm_test_artifacts_or_skip("restactd binary not built");
                return;
            };
            let anon = Principal::anonymous();
            // Parent warms the cache at deploy time.
            pe.deploy("ccw:echo", &demo, opts()).expect("deploy");
            let path = cc_entry(cfg.root(), &demo);
            let warm = std::fs::read(&path).expect("the parent wrote the entry");
            let warm_mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(30));

            // A worker invocation is correct and leaves the verified entry untouched (the parent's hit).
            let out = pe.invoke("ccw:echo", Some(VerbKind::Action), &anon, b"echo hi".to_vec()).expect("worker invoke");
            assert!(String::from_utf8_lossy(&out).contains("hi"));
            assert_eq!(std::fs::read(&path).unwrap(), warm, "a good entry was not rewritten");
            assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), warm_mtime);

            // Tamper. The invocation must still answer correctly (D5) and the parent rewrites the entry.
            let mut bad = warm.clone();
            let i = bad.len() - 1;
            bad[i] ^= 0xFF;
            std::fs::write(&path, &bad).unwrap();
            let out = pe
                .invoke("ccw:echo", Some(VerbKind::Action), &anon, b"echo hi".to_vec())
                .expect("worker invoke after tamper");
            assert!(String::from_utf8_lossy(&out).contains("hi"), "still correct after tamper");
            let healed = std::fs::read(&path).unwrap();
            assert_ne!(healed, bad, "the parent overwrote the tampered entry");

            // The rewritten entry verifies for a fresh process-side load.
            let probe_dir = tempfile::tempdir().unwrap();
            let probe = WasmtimeExecutor::new_with_compile_cache(
                Arc::new(FsStore::open(probe_dir.path()).unwrap()),
                Some(cfg.clone()),
            )
            .unwrap();
            probe.compile(&demo).unwrap();
            let s = probe.compile_cache_stats();
            assert_eq!((s.hits, s.rejected), (1, 0), "the rewrite is sealed under the cache key");
        }
        crate::tests::test_support::run_cases!(
            the_spawned_worker_environment_carries_no_key_material,
            the_worker_is_spawned_with_no_arguments,
            a_postgres_parents_worker_is_handed_no_data_dir,
            a_workers_invoke_leaves_a_good_entry_alone_and_the_parent_replaces_a_tampered_one,
        );
    }

    #[test]
    fn an_entry_planted_cases() {
        fn an_entry_planted_without_the_key_is_replaced_by_the_parent_for_a_worker() {
            // A filesystem attacker plants a valid-looking entry for the right component, sealed under
            // a key of their own. The parent must not load it, so the worker gets a fresh one.
            let Some(demo) = demo_bytes() else {
                crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "demo.wasm");
                return;
            };
            let dir = tempfile::tempdir().unwrap();
            let cfg = cc_tiny_cfg(dir.path());
            let Some(pe) = cc_process_executor(dir.path(), &cfg) else {
                require_llm_test_artifacts_or_skip("restactd binary not built");
                return;
            };
            pe.deploy("ccw:echo", &demo, opts()).expect("deploy");
            let path = cc_entry(cfg.root(), &demo);
            let engine_probe = WasmtimeExecutor::new_with_compile_cache(
                Arc::new(FsStore::open(tempfile::tempdir().unwrap().path()).unwrap()),
                None,
            )
            .unwrap();
            let comp = engine_probe.compile(&demo).unwrap();
            let fpr = restact_cwasm::Fingerprint::of(comp.engine());
            let attacker: Vec<u8> = (0..32u8).map(|i| i.wrapping_mul(17).wrapping_add(5)).collect();
            let attacker = restact_cwasm::CacheKey::from_bytes(&attacker).unwrap();
            let digest: [u8; 32] = {
                use sha2::{Digest, Sha256};
                Sha256::digest(&demo).into()
            };
            let planted = restact_cwasm::seal(&attacker, &fpr, &digest, &comp, |a| {
                crate::wasm_exec::component_charge::census_of(a).map(|c| c.encode())
            })
            .unwrap();
            std::fs::write(&path, &planted).unwrap();
            let out = pe
                .invoke("ccw:echo", Some(VerbKind::Action), &Principal::anonymous(), b"echo hi".to_vec())
                .expect("worker invoke");
            assert!(String::from_utf8_lossy(&out).contains("hi"));
            assert_ne!(std::fs::read(&path).unwrap(), planted, "the planted entry was rejected and replaced");
        }
        fn identity_key_travels_only_while_pairwise() {
            let key = Some(zeroize::Zeroizing::new([7u8; 32]));
            let mk =
                |disclose_real| crate::identity::IdentityConfig { key: key.clone(), disclose_real, claims: Vec::new() };
            assert!(identity_key_wire(&mk(true)).is_none(), "a disclosing host holding a key must not send it");
            assert_eq!(identity_key_wire(&mk(false)).as_deref().map(|k| unb64(k)), Some(vec![7u8; 32]));
        }
        fn b64_round_trips_and_unb64_tolerates_garbage() {
            assert_eq!(unb64(&b64(b"hello\x00\xff")), b"hello\x00\xff");
            assert_eq!(unb64(""), Vec::<u8>::new());
            // Invalid base64 decodes to empty rather than erroring (worker IPC).
            assert_eq!(unb64("!!!not base64!!!"), Vec::<u8>::new());
        }
        fn host_err_is_a_500_remote() {
            match host_err("boom".to_string()) {
                InvokeError::Remote { status, code, detail, .. } => {
                    assert_eq!(status, 500);
                    assert_eq!(code, "internal");
                    assert_eq!(detail, "boom");
                }
                other => unreachable!("expected Remote, got {other:?}"),
            }
        }
        crate::tests::test_support::run_cases!(
            an_entry_planted_without_the_key_is_replaced_by_the_parent_for_a_worker,
            identity_key_travels_only_while_pairwise,
            b64_round_trips_and_unb64_tolerates_garbage,
            host_err_is_a_500_remote,
        );
    }

    /// ADR-0225 D6: the worker is handed the names the call's tree holds, and an empty list costs nothing on the wire.
    #[test]
    fn the_worker_request_carries_the_refused_names_of_the_tree() {
        use crate::refused_subjects::{hold, Refused};
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
        let inner = WasmtimeExecutor::new(store).unwrap();
        let pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
        let wire = || pe.wire_request("o:v", None, &Principal::anonymous(), b"", None, "");
        {
            let _held = hold(Refused::from_names(["sam".to_string()]));
            assert_eq!(wire().refused_subjects, ["sam"]);
        }
        let _held = hold(Refused::default());
        let bare = serde_json::to_value(wire()).unwrap();
        assert!(bare.get("refused_subjects").is_none(), "an empty list names no member");
    }

    /// ADR-0225 D5 and D6: the worker decides from its parent's names, so both executors answer a refused owner alike.
    #[test]
    fn a_refused_owner_is_refused_by_both_executors_alike() {
        use crate::refused_subjects::{hold, Refused};
        let Some(demo) = demo_bytes() else {
            crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "demo.wasm");
            return;
        };
        let Some((pe, _dir)) = process_executor_with_host() else { return };
        let owned = DeployOptions { policy: Policy::default_for("sam"), runs_as_owner: true, ..opts() };
        pe.deploy("rs:echo", &demo, owned).expect("deploy");
        let anon = Principal::anonymous();
        let isolated = || pe.invoke("rs:echo", Some(VerbKind::Action), &anon, b"echo hi".to_vec());
        {
            let _held = hold(Refused::default());
            isolated().expect("the worker runs it while nobody is refused");
        }
        let _held = hold(Refused::from_names(["sam".to_string()]));
        let in_process = pe.inner.invoke("rs:echo", Some(VerbKind::Action), &anon, b"echo hi".to_vec());
        let Err(InvokeError::Refused { code, detail }) = in_process else {
            unreachable!("expected a refusal in process, got {in_process:?}")
        };
        assert_eq!(code, "unavailable");
        match isolated() {
            Err(InvokeError::Remote { status: 503, code: c, detail: d, .. }) => assert_eq!((c, d), (code, detail)),
            other => unreachable!("expected the worker's 503, got {other:?}"),
        }
    }

    /// Build a process executor over a durable temp store. Returns `None` (skip)
    /// when the demo component isn't built.
    fn process_executor() -> Option<(ProcessExecutor, tempfile::TempDir)> {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
        let inner = WasmtimeExecutor::new(store).unwrap();
        let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
        pe.set_confinement(None);
        Some((pe, dir))
    }

    /// Locate the standalone `restactd` binary to act as the worker,
    /// rebuilding it FIRST so it reflects the CURRENT source tree.
    ///
    /// The parent-side `run_in_worker`/`invoke` code we want to exercise
    /// lives in this (instrumented) test binary, so the spawned worker only
    /// has to be a working host — but `cargo test`/`cargo test --lib` does
    /// NOT rebuild `target/debug/restactd` as a side effect of building
    /// the test binary (measured: its mtime held constant across rebuild
    /// cycles while `target/debug/deps/restactd-*` was rewritten each
    /// time). Fix round 1 (I-3): an earlier revision of this function just
    /// located whatever binary happened to be on disk, with no freshness
    /// check — a mutation to `wasm_exec.rs`'s `llm_refusal` (the review's
    /// M3) left the SOURCE broken while a stale compiled worker binary
    /// stayed correct, and
    /// `llm_complete_refuses_under_process_isolation_from_a_real_js_guest`
    /// (below) passed anyway, proving nothing about the mutated code — the
    /// `make client does not re-embed` failure mode, for a Rust binary
    /// instead of an embedded client asset.
    ///
    /// `cargo build --bin restactd` here is idempotent and cheap when
    /// nothing changed (cargo's own staleness check no-ops) and rebuilds for
    /// real when it did, so this is the single source of truth for "does the
    /// on-disk worker binary match this source tree" — not a separate
    /// freshness heuristic layered on top. Run at most ONCE per test-binary
    /// invocation (`OnceLock`): every caller in this module wants the same
    /// answer, and a `cargo build` per test would be needlessly slow.
    /// Afterward, checks, in order: the test harness's sibling (the `cargo
    /// llvm-cov` layout, which uses a different target dir this rebuild does
    /// not populate), then the plain debug/release builds. `None` (skip) if
    /// none are found/buildable, so a fresh checkout never hangs.
    fn host_binary() -> Option<std::path::PathBuf> {
        static BUILT: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
        BUILT.get_or_init(build_and_locate_host_binary).clone()
    }

    /// [`host_binary`]'s once-per-process worker: see that function's doc
    /// comment for why this rebuilds rather than just searching.
    ///
    /// B-1 layer 2: this used to run `cargo build --bin
    /// restactd` with NO `--features`, unconditionally. In a single
    /// `cargo test --features postgres --lib --test <some-integration-test>`
    /// invocation, THIS `--lib` helper's own `cargo build` subprocess is a
    /// SEPARATE cargo invocation from the outer one -- it does not inherit
    /// `--features postgres` -- and it writes to the exact same
    /// `target/debug/restactd` path that `env!("CARGO_BIN_EXE_
    /// restactd")` resolves to for every integration test in this
    /// invocation, relinking it as a non-postgres binary out from under any
    /// `#[cfg(feature = "postgres")]`-gated integration test that spawns it
    /// afterward (observed: a mid-run relink, the binary then printing
    /// the non-postgres refusal instead of attempting to
    /// connect). Forwarding this crate's OWN currently-active features
    /// closes that gap -- whatever `cargo test` was invoked with here is
    /// what gets rebuilt, so the two invocations agree. `postgres`/`openbao`
    /// are the only features that change `restactd`'s own runtime
    /// behavior (`Cargo.toml`'s `[features]`), so both are checked; every
    /// future postgres/openbao-dependent process-level pin (this crate's or
    /// a sibling cluster's) needs this to hold, not just this test.
    fn build_and_locate_host_binary() -> Option<std::path::PathBuf> {
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent()?.to_path_buf();
        // `cfg!(...)` (a runtime-constant bool), not `#[cfg(...)]`, so `push`
        // stays syntactically present under every feature combination and
        // `features` doesn't spuriously read as unused-`mut` when neither
        // feature is active.
        let mut features: Vec<&str> = Vec::new();
        if cfg!(feature = "postgres") {
            features.push("postgres");
        }
        if cfg!(feature = "openbao") {
            features.push("openbao");
        }
        // ADR-0100 C.7a: without this, a `cargo test --features otel` run
        // rebuilds `target/debug/restactd` WITHOUT the feature here, and
        // every later `adr0100_c7a_*` integration binary (which spawns
        // `CARGO_BIN_EXE_restactd`) runs against a non-otel host and
        // fails for the wrong reason.
        if cfg!(feature = "otel") {
            features.push("otel");
        }
        let mut cmd = std::process::Command::new(env!("CARGO"));
        // restact#411: cargo test's per-package env would flip ring's fingerprint.
        crate::tests::require_artifact::prepare_nested_cargo(&mut cmd);
        cmd.args(["build", "-p", "restactd", "--bin", "restactd"]);
        if !features.is_empty() {
            cmd.arg(format!("--features={}", features.join(",")));
        }
        match cmd.current_dir(&repo).status() {
            Ok(s) if s.success() => {}
            Ok(s) => {
                eprintln!("host_binary: `cargo build --bin restactd` exited {s}; skipping subprocess tests");
                return None;
            }
            Err(e) => {
                eprintln!("host_binary: could not spawn `cargo build --bin restactd`: {e}; skipping subprocess tests");
                return None;
            }
        }

        let mut candidates: Vec<std::path::PathBuf> = Vec::new();
        if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent()?.parent().map(Into::into)) {
            let dir: std::path::PathBuf = dir;
            candidates.push(dir.join("restactd"));
        }
        candidates.push(repo.join("target/debug/restactd"));
        candidates.push(repo.join("target/release/restactd"));
        let found = candidates.into_iter().find(|p| p.exists())?;

        // Freshness diagnostic (I-3): the
        // `cargo build --bin restactd` above is the real freshness
        // guarantee (it rebuilds whenever the crate's own sources moved);
        // this mtime comparison is a DIAGNOSTIC only, not a second
        // guarantee, and must never `assert!`/panic. A dev-dependency-only
        // change relinks THIS test binary (bumping `exe_mtime`) while cargo
        // correctly no-ops the bin build (`bin_mtime` unchanged), which
        // would make a hard assert here fail on a perfectly fresh binary —
        // spuriously panicking every process-isolation test in this module
        // with a message blaming staleness that is not the real cause.
        if let (Ok(bin_meta), Ok(exe_meta)) = (found.metadata(), std::env::current_exe().and_then(|e| e.metadata())) {
            if let (Ok(bin_mtime), Ok(exe_mtime)) = (bin_meta.modified(), exe_meta.modified()) {
                if bin_mtime < exe_mtime {
                    eprintln!(
                        "host_binary: note: {found:?} (mtime {bin_mtime:?}) is older than this \
                         test binary (mtime {exe_mtime:?}) — expected after a dev-dependency-only \
                         change (cargo correctly no-ops the bin rebuild); not treated as staleness"
                    );
                }
            }
        }
        Some(found)
    }

    fn process_executor_with_host() -> Option<(ProcessExecutor, tempfile::TempDir)> {
        let host = host_binary()?;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
        let inner = WasmtimeExecutor::new(store).unwrap();
        let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
        pe.set_confinement(None);
        pe.with_test_compile_child();
        pe.set_exe(host);
        Some((pe, dir))
    }

    #[test]
    fn management_and_data_planes_cases() {
        fn management_and_data_planes_delegate_to_inner() {
            let demo = match demo_bytes() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Demo,
                        "demo.wasm",
                    );
                    return;
                }
            };
            let (pe, _dir) = process_executor().unwrap();

            // Deploy delegates and indexes the verb.
            let info = pe.deploy("pe:op", &demo, opts()).expect("deploy");
            assert!(!info.sha256.is_empty());

            // Read-side delegations.
            assert_eq!(pe.resolve_kind("pe:op"), Some(VerbKind::Action));
            assert!(pe.verb_policy("pe:op").is_some());
            assert!(pe.verb_code("pe:op").is_some());
            assert!(pe.verb_source("pe:op").is_none()); // wasm verb has no source repr
            assert!(pe.verb_info("pe:op").is_some());
            assert!(pe.verb_props("pe:op").is_some());
            assert!(pe.descriptors().iter().any(|d| d.route == "pe:op"));
            assert!(pe.script_languages().is_empty());

            // Property + policy mutation delegations.
            let wrote = pe.set_properties("pe:op", vec![], None, None);
            assert!(matches!(wrote, Some(Ok(crate::executors::PropsWrite::Saved(_)))));
            assert!(matches!(pe.set_policy("pe:op", Policy::default_for("anonymous"), None, None), Some(Ok(()))));
            // replace_code on the existing verb succeeds; replace on a missing verb is None.
            assert!(matches!(pe.replace_code("pe:op", &demo, None, None, None), Some(Ok(_))));
            assert!(pe.replace_code("nope:nope", &demo, None, None, None).is_none());
            assert!(pe.replace_source("nope:nope", b"x", "text/javascript", None, None, None).is_none());

            // ADR-0089: verb_history/rollback delegate too. The prior `replace_code`
            // re-persisted the SAME `demo` bytes (no hash change), so push a REAL
            // code change first to get a ring entry to roll back to.
            let wc = wc_bytes();
            if let Some(wc) = wc {
                let demo_sha = crate::store::sha256_hex(&demo);
                assert!(matches!(pe.replace_code("pe:op", &wc, Some("alice".to_string()), None, None), Some(Ok(_))));
                let hist = pe.verb_history("pe:op").expect("history delegates");
                assert_eq!(hist.history.len(), 1);
                assert_eq!(hist.history[0].sha256, demo_sha);
                assert!(matches!(
                    pe.rollback("pe:op", &demo_sha, None, None, Some("alice".to_string()), None, None),
                    Some(Ok(_))
                ));
                assert!(pe.verb_history("nope:nope").is_none());
                assert!(pe.rollback("nope:nope", &demo_sha, None, None, None, None, None).is_none());
            } else {
                crate::tests::require_artifact::missing(
                    crate::tests::require_artifact::Artifact::Demo,
                    "word_count.wasm",
                );
            }

            // Data plane delegations.
            let mut attrs = BTreeMap::new();
            attrs.insert("greeting".to_string(), serde_json::Value::from("hi".to_string()));
            let anon = Principal::anonymous();
            pe.object_put("peobj/1", &anon, attrs, None).expect("object_put");
            let got = pe.object_get("peobj/1", &anon).expect("object_get");
            assert_eq!(got.get("greeting").and_then(|v| v.as_str()), Some("hi"));

            // Quota delegations (no caps configured → never exceeded).
            assert!(pe.quota_exceeded("anonymous").is_none());
            pe.quota_debit("anonymous", 10);

            // register_script_runtime delegates (a non-component is rejected).
            assert!(pe.register_script_runtime("text/javascript", b"not wasm").is_err());

            // deploy_source with no registered runtime → UnsupportedLanguage.
            assert!(matches!(pe.deploy_source("pe:js", b"x", opts()), Err(DeployError::UnsupportedLanguage(_))));

            // remove succeeds once, then reports not-found (I-1: Option<Result<...>>).
            assert!(matches!(pe.remove("pe:op"), Some(Ok(()))));
            assert!(pe.remove("pe:op").is_none());
        }
        /// The worker refuses a verb whose required feature the parent does not advertise, exactly as
        /// the parent would: the set rides the wire request.
        fn worker_refuses_a_verb_requiring_an_unadvertised_feature() {
            let Some((pe, _dir)) = process_executor_with_host() else {
                crate::tests::require_artifact::missing(
                    crate::tests::require_artifact::Artifact::Demo,
                    "restactd binary",
                );
                return;
            };
            let mut o = crate::tests::link_at_deploy_tests::opts(VerbKind::Action, false, false);
            o.requires = vec!["event-subscriptions".to_string()];
            pe.deploy("pe:req", &crate::tests::link_at_deploy_tests::verb_component(""), o).expect("deploy");
            let who = Principal { subject: Some("alice".to_string()), ..Default::default() };

            pe.set_advertised_features(Arc::new(std::collections::BTreeSet::new()));
            let err = pe.invoke("pe:req", Some(VerbKind::Action), &who, Vec::new()).expect_err("refused");
            assert!(format!("{err:?}").contains("unsupported-feature"), "{err:?}");

            // Control: advertised, the worker does not refuse it for the feature.
            pe.set_advertised_features(Arc::new(std::collections::BTreeSet::from(["event-subscriptions".to_string()])));
            let r = pe.invoke("pe:req", Some(VerbKind::Action), &who, Vec::new());
            assert!(!format!("{r:?}").contains("unsupported-feature"), "{r:?}");
        }
        /// An executor nobody told about confinement hands its workers no decision, and a worker refuses that rather
        /// than run unconfined.
        fn a_worker_of_an_executor_without_a_confinement_decision_refuses() {
            let Some(demo) = demo_bytes() else {
                crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "demo.wasm");
                return;
            };
            let Some(host) = host_binary() else {
                require_llm_test_artifacts_or_skip("restactd binary not built");
                return;
            };
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
            let inner = WasmtimeExecutor::new(store).unwrap();
            let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
            pe.with_test_compile_child();
            pe.set_exe(host);
            pe.deploy("pw:undecided", &demo, opts()).expect("deploy");
            let anon = Principal::anonymous();
            let refused = pe.invoke("pw:undecided", Some(VerbKind::Action), &anon, b"echo hi".to_vec());
            assert!(refused.is_err(), "a worker with no confinement decision must not run the verb: {refused:?}");
            // Control: the same executor, told to skip, runs it.
            pe.set_confinement(None);
            let out =
                pe.invoke("pw:undecided", Some(VerbKind::Action), &anon, b"echo hi".to_vec()).expect("worker invoke");
            assert!(String::from_utf8_lossy(&out).contains("hi"));
        }
        fn worker_invocation_round_trips_through_real_host_binary() {
            // Exercise the actual process-isolation path: deploy in-parent (shared
            // durable store), then `invoke` spawns the real host in `RESTACT_WORKER`
            // mode to run the verb tree and report back. Skips unless both the demo
            // component and the built host binary are present.
            let demo = match demo_bytes() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Demo,
                        "demo.wasm",
                    );
                    return;
                }
            };
            let (pe, _dir) = match process_executor_with_host() {
                Some(x) => x,
                None => {
                    require_llm_test_artifacts_or_skip("restactd binary not built");
                    return;
                }
            };
            pe.deploy("pw:echo", &demo, opts()).expect("deploy");
            let anon = Principal::anonymous();

            // Happy path: the worker runs the verb and returns its output.
            let out = pe.invoke("pw:echo", Some(VerbKind::Action), &anon, b"echo hi".to_vec()).expect("worker invoke");
            assert!(String::from_utf8_lossy(&out).contains("hi"));

            // A verb error is mapped by the worker and surfaced as a Remote error
            // (the parent honors the worker's pre-mapped status verbatim).
            let err =
                pe.invoke("pw:echo", Some(VerbKind::Action), &anon, b"grow 100".to_vec()).expect_err("memory bomb");
            assert!(matches!(err, InvokeError::Remote { status: 507, .. }), "got {err:?}");

            // A method mismatch (function required on an action) is the parent's own answer.
            let err = pe
                .invoke("pw:echo", Some(VerbKind::Function), &anon, b"echo hi".to_vec())
                .expect_err("method mismatch");
            assert!(matches!(err, InvokeError::MethodMismatch(VerbKind::Action)), "got {err:?}");

            // So is an unknown route.
            let err = pe.invoke("no:such", None, &anon, Vec::new()).expect_err("unknown route");
            assert!(matches!(err, InvokeError::VerbNotDeployed), "got {err:?}");
        }
        /// Route, then method, then quota, on both backends (ADR-0138 D7): an over-quota caller still
        /// learns that a route is absent or takes another method.
        fn route_and_method_are_judged_before_the_quota_on_both_backends() {
            let Some(demo) = demo_bytes() else {
                crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "demo.wasm");
                return;
            };
            let Some(host) = host_binary() else {
                require_llm_test_artifacts_or_skip("restactd binary not built");
                return;
            };
            let (action, function) = (Some(VerbKind::Action), Some(VerbKind::Function));
            let cases: [(&str, &str, Option<VerbKind>, &str); 7] = [
                ("absent route", "no:such", action, "absent"),
                ("absent route, no method", "no:such", None, "absent"),
                ("unaddressable object", "a/../b:act", action, "not-found"),
                ("function call on an action", "mq:act", function, "takes-action"),
                ("action call on a function", "mq:fn", action, "takes-function"),
                ("right action", "mq:act", action, "run"),
                ("right function", "mq:fn", function, "run"),
            ];
            let anon = Principal::anonymous();
            let mut wrong = Vec::new();
            for (isolated, over) in [(false, false), (false, true), (true, false), (true, true)] {
                let dir = tempfile::tempdir().unwrap();
                let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
                let mut inner = WasmtimeExecutor::new(store).unwrap();
                if over {
                    inner.set_quotas(None, Some(0));
                }
                let exec: Box<dyn Executor> = if isolated {
                    let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
                    pe.set_confinement(None);
                    pe.with_test_compile_child();
                    pe.set_exe(host.clone());
                    Box::new(pe)
                } else {
                    Box::new(inner)
                };
                exec.deploy("mq:act", &demo, opts()).expect("deploy action");
                exec.deploy("mq:fn", &demo, DeployOptions { kind: VerbKind::Function, ..opts() })
                    .expect("deploy function");
                for (name, route, required, want) in cases {
                    let want = if want == "run" && over { "quota" } else { want };
                    let got = exec.invoke(route, required, &anon, b"echo hi".to_vec());
                    let answered = match &got {
                        Ok(_) => "run",
                        Err(InvokeError::VerbNotDeployed) => "absent",
                        Err(InvokeError::NotFound) => "not-found",
                        Err(InvokeError::MethodMismatch(VerbKind::Action)) => "takes-action",
                        Err(InvokeError::MethodMismatch(VerbKind::Function)) => "takes-function",
                        Err(InvokeError::Quota(_)) => "quota",
                        Err(_) => "other",
                    };
                    if answered != want {
                        wrong.push(format!(
                            "[isolated={isolated} over={over}] {name}: want {want}, got {:?}",
                            got.map(|_| "run")
                        ));
                    }
                }
            }
            assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        }
        crate::tests::test_support::run_cases!(
            management_and_data_planes_delegate_to_inner,
            worker_refuses_a_verb_requiring_an_unadvertised_feature,
            a_worker_of_an_executor_without_a_confinement_decision_refuses,
            worker_invocation_round_trips_through_real_host_binary,
            route_and_method_are_judged_before_the_quota_on_both_backends,
        );
    }

    /// [`http_tests.rs`'s `require_js_or_skip`], duplicated here rather than
    /// shared (sibling private test modules, no common exposed seam) — fix
    /// round 1 (I-8): `RESTACT_REQUIRE_JS=1` turns a missing runner/host
    /// binary in [`llm_complete_refuses_under_process_isolation_from_a_real_js_guest`]
    /// from a silent skip into a hard failure, matching every other js-runner
    /// "required" convention (`spike-smoke.sh`/`conformance-test.sh`).
    fn require_llm_test_artifacts_or_skip(reason: &str) {
        if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
            panic!("RESTACT_REQUIRE_JS=1 but {reason}");
        }
        eprintln!("  (skip) {reason}");
    }

    fn js_runner_bytes() -> Option<Vec<u8>> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()?
            .join("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
        std::fs::read(p).ok()
    }

    /// A tiny loopback TCP listener that just counts connections — a canary
    /// for "the stub sees zero connections" (ADR-0095 D7). Deliberately does
    /// not even read/reply: if a connection ever lands here at all, the test
    /// has already failed, so there is nothing to assert about the bytes.
    struct Canary {
        addr: std::net::SocketAddr,
        hits: Arc<std::sync::atomic::AtomicU32>,
        handle: Option<std::thread::JoinHandle<()>>,
        stop: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Canary {
        fn start() -> Self {
            use std::net::ToSocketAddrs as _;
            let bind_to = "localhost:0".to_socket_addrs().expect("resolve").next().expect("addr");
            let listener = std::net::TcpListener::bind(bind_to).expect("bind loopback");
            listener.set_nonblocking(true).expect("nonblocking");
            let addr = listener.local_addr().expect("addr");
            let hits = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (hits_w, stop_w) = (hits.clone(), stop.clone());
            let handle = std::thread::spawn(move || {
                while !stop_w.load(std::sync::atomic::Ordering::SeqCst) {
                    if listener.accept().is_ok() {
                        hits_w.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
            Self { addr, hits, handle: Some(handle), stop }
        }
        fn port(&self) -> u16 {
            self.addr.port()
        }
        fn hit_count(&self) -> u32 {
            self.hits.load(std::sync::atomic::Ordering::SeqCst)
        }
    }
    impl Drop for Canary {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn js_llm_opts() -> DeployOptions {
        DeployOptions {
            http: None,
            kind: VerbKind::Action,
            // restact#342: not a timing test; the 2 s default budget 504s on a loaded runner.
            limits: Limits { wall_clock_ms: 30_000, ..Limits::default() },
            allowed_calls: HashSet::new(),
            source_media_type: "text/javascript".to_string(),
            policy: Policy::default_for("anonymous"),
            grant_compose: false,
            grant_data: false,
            grant_event: false,
            grant_llm: true,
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

    /// A function's publish is `forbidden-side-effect` whatever its `event` grant; an action without the grant
    /// is `forbidden`. The same on both backends.
    #[test]
    fn a_functions_publish_is_a_side_effect_refusal_on_both_backends() {
        let Some(runner) = js_runner_bytes() else {
            require_llm_test_artifacts_or_skip("js runner not built");
            return;
        };
        let Some(host) = host_binary() else {
            require_llm_test_artifacts_or_skip("restactd binary not built");
            return;
        };
        let src = br#"function invoke(i){ publish("pf/t","ping","{}"); return "published"; }"#;
        let anon = Principal::anonymous();
        let mut wrong = Vec::new();
        for isolated in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
            let inner = WasmtimeExecutor::new(store).unwrap();
            let exec: Box<dyn Executor> = if isolated {
                let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
                pe.set_confinement(None);
                pe.with_test_compile_child();
                pe.set_exe(host.clone());
                Box::new(pe)
            } else {
                Box::new(inner)
            };
            exec.register_script_runtime("text/javascript", &runner).expect("register js runner");
            for (route, kind, grant_event, want) in [
                ("pf/a:fn", VerbKind::Function, true, "forbidden-side-effect"),
                ("pf/b:fn", VerbKind::Function, false, "forbidden-side-effect"),
                ("pf/c:act", VerbKind::Action, false, "forbidden"),
            ] {
                exec.deploy_source(route, src, DeployOptions { kind, grant_event, ..js_llm_opts() }).expect("deploy");
                let code = match exec.invoke(route, Some(kind), &anon, Vec::new()) {
                    Ok(_) => "ran".to_string(),
                    Err(InvokeError::Guest { code, .. } | InvokeError::Remote { code, .. }) => code,
                    Err(e) => format!("{e:?}"),
                };
                if code != want {
                    wrong.push(format!("[isolated={isolated}] {route} grant={grant_event}: want {want}, got {code}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn a_workers_verb_cases() {
        /// The parent resolves the route before it starts a worker, so a worker that then finds no verb raced a
        /// deploy or a delete. The caller gets the fail-closed `not-found`: the parent never takes a worker's
        /// word over its own registry (ADR-0138 D7).
        fn a_workers_verb_not_deployed_is_answered_not_found() {
            let Some(demo) = demo_bytes() else {
                crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "demo.wasm");
                return;
            };
            let Some(host) = host_binary() else {
                require_llm_test_artifacts_or_skip("restactd binary not built");
                return;
            };
            let dir = tempfile::tempdir().unwrap();
            let store: Arc<dyn Store> = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
            let inner = WasmtimeExecutor::new(store.clone()).unwrap();
            let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
            pe.set_confinement(None);
            pe.with_test_compile_child();
            pe.set_exe(host);
            let anon = Principal::anonymous();

            // A route the parent does not resolve is answered by the parent.
            let err = pe.invoke("no:such", None, &anon, Vec::new()).expect_err("absent in both");
            assert!(matches!(err, InvokeError::VerbNotDeployed), "the route is absent: {err:?}");

            // Deployed through the parent, then removed from the store behind its back: the worker finds
            // nothing, the parent's registry still resolves the route.
            pe.deploy("pw:gone", &demo, opts()).expect("deploy");
            let out =
                pe.invoke("pw:gone", Some(VerbKind::Action), &anon, b"echo hi".to_vec()).expect("control: it runs");
            assert!(String::from_utf8_lossy(&out).contains("hi"));
            store.delete_deployment("pw:gone").expect("delete behind the parent");
            let err = pe
                .invoke("pw:gone", Some(VerbKind::Action), &anon, b"echo hi".to_vec())
                .expect_err("the worker cannot find it");
            assert!(
                matches!(&err, InvokeError::Remote { status: 404, code, .. } if code == "not-found"),
                "the parent still resolves the route, so the worker's verb-not-deployed becomes not-found: {err:?}"
            );
        }
        /// A worker whose wasm deadline has already passed starts no frame: the response is a
        /// timeout (504) that consumed no fuel. Drives the real worker binary behind a proxy that overrides the
        /// request's deadline, so it pins the call site in `invoke_core`, not only the deadline helper.
        fn a_worker_past_its_wasm_deadline_runs_nothing_and_answers_504_with_no_fuel() {
            let Some(demo) = demo_bytes() else {
                crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "demo.wasm");
                return;
            };
            let Some((mut pe, dir)) = process_executor_with_host() else {
                require_llm_test_artifacts_or_skip("restactd binary not built");
                return;
            };
            let (proxy, out) = crate::tests::worker_no_cache_key_tests::patching_worker(
                dir.path(),
                &host_binary().expect("restactd binary"),
            );
            pe.set_exe(proxy);
            pe.deploy("pw:echo", &demo, opts()).expect("deploy");
            let run = |patch: &serde_json::Value| -> (Result<Vec<u8>, InvokeError>, WireResponse) {
                std::fs::write(out.join("patch.json"), patch.to_string()).unwrap();
                let got = pe.invoke("pw:echo", Some(VerbKind::Action), &Principal::anonymous(), b"echo hi".to_vec());
                let reply = std::fs::read(out.join("reply.json")).expect("the worker's reply frame");
                (got, serde_json::from_slice(&reply).expect("a WireResponse in the reply frame"))
            };
            let (_, ok) = run(&serde_json::json!({}));
            assert!(ok.ok, "control: with no deadline the verb runs: {:?}", ok.detail);
            let (_, late) = run(&serde_json::json!({"deadline_unix_ms": 1}));
            assert!(!late.ok);
            assert_eq!(late.status, Some(504), "{:?}", late.detail);
            assert_eq!(late.consumed_fuel, 0, "no frame started, so no fuel was spent");
        }
        /// ADR-0108 D7, process backend: the `readers:<path>` execute gate
        /// is enforced INSIDE the worker subprocess, against the shared durable store,
        /// and is live across invocations (each invoke is a fresh worker that reads
        /// the CURRENT object state). Mirrors the wasmtime-backend http tests; the
        /// black-box twin is the conformance suite's `AUTHZ/READERS-*` cases.
        fn readers_execute_gate_is_enforced_in_the_worker_live_and_fails_closed() {
            let demo = match demo_bytes() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Demo,
                        "demo.wasm",
                    );
                    return;
                }
            };
            let (pe, _dir) = match process_executor_with_host() {
                Some(x) => x,
                None => {
                    require_llm_test_artifacts_or_skip("restactd binary not built");
                    return;
                }
            };
            let who = |s: &str| Principal { subject: Some(s.to_string()), ..Principal::default() };
            let (alice, bob, carol) = (who("alice"), who("bob"), who("carol"));
            let put_ws = |read: &str| {
                let mut attrs = BTreeMap::new();
                attrs.insert("n".to_string(), serde_json::Value::from("1".to_string()));
                attrs.insert(
                    "$policy".to_string(),
                    serde_json::Value::from(format!(r#"{{"read":{read},"write":["owner"],"delete":["owner"]}}"#)),
                );
                pe.object_put("prw/ws", &alice, attrs, None).expect("object_put prw/ws");
            };
            put_ws(r#"["owner","sub:bob"]"#);
            let mut o = opts();
            o.policy = Policy {
                owner: "alice".to_string(),
                read: vec![crate::policy::Subject::Owner],
                execute: vec![crate::policy::Subject::Owner, crate::policy::Subject::Readers("prw/ws".to_string())],
                write: vec![crate::policy::Subject::Owner],
            };
            pe.deploy("pr:op", &demo, o).expect("deploy");
            let run = |p: &Principal| pe.invoke("pr:op", Some(VerbKind::Action), p, b"echo hi".to_vec());
            let is_403 =
                |e: &InvokeError| matches!(e, InvokeError::Forbidden(_) | InvokeError::Remote { status: 403, .. });

            assert!(run(&bob).is_ok(), "member admitted in the worker");
            let err = run(&carol).expect_err("non-member");
            assert!(is_403(&err), "non-member must be 403, got {err:?}");
            put_ws(r#"["owner"]"#);
            let err = run(&bob).expect_err("revoked");
            assert!(is_403(&err), "revoked member must be 403 on the next invoke, got {err:?}");
            put_ws(r#"["owner","sub:bob"]"#);
            assert!(run(&bob).is_ok(), "re-granted member admitted again");
            pe.object_delete("prw/ws", &alice, false, None).expect("delete prw/ws");
            let err = run(&bob).expect_err("object absent");
            assert!(is_403(&err), "absent object fails closed in the worker, got {err:?}");
            assert!(run(&alice).is_ok(), "the `owner` matcher still admits the verb owner");
        }
        /// ADR-0095 D7, from a REAL guest under process isolation: the
        /// gap `llm.rs`'s own module doc named — "nothing yet proves
        /// `effective.llm`/`granted_llm` reaches `llm::Host::complete` from a real
        /// wasm guest invocation" — closed here for the js-runner path AND the D7
        /// isolation refusal specifically, through the REAL subprocess re-exec
        /// (`RESTACT_WORKER=1`), not the pure `llm_refusal` predicate test
        /// (`wasm_exec.rs`'s `llm_seam_tests`). The connector is real and points
        /// at a live loopback listener — a canary.
        ///
        /// What actually proves the regression can be caught is the error-code
        /// assertion below (`typed-call-unavailable-under-isolation`), now that
        /// [`host_binary`] rebuilds the worker binary before every run — that is what disabling the D7 arm in
        /// `wasm_exec.rs` actually kills. The `canary.hit_count() == 0` assertion is honest DECORATION, not a second
        /// independent proof: a `build_worker_executor`'d worker never has an
        /// egress config or secrets backend wired AT ALL (that wiring happens
        /// only in the parent's `serve()`), so nothing could reach this canary
        /// even if the D7 check were bypassed entirely — confirmed by the same
        /// mutation, which left `hit_count()` at 0 while the primary
        /// assertion above failed. Making this negative load-bearing would need
        /// the worker to have a REAL egress config for the test's duration — a
        /// structural capability the worker deliberately does not have in
        /// production, not something to fake in for one test.
        fn llm_complete_refuses_under_process_isolation_from_a_real_js_guest() {
            let js_runner = match js_runner_bytes() {
                Some(b) => b,
                None => {
                    require_llm_test_artifacts_or_skip("js-runner.wasm unavailable");
                    return;
                }
            };
            let host = match host_binary() {
                Some(h) => h,
                None => {
                    require_llm_test_artifacts_or_skip("restactd binary not built");
                    return;
                }
            };
            let canary = Canary::start();
            let dir = tempfile::tempdir().unwrap();
            let concrete = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
            let store: Arc<dyn crate::store::Store> = concrete.clone();

            // A real, otherwise-usable `llm` connector (ADR-0095 D2) + the secret
            // it names — seeded directly into the shared store, mirroring
            // `llm.rs`'s own `llm_connector`/`secret_obj` test fixtures.
            let mut connector = BTreeMap::new();
            connector.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
            connector.insert(
                "$policy".to_string(),
                serde_json::Value::from(r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#.to_string()),
            );
            connector.insert("kind".to_string(), serde_json::Value::from("llm".to_string()));
            connector.insert("provider".to_string(), serde_json::Value::from("anthropic-messages/v1".to_string()));
            connector.insert(
                "destination".to_string(),
                serde_json::Value::from(format!(
                    r#"{{"host":"localhost","port":"{}","tls":"required"}}"#,
                    canary.port()
                )),
            );
            connector.insert("secretRefs".to_string(), serde_json::Value::from(r#"["ws/1/secrets/key"]"#.to_string()));
            connector.insert(
                "models".to_string(),
                serde_json::Value::from(
                    r#"{"default":"claude-3-5-sonnet","allowed":["claude-3-5-sonnet"]}"#.to_string(),
                ),
            );
            // Fix round 1 (I-2): `adr-0095-typed-connectors-impl` @ 943490c
            // (rebased onto here) refuses a budget-less connector before it ever
            // reaches D7's worker check — a `budget` member (and its paired
            // `<budget>/state`, seeded below) is required so this test still
            // exercises D7, not `budget-unconfigured`. Same shape as
            // `http_tests.rs`'s `llm_connector_attrs`/`llm_budget_state_attrs`.
            connector.insert("budget".to_string(), serde_json::Value::from("ws/1/budget".to_string()));
            crate::store::Store::put_attrs(store.as_ref(), "ws/1/connectors/anthropic", &connector)
                .expect("seed connector");
            let secret = crate::tests::secrets_rig::planted("alice", &["ws/1/connectors/anthropic"]);
            let record = crate::wasm_exec::secret_records::record_key("ws/1/secrets/key");
            crate::store::Store::put_attrs(store.as_ref(), &record, &secret).expect("seed secret");
            let mut budget = BTreeMap::new();
            budget.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
            budget.insert(
                "$policy".to_string(),
                serde_json::Value::from(r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#.to_string()),
            );
            budget.insert(
                "totals".to_string(),
                serde_json::Value::from(r#"{"periodStart":"0","nextLedgerSeq":"1"}"#.to_string()),
            );
            crate::store::Store::put_attrs(store.as_ref(), "ws/1/budget/state", &budget).expect("seed budget state");

            let mut inner = WasmtimeExecutor::new(store).unwrap();
            // The verb is only granted `llm` when the host offers the connector.
            match crate::egress::decide_egress_boot(
                Some("api.example.com:443"),
                Some("ws/{ws}/connectors"),
                false,
                true,
                Default::default(),
            ) {
                crate::egress::EgressBoot::On { config, .. } => inner.set_egress_config(config),
                other => panic!("expected the feature to configure, got {other:?}"),
            }
            let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
            pe.set_confinement(None);
            pe.with_test_compile_child();
            pe.set_exe(host);
            pe.register_script_runtime("text/javascript", &js_runner).expect("register js runner");
            let src = r#"function invoke(i) {
                return llm.complete({
                    connector: "ws/1/connectors/anthropic",
                    messages: [{role: "user", content: "hi"}]
                });
            }"#;
            pe.deploy_source("wrk:llm", src.as_bytes(), js_llm_opts()).expect("deploy js verb");
            assert!(Executor::verb_info(&pe, "wrk:llm").expect("deployed").granted_llm, "the verb must be granted llm");

            // The caller's subject is a marker the budget's state must never come to hold.
            let alice = Principal { subject: Some("zzmark1549".to_string()), ..Default::default() };
            let err = pe
                .invoke("wrk:llm", Some(VerbKind::Action), &alice, Vec::new())
                .expect_err("a worker must refuse llm.complete");
            assert!(
                matches!(&err, InvokeError::Remote { code, .. } if code == "typed-call-unavailable-under-isolation"),
                "got {err:?}"
            );

            // Give the canary a moment to have observed anything that WOULD have
            // arrived (loopback + a subprocess round trip is well under this).
            // Decoration, not the proof — see this test's own doc comment (I-3/m-4).
            std::thread::sleep(Duration::from_millis(200));
            assert_eq!(canary.hit_count(), 0, "the stub must see ZERO connections under process isolation");

            // The refusal comes before any budget step: the state is as seeded and no ledger row exists.
            let state = crate::store::Store::get_attrs(concrete.as_ref(), "ws/1/budget/state").expect("state readable");
            assert_eq!(
                state.get("totals").and_then(|v| v.as_str()),
                Some(r#"{"periodStart":"0","nextLedgerSeq":"1"}"#),
                "a worker's refused llm call must leave the budget's totals untouched"
            );
            assert!(!format!("{state:?}").contains("zzmark1549"), "the caller's subject is nowhere in the state");
            assert!(
                crate::store::Store::get_attrs(concrete.as_ref(), "ws/1/budget/ledger/1")
                    .map_or(true, |a| a.is_empty()),
                "no ledger row"
            );
        }
        crate::tests::test_support::run_cases!(
            a_workers_verb_not_deployed_is_answered_not_found,
            a_worker_past_its_wasm_deadline_runs_nothing_and_answers_504_with_no_fuel,
            readers_execute_gate_is_enforced_in_the_worker_live_and_fails_closed,
            llm_complete_refuses_under_process_isolation_from_a_real_js_guest,
        );
    }

    #[test]
    fn reaping_a_worker_retires_cases() {
        /// ADR-0077 item 2, through the REAL subprocess path: reaping a worker
        /// must retire the parent's cached parse of the shared object index, because a
        /// worker opens its own `FsStore` over the same data dir and may have written
        /// it (review OPS-1 — the freshness requirement the companion cache was
        /// declined on the first time).
        ///
        /// Observed by the parse COUNT rather than by a worker that writes: it isolates
        /// exactly the link this test owns — that `run_in_worker` reaches
        /// `Store::note_foreign_write` when a real spawned process exits. That the
        /// invalidation then restores freshness is pinned at the store layer
        /// (`fsstore_index_cache_yields_to_a_reaped_workers_write`), and end to end over
        /// HTTP by `scripts/native-test.sh`'s process-isolation matrix.
        fn reaping_a_worker_retires_the_parents_cached_object_index() {
            let demo = match demo_bytes() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Demo,
                        "demo.wasm",
                    );
                    return;
                }
            };
            let host = match host_binary() {
                Some(h) => h,
                None => {
                    require_llm_test_artifacts_or_skip("restactd binary not built");
                    return;
                }
            };
            let dir = tempfile::tempdir().unwrap();
            let concrete = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
            let store: Arc<dyn crate::store::Store> = concrete.clone();
            let inner = WasmtimeExecutor::new(store).unwrap();
            let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
            pe.set_confinement(None);
            pe.with_test_compile_child();
            pe.set_exe(host);
            pe.deploy("pw:reap", &demo, opts()).expect("deploy");

            // Warm the parent's cache, then confirm it really is warm — otherwise the
            // assertion after the worker run could pass for the wrong reason.
            let _ = concrete.list_objects().unwrap();
            let warm = concrete.index_parses();
            let _ = concrete.list_objects().unwrap();
            assert_eq!(concrete.index_parses(), warm, "the parent's index cache is not engaged");

            pe.invoke("pw:reap", Some(VerbKind::Action), &Principal::anonymous(), b"echo hi".to_vec())
                .expect("worker invoke");

            let _ = concrete.list_objects().unwrap();
            assert_eq!(
                concrete.index_parses(),
                warm + 1,
                "the parent served a cached object index across a worker's whole \
                 lifetime — a worker write would have been invisible (review OPS-1)"
            );
        }
        fn worker_that_outlives_the_deadline_is_killed_as_timeout() {
            // A near-zero worker deadline makes the parent kill the subprocess before
            // it can answer → InvokeError::Timeout (the outer kill path, PERF-C1).
            let demo = match demo_bytes() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Demo,
                        "demo.wasm",
                    );
                    return;
                }
            };
            let (mut pe, _dir) = match process_executor_with_host() {
                Some(x) => x,
                None => {
                    require_llm_test_artifacts_or_skip("restactd binary not built");
                    return;
                }
            };
            pe.deploy("pw:slow", &demo, opts()).expect("deploy");
            pe.set_worker_timeout_ms(1); // 1 ms: the worker cannot finish in time
            let err = pe
                .invoke("pw:slow", Some(VerbKind::Action), &Principal::anonymous(), b"echo hi".to_vec())
                .expect_err("deadline");
            assert!(matches!(err, InvokeError::Timeout), "got {err:?}");
        }
        /// #722 E5: a worker killed at the deadline after a set-bytes reports nothing, yet the bytes it
        /// wrote through are reclaimed, because the parent releases the worker's pins after reaping it.
        /// A watcher confirms the worker really wrote before it was killed, so the absence afterwards
        /// is a reclaim and not a kill that came too early.
        fn a_killed_workers_unreferenced_blob_is_reclaimed() {
            let probe = {
                let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm");
                match std::fs::read(p) {
                    Ok(b) => b,
                    Err(_) => {
                        crate::tests::require_artifact::missing(
                            crate::tests::require_artifact::Artifact::Demo,
                            "obj_probe.wasm",
                        );
                        return;
                    }
                }
            };
            let host = match host_binary() {
                Some(h) => h,
                None => {
                    require_llm_test_artifacts_or_skip("restactd binary not built");
                    return;
                }
            };
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
            let inner = WasmtimeExecutor::new(store.clone()).unwrap();
            let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
            pe.set_confinement(None);
            pe.with_test_compile_child();
            pe.set_exe(host);
            let mut o = opts();
            o.limits = Limits { wall_clock_ms: 120_000, fuel: 100_000_000_000_000, ..Limits::default() };
            pe.deploy("pw/e5:spin", &probe, o).expect("deploy");
            let mut attrs = crate::store::Attrs::new();
            attrs.insert(
                "$policy".into(),
                serde_json::json!(r#"{"read":["public"],"write":["public"],"delete":["public"]}"#),
            );
            store.put_attrs("pw/e5", &attrs).expect("seed the bound object");

            let text = format!("spin-{}", crate::store::sha256_hex(dir.path().to_string_lossy().as_bytes()));
            let sha = crate::store::sha256_hex(text.as_bytes());
            let file = crate::store::fs_store_root(dir.path()).join("blobs").join(format!("{sha}.wasm"));
            let seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let watcher = {
                let (file, seen, stop) = (file.clone(), seen.clone(), stop.clone());
                std::thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                        if file.exists() {
                            seen.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                })
            };
            // Long enough for the worker to start and write, short enough to keep the test quick; the
            // probe then spins until the parent's deadline kills it.
            pe.set_worker_timeout_ms(6_000);
            let err = pe
                .invoke(
                    "pw/e5:spin",
                    Some(VerbKind::Action),
                    &Principal::anonymous(),
                    format!("setbytes-spin text/plain {text}").into_bytes(),
                )
                .expect_err("the spinning worker is killed at the deadline");
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            watcher.join().unwrap();
            assert!(matches!(err, InvokeError::Timeout), "got {err:?}");
            assert!(
                seen.load(std::sync::atomic::Ordering::SeqCst),
                "the worker never wrote its blob before the kill, so the case is vacuous"
            );
            assert!(
                !store.get_attrs("pw/e5").unwrap().contains_key("$blob"),
                "the killed worker committed no reference"
            );
            assert!(!file.exists(), "the parent's release after the reap reclaimed the killed worker's blob");
            assert!(store.blob_unbounded(&sha).unwrap().is_none(), "and the store agrees");
        }
        crate::tests::test_support::run_cases!(
            reaping_a_worker_retires_the_parents_cached_object_index,
            worker_that_outlives_the_deadline_is_killed_as_timeout,
            a_killed_workers_unreferenced_blob_is_reclaimed,
        );
    }

    /// A worker killed mid-write leaves a blob temp file named for its pid. The parent's reap removes it.
    /// The watcher plants one named for this executor's worker (by the pid it recorded) once the worker
    /// has written, then SIGKILLs it, and plants a second for a pid that is not a worker, which must stay.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_killed_workers_blob_temp_file_is_removed_by_the_reap() {
        let probe = {
            let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .unwrap()
                .join("examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm");
            match std::fs::read(p) {
                Ok(b) => b,
                Err(_) => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Demo,
                        "obj_probe.wasm",
                    );
                    return;
                }
            }
        };
        let host = match host_binary() {
            Some(h) => h,
            None => {
                require_llm_test_artifacts_or_skip("restactd binary not built");
                return;
            }
        };
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
        let inner = WasmtimeExecutor::new(store.clone()).unwrap();
        let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
        pe.set_confinement(None);
        pe.with_test_compile_child();
        pe.set_exe(host);
        let mut o = opts();
        o.limits = Limits { wall_clock_ms: 120_000, fuel: 100_000_000_000_000, ..Limits::default() };
        pe.deploy("pw/tmp:spin", &probe, o).expect("deploy");
        let mut attrs = crate::store::Attrs::new();
        attrs.insert(
            "$policy".into(),
            serde_json::json!(r#"{"read":["public"],"write":["public"],"delete":["public"]}"#),
        );
        store.put_attrs("pw/tmp", &attrs).expect("seed the bound object");

        let text = format!("spin-{}", crate::store::sha256_hex(dir.path().to_string_lossy().as_bytes()));
        let sha = crate::store::sha256_hex(text.as_bytes());
        let blobs = crate::store::fs_store_root(dir.path()).join("blobs");
        let worker_tmp = Arc::new(std::sync::Mutex::new(None::<std::path::PathBuf>));
        let stranger_tmp = blobs.join(crate::store::temp_file_name(&format!("{sha}.wasm"), u32::MAX, 0));
        std::fs::write(&stranger_tmp, b"not a worker's").unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watcher = {
            let (blobs, worker_tmp, stop, pids) = (blobs.clone(), worker_tmp.clone(), stop.clone(), pe.spawned_pids());
            let sha = sha.clone();
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    let pid = pids.lock().unwrap().last().copied();
                    if let (Some(pid), true) = (pid, blobs.join(format!("{sha}.wasm")).exists()) {
                        let tmp = blobs.join(crate::store::temp_file_name(&format!("{sha}.wasm"), pid, 0));
                        std::fs::write(&tmp, b"half-written").unwrap();
                        *worker_tmp.lock().unwrap() = Some(tmp);
                        // Killed as if mid-write: a worker that exits on its own has finished its writes.
                        let killed = std::process::Command::new("kill").args(["-KILL", &pid.to_string()]).status();
                        assert!(killed.is_ok_and(|s| s.success()), "could not kill the worker {pid}");
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            })
        };
        pe.set_worker_timeout_ms(6_000);
        let logs = crate::telemetry::test_capture::CaptureLayer::new();
        let _guard = {
            use tracing_subscriber::layer::SubscriberExt as _;
            tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()))
        };
        tracing::callsite::rebuild_interest_cache();
        let err = pe
            .invoke(
                "pw/tmp:spin",
                Some(VerbKind::Action),
                &Principal::anonymous(),
                format!("setbytes-spin text/plain {text}").into_bytes(),
            )
            .expect_err("the killed worker answers no result");
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        watcher.join().unwrap();
        // A SIGKILLed worker writes no reply frame, so the exchange breaks: not the deadline's `Timeout`.
        assert!(
            matches!(&err, InvokeError::Remote { status: 500, detail, .. } if detail == WORKER_NO_REPLY_DETAIL),
            "the worker must die by the kill, not its own deadline: got {err:?}"
        );
        let lines: Vec<String> = logs.events().iter().filter_map(|e| e.fields.get("message").cloned()).collect();
        assert!(lines.iter().any(|m| m.starts_with("worker exchange: frame i/o")), "{lines:?}");
        let planted = worker_tmp
            .lock()
            .unwrap()
            .clone()
            .expect("the watcher never found the live worker, so the case is vacuous");
        assert!(!planted.exists(), "the reap left the dead worker's temp file {planted:?}");
        assert!(stranger_tmp.exists(), "a temp file named for another pid must stay");
    }

    // ═════════════════════════════════════════════════════════════════════
    // ADR-0100 B.5 — `restact.worker.exit` under `RESTACT_ISOLATION=process`
    // (`ok`|`timeout`|`killed`|`decode-failed`, D4's closed enum). Every
    // scenario here drives the REAL `ProcessExecutor::invoke` synchronously
    // (no `.await` anywhere in this call chain), so a plain
    // `tracing::subscriber::set_default` guard covering the whole call is
    // sufficient — no spawn_blocking carry-over concern applies at this
    // layer (that pin lives in `spans_tests.rs`, at the async HTTP seam).
    // ═════════════════════════════════════════════════════════════════════

    fn capture_worker_span(f: impl FnOnce()) -> Vec<crate::telemetry::test_capture::CapturedSpan> {
        use tracing_subscriber::layer::SubscriberExt as _;
        let layer = crate::telemetry::test_capture::CaptureLayer::new();
        let subscriber = tracing_subscriber::registry().with(layer.clone());
        let _guard = tracing::subscriber::set_default(subscriber);
        f();
        layer.spans_named("restact.worker")
    }

    #[test]
    fn worker_wasi_sleep_forever_cases() {
        fn worker_wasi_sleep_forever_ends_at_the_verb_wall_limit_not_the_worker_timeout() {
            // restact#976: a verb parked in a WASI host call (`sleep(Duration::MAX)`) is bounded
            // today only by the worker kill. The verb's own wall limit must end it first, with the
            // usual wall-limit error. The worker timeout is set far above the wall limit so the
            // kill path cannot satisfy this.
            let probe = {
                let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("examples/clock-probe-sdk/target/wasm32-wasip2/release/clock_probe_sdk.wasm");
                match std::fs::read(p) {
                    Ok(b) => b,
                    Err(_) => {
                        crate::tests::require_artifact::missing(
                            crate::tests::require_artifact::Artifact::Demo,
                            "clock_probe_sdk.wasm",
                        );
                        return;
                    }
                }
            };
            let (mut pe, _dir) = match process_executor_with_host() {
                Some(x) => x,
                None => {
                    require_llm_test_artifacts_or_skip("restactd binary not built");
                    return;
                }
            };
            let mut o = opts();
            o.limits = Limits { wall_clock_ms: 1_500, ..Limits::default() };
            pe.deploy("pw:sleep", &probe, o).expect("deploy");
            pe.set_worker_timeout_ms(10_000);
            let t = std::time::Instant::now();
            let err = pe
                .invoke("pw:sleep", Some(VerbKind::Action), &Principal::anonymous(), b"sleep:max".to_vec())
                .expect_err("a forever sleep must not succeed");
            let took = t.elapsed();
            assert!(matches!(err, InvokeError::Timeout), "got {err:?}");
            assert!(
                took < std::time::Duration::from_secs(5),
                "ended after {took:?}: bounded by the 10 s worker kill, not the 1500 ms verb wall limit"
            );
        }
        fn worker_span_records_ok_exit_class() {
            // This was a bare `eprintln!`/`return`, so a lane
            // missing the js-runner artifact or built host binary passed
            // vacuously with no `RESTACT_REQUIRE_JS=1` escape hatch, unlike
            // every sibling "required artifact" convention in this repo.
            let js_runner = match js_runner_bytes() {
                Some(b) => b,
                None => {
                    require_llm_test_artifacts_or_skip("js-runner.wasm unavailable");
                    return;
                }
            };
            let (pe, _dir) = match process_executor_with_host() {
                Some(x) => x,
                None => {
                    require_llm_test_artifacts_or_skip("restactd binary not built");
                    return;
                }
            };
            pe.register_script_runtime("text/javascript", &js_runner).expect("register js runner");
            pe.deploy_source("wrk:ok", b"function invoke(i){ return i; }", js_llm_opts()).expect("deploy js verb");

            let workers = capture_worker_span(|| {
                let out = pe
                    .invoke("wrk:ok", Some(VerbKind::Action), &Principal::anonymous(), b"hi".to_vec())
                    .expect("worker invoke");
                assert_eq!(out, b"hi");
            });
            assert_eq!(workers.len(), 1, "expected one restact.worker span");
            assert_eq!(
                workers[0].fields.get("restact.worker.exit").map(String::as_str),
                Some("ok"),
                "got {:?}",
                workers[0].fields
            );
        }
        fn worker_span_records_timeout_exit_class() {
            // Same fix as `worker_span_records_ok_exit_class`
            // above.
            let js_runner = match js_runner_bytes() {
                Some(b) => b,
                None => {
                    require_llm_test_artifacts_or_skip("js-runner.wasm unavailable");
                    return;
                }
            };
            let (mut pe, _dir) = match process_executor_with_host() {
                Some(x) => x,
                None => {
                    require_llm_test_artifacts_or_skip("restactd binary not built");
                    return;
                }
            };
            pe.register_script_runtime("text/javascript", &js_runner).expect("register js runner");
            pe.deploy_source("wrk:slow", b"function invoke(i){ return i; }", js_llm_opts()).expect("deploy js verb");
            pe.set_worker_timeout_ms(1); // the worker cannot finish in 1ms

            let workers = capture_worker_span(|| {
                let err = pe
                    .invoke("wrk:slow", Some(VerbKind::Action), &Principal::anonymous(), b"hi".to_vec())
                    .expect_err("deadline");
                assert!(matches!(err, InvokeError::Timeout), "got {err:?}");
            });
            assert_eq!(workers.len(), 1, "expected one restact.worker span");
            assert_eq!(
                workers[0].fields.get("restact.worker.exit").map(String::as_str),
                Some("timeout"),
                "got {:?}",
                workers[0].fields
            );
        }
        fn worker_span_records_decode_failed_exit_class() {
            // No real host binary or deploy is needed: `set_exe` redirects the
            // spawn at `/bin/echo`, which ignores stdin, prints one bare
            // newline to stdout, and exits 0 near-instantly — valid process
            // exit, invalid `WireResponse` JSON.
            if !std::path::Path::new("/bin/echo").exists() {
                eprintln!("  (skip) /bin/echo unavailable on this machine");
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
            let inner = WasmtimeExecutor::new(store).unwrap();
            crate::tests::test_support::register_stub_route(&inner, "any:thing");
            let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
            pe.set_confinement(None);
            pe.set_exe(std::path::PathBuf::from("/bin/echo"));

            let workers = capture_worker_span(|| {
                let err = pe
                    .invoke("any:thing", None, &Principal::anonymous(), Vec::new())
                    .expect_err("garbage stdout must not decode as a WireResponse");
                assert!(matches!(&err, InvokeError::Remote { code, .. } if code == "internal"), "got {err:?}");
            });
            assert_eq!(workers.len(), 1, "expected one restact.worker span");
            assert_eq!(
                workers[0].fields.get("restact.worker.exit").map(String::as_str),
                Some("decode-failed"),
                "got {:?}",
                workers[0].fields
            );
        }
        crate::tests::test_support::run_cases!(
            worker_wasi_sleep_forever_ends_at_the_verb_wall_limit_not_the_worker_timeout,
            worker_span_records_ok_exit_class,
            worker_span_records_timeout_exit_class,
            worker_span_records_decode_failed_exit_class,
        );
    }

    // ═════════════════════════════════════════════════════════════════════
    // `ProcessExecutor::invoke`'s `restact.invoke` span (see the doc comment
    // on `invoke` above) records `restact.invoke.outcome` via
    // `facade::invoke_outcome(&result)`. An earlier design classified
    // `Remote{code,..}` by re-deriving from `code` (`"forbidden"` →
    // `policy-denied`, `"cpu-budget"`/`"quota"` → `fuel-exhausted`,
    // anything else → `verb-error`) — retired, because `code` can be a
    // guest's own chosen string (`Guest{code:"forbidden"}` flattened by
    // `invoke_error_parts`), so classifying by it let a guest steer its own
    // outcome tag. Current behavior: every `Remote{..}` classifies
    // `worker-failed` unconditionally (`facade::invoke_outcome`'s `Remote`
    // arm); the worker's OWN native classification (computed in-process, on
    // the fully-typed error, before any guest-visible string exists) is
    // what actually reaches the parent, via `WireResponse.outcome`/
    // `wire_outcome` above — never a re-derivation from `code`.
    // `capture_invoke_span` mirrors `capture_worker_span` above but selects
    // `restact.invoke` instead of `restact.worker`.
    // ═════════════════════════════════════════════════════════════════════

    fn capture_invoke_span(f: impl FnOnce()) -> Vec<crate::telemetry::test_capture::CapturedSpan> {
        use tracing_subscriber::layer::SubscriberExt as _;
        let layer = crate::telemetry::test_capture::CaptureLayer::new();
        let subscriber = tracing_subscriber::registry().with(layer.clone());
        let _guard = tracing::subscriber::set_default(subscriber);
        f();
        layer.spans_named("restact.invoke")
    }

    #[test]
    fn worker_span_records_decode_cases() {
        /// `/bin/echo` ignores stdin and exits near-instantly, so a request
        /// large enough to overflow the pipe's 64 KiB buffer makes the parent's
        /// `stdin.write_all` fail with EPIPE DETERMINISTICALLY — no timing race,
        /// unlike the small requests the sibling tests above/below send (whose
        /// EPIPE depends on whether the child has already exited by the time
        /// the parent writes, which is why those were found flaky under load).
        /// A child that spawned successfully and then exited/closed its pipe
        /// before or during the write is NOT a spawn failure; it must still be
        /// classified from what it actually did — here, `decode-failed` (echo's
        /// stdout is not a `WireResponse`).
        fn worker_span_records_decode_failed_exit_class_when_stdin_write_epipes_after_a_large_input() {
            if !std::path::Path::new("/bin/echo").exists() {
                eprintln!("  (skip) /bin/echo unavailable on this machine");
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
            let inner = WasmtimeExecutor::new(store).unwrap();
            crate::tests::test_support::register_stub_route(&inner, "any:thing");
            let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
            pe.set_confinement(None);
            pe.set_exe(std::path::PathBuf::from("/bin/echo"));

            // > the pipe's 64 KiB capacity — guarantees the write blocks (or is
            // refused) rather than completing before echo has any chance to exit.
            let big_input = vec![b'x'; 1024 * 1024];
            let workers = capture_worker_span(|| {
                let err = pe
                    .invoke("any:thing", None, &Principal::anonymous(), big_input)
                    .expect_err("garbage stdout must not decode as a WireResponse");
                assert!(matches!(&err, InvokeError::Remote { code, .. } if code == "internal"), "got {err:?}");
            });
            assert_eq!(workers.len(), 1, "expected one restact.worker span");
            assert_eq!(
                workers[0].fields.get("restact.worker.exit").map(String::as_str),
                Some("decode-failed"),
                "an EPIPE on stdin after a successful spawn must classify from what the child \
                 actually did (decode-failed here, since the child ran and exited with garbage \
                 stdout), never spawn-failed (that means the worker never started, or the parent \
                 lost its own handle to it); got {:?}",
                workers[0].fields
            );
        }
        /// D4's `restact.worker.exit` closed enum gains `spawn-failed`, reserved
        /// for `Command::spawn`/stdout-take/`wait`/reader-panic failures — a
        /// process that never ran, or one whose plumbing broke before it could
        /// produce ANY output — distinct from `decode-failed`, which means a
        /// process exited cleanly but its stdout was not valid `WireResponse`
        /// JSON (`worker_span_records_decode_failed_exit_class` above, via
        /// `/bin/echo`). A stdin-write failure is NOT in `spawn-failed`'s list:
        /// by the time a write to the child can fail, it has already spawned,
        /// so it falls through to the wait/drain/decode path and is classified
        /// from what it actually did instead. `set_exe` at a nonexistent path
        /// makes `cmd.spawn()` itself fail (ENOENT); that arm (this file,
        /// the `Err(e)` right after `cmd.spawn()`) must classify as
        /// `spawn-failed`, never `decode-failed`.
        fn worker_span_records_spawn_failed_exit_class_when_the_worker_binary_does_not_exist() {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
            let inner = WasmtimeExecutor::new(store).unwrap();
            crate::tests::test_support::register_stub_route(&inner, "any:thing");
            let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
            pe.set_confinement(None);
            let nonexistent = dir.path().join("no-such-restactd-binary");
            assert!(!nonexistent.exists(), "fixture bug: path must not exist");
            pe.set_exe(nonexistent);

            let workers = capture_worker_span(|| {
                let err = pe
                    .invoke("any:thing", None, &Principal::anonymous(), Vec::new())
                    .expect_err("a nonexistent worker binary must not report success");
                assert!(matches!(&err, InvokeError::Remote { code, .. } if code == "internal"), "got {err:?}");
            });
            assert_eq!(workers.len(), 1, "expected one restact.worker span");
            assert_eq!(
                workers[0].fields.get("restact.worker.exit").map(String::as_str),
                Some("spawn-failed"),
                "a worker that never spawned must be classified `spawn-failed`, distinct from \
                 `decode-failed` (a clean exit with unparseable stdout); got {:?}",
                workers[0].fields
            );
        }
        fn worker_span_records_killed_exit_class_when_the_child_dies_by_signal() {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
            let inner = WasmtimeExecutor::new(store).unwrap();
            crate::tests::test_support::register_stub_route(&inner, "any:thing");
            let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
            pe.set_confinement(None);

            // A minimal self-terminating "worker": the kernel execs it directly
            // off its shebang line (`Command::new` passes no args), and it dies
            // by SIGKILL of its OWN making before producing any stdout — a
            // process death distinct from BOTH the parent's timeout-kill path
            // AND a clean exit with unparseable stdout.
            let killer = dir.path().join("self_kill.sh");
            crate::tests::compile_deploy_tests::script(&killer, "#!/bin/sh\nkill -9 $$\n");
            pe.set_exe(killer);

            let workers = capture_worker_span(|| {
                let err = pe
                    .invoke("any:thing", None, &Principal::anonymous(), Vec::new())
                    .expect_err("a signal-killed worker must not report success");
                assert!(matches!(&err, InvokeError::Remote { code, .. } if code == "internal"), "got {err:?}");
            });
            assert_eq!(workers.len(), 1, "expected one restact.worker span");
            assert_eq!(
                workers[0].fields.get("restact.worker.exit").map(String::as_str),
                Some("killed"),
                "a child that dies by signal (not the parent's own timeout kill, not a clean exit \
                 with bad JSON) must be classified `killed`, distinct from `timeout`/`decode-failed`; \
                 got {:?}",
                workers[0].fields
            );
        }
        /// The isolated site labels a delegated request's
        /// invoke span `delegated` (and an ordinary one by its principal's shape).
        fn the_isolated_invoke_span_of_a_delegated_request_is_labelled_delegated() {
            let Some(js_runner) = js_runner_bytes() else {
                crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Js, "js-runner.wasm");
                return;
            };
            let Some((pe, _dir)) = process_executor_with_host() else {
                require_llm_test_artifacts_or_skip("restactd binary not built");
                return;
            };
            pe.register_script_runtime("text/javascript", &js_runner).expect("register js runner");
            pe.deploy_source(
                "wrk:kind",
                b"function invoke(i){ return 'ok'; }",
                js_opts_with_policy(Policy::default_for("anonymous")),
            )
            .expect("deploy js verb");
            let kind = |delegated: bool| {
                let spans = capture_invoke_span(|| {
                    crate::delegation::with_invoke_delegated(delegated, || {
                        pe.invoke("wrk:kind", Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
                            .expect("invoke");
                    });
                });
                assert_eq!(spans.len(), 1);
                spans[0].fields.get(crate::telemetry::facade::CALLER_KIND).cloned()
            };
            assert_eq!(kind(false).as_deref(), Some("anonymous"), "control");
            assert_eq!(kind(true).as_deref(), Some("delegated"));
        }
        crate::tests::test_support::run_cases!(
            worker_span_records_decode_failed_exit_class_when_stdin_write_epipes_after_a_large_input,
            worker_span_records_spawn_failed_exit_class_when_the_worker_binary_does_not_exist,
            worker_span_records_killed_exit_class_when_the_child_dies_by_signal,
            the_isolated_invoke_span_of_a_delegated_request_is_labelled_delegated,
        );
    }

    /// There was no `RESTACT_ISOLATION=process` test at the HTTP seam (i.e.
    /// the `Executor::invoke` seam this whole module drives), so the
    /// PROCESS-ISOLATION variant of D4's tree — pinning that
    /// `restact.worker`/`restact.store.op`/`restact.egress.call` are
    /// children of `restact.invoke` — had no coverage. This captures BOTH span names from one
    /// window (unlike `capture_invoke_span`/`capture_worker_span` above,
    /// which each select one name) so the parent-by-id comparison below can
    /// be made.
    fn capture_invoke_and_worker_spans(f: impl FnOnce()) -> Vec<crate::telemetry::test_capture::CapturedSpan> {
        use tracing_subscriber::layer::SubscriberExt as _;
        let layer = crate::telemetry::test_capture::CaptureLayer::new();
        let subscriber = tracing_subscriber::registry().with(layer.clone());
        let _guard = tracing::subscriber::set_default(subscriber);
        f();
        layer.spans()
    }

    /// A JS-source `DeployOptions` with a caller-supplied policy and every
    /// grant off — none of the B1 scenarios need compose/data/event/llm.
    fn js_opts_with_policy(policy: Policy) -> DeployOptions {
        DeployOptions {
            http: None,
            kind: VerbKind::Action,
            // restact#342: not a timing test; the 2 s default budget 504s on a loaded runner.
            limits: Limits { wall_clock_ms: 30_000, ..Limits::default() },
            allowed_calls: HashSet::new(),
            source_media_type: "text/javascript".to_string(),
            policy,
            grant_compose: false,
            grant_data: false,
            grant_event: false,
            grant_llm: false,
            produces: None,
            runs_as_owner: false,
            invoker_grant: false,
            paused: false,
            deployed_by: None,
            description: None,
            requires: Vec::new(),
            schemas: Default::default(),
            stamp: Default::default(),
        }
    }

    #[test]
    fn i4_worker_span_cases() {
        /// I4: `restact.worker` (created inside `run_in_worker`, called from
        /// `ProcessExecutor::invoke` while the `restact.invoke` span built above
        /// it is entered) must be a CHILD of that `restact.invoke` span — a span
        /// id comparison, not just a name match.
        fn i4_worker_span_is_a_child_of_the_invoke_span_under_process_isolation() {
            let js_runner = match js_runner_bytes() {
                Some(b) => b,
                None => {
                    require_llm_test_artifacts_or_skip("js-runner.wasm unavailable");
                    return;
                }
            };
            let (pe, _dir) = match process_executor_with_host() {
                Some(x) => x,
                None => {
                    require_llm_test_artifacts_or_skip("restactd binary not built");
                    return;
                }
            };
            pe.register_script_runtime("text/javascript", &js_runner).expect("register js runner");
            pe.deploy_source(
                "wrk:treecheck",
                b"function invoke(i){ return i; }",
                js_opts_with_policy(Policy::default_for("anonymous")),
            )
            .expect("deploy js verb");

            let spans = capture_invoke_and_worker_spans(|| {
                let out = pe
                    .invoke("wrk:treecheck", Some(VerbKind::Action), &Principal::anonymous(), b"hi".to_vec())
                    .expect("worker invoke");
                assert_eq!(out, b"hi");
            });
            let invokes: Vec<_> = spans.iter().filter(|s| s.name == "restact.invoke").collect();
            let workers: Vec<_> = spans.iter().filter(|s| s.name == "restact.worker").collect();
            assert_eq!(invokes.len(), 1, "captured: {spans:?}");
            assert_eq!(workers.len(), 1, "captured: {spans:?}");
            assert_eq!(
                workers[0].parent,
                Some(invokes[0].id),
                "restact.worker must be a child of restact.invoke under process isolation; \
                 invoke.id={}, worker.parent={:?}",
                invokes[0].id,
                workers[0].parent
            );
        }
        /// The verb-arm `restact.policy` pre-check (D4's documented parent of
        /// the root `restact.invoke` — see `WasmtimeExecutor::invoke`,
        /// `wasm_exec.rs:2742-2759`, the execute-policy re-evaluation entered
        /// just long enough for `invoke_span` to pick it up as parent) must
        /// exist under process isolation too, not only in the in-process
        /// backend — `ProcessExecutor::invoke` (this file, just above) mints its
        /// OWN `restact.policy` span for the same reason, so under
        /// `RESTACT_ISOLATION=process` (the ADR's own tree diagram is explicitly
        /// captioned "under process isolation") the documented parent is
        /// present too.
        fn i4_policy_span_wraps_the_invoke_span_under_process_isolation_too() {
            let js_runner = match js_runner_bytes() {
                Some(b) => b,
                None => {
                    require_llm_test_artifacts_or_skip("js-runner.wasm unavailable");
                    return;
                }
            };
            let (pe, _dir) = match process_executor_with_host() {
                Some(x) => x,
                None => {
                    require_llm_test_artifacts_or_skip("restactd binary not built");
                    return;
                }
            };
            pe.register_script_runtime("text/javascript", &js_runner).expect("register js runner");
            pe.deploy_source(
                "wrk:policytree",
                b"function invoke(i){ return i; }",
                js_opts_with_policy(Policy::default_for("anonymous")),
            )
            .expect("deploy js verb");

            let spans = capture_invoke_and_worker_spans(|| {
                let out = pe
                    .invoke("wrk:policytree", Some(VerbKind::Action), &Principal::anonymous(), b"hi".to_vec())
                    .expect("worker invoke");
                assert_eq!(out, b"hi");
            });
            let policies: Vec<_> = spans.iter().filter(|s| s.name == "restact.policy").collect();
            let invokes: Vec<_> = spans.iter().filter(|s| s.name == "restact.invoke").collect();
            assert_eq!(invokes.len(), 1, "captured: {spans:?}");
            assert_eq!(
                policies.len(),
                1,
                "ProcessExecutor::invoke must mint a restact.policy span (the verb-arm execute- \
                 policy pre-check) exactly like WasmtimeExecutor::invoke does, under process \
                 isolation too; captured: {spans:?}"
            );
            assert_eq!(
                invokes[0].parent,
                Some(policies[0].id),
                "restact.invoke must be a CHILD of restact.policy (the tree diagram's documented \
                 parent), under process isolation too; policy.id={:?}, invoke.parent={:?}",
                policies.first().map(|p| p.id),
                invokes[0].parent
            );
        }
        /// The pin above covers ALLOW only for the process-isolation verb-arm
        /// `restact.policy` span — cheap to also pin DENY. An owner-only verb,
        /// invoked by a non-owner, must still mint
        /// exactly one `restact.policy{decision=deny}` span under process
        /// isolation, mirroring the in-process backend's verb-arm gate.
        fn i4_policy_span_records_deny_for_an_execute_refusal_under_process_isolation() {
            let js_runner = match js_runner_bytes() {
                Some(b) => b,
                None => {
                    require_llm_test_artifacts_or_skip("js-runner.wasm unavailable");
                    return;
                }
            };
            let (pe, _dir) = match process_executor_with_host() {
                Some(x) => x,
                None => {
                    require_llm_test_artifacts_or_skip("restactd binary not built");
                    return;
                }
            };
            pe.register_script_runtime("text/javascript", &js_runner).expect("register js runner");
            let owner_only = Policy {
                owner: "alice".to_string(),
                read: vec![crate::policy::Subject::Public],
                execute: vec![crate::policy::Subject::Owner],
                write: vec![crate::policy::Subject::Owner],
            };
            pe.deploy_source("wrk:policytreedeny", b"function invoke(i){ return i; }", js_opts_with_policy(owner_only))
                .expect("deploy js verb");

            let mallory = Principal { subject: Some("mallory".to_string()), ..Default::default() };
            let spans = capture_invoke_and_worker_spans(|| {
                let err = pe
                    .invoke("wrk:policytreedeny", Some(VerbKind::Action), &mallory, Vec::new())
                    .expect_err("a non-owner must be refused execute");
                assert!(matches!(&err, InvokeError::Remote { code, .. } if code == "forbidden"), "got {err:?}");
            });
            let policies: Vec<_> = spans.iter().filter(|s| s.name == "restact.policy").collect();
            assert_eq!(
                policies.len(),
                1,
                "Minor 12: a DENIED verb-arm execute check must mint exactly one restact.policy \
                 span under process isolation too; captured: {spans:?}"
            );
            assert_eq!(
                policies[0].fields.get("restact.policy.decision").map(String::as_str),
                Some("deny"),
                "got {:?}",
                policies[0].fields
            );
        }
        /// B1: an uncaught script-level `throw` (no host-capability tag) reaches
        /// the parent as `Remote{code:"script-error",..}` (the js-runner's own
        /// `run()` — `examples/js-runner/src/lib.rs` — maps a bare guest throw to
        /// `"script-error"`, distinct from a propagated host-capability code).
        /// Expected: `restact.invoke.outcome == "verb-error"`, matching the
        /// in-process path's `InvokeError::Guest{..} => "verb-error"` arm;
        /// `invoke_outcome` must not report `"worker-failed"` for every `Remote`.
        fn b1_invoke_outcome_is_verb_error_for_a_guest_exception_under_process_isolation() {
            let js_runner = match js_runner_bytes() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Js,
                        "js-runner.wasm",
                    );
                    return;
                }
            };
            let (pe, _dir) = match process_executor_with_host() {
                Some(x) => x,
                None => {
                    require_llm_test_artifacts_or_skip("restactd binary not built");
                    return;
                }
            };
            pe.register_script_runtime("text/javascript", &js_runner).expect("register js runner");
            pe.deploy_source(
                "wrk:throws",
                b"function invoke(i){ throw new Error('boom'); }",
                js_opts_with_policy(Policy::default_for("anonymous")),
            )
            .expect("deploy js verb");

            let invokes = capture_invoke_span(|| {
                let err = pe
                    .invoke("wrk:throws", Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
                    .expect_err("an uncaught script throw must not report success");
                assert!(matches!(&err, InvokeError::VerbFailed(f) if f.code() == "script-error"), "got {err:?}");
            });
            assert_eq!(invokes.len(), 1, "expected one restact.invoke span");
            assert_eq!(
                invokes[0].fields.get("restact.invoke.outcome").map(String::as_str),
                Some("verb-error"),
                "got {:?}",
                invokes[0].fields
            );
        }
        crate::tests::test_support::run_cases!(
            i4_worker_span_is_a_child_of_the_invoke_span_under_process_isolation,
            i4_policy_span_wraps_the_invoke_span_under_process_isolation_too,
            i4_policy_span_records_deny_for_an_execute_refusal_under_process_isolation,
            b1_invoke_outcome_is_verb_error_for_a_guest_exception_under_process_isolation,
        );
    }

    #[test]
    fn b1_invoke_outcome_cases() {
        /// B1: a verb whose `execute` policy admits only its owner, invoked by a
        /// different named principal, produces `InvokeError::Forbidden` inside
        /// the worker (`wasm_exec.rs`'s execute-policy gate runs in-process
        /// inside the child under process isolation, same as any other
        /// invocation), which `invoke_error_parts` maps to `code:"forbidden"`.
        /// Expected: `restact.invoke.outcome == "policy-denied"`, matching the
        /// in-process path's `InvokeError::Forbidden(_) => "policy-denied"` arm.
        /// Same classification rule as the guest-exception pin above.
        fn b1_invoke_outcome_is_policy_denied_for_an_execute_refusal_under_process_isolation() {
            let js_runner = match js_runner_bytes() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Js,
                        "js-runner.wasm",
                    );
                    return;
                }
            };
            let (pe, _dir) = match process_executor_with_host() {
                Some(x) => x,
                None => {
                    require_llm_test_artifacts_or_skip("restactd binary not built");
                    return;
                }
            };
            pe.register_script_runtime("text/javascript", &js_runner).expect("register js runner");
            let owner_only = Policy {
                owner: "alice".to_string(),
                read: vec![crate::policy::Subject::Public],
                execute: vec![crate::policy::Subject::Owner],
                write: vec![crate::policy::Subject::Owner],
            };
            pe.deploy_source("wrk:ownersonly", b"function invoke(i){ return i; }", js_opts_with_policy(owner_only))
                .expect("deploy js verb");

            let mallory = Principal { subject: Some("mallory".to_string()), ..Default::default() };
            let invokes = capture_invoke_span(|| {
                let err = pe
                    .invoke("wrk:ownersonly", Some(VerbKind::Action), &mallory, Vec::new())
                    .expect_err("a non-owner must be refused execute");
                assert!(matches!(&err, InvokeError::Remote { code, .. } if code == "forbidden"), "got {err:?}");
            });
            assert_eq!(invokes.len(), 1, "expected one restact.invoke span");
            assert_eq!(
                invokes[0].fields.get("restact.invoke.outcome").map(String::as_str),
                Some("policy-denied"),
                "got {:?}",
                invokes[0].fields
            );
        }
        /// B1: a busy loop (`while(true){}`) exhausts the worker's wasmtime fuel
        /// (`wasmtime::Trap::OutOfFuel` → `InvokeError::OutOfFuel` →
        /// `code:"cpu-budget"`, the same mapping `spans_tests.rs`'s in-process
        /// `invoke_outcome_is_fuel_exhausted_on_a_busy_loop` pins). Expected:
        /// `restact.invoke.outcome == "fuel-exhausted"`, matching the in-process
        /// path's `OutOfFuel | BudgetExhausted | Quota(_) => "fuel-exhausted"`
        /// arm, by the same rule as the two pins above.
        fn b1_invoke_outcome_is_fuel_exhausted_on_a_busy_loop_under_process_isolation() {
            let js_runner = match js_runner_bytes() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Js,
                        "js-runner.wasm",
                    );
                    return;
                }
            };
            let (pe, _dir) = match process_executor_with_host() {
                Some(x) => x,
                None => {
                    require_llm_test_artifacts_or_skip("restactd binary not built");
                    return;
                }
            };
            pe.register_script_runtime("text/javascript", &js_runner).expect("register js runner");
            pe.deploy_source(
                "wrk:loop",
                b"function invoke(i){ while(true){} }",
                js_opts_with_policy(Policy::default_for("anonymous")),
            )
            .expect("deploy js verb");

            let invokes = capture_invoke_span(|| {
                let err = pe
                    .invoke("wrk:loop", Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
                    .expect_err("a busy loop must not report success");
                assert!(matches!(&err, InvokeError::Remote { code, .. } if code == "cpu-budget"), "got {err:?}");
            });
            assert_eq!(invokes.len(), 1, "expected one restact.invoke span");
            assert_eq!(
                invokes[0].fields.get("restact.invoke.outcome").map(String::as_str),
                Some("fuel-exhausted"),
                "got {:?}",
                invokes[0].fields
            );
        }
        /// B1 (confirming pin, not a defect): a genuine HOST-ERROR class remote
        /// failure (`code:"internal"`, produced here by swapping the worker
        /// exe to `/bin/echo` AFTER a real deploy — `verb_info` still resolves
        /// locally so the invoke stays spanned, but the spawned "worker" emits
        /// unparseable stdout) is the one class `"worker-failed"` legitimately
        /// covers. It exists so a future change that widens
        /// `worker-failed` to swallow another class again is caught here, not just
        /// by the three pins above.
        fn b1_invoke_outcome_stays_worker_failed_for_a_genuine_host_error() {
            let js_runner = match js_runner_bytes() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Js,
                        "js-runner.wasm",
                    );
                    return;
                }
            };
            let (mut pe, _dir) = match process_executor_with_host() {
                Some(x) => x,
                None => {
                    require_llm_test_artifacts_or_skip("restactd binary not built");
                    return;
                }
            };
            pe.register_script_runtime("text/javascript", &js_runner).expect("register js runner");
            pe.deploy_source(
                "wrk:hosterr",
                b"function invoke(i){ return i; }",
                js_opts_with_policy(Policy::default_for("anonymous")),
            )
            .expect("deploy js verb");
            if !std::path::Path::new("/bin/echo").exists() {
                eprintln!("  (skip) /bin/echo unavailable on this machine");
                return;
            }
            // Swap the worker exe AFTER deploy: deploy metadata lives in the
            // parent's own store, so `verb_info` still resolves and the invoke
            // stays spanned, but the spawned process is now /bin/echo, which
            // ignores stdin and prints an unparseable line — a genuine
            // decode/internal, not a verb-level failure.
            pe.set_exe(std::path::PathBuf::from("/bin/echo"));

            let invokes = capture_invoke_span(|| {
                let err = pe
                    .invoke("wrk:hosterr", Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
                    .expect_err("garbage stdout must not decode as a WireResponse");
                assert!(matches!(&err, InvokeError::Remote { code, .. } if code == "internal"), "got {err:?}");
            });
            assert_eq!(invokes.len(), 1, "expected one restact.invoke span");
            assert_eq!(
                invokes[0].fields.get("restact.invoke.outcome").map(String::as_str),
                Some("worker-failed"),
                "got {:?}",
                invokes[0].fields
            );
        }
        crate::tests::test_support::run_cases!(
            b1_invoke_outcome_is_policy_denied_for_an_execute_refusal_under_process_isolation,
            b1_invoke_outcome_is_fuel_exhausted_on_a_busy_loop_under_process_isolation,
            b1_invoke_outcome_stays_worker_failed_for_a_genuine_host_error,
        );
    }

    #[test]
    fn b1_guest_forged_forbidden_cases() {
        /// The four `b1_invoke_outcome_*` pins above only
        /// exercise a NATIVE class or a plain script-error; none of them can
        /// distinguish "classify natively, on the fully-typed error, before it
        /// is flattened to `code`" (the correct design) from "re-derive from the
        /// FLATTENED `code` string" (the hole that design closes) for a code REUSED by
        /// both a real refusal and a guest forgery — `b1_invoke_outcome_is_
        /// policy_denied_for_an_execute_refusal_under_process_isolation` above
        /// cannot: a GENUINE forbidden also flattens to `code:"forbidden"`, so
        /// re-deriving from `code` gives the SAME (correct) answer for it too.
        /// This drives a GUEST that throws the exact tagged shape a real
        /// host-capability error carries (`\u{1}restact-host-error\u{1}<code>
        /// \u{1}<message>`, see `examples/js-runner/src/lib.rs`'s `HOST_ERR_TAG`/
        /// `host_error_from`) WITHOUT calling anything that could produce a real
        /// one — a guest forgery of a RESERVED code — and asserts the recorded
        /// outcome is `verb-error`, never `policy-denied`.
        fn b1_guest_forged_forbidden_code_still_classifies_verb_error_under_process_isolation() {
            let js_runner = match js_runner_bytes() {
                Some(b) => b,
                None => {
                    require_llm_test_artifacts_or_skip("js-runner.wasm unavailable");
                    return;
                }
            };
            let (pe, _dir) = match process_executor_with_host() {
                Some(x) => x,
                None => {
                    require_llm_test_artifacts_or_skip("restactd binary not built");
                    return;
                }
            };
            pe.register_script_runtime("text/javascript", &js_runner).expect("register js runner");
            pe.deploy_source(
                "wrk:forgedforbidden",
                b"function invoke(i){ throw new Error('\\u0001restact-host-error\\u0001forbidden\\u0001x'); }",
                js_opts_with_policy(Policy::default_for("anonymous")),
            )
            .expect("deploy js verb");

            let invokes = capture_invoke_span(|| {
                let err = pe
                    .invoke("wrk:forgedforbidden", Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
                    .expect_err("a guest-forged host error must still surface as an error");
                assert!(matches!(&err, InvokeError::Remote { code, .. } if code == "forbidden"), "got {err:?}");
            });
            assert_eq!(invokes.len(), 1, "expected one restact.invoke span");
            assert_eq!(
                invokes[0].fields.get("restact.invoke.outcome").map(String::as_str),
                Some("verb-error"),
                "I-A: a GUEST-forged \"forbidden\" code must classify as verb-error — the worker \
                 tags its OWN Guest{{..}} natively, before flattening to `code` — never policy-denied, \
                 which is what re-deriving from the flattened `code` string would give; got {:?}",
                invokes[0].fields
            );
        }
        /// A worker that produced a DECODABLE `WireResponse` — it spoke the wire
        /// protocol, unlike the decode-failure/spawn-failure/timeout paths
        /// above, all of which never reach a worker able to classify anything —
        /// but sent no recognized `outcome` tag is NOT given a second chance to
        /// steer the outcome via `code`. Ruling: such a response is itself a
        /// worker failure, classified `worker-failed` REGARDLESS of `code` —
        /// covering both a value a per-code fallback would have mapped to
        /// `policy-denied` (`"forbidden"`) and one it would have mapped to
        /// `fuel-exhausted` (`"quota"`), the two codes found exploitable under
        /// that design (a guest could choose either string for its OWN failure
        /// and land on a more favorable classification). Mutation: revert
        /// `run_in_worker_inner`'s no-tag arm to fall back to `code`/`detail`
        /// (i.e. `None` instead of `Some(WorkerFailed)`) → the test fails (both codes land
        /// back on the retired per-code bucket).
        fn b1_no_wire_tag_classifies_worker_failed_regardless_of_code() {
            let demo = match demo_bytes() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Demo,
                        "demo.wasm",
                    );
                    return;
                }
            };
            for code in ["forbidden", "quota"] {
                let dir = tempfile::tempdir().unwrap();
                let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
                let inner = WasmtimeExecutor::new(store).unwrap();
                let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
                pe.set_confinement(None);
                pe.deploy("wrk:notag", &demo, opts()).expect("deploy");

                // A minimal "worker" that speaks the wire protocol (valid,
                // decodable `WireResponse` JSON, `ok:false`) but never sets
                // `outcome` (the field is `#[serde(default)]`, so an absent key
                // decodes to `None` — exactly "the wire carries no outcome
                // tag"). The kernel execs it directly off its shebang line
                // (`Command::new` passes no args); it ignores stdin.
                let responder = dir.path().join("no_tag_responder.sh");
                let reply_file = dir.path().join("no_tag_reply.bin");
                write_framed(
                    &reply_file,
                    format!(
                        "{{\"ok\":false,\"output_b64\":null,\"status\":500,\"code\":\"{code}\",\"detail\":\"d\",\"consumed_fuel\":0,\"events\":[]}}"
                    )
                    .as_bytes(),
                );
                let body = format!("#!/bin/sh\ncat '{}'\n", reply_file.display());
                crate::tests::compile_deploy_tests::script(&responder, &body);
                pe.set_exe(responder);

                let invokes = capture_invoke_span(|| {
                    let err = pe
                        .invoke("wrk:notag", Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
                        .expect_err("an untagged failure response must not report success");
                    assert!(matches!(&err, InvokeError::Remote { code: c, .. } if c == code), "got {err:?}");
                });
                assert_eq!(invokes.len(), 1, "expected one restact.invoke span for code {code:?}");
                assert_eq!(
                    invokes[0].fields.get("restact.invoke.outcome").map(String::as_str),
                    Some("worker-failed"),
                    "B-1 Part A 1(b): a decodable WireResponse with code {code:?} and NO outcome tag \
                     must classify worker-failed, never re-derived from `code` (which would leak \
                     policy-denied/fuel-exhausted here); got {:?}",
                    invokes[0].fields
                );
            }
        }
        crate::tests::test_support::run_cases!(
            b1_guest_forged_forbidden_code_still_classifies_verb_error_under_process_isolation,
            b1_no_wire_tag_classifies_worker_failed_regardless_of_code,
        );
    }
    /// The parent decodes a NON-EMPTY `hook_usage` from the worker's reply and debits each entry
    /// to its registrant's ledger; an entry naming anyone who is not a deployed hook's registrant
    /// debits nothing. A stub worker (a shell script that ignores stdin and prints a canned reply)
    /// stands in for the real worker, so this is the decode-and-charge round trip alone.
    #[test]
    #[cfg(unix)]
    fn the_parent_charges_a_nonempty_hook_usage_to_the_registrant_and_ignores_a_stranger() {
        use std::os::unix::fs::PermissionsExt;
        let Some(demo) = demo_bytes() else {
            crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "demo.wasm");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let reply = r#"{"ok":true,"output_b64":"","consumed_fuel":0,"hook_usage":[["bob",1000],["mallory",1000]]}"#;
        let script = dir.path().join("stub-worker.sh");
        let reply_file = dir.path().join("reply.bin");
        write_framed(&reply_file, reply.as_bytes());
        std::fs::write(&script, format!("#!/bin/sh\ncat '{}'\n", reply_file.display())).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
        let mut inner = WasmtimeExecutor::new(store).unwrap();
        inner.set_quotas(Some(500), None); // one 1000-fuel hook run is over the cap
        crate::tests::test_support::register_stub_route(&inner, "any:thing");
        let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
        pe.set_confinement(None);
        pe.set_exe(script);

        let mut hook_opts = opts();
        hook_opts.policy = Policy::default_for("bob");
        pe.deploy("hq/{id}:onChange", &demo, hook_opts).expect("bob deploys a hook");
        assert!(pe.quota_exceeded("bob").is_none(), "control: bob starts within quota");

        let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());

        assert!(
            pe.quota_exceeded("bob").is_some(),
            "hook compute the worker reported for its registrant must be debited on the parent ledger"
        );
        assert!(
            pe.quota_exceeded("mallory").is_none(),
            "usage naming a principal who registered no hook must debit nothing"
        );
    }

    /// The parent-side root quota gate marks its refusal `pre_run`; the registration classifier relies on it.
    #[test]
    fn the_process_parent_root_quota_gate_marks_its_refusal_pre_run() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
        let mut inner = WasmtimeExecutor::new(store).unwrap();
        inner.set_quotas(None, Some(0));
        crate::tests::test_support::register_stub_route(&inner, "any:thing");
        let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
        pe.set_confinement(None);
        let err = pe
            .invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
            .expect_err("a zero calls cap refuses before dispatch");
        assert!(matches!(&err, InvokeError::Quota(h) if h.pre_run), "got {err:?}");
    }

    // ---- restact#1014: the response type is the ran definition's, carried back by the worker ----

    /// Run `pe.invoke` for the request root inside a request context and return what it recorded.
    fn ran_produces_of(pe: &ProcessExecutor, route: &str) -> Option<String> {
        let ctx = Arc::new(crate::request::RequestContext::new("POST", Vec::new()));
        crate::request::with_request(ctx.clone(), || {
            let _ = pe.invoke(route, Some(VerbKind::Action), &Principal::anonymous(), b"echo hi".to_vec());
        });
        ctx.ran_produces()
    }

    #[cfg(unix)]
    #[test]
    fn the_parent_serves_the_type_the_worker_reports_its_ran_definition_declared() {
        let (pe, _dir) = stub_worker(r#"{"ok":true,"output_b64":"","consumed_fuel":0,"ran_produces":"text/html"}"#);
        assert_eq!(ran_produces_of(&pe, "any:thing").as_deref(), Some("text/html"));
        // A ran definition that declares nothing (or a worker that reached no run) serves
        // octet-stream.
        let (pe, _dir) = stub_worker(r#"{"ok":true,"output_b64":"","consumed_fuel":0,"ran_produces":null}"#);
        assert_eq!(ran_produces_of(&pe, "any:thing"), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_worker_fuel_charge_alone_is_not_a_measurement() {
        let caller = Principal { subject: Some("alice".into()), ..Principal::anonymous() };
        for owned in [None, Some("OperatorOnly"), Some("Owner")] {
            let mut reply = serde_json::json!({"ok": true, "output_b64": "", "consumed_fuel": 17});
            if let Some(value) = owned {
                reply["fuel_audience"] = value.into();
            }
            let (pe, _dir) = stub_worker(&reply.to_string());
            let ctx = Arc::new(crate::request::RequestContext::new("POST", Vec::new()));
            crate::request::with_request(ctx.clone(), || {
                pe.invoke("any:thing", Some(VerbKind::Action), &caller, Vec::new()).expect("successful reply");
            });
            assert_eq!(
                ctx.measured_fuel.get().map(|m| (m.units, format!("{:?}", m.audience))),
                owned.map(|o| (17, o.to_owned()))
            );
        }
    }

    #[test]
    fn a_real_worker_reports_the_produces_of_the_definition_it_ran() {
        let Some(demo) = demo_bytes() else {
            crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "demo.wasm");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let cfg = cc_tiny_cfg(dir.path());
        let Some(pe) = cc_process_executor(dir.path(), &cfg) else {
            require_llm_test_artifacts_or_skip("restactd binary not built");
            return;
        };
        pe.deploy("rp:echo", &demo, opts()).expect("deploy");
        assert_eq!(ran_produces_of(&pe, "rp:echo").as_deref(), Some("text/plain"));
    }

    // ---- ADR-0214: what the parent accepts as a failed frame from a worker's reply ----

    #[cfg(unix)]
    const R14_MARK: &str = "leak-r14";

    #[cfg(unix)]
    fn wire_failure(kind: &str) -> WireFailure {
        WireFailure {
            kind: kind.into(),
            message: format!("Error: {R14_MARK}"),
            position: Some((8, Some(10))),
            frames: vec![(Some("invoke".into()), 8, Some(10))],
            route: "pantry/{id}:recount".into(),
            code_sha: "ab".repeat(32),
            lent: true,
            owner: "alice".into(),
            log_text: format!("Error: {R14_MARK}\n    at invoke (eval_script:8:10)\n"),
        }
    }

    /// An error reply as a worker writes one. Its `detail` carries the marker, which no parent may serve.
    #[cfg(unix)]
    fn failed_reply(code: &str, failure: Option<WireFailure>) -> WireResponse {
        WireResponse {
            ok: false,
            output_b64: None,
            status: Some(if code == "trap" { 500 } else { 422 }),
            code: Some(code.into()),
            detail: Some(format!("detail {R14_MARK}")),
            consumed_fuel: 1,
            fuel_audience: None,
            events: Vec::new(),
            pending_marks: Vec::new(),
            outcome: None,
            hook_usage: Vec::new(),
            unlinkable: Vec::new(),
            ran_produces: None,
            http: None,
            superseded: false,
            unknown_outcome: false,
            property_refused: false,
            store_fault: None,
            busy_retry_after: None,
            failure,
        }
    }

    #[cfg(unix)]
    fn invoke_stub(reply: &WireResponse) -> Result<Vec<u8>, InvokeError> {
        let (pe, _dir) = stub_worker(&serde_json::to_string(reply).unwrap());
        pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
    }

    /// Nothing of the reply's text reaches a caller or a print of the error.
    #[cfg(unix)]
    fn assert_no_worker_text(e: InvokeError, ctx: &str) {
        let shown = format!("{e} {e:?}");
        assert!(!shown.contains(R14_MARK), "{ctx}: printed: {shown}");
        if let InvokeError::VerbFailed(f) = &e {
            let held = f.snapshot().to_string();
            assert!(!held.contains(R14_MARK), "{ctx}: the failure was taken: {held}");
        }
        let (_, _, detail) = crate::http_util::invoke_error_parts(e);
        assert!(!detail.contains(R14_MARK), "{ctx}: the caller reads the worker's text: {shown}");
    }

    /// A busy host's answer keeps its `Retry-After` across the worker reply, and a verb's own `unavailable` gains none.
    #[cfg(unix)]
    #[test]
    fn a_worker_reply_carries_the_retry_time_of_a_busy_host_only() {
        for (code, status, typed, want) in [
            ("unavailable", 503, Some(7), Some("7")),
            ("unavailable", 503, Some(0), Some("1")),
            ("unavailable", 503, Some(u64::MAX), Some("60")),
            ("unavailable", 503, None, None),
            ("internal", 500, Some(7), None),
        ] {
            let mut reply = failed_reply(code, None);
            reply.status = Some(status);
            reply.busy_retry_after = typed;
            let err = invoke_stub(&reply).expect_err("an error reply");
            let resp = crate::http_util::invoke_error_to_problem("any:thing", err);
            assert_eq!(resp.status().as_u16(), status, "{code} {typed:?}");
            let got = resp.headers().get(axum::http::header::RETRY_AFTER).and_then(|v| v.to_str().ok());
            assert_eq!(got, want, "{code} {typed:?}");
        }
    }

    /// A worker that could not list the deployments says so by kind, and the parent answers in its own words.
    #[cfg(unix)]
    #[test]
    fn a_worker_that_could_not_list_deployments_is_answered_about_the_list() {
        let mut reply = serde_json::to_value(failed_reply("unavailable", None)).unwrap();
        reply["store_fault"] = "list-error".into();
        reply["detail"] = R14_MARK.into();
        let (pe, _dir) = stub_worker(&reply.to_string());
        let err = pe
            .invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
            .expect_err("a store fault");
        assert!(matches!(err, InvokeError::Busy { retry_after_secs: 1, .. }), "Retry-After: 1: {err:?}");
        let (status, code, detail) = crate::http_util::invoke_error_parts(err);
        assert_eq!(
            (status.as_u16(), code.as_str(), detail.as_str()),
            (503, "unavailable", "the list of deployed verbs could not be read; retry")
        );
    }

    #[test]
    fn only_a_busy_host_sends_a_retry_time_from_a_worker() {
        let detail = || "the host is busy compiling; retry later".to_string();
        assert_eq!(busy_to_wire(&InvokeError::Busy { detail: detail(), retry_after_secs: 7 }), Some(7));
        assert_eq!(busy_to_wire(&InvokeError::Guest { code: "unavailable".into(), message: detail() }), None);
        assert_eq!(busy_to_wire(&InvokeError::Unavailable(detail())), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_typed_failure_in_a_worker_reply_is_rebuilt_as_a_failed_verb() {
        for (kind, detail) in
            [("trap", crate::failure::TRAP_DETAIL), ("script-error", crate::failure::SCRIPT_ERROR_DETAIL)]
        {
            let err = invoke_stub(&failed_reply(kind, Some(wire_failure(kind)))).expect_err("an error reply");
            let InvokeError::VerbFailed(f) = err else { panic!("{kind}: want VerbFailed, got {err:?}") };
            let got = f.snapshot();
            assert_eq!(got["kind"], kind);
            assert_eq!(got["message"], format!("Error: {R14_MARK}"), "{got}");
            assert_eq!(got["position"], serde_json::json!([8, 10]), "{got}");
            assert_eq!(got["frames"], serde_json::json!([["invoke", 8, 10]]), "{got}");
            assert_eq!(got["route"], "pantry/{id}:recount", "{got}");
            assert_eq!(got["code_sha"], "ab".repeat(32), "{got}");
            assert_eq!(got["lent"], true, "a lent frame must stay lent across the boundary: {got}");
            assert!(got["log_text"].as_str().unwrap().contains("eval_script:8:10"), "{got}");
            assert_eq!(f.detail(), detail);
            assert!(!format!("{f} {f:?}").contains(R14_MARK));
        }
    }

    /// The parent bounds every field again: a worker's bounds are not the parent's.
    #[cfg(unix)]
    #[test]
    fn the_parent_bounds_a_worker_failure_again() {
        let mut wf = wire_failure("script-error");
        wf.message = format!("\0{}", "m".repeat(20_000));
        wf.log_text = "l".repeat(20_000);
        wf.frames = vec![(Some("n".repeat(1000)), 1, Some(1)); 200];
        let err = invoke_stub(&failed_reply("script-error", Some(wf))).expect_err("an error reply");
        let InvokeError::VerbFailed(f) = err else { panic!("want VerbFailed, got {err:?}") };
        let got = f.snapshot();
        let (message, log) = (got["message"].as_str().unwrap(), got["log_text"].as_str().unwrap());
        assert!(message.len() <= 4096 && !message.contains('\0'), "message of {} bytes", message.len());
        assert!(log.len() <= 4096, "log text of {} bytes", log.len());
        let frames = got["frames"].as_array().unwrap();
        assert!(frames.len() <= 32, "{} frames", frames.len());
        assert!(frames.iter().all(|f| f[0].as_str().unwrap().len() <= 128), "a frame name over the bound");
    }

    #[cfg(unix)]
    #[test]
    fn a_failure_the_reply_does_not_support_is_not_taken() {
        // The kind and the reply's code disagree, either way round.
        for (code, kind) in [("script-error", "trap"), ("trap", "script-error"), ("forbidden", "trap")] {
            let e = invoke_stub(&failed_reply(code, Some(wire_failure(kind)))).expect_err("an error reply");
            if code == "forbidden" {
                assert!(!matches!(e, InvokeError::VerbFailed(_)), "{code}/{kind}: {e:?}");
            } else {
                assert_no_worker_text(e, &format!("{code}/{kind}"));
            }
        }
        // No failure at all: the sentence is this process's, never the worker's detail.
        for code in ["trap", "script-error"] {
            let e = invoke_stub(&failed_reply(code, None)).expect_err("an error reply");
            assert_no_worker_text(e, code);
        }
        // A kind no failure has.
        let e = invoke_stub(&failed_reply("script-error", Some(wire_failure("other")))).expect_err("an error reply");
        assert_no_worker_text(e, "unknown kind");

        let mut superseded = failed_reply("script-error", Some(wire_failure("script-error")));
        superseded.superseded = true;
        assert_no_worker_text(invoke_stub(&superseded).expect_err("superseded"), "superseded");

        let mut fault = failed_reply("script-error", Some(wire_failure("script-error")));
        fault.store_fault = Some(StoreFaultKind::from(crate::registry::CodeFault::Missing));
        assert_no_worker_text(invoke_stub(&fault).expect_err("a store fault"), "store fault");

        let mut timeout = failed_reply("script-error", Some(wire_failure("script-error")));
        timeout.outcome = Some(WireOutcomeTag::Timeout);
        assert_no_worker_text(invoke_stub(&timeout).expect_err("a timeout"), "timeout outcome");

        let mut ok = failed_reply("script-error", Some(wire_failure("script-error")));
        (ok.ok, ok.output_b64) = (true, Some(b64(b"fine")));
        assert_eq!(invoke_stub(&ok).expect("a success carries no failure"), b"fine");
    }

    /// A forged reply for a verb that failed to run carries no words of the worker's, with a detail or
    /// without one. The one exception is the host's own component-ceiling refusal.
    #[cfg(unix)]
    #[test]
    fn a_worker_detail_for_a_failed_verb_is_replaced_by_the_parent() {
        for (code, sentence) in
            [("trap", crate::failure::TRAP_DETAIL), ("script-error", crate::failure::SCRIPT_ERROR_DETAIL)]
        {
            for detail in [Some(format!("forged {R14_MARK}")), None] {
                let mut reply = failed_reply(code, None);
                reply.detail = detail;
                let (_, got, said) = crate::http_util::invoke_error_parts(invoke_stub(&reply).expect_err("error"));
                assert_eq!((got.as_str(), said.as_str()), (code, sentence));
            }
        }
        // The one kept sentence is the host's component-ceiling refusal, with the parent's own number (ADR-0168 D8).
        use crate::wasm_exec::component_charge::{ceiling_detail, CEILING};
        for claimed in [1, 1 << 20, u64::MAX] {
            let mut reply = failed_reply("trap", None);
            reply.detail = Some(ceiling_detail(claimed));
            let (_, _, said) = crate::http_util::invoke_error_parts(invoke_stub(&reply).expect_err("error"));
            assert_eq!(said, ceiling_detail(CEILING), "the worker claimed {claimed}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_workers_code_and_detail_are_cut_by_the_parent() {
        let mut reply = failed_reply("forbidden", None);
        reply.code = Some("c".repeat(10_000));
        reply.detail = Some("d".repeat(100_000));
        let err = invoke_stub(&reply).expect_err("an error reply");
        let InvokeError::Remote { code, detail, .. } = err else { panic!("want Remote, got {err:?}") };
        assert_eq!((code.len(), detail.len()), (WORKER_CODE_MAX_BYTES, WORKER_DETAIL_MAX_BYTES));
    }

    /// A route or a hash the parent cannot take is dropped whole, and a line or column of 0 is no position.
    #[cfg(unix)]
    #[test]
    fn the_parent_drops_a_workers_route_hash_or_position_that_cannot_be() {
        let taken = |wf: WireFailure| {
            let err = invoke_stub(&failed_reply("script-error", Some(wf))).expect_err("an error reply");
            let InvokeError::VerbFailed(f) = err else { panic!("want VerbFailed, got {err:?}") };
            f.snapshot()
        };
        let nul = |s: &str| s.replace('.', "\0");
        for (route, code_sha) in [("r".repeat(20_000), "a".repeat(65)), (nul("a.b"), nul("c.d"))] {
            let mut wf = wire_failure("script-error");
            (wf.route, wf.code_sha) = (route, code_sha);
            wf.position = Some((0, Some(3)));
            wf.frames = vec![(Some("zero".into()), 0, Some(1)), (Some("kept".into()), 2, Some(0))];
            let got = taken(wf);
            assert_eq!(got["route"], "", "{got}");
            assert_eq!(got["code_sha"], "", "{got}");
            assert_eq!(got["position"], serde_json::Value::Null, "{got}");
            assert_eq!(got["frames"], serde_json::json!([["kept", 2, null]]), "{got}");
        }
        let mut wf = wire_failure("script-error");
        wf.position = Some((8, Some(0)));
        assert_eq!(taken(wf)["position"], serde_json::json!([8, null]));
    }

    /// An exchange with the worker that failed is the host's fault: the caller reads a sentence of its
    /// own, with no operating-system or decoder text and nothing the worker wrote.
    #[cfg(unix)]
    #[test]
    fn a_failed_worker_exchange_names_nothing_to_the_caller() {
        fn check(what: &str, sentence: &str, r: Result<Vec<u8>, InvokeError>) {
            let (status, code, detail) = crate::http_util::invoke_error_parts(r.expect_err(what));
            assert_eq!(
                (status.as_u16(), code.as_str(), detail.as_str()),
                (500, "internal", sentence),
                "{what}: the caller acts on whether the call may have run"
            );
            for banned in [R14_MARK, "stderr", "os error", "No such file", "decode", "line 1"] {
                assert!(!detail.contains(banned), "{what}: `{banned}` in {sentence:?}");
            }
        }
        let invoke =
            |pe: &ProcessExecutor| pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
        // A decoder quotes the value it could not read.
        let (pe, _dir) = stub_worker(&format!(r#"{{"ok":"{R14_MARK}"}}"#));
        check("an undecodable reply", WORKER_NO_REPLY_DETAIL, invoke(&pe));
        let (pe, _dir) = stub_worker_sh(tempfile::tempdir().unwrap(), "exit 3");
        check("a worker that exits with no reply", WORKER_NO_REPLY_DETAIL, invoke(&pe));
        let (mut pe, dir) = stub_worker_sh(tempfile::tempdir().unwrap(), "exit 0");
        pe.set_exe(dir.path().join("absent"));
        check("a worker that cannot be spawned", WORKER_NOT_STARTED_DETAIL, invoke(&pe));
    }

    /// A decoder quotes what it could not read, so its line is kept off the exported targets (ADR-0100
    /// rule 8), bounded and on one line.
    #[cfg(unix)]
    #[test]
    fn a_line_that_quotes_the_worker_is_bounded_escaped_and_never_exported() {
        use tracing_subscriber::layer::SubscriberExt;
        let logs = crate::telemetry::test_capture::CaptureLayer::new();
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()));
        tracing::callsite::rebuild_interest_cache();
        // An unknown variant is quoted raw by the decoder, unlike a mistyped string.
        let long = "x".repeat(100_000);
        let hostile = format!("{R14_MARK}\nforged-second-line\x1b\u{202e}{long}");
        let (pe, _dir) = stub_worker(&serde_json::json!({"ok": false, "store_fault": hostile}).to_string());
        pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new()).expect_err("undecodable");
        let events = logs.events();
        let quoting: Vec<_> =
            events.iter().filter(|e| e.fields.get("message").is_some_and(|m| m.contains(R14_MARK))).collect();
        assert_eq!(quoting.len(), 1, "one line quotes the worker");
        let line = &quoting[0].fields["message"];
        assert!(quoting[0].target.starts_with("restact.guest."), "target {}", quoting[0].target);
        assert!(line.contains("forged-second-line"), "the operator reads the text: {line:.300}");
        assert!(!line.contains(['\n', '\x1b', '\u{202e}']), "unescaped: {line:.300}");
        assert!(line.len() <= 4096 + 512, "an unbounded line of {} bytes", line.len());
    }

    /// The real worker sends what it holds: the message, position, and the route of the frame that
    /// failed, which for a passed-on error is the callee.
    #[test]
    fn an_isolated_verb_failure_reaches_the_parent_typed() {
        let Some(js_runner) = js_runner_bytes() else {
            crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Js, "js-runner.wasm");
            return;
        };
        let Some((pe, _dir)) = process_executor_with_host() else {
            require_llm_test_artifacts_or_skip("restactd binary not built");
            return;
        };
        pe.register_script_runtime("text/javascript", &js_runner).expect("register js runner");
        let opts = || js_opts_with_policy(Policy::default_for("anonymous"));
        pe.deploy_source("wrk:inner", b"function invoke(i){ throw new Error('leak-wrk'); }", opts()).expect("inner");
        let mut outer = opts();
        outer.grant_compose = true;
        outer.allowed_calls = HashSet::from(["wrk:inner".to_string()]);
        pe.deploy_source("wrk:outer", b"function invoke(i){ return compose('wrk:inner', ''); }", outer).expect("outer");

        for route in ["wrk:inner", "wrk:outer"] {
            let err = pe
                .invoke(route, Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
                .expect_err("an uncaught throw");
            let InvokeError::VerbFailed(f) = err else { panic!("{route}: want VerbFailed, got {err:?}") };
            let got = f.snapshot();
            assert_eq!(got["message"], "Error: leak-wrk", "{route}: {got}");
            assert_eq!(got["route"], "wrk:inner", "{route}: the failed frame is the callee: {got}");
            assert_eq!(got["position"][0], 1, "{route}: {got}");
            assert!(!got["code_sha"].as_str().unwrap().is_empty(), "{route}: {got}");
        }
    }

    // ---- restact#645: what the parent accepts from a worker's reply is bounded ----

    /// A stub worker that ignores stdin and prints the canned `reply`, wired to a fresh executor.
    #[cfg(unix)]
    fn stub_worker(reply: &str) -> (ProcessExecutor, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let body = dir.path().join("reply.json");
        write_framed(&body, reply.as_bytes());
        stub_worker_sh(dir, &format!("cat '{}'", body.display()))
    }

    /// A stub worker that ignores stdin and runs the shell `script` as its output.
    #[cfg(unix)]
    fn stub_worker_sh(dir: tempfile::TempDir, script_body: &str) -> (ProcessExecutor, tempfile::TempDir) {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.path().join("stub-worker.sh");
        std::fs::write(&script, format!("#!/bin/sh\n{script_body}\n")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
        let inner = WasmtimeExecutor::new(store).unwrap();
        crate::tests::test_support::register_stub_route(&inner, "any:thing");
        let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
        pe.set_confinement(None);
        pe.set_exe(script);
        (pe, dir)
    }

    /// A complete reply is used however its worker then ends. Only an exit with success skips the scan for the temp
    /// files a cut write leaves, and a worker that never exits is killed at the deadline.
    #[cfg(unix)]
    #[test]
    fn a_complete_reply_is_used_however_the_worker_ends() {
        for (tail, scanned, killed) in [
            ("exit 0", false, false),
            ("exit 3", true, false),
            ("kill -9 $$", true, false),
            ("exec sleep 60", true, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let body = dir.path().join("reply.json");
            write_framed(&body, br#"{"ok":true,"output_b64":"aGk=","consumed_fuel":0}"#);
            let blobs = crate::store::fs_store_root(dir.path()).join("blobs");
            let stem = format!("{}.wasm", "a".repeat(64));
            // The shell writes the file under its own pid, which is the worker's.
            let script = format!("echo half > '{}'/{stem}.$$.0.tmp\ncat '{}'\n{tail}", blobs.display(), body.display());
            let (mut pe, _dir) = stub_worker_sh(dir, &script);
            pe.set_worker_timeout_ms(if killed { 3_000 } else { 60_000 });
            let start = Instant::now();
            let out = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            assert_eq!(out.expect(tail), b"hi", "{tail}");
            if killed {
                let took = start.elapsed();
                assert!((3..30).contains(&took.as_secs()), "cut at the deadline, not after {took:?}");
            }
            let pid = *pe.spawned_pids().lock().unwrap().last().unwrap();
            let tmp = blobs.join(crate::store::temp_file_name(&stem, pid, 0));
            assert_eq!(tmp.exists(), !scanned, "{tail}: the worker's temp file");
        }
    }

    #[cfg(unix)]
    fn replay_names(pe: &ProcessExecutor, topic: &str) -> Vec<String> {
        pe.inner.event_bus().subscribe(topic, 0).0.into_iter().map(|e| e.name).collect()
    }

    // ---- ADR-0156 D8: the republish drops topics deleted while the worker ran ----

    /// A stub worker that prints a canned reply only after the test releases it, so the test can act on the
    /// parent's bus while the "worker" is running. `started` appears once the worker is up.
    #[cfg(unix)]
    fn gated_stub_worker(reply: &str) -> (ProcessExecutor, tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let body = dir.path().join("reply.json");
        write_framed(&body, reply.as_bytes());
        let (started, go) = (dir.path().join("started"), dir.path().join("go"));
        let script = format!(
            "touch '{}'; i=0; while [ ! -f '{}' ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done; cat '{}'",
            started.display(),
            go.display(),
            body.display()
        );
        let (pe, dir) = stub_worker_sh(dir, &script);
        (pe, dir, started, go)
    }

    #[cfg(unix)]
    fn events_reply(events: serde_json::Value) -> String {
        serde_json::json!({ "ok": true, "output_b64": "", "consumed_fuel": 0, "events": events }).to_string()
    }

    #[cfg(unix)]
    fn delete_on(bus: &crate::events::EventBus, topic: &str) {
        let set = Arc::new(crate::policy::PreDeleteRead::from_atoms(vec![]));
        bus.publish_delete(topic, "onDelete", "{}", set);
    }

    /// Runs one invocation of the stub on this thread (so a log capture installed by the test sees the
    /// republish); a helper thread calls `during` once the worker is up, then releases it.
    #[cfg(unix)]
    fn invoke_with(
        pe: &ProcessExecutor,
        started: std::path::PathBuf,
        go: std::path::PathBuf,
        during: impl FnOnce(&crate::events::EventBus) + Send + 'static,
    ) {
        let bus = pe.inner.event_bus();
        let helper = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while !started.exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the stub worker never started (the intercept did not fire)"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            during(&bus);
            std::fs::write(go, "").unwrap();
        });
        let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
        helper.join().expect("helper thread");
    }

    #[cfg(unix)]
    #[test]
    fn the_parent_drops_cases() {
        /// The parent does not rely on the worker having checked the per-event cap: an over-cap event in a
        /// reply is dropped with a warn line and never forwarded; a within-cap event in the same reply is.
        fn the_parent_drops_a_worker_event_over_the_data_cap_and_logs_it() {
            use tracing_subscriber::layer::SubscriberExt as _;
            let big = format!(r#"{{"p":"{}"}}"#, "o".repeat(70 * 1024));
            let reply = serde_json::json!({
                "ok": true, "output_b64": "", "consumed_fuel": 0,
                "events": [["wk/t", "over", big, true], ["wk/t", "fine", "{}", true]]
            })
            .to_string();
            let (pe, _dir) = stub_worker(&reply);
            let layer = crate::telemetry::test_capture::CaptureLayer::new();
            let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
            let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            assert_eq!(replay_names(&pe, "wk/t"), vec!["fine"]);
            let warned = layer.events().into_iter().any(|e| {
                e.level == "WARN"
                    && e.fields.get("message").map(|m| m.contains("over the event data cap")).unwrap_or(false)
            });
            assert!(warned, "a warn line records the dropped event");
        }
        fn the_parent_drops_a_worker_event_on_a_topic_over_the_length_cap() {
            let long = format!("wk/{}", "t".repeat(crate::events::MAX_TOPIC_BYTES));
            let reply = serde_json::json!({
                "ok": true, "output_b64": "", "consumed_fuel": 0,
                "events": [[long, "over", "{}", true], ["wk/short", "fine", "{}", true]]
            })
            .to_string();
            let (pe, _dir) = stub_worker(&reply);
            let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            assert!(replay_names(&pe, &long).is_empty());
            assert_eq!(replay_names(&pe, "wk/short"), vec!["fine"]);
        }
        /// The parent does not rely on the worker having checked that a topic is an object path: no kind of event
        /// reaches a topic that is not one, a server topic included, and each drop is logged. The events around it
        /// arrive.
        fn the_parent_drops_a_worker_event_on_a_topic_that_is_no_object_path() {
            use tracing_subscriber::layer::SubscriberExt as _;
            let nul = format!("wk/nul{}x", char::from(0u8));
            let read = crate::policy::PreDeleteRead::from_atoms(vec![]);
            let set = read.encode();
            for topic in ["@host/checkpoint", "wk/@shared/x", "", "/wk/lead", "wk//x", "wk/../x", nul.as_str()] {
                for (name, by_verb) in [
                    ("note", true),
                    ("onCreate", true),
                    ("onDelete", true),
                    ("onCreate", false),
                    ("onChange", false),
                    ("onDelete", false),
                ] {
                    let what = format!("{topic:?} {name}");
                    let (pe, _dir) = stub_worker(&events_reply(serde_json::json!([
                        ["wk/before", "note", "{}", true],
                        [topic, name, "{}", by_verb, if name == "onDelete" { Some(&set) } else { None }],
                        ["wk/after", "onCreate", "{}", false],
                        ["wk/after", "onChange", "{}", false],
                        ["wk/after", "note", "{}", true],
                        ["wk/gone", "onDelete", "{}", false, set]
                    ])));
                    let layer = crate::telemetry::test_capture::CaptureLayer::new();
                    let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
                    let mut tap = pe.inner.event_bus().tap_subscribe();
                    let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
                    let mut seen = Vec::new();
                    while let Ok(e) = tap.try_recv() {
                        seen.push((e.topic, e.name));
                    }
                    let want = [
                        ("wk/before", "note"),
                        ("wk/after", "onCreate"),
                        ("wk/after", "onChange"),
                        ("wk/after", "note"),
                        ("wk/gone", "onDelete"),
                    ];
                    assert_eq!(seen, want.map(|(t, n)| (t.to_string(), n.to_string())), "{what}");
                    assert!(replay_names(&pe, topic).is_empty(), "{what}: kept for replay");
                    let lines: Vec<String> = layer
                        .events()
                        .into_iter()
                        .filter(|e| e.level == "WARN")
                        .filter_map(|e| e.fields.get("message").cloned())
                        .filter(|m| m.contains("is not an object path"))
                        .collect();
                    assert_eq!(lines.len(), 1, "{what}: one warn line: {lines:?}");
                    assert!(!lines[0].contains('\0'), "{what}: the topic is escaped");
                }
            }
        }
        /// A topic deleted while the worker ran loses the worker's events on it, lifecycle and verb alike; a topic
        /// that was not deleted keeps its events, and one warn line gives the count.
        fn the_republish_drops_a_workers_events_on_a_topic_deleted_during_the_run() {
            use tracing_subscriber::layer::SubscriberExt as _;
            let reply = events_reply(serde_json::json!([
                ["wk/del", "note", "{\"m\":\"EARLIER-INCARNATION\"}", true],
                ["wk/del", "onChange", "{\"m\":\"EARLIER-INCARNATION\"}", false],
                ["wk/keep", "note", "{}", true],
                ["wk/keep", "onChange", "{}", false]
            ]));
            let (pe, _dir, started, go) = gated_stub_worker(&reply);
            let (_, mut rx_del) = pe.inner.event_bus().subscribe("wk/del", 0);
            let layer = crate::telemetry::test_capture::CaptureLayer::new();
            let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
            tracing::callsite::rebuild_interest_cache();
            invoke_with(&pe, started, go, |bus| delete_on(bus, "wk/del"));
            let del = replay_names(&pe, "wk/del");
            assert_eq!(
                del,
                vec!["onDelete"],
                "control: the boundary is there, and nothing of the worker's survived it: {del:?}"
            );
            let live: Vec<String> = drain_rx(&mut rx_del).into_iter().map(|e| e.1).collect();
            assert_eq!(
                live,
                vec!["onDelete"],
                "a deleted topic's subscriber gets no gap and none of the run's events: {live:?}"
            );
            assert_eq!(
                replay_names(&pe, "wk/keep"),
                vec!["note", "onChange"],
                "control: the topic nobody deleted keeps both events"
            );
            let warned: Vec<String> = layer
                .events()
                .into_iter()
                .filter(|e| e.level == "WARN")
                .filter_map(|e| e.fields.get("message").cloned())
                .filter(|m| m.contains('2') && m.to_ascii_lowercase().contains("delet"))
                .collect();
            assert_eq!(
                warned.len(),
                1,
                "one warn line gives the number of events dropped (2) for the deleted topic: {warned:?}"
            );
            assert!(!warned[0].contains("EARLIER-INCARNATION"), "the line carries no event data: {warned:?}");
        }
        /// The mark is taken when the worker spawns: a topic deleted before then is an earlier incarnation the
        /// worker already saw, so its events are kept. The same events on a topic deleted during the run are not.
        fn the_republish_keeps_events_on_a_topic_deleted_before_the_worker_spawned() {
            let reply =
                events_reply(serde_json::json!([["wk/old", "note", "{}", true], ["wk/mid", "note", "{}", true]]));
            let (pe, _dir, started, go) = gated_stub_worker(&reply);
            delete_on(&pe.inner.event_bus(), "wk/old");
            invoke_with(&pe, started, go, |bus| delete_on(bus, "wk/mid"));
            assert_eq!(
                replay_names(&pe, "wk/old"),
                vec!["onDelete", "note"],
                "a delete before the spawn does not drop the worker's events"
            );
            assert_eq!(replay_names(&pe, "wk/mid"), vec!["onDelete"], "control: a delete during the run does");
        }
        crate::tests::test_support::run_cases!(
            the_parent_drops_a_worker_event_over_the_data_cap_and_logs_it,
            the_parent_drops_a_worker_event_on_a_topic_over_the_length_cap,
            the_parent_drops_a_worker_event_on_a_topic_that_is_no_object_path,
            the_republish_drops_a_workers_events_on_a_topic_deleted_during_the_run,
            the_republish_keeps_events_on_a_topic_deleted_before_the_worker_spawned,
        );
    }

    // ---- ADR-0158 D8: the republish drops events on a topic whose authorization floor moved during the run ----

    /// [`gated_stub_worker`] that also hands the test the executor's own store, so it can commit an
    /// authorization mark on the parent while the "worker" runs.
    #[cfg(unix)]
    fn gated_stub_worker_with_store(
        reply: &str,
    ) -> (ProcessExecutor, tempfile::TempDir, std::path::PathBuf, std::path::PathBuf, Arc<FsStore>) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let body = dir.path().join("reply.json");
        write_framed(&body, reply.as_bytes());
        let (started, go) = (dir.path().join("started"), dir.path().join("go"));
        let script = dir.path().join("stub-worker.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ntouch '{}'; i=0; while [ ! -f '{}' ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done; cat '{}'\n",
                started.display(),
                go.display(),
                body.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
        let inner = WasmtimeExecutor::new(store.clone()).unwrap();
        crate::tests::test_support::register_stub_route(&inner, "any:thing");
        let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
        pe.set_confinement(None);
        pe.set_exe(script);
        (pe, dir, started, go, store)
    }

    /// Commit an authorization mark on `topic` at the bus's current high-water, as a `$policy` change would.
    #[cfg(unix)]
    fn mark_floor(store: &FsStore, bus: &crate::events::EventBus, topic: &str) {
        let mark = bus.replay_mark().expect("an in-process bus has a mark");
        let mut attrs = store.get_attrs(topic).unwrap();
        crate::replay_floor::stamp(&mut attrs, &mark);
        store.put_attrs(topic, &attrs).unwrap();
    }

    /// Every event a live receiver holds right now, as `(seq, name)`.
    #[cfg(unix)]
    fn drain_rx(rx: &mut crate::events::LiveReceiver) -> Vec<(u64, String)> {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            out.push((ev.seq, ev.name));
        }
        out
    }

    // ---- ADR-0158 D7/D11: a run's events on a topic its own commit or a concurrent change marked are dropped ----

    /// Store a worker's `pending` mark on `topic` as its commit would, qualified by the parent's epoch.
    #[cfg(unix)]
    fn store_pending(store: &FsStore, bus: &crate::events::EventBus, topic: &str) {
        let epoch = bus.replay_mark().expect("an in-process bus has a mark").0;
        let mut attrs = store.get_attrs(topic).unwrap();
        attrs.insert(
            crate::replay_floor::ATTR.to_string(),
            format!("{}{epoch}", crate::replay_floor::PENDING_PREFIX).into(),
        );
        store.put_attrs(topic, &attrs).unwrap();
    }

    /// The reply of a run that published a verb event and then its own `onChange` on `wk/pp`, reporting the
    /// object whose `pending` mark its commit stored, and an untouched control topic.
    #[cfg(unix)]
    fn pending_reply() -> String {
        serde_json::json!({
            "ok": true, "output_b64": "", "consumed_fuel": 0,
            "events": [
                ["wk/pp", "note", "{\"m\":\"PRE\"}", true],
                ["wk/pp", "onChange", "{}", false],
                ["wk/ok", "note", "{}", true]
            ],
            "pending_marks": ["wk/pp"]
        })
        .to_string()
    }

    /// The seq of the mark stored on `topic`, and whether it is a worker's `pending`.
    #[cfg(unix)]
    fn stored_mark(store: &FsStore, topic: &str) -> (bool, u64) {
        let attrs = store.get_attrs(topic).unwrap();
        let v = attrs.get(crate::replay_floor::ATTR).and_then(|v| v.as_str()).expect("a mark").to_string();
        let seq = v.rsplit_once(':').and_then(|(_, s)| s.parse().ok()).unwrap_or(u64::MAX);
        (crate::replay_floor::is_pending(&v), seq)
    }

    #[cfg(unix)]
    #[test]
    fn the_republish_cases() {
        /// A topic whose authorization floor reaches the dispatch high-water while the worker runs loses the
        /// worker's events on it, lifecycle and verb alike, because the parent cannot tell which were published
        /// under the old authority. Its live subscribers get one seq-0 `gap` for the lot, nothing is retained, and
        /// a topic whose floor did not move keeps its events and gets no gap.
        /// Kills: a republish that ignores the floor (both events reach the subscriber); one gap per dropped
        /// event; a gap for the untouched topic; a retained gap.
        fn the_republish_drops_a_workers_events_on_a_topic_whose_floor_moved_during_the_run() {
            let reply = events_reply(serde_json::json!([
                ["wk/pol", "note", "{\"m\":\"PRE-CHANGE\"}", true],
                ["wk/pol", "onChange", "{\"m\":\"PRE-CHANGE\"}", false],
                ["wk/ok", "note", "{}", true]
            ]));
            let (pe, _dir, started, go, store) = gated_stub_worker_with_store(&reply);
            let bus = pe.inner.event_bus();
            let (_, mut rx_pol) = bus.subscribe("wk/pol", 0);
            let (_, mut rx_ok) = bus.subscribe("wk/ok", 0);
            let floor_written = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let seen = floor_written.clone();
            invoke_with(&pe, started, go, move |bus| {
                mark_floor(&store, bus, "wk/pol");
                seen.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            assert!(
                floor_written.load(std::sync::atomic::Ordering::SeqCst),
                "the intercept did not fire: the mark was never committed during the run"
            );
            assert_eq!(
                replay_names(&pe, "wk/pol"),
                Vec::<String>::new(),
                "the worker's events on the moved topic were republished or the gap was retained"
            );
            let pol = drain_rx(&mut rx_pol);
            assert_eq!(pol.len(), 1, "the live subscriber gets exactly one frame for the dropped run: {pol:?}");
            assert_eq!(pol[0], (0, "gap".to_string()), "and it is the bus's seq-0 gap: {pol:?}");
            assert_eq!(
                replay_names(&pe, "wk/ok"),
                vec!["note"],
                "control: the topic whose floor did not move keeps its event"
            );
            assert_eq!(
                drain_rx(&mut rx_ok).iter().map(|e| e.1.as_str()).collect::<Vec<_>>(),
                vec!["note"],
                "control: and its subscriber gets no gap"
            );
        }
        /// A floor below the dispatch high-water belongs to a change the worker had already seen when it was
        /// dispatched, so what it publishes afterwards is republished as before and no gap is sent.
        /// Kills: a drop on any non-zero floor.
        fn the_republish_keeps_a_workers_events_when_the_floor_is_below_the_dispatch_mark() {
            let reply =
                events_reply(serde_json::json!([["wk/pol", "note", "{}", true], ["wk/pol", "onChange", "{}", false]]));
            let (pe, _dir, started, go, store) = gated_stub_worker_with_store(&reply);
            let bus = pe.inner.event_bus();
            mark_floor(&store, &bus, "wk/pol");
            bus.publish("wk/elsewhere", "advance", "{}");
            let (_, mut rx) = bus.subscribe("wk/pol", 0);
            invoke_with(&pe, started, go, |_| {});
            assert_eq!(
                replay_names(&pe, "wk/pol"),
                vec!["note", "onChange"],
                "a change before the dispatch must not drop the worker's events"
            );
            let live: Vec<String> = drain_rx(&mut rx).into_iter().map(|e| e.1).collect();
            assert_eq!(live, vec!["note", "onChange"], "and the subscriber gets them with no gap: {live:?}");
        }
        /// A real authorization change lands on the topic a run reports a `pending` mark for, while the run is
        /// under way. Whatever the run published there may predate that change, and the parent cannot say which,
        /// so all of it is dropped and the subscribers get one gap. The reported topic is no exception.
        /// Kills: a republish that exempts the topics a run reports `pending` marks for (the run's events are
        /// delivered above a mark that postdates its dispatch).
        fn the_republish_drops_events_on_its_own_pending_topic_when_a_real_mark_overwrote_it() {
            let (pe, _dir, started, go, store) = gated_stub_worker_with_store(&pending_reply());
            let bus = pe.inner.event_bus();
            bus.publish("wk/elsewhere", "advance", "{}");
            let before = bus.replay_mark().unwrap().1;
            store_pending(&store, &bus, "wk/pp");
            let (_, mut rx_pp) = bus.subscribe("wk/pp", 0);
            let (_, mut rx_ok) = bus.subscribe("wk/ok", 0);
            let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let seen = fired.clone();
            let st = store.clone();
            invoke_with(&pe, started, go, move |bus| {
                mark_floor(&st, bus, "wk/pp");
                seen.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            assert!(
                fired.load(std::sync::atomic::Ordering::SeqCst),
                "the intercept did not fire: no real mark landed during the run"
            );
            let (pending, seq) = stored_mark(&store, "wk/pp");
            assert!(
                !pending && seq > before,
                "setup: the real mark replaced the pending one (pending={pending}, seq={seq}, before={before})"
            );
            assert_eq!(
                replay_names(&pe, "wk/pp"),
                Vec::<String>::new(),
                "the run's events above a concurrent real mark were republished"
            );
            let pp = drain_rx(&mut rx_pp);
            assert_eq!(pp, vec![(0, "gap".to_string())], "the subscriber gets one gap for the dropped run: {pp:?}");
            assert_eq!(replay_names(&pe, "wk/ok"), vec!["note"], "control: a topic nobody marked keeps its event");
            assert_eq!(drain_rx(&mut rx_ok).len(), 1, "control: and gets no gap");
        }
        /// The run's own commit stored `pending`. Everything the run published on that topic is dropped, its
        /// `onChange` included, the parent dates the commit with a real mark, and the next run on the topic, which
        /// is dispatched after that mark, keeps its events.
        /// Kills: the exemption for a reported `pending` topic; a dating mark the next run's dispatch can equal.
        fn the_republish_drops_events_on_a_topic_the_run_itself_marked() {
            let (pe, _dir, started, go, store) = gated_stub_worker_with_store(&pending_reply());
            let bus = pe.inner.event_bus();
            bus.publish("wk/elsewhere", "advance", "{}");
            let before = bus.replay_mark().unwrap().1;
            store_pending(&store, &bus, "wk/pp");
            let (_, mut rx_pp) = bus.subscribe("wk/pp", 0);
            let (_, mut rx_ok) = bus.subscribe("wk/ok", 0);
            invoke_with(&pe, started, go, |_| {});
            assert_eq!(
                replay_names(&pe, "wk/ok"),
                vec!["note"],
                "setup: the run's reply was republished (control topic)"
            );
            assert_eq!(drain_rx(&mut rx_ok).len(), 1, "control: the untouched topic gets no gap");
            assert_eq!(
                replay_names(&pe, "wk/pp"),
                Vec::<String>::new(),
                "the run's own events on the topic its commit marked were republished"
            );
            let pp = drain_rx(&mut rx_pp);
            assert_eq!(pp, vec![(0, "gap".to_string())], "one gap, and neither the note nor the onChange: {pp:?}");
            let (pending, seq) = stored_mark(&store, "wk/pp");
            assert!(!pending, "the parent dated the commit with a real mark");
            assert!(seq > before, "and it is above everything published before the run ({seq} <= {before})");
            // The same reply again: no new change, no pending, so this run is dispatched after the mark.
            let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            assert_eq!(
                replay_names(&pe, "wk/pp"),
                vec!["note", "onChange"],
                "a later run on the topic is dispatched after the dating mark and keeps its events"
            );
            let again: Vec<String> = drain_rx(&mut rx_pp).into_iter().map(|e| e.1).collect();
            assert_eq!(again, vec!["note", "onChange"], "and its subscriber gets them, with no gap: {again:?}");
        }
        crate::tests::test_support::run_cases!(
            the_republish_drops_a_workers_events_on_a_topic_whose_floor_moved_during_the_run,
            the_republish_keeps_a_workers_events_when_the_floor_is_below_the_dispatch_mark,
            the_republish_drops_events_on_its_own_pending_topic_when_a_real_mark_overwrote_it,
            the_republish_drops_events_on_a_topic_the_run_itself_marked,
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_republish_drops_events_cases() {
        /// Another run's parent dates the same `pending` mark while this run is under way. The mark it stamps is
        /// a real one above this run's dispatch, so this run's events there are dropped too.
        /// Kills: the exemption, on the second interleaving that overwrites the reported `pending`.
        fn the_republish_drops_events_when_another_runs_parent_dated_the_pending_during_the_run() {
            let (pe, _dir, started, go, store) = gated_stub_worker_with_store(&pending_reply());
            let bus = pe.inner.event_bus();
            bus.publish("wk/elsewhere", "advance", "{}");
            store_pending(&store, &bus, "wk/pp");
            let (_, mut rx_pp) = bus.subscribe("wk/pp", 0);
            let pe = Arc::new(pe);
            let other = pe.clone();
            let dated = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let seen = dated.clone();
            let helper = std::thread::spawn(move || {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
                while !started.exists() {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the stub worker never started (the intercept did not fire)"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                other.inner.replace_pending_replay_floor("wk/pp");
                seen.store(true, std::sync::atomic::Ordering::SeqCst);
                std::fs::write(go, "").unwrap();
            });
            let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            helper.join().expect("helper thread");
            assert!(
                dated.load(std::sync::atomic::Ordering::SeqCst),
                "the intercept did not fire: no other parent dated the mark"
            );
            assert!(!stored_mark(&store, "wk/pp").0, "setup: the mark is a real one now");
            assert_eq!(
                replay_names(&pe, "wk/pp"),
                Vec::<String>::new(),
                "the run's events above the other parent's mark were republished"
            );
            let pp = drain_rx(&mut rx_pp);
            assert_eq!(pp, vec![(0, "gap".to_string())], "one gap for the dropped run: {pp:?}");
            assert_eq!(replay_names(&pe, "wk/ok"), vec!["note"], "control: the untouched topic keeps its event");
        }
        /// A run publishes for the reader the topic had, then its commit hands the topic to another. Nothing it
        /// published reaches the bus, so no tap, ring or receiver can show it to a reader who was not one then; the
        /// subscriber who can read the topic now gets one gap.
        /// Kills: a republish that hands the pre-commit event to `fan_out` once the commit is stored.
        fn an_isolated_runs_pre_commit_event_never_reaches_the_bus_after_its_own_commit() {
            let reply = serde_json::json!({
                "ok": true, "output_b64": "", "consumed_fuel": 0,
                "events": [["room/x", "note", "{\"m\":\"PLAN-FOR-BOB\"}", true], ["room/x", "onChange", "{}", false], ["room/ok", "note", "{}", true]],
                "pending_marks": ["room/x"]
            })
            .to_string();
            let (pe, _dir, started, go, store) = gated_stub_worker_with_store(&reply);
            let bus = pe.inner.event_bus();
            let mut attrs = store.get_attrs("room/x").unwrap();
            let rec = serde_json::json!({"read": ["owner", "prop:team"], "write": ["owner"], "delete": ["owner"]});
            attrs.insert("$policy".to_string(), rec.to_string().into());
            attrs.insert("team".to_string(), "bob".into());
            store.put_attrs("room/x", &attrs).unwrap();
            let mut tap = bus.tap_subscribe();
            let (_, mut rx) = bus.subscribe("room/x", 0);
            let st = store.clone();
            let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let seen = fired.clone();
            invoke_with(&pe, started, go, move |bus| {
                // The worker's commit: the new team, and `pending` because it cannot read the parent's counter.
                let mut a = st.get_attrs("room/x").unwrap();
                a.insert("team".to_string(), "carol".into());
                st.put_attrs("room/x", &a).unwrap();
                store_pending(&st, bus, "room/x");
                seen.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            assert!(
                fired.load(std::sync::atomic::Ordering::SeqCst),
                "the intercept did not fire: the worker's commit never landed"
            );
            let mut tapped = Vec::new();
            while let Ok(ev) = tap.try_recv() {
                tapped.push((ev.topic, ev.name));
            }
            assert!(
                tapped.contains(&("room/ok".to_string(), "note".to_string())),
                "control: the run's event on an unmarked topic reached the tap: {tapped:?}"
            );
            assert!(
                !tapped.iter().any(|(t, _)| t == "room/x"),
                "an event of the run on the handed-over topic reached the tap: {tapped:?}"
            );
            assert_eq!(replay_names(&pe, "room/x"), Vec::<String>::new(), "the topic's ring holds an event of the run");
            assert_eq!(drain_rx(&mut rx), vec![(0, "gap".to_string())], "the subscriber holds only the gap");
        }
        crate::tests::test_support::run_cases!(
            the_republish_drops_events_when_another_runs_parent_dated_the_pending_during_the_run,
            an_isolated_runs_pre_commit_event_never_reaches_the_bus_after_its_own_commit,
        );
    }

    /// What a PostgreSQL republish left in the log.
    #[cfg(all(unix, feature = "postgres"))]
    struct RacedRepublish {
        /// Event names on the raced topic in seq order, the delete and the re-create included.
        raced_rows: Vec<String>,
        /// What a subscriber of the re-created object replays.
        replay_after_recreate: Vec<String>,
        /// Event names on a topic nobody deleted.
        kept_rows: Vec<String>,
    }

    /// One isolation invocation on a scratch PostgreSQL whose event-log ledger lock the test holds, so the parent's
    /// republish append waits behind it: the parent's deletion check has already run when it waits. With
    /// `commit_delete` the held transaction then commits an `onDelete` of the topic and releases; without, it only
    /// releases. `None` when no database is configured.
    #[cfg(all(unix, feature = "postgres"))]
    fn republish_with_the_log_locked(commit_delete: bool) -> Option<RacedRepublish> {
        use std::os::unix::fs::PermissionsExt as _;
        let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) else {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP the PostgreSQL republish test: RESTACT_DATABASE_URL unset");
            return None;
        };
        let _scope = crate::pg::test_support::scope_for(1, 2);
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let (base, query) =
            url.split_once('?').map(|(a, b)| (a.to_string(), format!("?{b}"))).unwrap_or((url.clone(), String::new()));
        let (raced, kept) = (format!("rprace{n}/obj"), format!("rprace{n}/kept"));
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let mut admin = rt.block_on(crate::pg::test_support::raw_connect(&url)).expect("admin connection");
        let db = rt
            .block_on(crate::pg::test_support::create_scratch_database(&mut admin, "rprace"))
            .expect("create scratch database");
        let scratch_url =
            format!("{}/{db}{query}", &base[..base.rfind('/').expect("database url has a database name")]);
        let pg = crate::pg::test_support::connect(&scratch_url).expect("connect the parent's backend");

        let dir = tempfile::tempdir().unwrap();
        let body = dir.path().join("reply.json");
        write_framed(
            &body,
            events_reply(serde_json::json!([
                [raced, "note", "{\"m\":\"EARLIER-INCARNATION\"}", true],
                [kept, "note", "{}", true]
            ]))
            .as_bytes(),
        );
        let script = dir.path().join("stub-worker.sh");
        std::fs::write(&script, format!("#!/bin/sh\ncat '{}'\n", body.display())).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let inner = WasmtimeExecutor::new(pg.store.clone()).unwrap();
        inner.event_bus().set_transport(pg.event_transport.clone());
        crate::tests::test_support::register_stub_route(&inner, "any:thing");
        let mut pe = ProcessExecutor::new(inner, None).unwrap();
        pe.set_confinement(None);
        pe.set_exe(script);

        let mut holder = rt.block_on(crate::pg::test_support::raw_connect(&scratch_url)).expect("holder connection");
        rt.block_on(async {
            sqlx::query("BEGIN").execute(&mut holder).await.expect("begin");
            sqlx::query("SELECT 1 FROM event_log_ledger WHERE id = 1 FOR UPDATE")
                .execute(&mut holder)
                .await
                .expect("lock the ledger");
        });
        let holder_pid: i32 =
            rt.block_on(sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut holder)).expect("holder pid");
        std::thread::scope(|s| {
            let run = s.spawn(|| {
                let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                let waiting: i64 = rt
                    .block_on(
                        sqlx::query_scalar(
                            "SELECT count(*) FROM pg_locks WHERE NOT granted AND $1 = ANY(pg_blocking_pids(pid))",
                        )
                        .bind(holder_pid)
                        .fetch_one(&mut admin),
                    )
                    .expect("probe");
                if waiting > 0 {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the republish never waited on the log lock (the intercept did not fire)"
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            rt.block_on(async {
                if commit_delete {
                    sqlx::query(
                        "SELECT restact_event_append($1, 'onDelete', '{}', 0, 70, sha256(convert_to($1, 'UTF8')), 1073741824, 100000, '[]')",
                    )
                    .bind(&raced)
                    .execute(&mut holder)
                    .await
                    .expect("the delete commits behind the republish's check");
                }
                sqlx::query("COMMIT").execute(&mut holder).await.expect("commit");
            });
            run.join().expect("the invocation thread");
        });

        let mut names = |topic: &str| -> Vec<String> {
            rt.block_on(
                sqlx::query_scalar("SELECT name FROM event_log WHERE topic = $1 ORDER BY seq")
                    .bind(topic.to_string())
                    .fetch_all(&mut holder),
            )
            .expect("read the log")
        };
        let (raced_rows, kept_rows) = (names(&raced), names(&kept));
        let mut out = RacedRepublish { raced_rows, replay_after_recreate: Vec::new(), kept_rows };
        if commit_delete {
            assert!(out.raced_rows.iter().any(|r| r == "onDelete"), "setup: the delete is in the log");
            assert!(
                crate::events::EventTransport::publish(&*pg.event_transport, &raced, "onCreate", "{}", None) > 0,
                "setup: the re-create"
            );
            out.replay_after_recreate =
                crate::events::EventTransport::replay(&*pg.event_transport, &raced, 0, 64, 1 << 20)
                    .0
                    .into_iter()
                    .map(|e| e.name)
                    .collect();
        }
        drop(pg);
        let _ = rt.block_on(
            sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)"))).execute(&mut admin),
        );
        Some(out)
    }

    #[cfg(all(unix, feature = "postgres"))]
    #[test]
    fn pg_the_republish_drops_cases() {
        /// On PostgreSQL a delete a PEER committed while the worker ran is not on this node's bus yet, so the
        /// republish asks the database: the worker's events on that topic are dropped, a topic nobody deleted keeps
        /// its events.
        /// Kills: a republish that trusts only the local bus (the peer's delete is invisible to it).
        fn pg_the_republish_drops_events_on_a_topic_a_peer_deleted_during_the_run() {
            use std::os::unix::fs::PermissionsExt as _;
            let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) else {
                assert!(
                    std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                    "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
                );
                eprintln!("SKIP the PostgreSQL republish test: RESTACT_DATABASE_URL unset");
                return;
            };
            let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
            let _scope = crate::pg::test_support::scope_for(2, 0);
            let n =
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
            let (del, keep) = (format!("wkpg{n}/del"), format!("wkpg{n}/keep"));
            let pg = crate::pg::test_support::connect(&url).expect("connect the parent's backend");
            let peer = crate::pg::test_support::connect(&url).expect("connect the peer's backend");
            let dir = tempfile::tempdir().unwrap();
            let reply = events_reply(serde_json::json!([
                [del, "note", "{\"m\":\"EARLIER-INCARNATION\"}", true],
                [del, "onChange", "{}", false],
                [keep, "note", "{}", true]
            ]));
            let body = dir.path().join("reply.json");
            write_framed(&body, reply.as_bytes());
            let (started, go) = (dir.path().join("started"), dir.path().join("go"));
            let script = dir.path().join("stub-worker.sh");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\ntouch '{}'; i=0; while [ ! -f '{}' ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done; cat '{}'\n",
                    started.display(),
                    go.display(),
                    body.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let inner = WasmtimeExecutor::new(pg.store.clone()).unwrap();
            inner.event_bus().set_transport(pg.event_transport.clone());
            crate::tests::test_support::register_stub_route(&inner, "any:thing");
            let mut pe = ProcessExecutor::new(inner, None).unwrap();
            pe.set_confinement(None);
            pe.set_exe(script);

            let peer_seq = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let slot = peer_seq.clone();
            let peer_del = del.clone();
            invoke_with(&pe, started, go, move |_bus| {
                let set = crate::policy::PreDeleteRead::from_atoms(vec![]);
                slot.store(
                    crate::events::EventTransport::publish(
                        &*peer.event_transport,
                        &peer_del,
                        "onDelete",
                        "{}",
                        Some(&set),
                    ),
                    std::sync::atomic::Ordering::SeqCst,
                );
            });
            assert!(
                peer_seq.load(std::sync::atomic::Ordering::SeqCst) > 0,
                "setup: the peer committed its delete during the run (the intercept fired)"
            );
            let del_names = replay_names(&pe, &del);
            assert!(
                del_names.iter().all(|n| n == "onDelete"),
                "the worker's events on a topic a peer deleted during the run were republished: {del_names:?}"
            );
            assert_eq!(replay_names(&pe, &keep), vec!["note"], "control: a topic nobody deleted keeps its event");
        }
        /// A delete a peer committed BEFORE the worker spawned is an earlier incarnation: the mark is the node's
        /// head, so the database check does not count it and the worker's events are kept.
        /// Kills: a mark that is 0 on a node whose listener has not drained (every old delete reads as new).
        fn pg_the_republish_keeps_events_on_a_topic_a_peer_deleted_before_the_worker_spawned() {
            use std::os::unix::fs::PermissionsExt as _;
            let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) else {
                assert!(
                    std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                    "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
                );
                eprintln!("SKIP the PostgreSQL republish test: RESTACT_DATABASE_URL unset");
                return;
            };
            let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
            let _scope = crate::pg::test_support::scope_for(2, 0);
            let n =
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
            let (del, keep) = (format!("wkpgb{n}/del"), format!("wkpgb{n}/keep"));
            let pg = crate::pg::test_support::connect(&url).expect("connect the parent's backend");
            let peer = crate::pg::test_support::connect(&url).expect("connect the peer's backend");
            let dir = tempfile::tempdir().unwrap();
            let reply = events_reply(serde_json::json!([
                [del, "note", "{\"m\":\"EARLIER-INCARNATION\"}", true],
                [del, "onChange", "{}", false],
                [keep, "note", "{}", true]
            ]));
            let body = dir.path().join("reply.json");
            write_framed(&body, reply.as_bytes());
            let (started, go) = (dir.path().join("started"), dir.path().join("go"));
            let script = dir.path().join("stub-worker.sh");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\ntouch '{}'; i=0; while [ ! -f '{}' ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done; cat '{}'\n",
                    started.display(),
                    go.display(),
                    body.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let inner = WasmtimeExecutor::new(pg.store.clone()).unwrap();
            inner.event_bus().set_transport(pg.event_transport.clone());
            crate::tests::test_support::register_stub_route(&inner, "any:thing");
            let mut pe = ProcessExecutor::new(inner, None).unwrap();
            pe.set_confinement(None);
            pe.set_exe(script);

            let set = crate::policy::PreDeleteRead::from_atoms(vec![]);
            let peer_seq =
                crate::events::EventTransport::publish(&*peer.event_transport, &del, "onDelete", "{}", Some(&set));
            assert!(peer_seq > 0, "setup: the peer committed its delete before the spawn");
            use crate::events::EventTransport as _;
            pe.inner.event_bus().note_head(pg.event_transport.try_head().unwrap_or(0));
            invoke_with(&pe, started, go, |_bus| {});
            let del_names = replay_names(&pe, &del);
            assert!(
                del_names.iter().any(|n| n == "note"),
                "a delete before the spawn dropped the worker's events: {del_names:?}"
            );
            assert_eq!(replay_names(&pe, &keep), vec!["note"], "control: a topic nobody deleted keeps its event");
        }
        /// A delete that commits after the parent's deletion check and before its republish append is not seen by the
        /// check, so one pre-delete event lands after the boundary and a subscriber of the re-created object replays it.
        /// The test holds the log's ledger lock so the append waits behind the delete; a fix that checks and appends
        /// under one statement or lock decides after the delete commits.
        fn pg_a_delete_between_the_republish_check_and_its_append_drops_the_event() {
            let Some(out) = republish_with_the_log_locked(true) else { return };
            assert!(
                !out.raced_rows.iter().skip_while(|r| *r != "onDelete").any(|r| r == "note"),
                "a pre-delete event was appended after the deletion boundary: {:?}",
                out.raced_rows
            );
            assert!(
                !out.replay_after_recreate.iter().any(|r| r == "note"),
                "a subscriber of the re-created object replays the earlier incarnation's event: {:?}",
                out.replay_after_recreate
            );
            assert_eq!(out.kept_rows, vec!["note"], "control: a topic nobody deleted keeps its event");
        }
        /// Control: the same held append with no delete behind it is only delayed, never lost or doubled.
        fn pg_a_delayed_republish_append_with_no_delete_lands_once() {
            let Some(out) = republish_with_the_log_locked(false) else { return };
            assert_eq!(out.raced_rows, vec!["note"]);
            assert_eq!(out.kept_rows, vec!["note"]);
        }
        crate::tests::test_support::run_cases!(
            pg_the_republish_drops_events_on_a_topic_a_peer_deleted_during_the_run,
            pg_the_republish_keeps_events_on_a_topic_a_peer_deleted_before_the_worker_spawned,
            pg_a_delete_between_the_republish_check_and_its_append_drops_the_event,
            pg_a_delayed_republish_append_with_no_delete_lands_once,
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_parent_forwards_lifecycle_cases() {
        /// The host's own lifecycle events in a reply are not held to the verb's caps: past a full total and
        /// on a topic over the length cap they still reach the bus. The same events marked as a verb's are not.
        fn the_parent_forwards_lifecycle_events_past_the_verb_caps() {
            let data = format!(r#"{{"p":"{}"}}"#, "t".repeat(60 * 1024));
            let long = format!("wk/{}", "t".repeat(crate::events::MAX_TOPIC_BYTES));
            let mut events: Vec<_> =
                (0..80).map(|i| serde_json::json!([format!("wk/lc/{i}"), "e", data, true])).collect();
            events.push(serde_json::json!(["wk/lc/obj", "onChange", "{}", false]));
            events.push(serde_json::json!([long, "onChange", "{}", false]));
            events.push(serde_json::json!(["wk/lc/forged", "onChange", "{}", true]));
            let reply =
                serde_json::json!({ "ok": true, "output_b64": "", "consumed_fuel": 0, "events": events }).to_string();
            let (pe, _dir) = stub_worker(&reply);
            let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            assert_eq!(replay_names(&pe, "wk/lc/obj"), vec!["onChange"]);
            assert_eq!(replay_names(&pe, &long), vec!["onChange"]);
            assert!(replay_names(&pe, "wk/lc/forged").is_empty(), "an event marked as the verb's is held to the total");
        }
        fn unmarked_worker_events_must_be_bounded_lifecycle_events() {
            let big = format!(r#"{{"p":"{}"}}"#, "o".repeat(70 * 1024));
            let events = serde_json::json!([
                ["wk/u/other", "say", "{}", false],
                ["wk/u/gap", "gap", "{}", false],
                ["wk/u/big", "onChange", big, false],
                ["wk/u/ok", "onChange", "{}", false],
                ["wk/u/reserved", "onDelete", "{}", true],
                ["wk/u/reserved2", "gap", "{}", true],
                ["wk/u/verb", "say", "{}", true]
            ]);
            let reply =
                serde_json::json!({ "ok": true, "output_b64": "", "consumed_fuel": 0, "events": events }).to_string();
            let (pe, _dir) = stub_worker(&reply);
            let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            for t in ["wk/u/other", "wk/u/gap", "wk/u/big", "wk/u/reserved", "wk/u/reserved2"] {
                assert!(replay_names(&pe, t).is_empty(), "{t} was forwarded");
            }
            assert_eq!(replay_names(&pe, "wk/u/ok"), vec!["onChange"]);
            assert_eq!(replay_names(&pe, "wk/u/verb"), vec!["say"]);
        }
        /// The host-built lifecycle payload carries the object path, so a long path makes the payload longer than
        /// the data cap without being oversized: it is forwarded.
        fn an_unmarked_lifecycle_event_may_exceed_the_data_cap_by_its_topic() {
            let topic = format!("wk/{}", "t".repeat(70 * 1024));
            let data = format!(r#"{{"object":"{}"}}"#, "t".repeat(66_000));
            assert!(
                data.len() > crate::events::max_event_data_bytes()
                    && data.len() <= crate::events::max_event_data_bytes() + topic.len()
            );
            let events = serde_json::json!([[topic, "onChange", data, false]]);
            let reply =
                serde_json::json!({ "ok": true, "output_b64": "", "consumed_fuel": 0, "events": events }).to_string();
            let (pe, _dir) = stub_worker(&reply);
            let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            assert_eq!(replay_names(&pe, &topic), vec!["onChange"]);
        }
        fn unmarked_worker_events_past_the_lifecycle_total_are_dropped() {
            // 30 lifecycle events of ~60 KiB against a 256 KiB reply budget: only the first few fit.
            let data = format!(r#"{{"p":"{}"}}"#, "l".repeat(60 * 1024));
            let events: Vec<_> =
                (0..30).map(|i| serde_json::json!([format!("wk/lt/{i}"), "onChange", data, false])).collect();
            let reply =
                serde_json::json!({ "ok": true, "output_b64": "", "consumed_fuel": 0, "events": events }).to_string();
            let (mut pe, _dir) = stub_worker(&reply);
            pe.set_lifecycle_limit(262144);
            let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            let n: usize = (0..30).map(|i| replay_names(&pe, &format!("wk/lt/{i}")).len()).sum();
            assert!(n > 0 && n < 30, "{n} lifecycle events forwarded");
        }
        crate::tests::test_support::run_cases!(
            the_parent_forwards_lifecycle_events_past_the_verb_caps,
            unmarked_worker_events_must_be_bounded_lifecycle_events,
            an_unmarked_lifecycle_event_may_exceed_the_data_cap_by_its_topic,
            unmarked_worker_events_past_the_lifecycle_total_are_dropped,
        );
    }

    // ---- a worker's verb-side delete reaches the parent's bus as a real onDelete ----
    //
    // A captured event on the wire is the array [topic, name, data, by_verb, read_set]; read_set is the
    // PreDeleteRead::encode() string of an onDelete and absent or null for every other event.

    #[cfg(unix)]
    #[test]
    fn the_worker_ondelete_cases() {
        fn the_set(sub: &str) -> crate::policy::PreDeleteRead {
            crate::policy::PreDeleteRead::from_atoms(vec![crate::policy::ReadAtom::Sub(sub.to_string())])
        }
        fn alice() -> Principal {
            Principal { subject: Some("alice".into()), ..Default::default() }
        }
        fn first_live(rx: &mut crate::events::LiveReceiver) -> Option<crate::events::Event> {
            rx.try_recv().ok()
        }
        /// odi_captured_ondelete_carries_read_set_roundtrip: the capture record of an onDelete keeps its encoded
        /// read set where the worker's reply serializes it.
        fn odi_captured_ondelete_carries_read_set_roundtrip() {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
            let exec = WasmtimeExecutor::new(store).unwrap();
            let bus = exec.event_bus();
            bus.start_capture();
            let set = Arc::new(the_set("alice"));
            assert!(bus.publish_delete_checked("wk/od/cap", "onDelete", "{}", set.clone()).is_ok());
            let drained = bus.drain_captured();
            assert_eq!(drained.len(), 1, "{drained:?}");
            let wire = serde_json::to_value(&drained[0]).expect("a captured event serializes");
            let arr = wire.as_array().expect("an array on the wire");
            assert_eq!(arr[1], "onDelete");
            assert_eq!(
                arr.get(4).and_then(|v| v.as_str()),
                Some(set.encode()),
                "the read set rides the capture: {wire}"
            );
        }
        /// odi_parent_accepts_unmarked_worker_ondelete: the host's own onDelete is a lifecycle event like onChange,
        /// and the parent publishes it with the set the worker captured.
        fn odi_parent_accepts_unmarked_worker_ondelete() {
            let set = the_set("alice");
            let reply = events_reply(serde_json::json!([["wk/od/ok", "onDelete", "{}", false, set.encode()]]));
            let (pe, _dir) = stub_worker(&reply);
            let (_, mut rx) = pe.inner.event_bus().subscribe("wk/od/ok", 0);
            let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            assert_eq!(replay_names(&pe, "wk/od/ok"), vec!["onDelete"], "the unmarked onDelete was dropped");
            let ev = first_live(&mut rx).expect("a live subscriber receives it");
            let got = ev.pre_delete_read.as_deref().expect("the read set survives the hop");
            assert!(got.admits(&alice()), "the reader named in the set is admitted");
            assert!(
                !got.admits(&Principal { subject: Some("bob".into()), ..Default::default() }),
                "and only that reader"
            );
        }
        /// odi_parent_still_refuses_other_unmarked_events: only onCreate, onChange and onDelete pass unmarked; a verb
        /// still cannot publish onDelete (reserved) or any other server name.
        fn odi_parent_still_refuses_other_unmarked_events() {
            let set = the_set("alice");
            let events = serde_json::json!([
                ["wk/od/say", "say", "{}", false],
                ["wk/od/gap", "gap", "{}", false],
                ["wk/od/forged", "onDelete", "{}", true, set.encode()],
                ["wk/od/ok", "onDelete", "{}", false, set.encode()]
            ]);
            let (pe, _dir) = stub_worker(&events_reply(events));
            let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            for t in ["wk/od/say", "wk/od/gap", "wk/od/forged"] {
                assert!(replay_names(&pe, t).is_empty(), "{t} was forwarded");
            }
            assert_eq!(replay_names(&pe, "wk/od/ok"), vec!["onDelete"], "control: the lifecycle onDelete passes");
        }
        /// odi_parent_bad_read_set_fails_closed: a set that does not decode is published as deny_all, never widened.
        fn odi_parent_bad_read_set_fails_closed() {
            let events = serde_json::json!([["wk/od/bad", "onDelete", "{}", false, "{not a set"]]);
            let (pe, _dir) = stub_worker(&events_reply(events));
            let (_, mut rx) = pe.inner.event_bus().subscribe("wk/od/bad", 0);
            let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            let ev = first_live(&mut rx).expect("the event is still published");
            let got = ev.pre_delete_read.as_deref().expect("with a set");
            assert!(!got.admits(&alice()) && !got.admits(&Principal::anonymous()), "an undecodable set admits no one");
        }
        /// odi_worker_tombstone_reports_pending_and_parent_replaces: a tombstone the worker stored as pending is
        /// reported in pending_marks and replaced by the parent with a real mark (ADR-0158 D4, D11).
        fn odi_worker_tombstone_reports_pending_and_parent_replaces() {
            let reply = serde_json::json!({
                "ok": true, "output_b64": "", "consumed_fuel": 0, "events": [], "pending_marks": ["wk/tomb"]
            })
            .to_string();
            let (pe, _dir) = stub_worker(&reply);
            let epoch = pe.inner.event_bus().replay_mark().expect("an in-process bus has a mark").0;
            let key = crate::replay_floor::tombstone_key("wk/tomb");
            let mut attrs = crate::store::Attrs::new();
            attrs.insert(
                crate::replay_floor::ATTR.to_string(),
                format!("{}{epoch}", crate::replay_floor::PENDING_PREFIX).into(),
            );
            pe.inner.store().put_attrs(&key, &attrs).unwrap();
            let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            let after = pe.inner.store().get_attrs(&key).unwrap();
            let mark = after.get(crate::replay_floor::ATTR).and_then(|v| v.as_str()).expect("a mark stays");
            assert!(
                !crate::replay_floor::is_pending(mark),
                "the parent replaced the worker's pending tombstone: {mark}"
            );
        }
        /// odi_unreported_pending_tombstone_withholds_and_is_not_swept: a worker killed before it reports leaves its
        /// pending tombstone, which withholds every descendant event of the parent's epoch and no sweep removes
        /// (ADR-0158 D4, D11); the parent's replacement then dates it.
        fn odi_unreported_pending_tombstone_withholds_and_is_not_swept() {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
            let mut exec = WasmtimeExecutor::new(store.clone()).unwrap();
            exec.set_policy_inheritance(true);
            let bus = exec.event_bus();
            bus.publish("wk/anc/child", "onChange", "{}");
            let epoch = bus.replay_mark().expect("an in-process bus has a mark").0;
            let key = crate::replay_floor::tombstone_key("wk/anc");
            let mut attrs = crate::store::Attrs::new();
            attrs.insert(
                crate::replay_floor::ATTR.to_string(),
                format!("{}{epoch}", crate::replay_floor::PENDING_PREFIX).into(),
            );
            store.put_attrs(&key, &attrs).unwrap();
            assert_eq!(
                exec.replay_floor("wk/anc/child").unwrap(),
                u64::MAX,
                "a pending tombstone withholds everything"
            );
            let coord = crate::coordinator::InProcessCoordinator::new(store.clone()).unwrap();
            crate::replay_floor::sweep_once(&*store, &bus, &coord);
            assert!(
                store.get_attrs(&key).unwrap().contains_key(crate::replay_floor::ATTR),
                "the sweep must not remove a pending tombstone"
            );
            exec.replace_pending_replay_floor("wk/anc");
            assert!(
                exec.replay_floor("wk/anc/child").unwrap() < u64::MAX,
                "the parent's replacement dates the tombstone"
            );
        }
        fn live_events(rx: &mut crate::events::LiveReceiver) -> Vec<crate::events::Event> {
            let mut out = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                out.push(ev);
            }
            out
        }
        /// Whether a live subscriber who may read what alice may read is handed an onDelete among `evs`.
        fn admits_alice(evs: &[crate::events::Event]) -> bool {
            evs.iter().any(|e| e.name == "onDelete" && e.pre_delete_read.as_deref().is_some_and(|s| s.admits(&alice())))
        }
        /// A transport that records what the parent appends, answers `own_seq` for an onDelete (0: the append
        /// failed) and, when `deleted_after_own`, reports the topic deleted again past that seq.
        struct Rec {
            own_seq: u64,
            deleted_after_own: bool,
            log: Arc<std::sync::Mutex<Vec<String>>>,
        }
        impl crate::events::EventTransport for Rec {
            fn publish(&self, t: &str, n: &str, _d: &str, _p: Option<&crate::policy::PreDeleteRead>) -> u64 {
                self.log.lock().unwrap().push(format!("{t}:{n}"));
                if n == "onDelete" {
                    self.own_seq
                } else {
                    9
                }
            }
            fn replay(&self, _t: &str, _a: u64, _e: usize, _b: usize) -> (Vec<crate::events::Event>, bool) {
                (Vec::new(), false)
            }
            fn replay_mark(&self) -> Option<(String, u64)> {
                Some(("const".to_string(), 3))
            }
            fn deleted_since(&self, t: &[String], mark: u64) -> Option<Vec<String>> {
                Some(if self.deleted_after_own && mark == self.own_seq { t.to_vec() } else { Vec::new() })
            }
            fn deleted_after(&self, _t: &str, _s: u64) -> bool {
                false
            }
        }
        fn with_transport(events: serde_json::Value, own_seq: u64, deleted_after_own: bool) -> Vec<String> {
            let (pe, _dir) = stub_worker(&events_reply(events));
            let log = Arc::new(std::sync::Mutex::new(Vec::new()));
            pe.inner.event_bus().set_transport(Arc::new(Rec { own_seq, deleted_after_own, log: log.clone() }));
            let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            let got = log.lock().unwrap().clone();
            got
        }

        /// A run that deletes two children and then their marked anchor. `reported`: the worker reports the anchor's
        /// pending mark (the real scenario); otherwise the pending tombstone at the anchor goes unreported.
        fn children_then_anchor(
            reported: bool,
        ) -> (Vec<crate::events::Event>, Vec<crate::events::Event>, ProcessExecutor, tempfile::TempDir) {
            let set = the_set("alice");
            let events = serde_json::json!([
                ["wk/anc/x", "onDelete", "{}", false, set.encode()],
                ["wk/anc", "onDelete", "{}", false, set.encode()]
            ]);
            let mut reply = serde_json::json!({ "ok": true, "output_b64": "", "consumed_fuel": 0, "events": events });
            if reported {
                reply["pending_marks"] = serde_json::json!(["wk/anc"]);
            }
            let (mut pe, dir) = stub_worker(&reply.to_string());
            pe.inner.set_policy_inheritance(true);
            let bus = pe.inner.event_bus();
            bus.publish("wk/anc/x", "onCreate", "{}");
            {
                // The worker's delete stored the tombstone `pending` in the shared store whether or not it reports it.
                let epoch = bus.replay_mark().expect("an in-process bus has a mark").0;
                let mut attrs = crate::store::Attrs::new();
                attrs.insert(
                    crate::replay_floor::ATTR.to_string(),
                    format!("{}{epoch}", crate::replay_floor::PENDING_PREFIX).into(),
                );
                pe.inner.store().put_attrs(&crate::replay_floor::tombstone_key("wk/anc"), &attrs).unwrap();
            }
            let (_, mut rx_x) = bus.subscribe("wk/anc/x", 0);
            let (_, mut rx_a) = bus.subscribe("wk/anc", 0);
            let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            let (ex, ea) = (live_events(&mut rx_x), live_events(&mut rx_a));
            (ex, ea, pe, dir)
        }
        fn check_children_then_anchor(reported: bool) {
            let (ex, ea, pe, _dir) = children_then_anchor(reported);
            let bus = pe.inner.event_bus();
            assert!(bus.deletion_floor("wk/anc/x") > 0, "the child's deletion floor did not advance");
            assert!(bus.deletion_floor("wk/anc") > 0, "the anchor's deletion floor did not advance");
            only_its_reader_is_handed_the_delete("the child", &ex);
            only_its_reader_is_handed_the_delete("the anchor", &ea);
        }
        fn bob() -> Principal {
            Principal { subject: Some("bob".into()), ..Default::default() }
        }
        /// One onDelete, for the readers its set names (alice) and nobody else, and no gap.
        fn only_its_reader_is_handed_the_delete(what: &str, evs: &[crate::events::Event]) {
            let del: Vec<_> = evs.iter().filter(|e| e.name == "onDelete").collect();
            assert_eq!(del.len(), 1, "{what}: {evs:?}");
            let set = del[0].pre_delete_read.as_deref().expect("the onDelete carries a read set");
            assert!(set.admits(&alice()), "{what}: the onDelete was withheld from its reader: {evs:?}");
            assert!(!set.admits(&bob()), "{what}: a principal the carried set does not name is admitted");
            assert!(!set.admits(&Principal::anonymous()), "{what}: anonymous is admitted");
            assert!(!evs.iter().any(|e| e.floor_gap), "{what}: a gap was sent beside a delivered onDelete: {evs:?}");
        }
        /// A pending replay-floor tombstone at `anchor`, as a worker's delete of a marked anchor stores it: every
        /// descendant topic is withheld.
        fn pend_tombstone(pe: &ProcessExecutor, anchor: &str) {
            let epoch = pe.inner.event_bus().replay_mark().expect("an in-process bus has a mark").0;
            let mut attrs = crate::store::Attrs::new();
            attrs.insert(
                crate::replay_floor::ATTR.to_string(),
                format!("{}{epoch}", crate::replay_floor::PENDING_PREFIX).into(),
            );
            pe.inner.store().put_attrs(&crate::replay_floor::tombstone_key(anchor), &attrs).unwrap();
        }
        /// odi_children_then_anchor_records_both_boundaries: a run that deletes a child and then its marked anchor
        /// records both boundaries (ADR-0143 D2, ADR-0156 D8), and each onDelete goes to the readers it carries,
        /// the child's too although the run's own pending anchor mark holds that topic's floor (ADR-0158 D7).
        fn odi_children_then_anchor_records_both_boundaries() {
            check_children_then_anchor(true);
        }
        /// The subscription loop's tap sees the child's onDelete with its read set, so a subscribed verb is fired.
        fn odi_a_childs_ondelete_reaches_the_global_tap() {
            let set = the_set("alice");
            let reply = events_reply(serde_json::json!([["wk/anc/x", "onDelete", "{}", false, set.encode()]]));
            let (mut pe, _dir) = stub_worker(&reply);
            pe.inner.set_policy_inheritance(true);
            pend_tombstone(&pe, "wk/anc");
            let mut tap = pe.inner.event_bus().tap_subscribe();
            let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            let mut seen = Vec::new();
            while let Ok(ev) = tap.try_recv() {
                seen.push(ev);
            }
            only_its_reader_is_handed_the_delete("the tap", &seen);
        }
        /// A change another principal makes during the run moves the floor; the run's onDelete is still decided by
        /// its carried set.
        fn odi_own_ondelete_is_delivered_past_a_floor_moved_by_another_change() {
            let set = the_set("alice");
            let reply = events_reply(serde_json::json!([["wk/pol", "onDelete", "{}", false, set.encode()]]));
            let (pe, _dir, started, go, store) = gated_stub_worker_with_store(&reply);
            let (_, mut rx) = pe.inner.event_bus().subscribe("wk/pol", 0);
            let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let seen = fired.clone();
            invoke_with(&pe, started, go, move |bus| {
                mark_floor(&store, bus, "wk/pol");
                seen.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            assert!(fired.load(std::sync::atomic::Ordering::SeqCst), "the intercept did not fire: no mark committed");
            only_its_reader_is_handed_the_delete("the moved topic", &live_events(&mut rx));
        }
        /// Only the onDelete passes a moved floor: what the run published on the same topic before and after it,
        /// by the host or by the verb, stays withheld even from a reader admitted since, with one plain gap.
        fn odi_the_runs_other_events_stay_withheld_beside_its_ondelete() {
            let set = the_set("alice");
            let reply = events_reply(serde_json::json!([
                ["wk/pol", "note", "{\"m\":\"PRE\"}", true],
                ["wk/pol", "onChange", "{}", false],
                ["wk/pol", "onDelete", "{}", false, set.encode()],
                ["wk/pol", "onCreate", "{}", false],
                ["wk/pol", "note", "{\"m\":\"POST\"}", true]
            ]));
            let (pe, _dir, started, go, store) = gated_stub_worker_with_store(&reply);
            let (_, mut rx) = pe.inner.event_bus().subscribe("wk/pol", 0);
            let mut tap = pe.inner.event_bus().tap_subscribe();
            let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let seen = fired.clone();
            invoke_with(&pe, started, go, move |bus| {
                mark_floor(&store, bus, "wk/pol");
                seen.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            assert!(fired.load(std::sync::atomic::Ordering::SeqCst), "the intercept did not fire: no mark committed");
            let live = live_events(&mut rx);
            assert!(
                live.iter().all(|e| e.name == "onDelete" || e.name == "gap"),
                "a withheld event reached a live subscriber: {live:?}"
            );
            let plain = live.iter().filter(|e| e.floor_gap && e.pre_delete_read.is_none()).count();
            assert_eq!(plain, 1, "one gap for the withheld events: {live:?}");
            while let Ok(ev) = tap.try_recv() {
                assert!(ev.name == "onDelete", "a withheld event reached the tap: {ev:?}");
            }
            let replay = replay_names(&pe, "wk/pol");
            assert!(replay.iter().all(|n| n == "onDelete"), "a withheld event was retained: {replay:?}");
        }
        /// A failed sequence reservation dates the run at 0 (ADR-0158 D7): every marked topic withholds the run's
        /// other events, and its onDelete still goes to the readers it carries.
        fn odi_own_ondelete_is_delivered_when_the_sequence_reservation_fails() {
            type Published = (String, Option<(bool, bool)>);
            struct Reserving {
                reserved: Option<u64>,
                asked: Arc<std::sync::atomic::AtomicBool>,
                log: Arc<std::sync::Mutex<Vec<Published>>>,
            }
            impl crate::events::EventTransport for Reserving {
                fn publish(&self, _t: &str, n: &str, _d: &str, p: Option<&crate::policy::PreDeleteRead>) -> u64 {
                    let readers = p.map(|s| (s.admits(&alice()), s.admits(&bob())));
                    self.log.lock().unwrap().push((n.to_string(), readers));
                    20
                }
                fn reserve_seq(&self) -> Option<u64> {
                    self.asked.store(true, std::sync::atomic::Ordering::SeqCst);
                    self.reserved
                }
                fn replay(&self, _t: &str, _a: u64, _e: usize, _b: usize) -> (Vec<crate::events::Event>, bool) {
                    (Vec::new(), false)
                }
                fn replay_mark(&self) -> Option<(String, u64)> {
                    Some(("const".to_string(), 5))
                }
                fn deleted_since(&self, _t: &[String], _m: u64) -> Option<Vec<String>> {
                    Some(Vec::new())
                }
                fn deleted_after(&self, _t: &str, _s: u64) -> bool {
                    false
                }
            }
            let set = the_set("alice");
            let reply = events_reply(serde_json::json!([
                ["wk/pol", "onChange", "{}", false],
                ["wk/pol", "onDelete", "{}", false, set.encode()]
            ]));
            // With a reservation past the mark the onChange goes out too, so only the failure can withhold it.
            for reserved in [Some(9), None] {
                let (pe, _dir) = stub_worker(&reply);
                let asked = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let log = Arc::new(std::sync::Mutex::new(Vec::new()));
                let bus = pe.inner.event_bus();
                bus.set_transport(Arc::new(Reserving { reserved, asked: asked.clone(), log: log.clone() }));
                let mut attrs = crate::store::Attrs::new();
                crate::replay_floor::stamp(&mut attrs, &bus.replay_mark().expect("the transport's mark"));
                pe.inner.store().put_attrs("wk/pol", &attrs).unwrap();
                let (_, mut rx) = bus.subscribe("wk/pol", 0);
                let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
                assert!(asked.load(std::sync::atomic::Ordering::SeqCst), "the intercept did not fire: no reservation");
                let got = log.lock().unwrap().clone();
                let delete = ("onDelete".to_string(), Some((true, false)));
                let gaps = live_events(&mut rx).iter().filter(|e| e.floor_gap).count();
                if reserved.is_some() {
                    assert_eq!(got, [("onChange".to_string(), None), delete], "control: a reserved run");
                    assert_eq!(gaps, 0, "control: a reserved run");
                } else {
                    assert_eq!(got, [delete], "an undated run");
                    assert_eq!(gaps, 1, "one gap for the withheld onChange");
                }
            }
        }
        /// Neither a verb's own event named onDelete nor a host onDelete on a topic no object can have gets past a
        /// floor: the name alone decides nothing.
        fn odi_only_the_hosts_ondelete_of_an_object_passes_a_floor() {
            let set = the_set("alice");
            let reply = events_reply(serde_json::json!([
                ["wk/anc/verb", "onDelete", "{}", true, set.encode()],
                ["wk/anc/@sys/x", "onDelete", "{}", false, set.encode()],
                ["wk/anc/say", "say", "{}", true]
            ]));
            let (mut pe, _dir) = stub_worker(&reply);
            pe.inner.set_policy_inheritance(true);
            pend_tombstone(&pe, "wk/anc");
            let mut tap = pe.inner.event_bus().tap_subscribe();
            let topics = ["wk/anc/verb", "wk/anc/@sys/x", "wk/anc/say"];
            let mut rxs: Vec<_> = topics.iter().map(|t| pe.inner.event_bus().subscribe(t, 0).1).collect();
            let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            for (t, rx) in topics.iter().zip(rxs.iter_mut()) {
                let live = live_events(rx);
                assert!(live.iter().all(|e| e.name == "gap"), "{t}: published: {live:?}");
                assert!(replay_names(&pe, t).is_empty(), "{t}: retained");
            }
            let tapped = tap.try_recv();
            assert!(tapped.is_err(), "published to the tap: {tapped:?}");
            assert!(pe.inner.event_bus().deletion_floor("wk/anc/verb") == 0, "a verb's onDelete recorded a boundary");
        }
        /// A missing, undecodable or oversized read set admits no one and sends one gap, whether or not the floor
        /// holds the topic.
        fn odi_a_bad_read_set_admits_no_one_with_one_gap() {
            let huge = crate::policy::PreDeleteRead::from_atoms(vec![crate::policy::ReadAtom::Sub(
                "a".repeat(crate::events::max_event_data_bytes() + 1024),
            )]);
            let topics = ["wk/anc/absent", "wk/anc/junk", "wk/anc/huge"];
            for floored in [false, true] {
                let reply = events_reply(serde_json::json!([
                    [topics[0], "onDelete", "{}", false],
                    [topics[1], "onDelete", "{}", false, "{not a set"],
                    [topics[2], "onDelete", "{}", false, huge.encode()]
                ]));
                let (mut pe, _dir) = stub_worker(&reply);
                pe.inner.set_policy_inheritance(true);
                if floored {
                    pend_tombstone(&pe, "wk/anc");
                }
                let mut rxs: Vec<_> = topics.iter().map(|t| pe.inner.event_bus().subscribe(t, 0).1).collect();
                let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
                for (t, rx) in topics.iter().zip(rxs.iter_mut()) {
                    let evs = live_events(rx);
                    assert_eq!(evs.iter().filter(|e| e.floor_gap).count(), 1, "{t} floored={floored}: {evs:?}");
                    assert_eq!(evs.iter().filter(|e| e.name == "onDelete").count(), 1, "{t} floored={floored}");
                    for e in &evs {
                        let admitted = e
                            .pre_delete_read
                            .as_deref()
                            .is_some_and(|s| s.admits(&alice()) || s.admits(&Principal::anonymous()));
                        assert!(!admitted, "{t} floored={floored}: a bad set admitted someone: {e:?}");
                    }
                }
            }
        }
        /// odi_children_then_anchor_with_an_unreported_pending_mark: the same outcome when the pending mark at the
        /// anchor path is not in the worker's report.
        fn odi_children_then_anchor_with_an_unreported_pending_mark() {
            check_children_then_anchor(false);
        }
        /// odi_ondelete_boundary_survives_another_delete_during_the_run: another delete and re-creation of the path
        /// while the worker ran does not drop the worker's own boundary, which lands above the other one.
        fn odi_ondelete_boundary_survives_another_delete_during_the_run() {
            let set = the_set("alice");
            let reply = events_reply(serde_json::json!([["wk/dv", "onDelete", "{}", false, set.encode()]]));
            let (pe, _dir, started, go) = gated_stub_worker(&reply);
            let other = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let o = other.clone();
            invoke_with(&pe, started, go, move |bus| {
                delete_on(bus, "wk/dv");
                o.store(bus.deletion_floor("wk/dv"), std::sync::atomic::Ordering::SeqCst);
            });
            let other = other.load(std::sync::atomic::Ordering::SeqCst);
            assert!(other > 0, "control: the other delete was recorded (the intercept fired)");
            assert!(
                pe.inner.event_bus().deletion_floor("wk/dv") > other,
                "the worker's own onDelete was dropped by the Deleted verdict"
            );
        }
        /// odi_ondelete_is_not_dropped_by_the_lifecycle_total: past the reply's lifecycle budget the host's own
        /// onDelete is still published, with a set that admits no one, never dropped.
        fn odi_ondelete_is_not_dropped_by_the_lifecycle_total() {
            let fill = format!(r#"{{"p":"{}"}}"#, "f".repeat(280));
            let set = the_set("alice");
            let events = serde_json::json!([
                ["wk/ov/fill", "onChange", fill, false],
                ["wk/ov/del", "onDelete", "{}", false, set.encode()]
            ]);
            let (mut pe, _dir) = stub_worker(&events_reply(events));
            pe.set_lifecycle_limit(320);
            let (_, mut rx) = pe.inner.event_bus().subscribe("wk/ov/del", 0);
            let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            assert_eq!(replay_names(&pe, "wk/ov/fill"), vec!["onChange"], "control: the first event fit");
            let evs = live_events(&mut rx);
            assert!(evs.iter().any(|e| e.name == "onDelete"), "the onDelete was dropped: {evs:?}");
            assert!(!admits_alice(&evs), "an onDelete past the total must admit no one");
            assert!(pe.inner.event_bus().deletion_floor("wk/ov/del") > 0, "no boundary was recorded");
            assert_eq!(evs.iter().filter(|e| e.floor_gap).count(), 1, "narrowing to deny-all sends one gap: {evs:?}");
        }
        /// odi_unmarked_ondelete_on_a_non_addressable_topic_is_refused: the host's own onDelete names an object, so
        /// a topic no object can have is not forwarded even unmarked.
        fn odi_unmarked_ondelete_on_a_non_addressable_topic_is_refused() {
            let set = the_set("alice");
            let events = serde_json::json!([
                ["wk/@sys/x", "onDelete", "{}", false, set.encode()],
                ["wk/od/ctl", "onDelete", "{}", false, set.encode()]
            ]);
            let (pe, _dir) = stub_worker(&events_reply(events));
            let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            assert!(replay_names(&pe, "wk/@sys/x").is_empty(), "a non-addressable onDelete was forwarded");
            assert_eq!(replay_names(&pe, "wk/od/ctl"), vec!["onDelete"], "control: an addressable one passes");
        }
        /// odi_absent_or_oversized_read_set_admits_no_one: a 4-element capture record and a set past the event data
        /// cap are both published as deny_all.
        fn odi_absent_or_oversized_read_set_admits_no_one() {
            let huge = crate::policy::PreDeleteRead::from_atoms(vec![crate::policy::ReadAtom::Sub(
                "a".repeat(crate::events::max_event_data_bytes() + 1024),
            )]);
            assert!(huge.encode().len() > crate::events::max_event_data_bytes(), "control: the set is over the cap");
            let events = serde_json::json!([
                ["wk/od/four", "onDelete", "{}", false],
                ["wk/od/huge", "onDelete", "{}", false, huge.encode()]
            ]);
            let (pe, _dir) = stub_worker(&events_reply(events));
            let bus = pe.inner.event_bus();
            let (_, mut rx4) = bus.subscribe("wk/od/four", 0);
            let (_, mut rxh) = bus.subscribe("wk/od/huge", 0);
            let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            for (what, rx) in [("four-element", &mut rx4), ("oversized", &mut rxh)] {
                let evs = live_events(rx);
                assert!(evs.iter().any(|e| e.name == "onDelete"), "{what}: the onDelete was not published");
                assert!(!admits_alice(&evs), "{what}: the read set admitted a subscriber");
                assert!(
                    !evs.iter()
                        .any(|e| e.pre_delete_read.as_deref().is_some_and(|s| s.admits(&Principal::anonymous()))),
                    "{what}: the read set admitted anonymous"
                );
            }
        }
        /// odi_read_set_bytes_count_toward_the_lifecycle_total: the same reply holds a later onChange with a small
        /// read set and drops it with a large one.
        fn odi_read_set_bytes_count_toward_the_lifecycle_total() {
            let big = crate::policy::PreDeleteRead::from_atoms(vec![crate::policy::ReadAtom::Sub("a".repeat(2400))]);
            let small = the_set("alice");
            assert!(big.encode().len() > 2400 && big.encode().len() < 2800, "control: the set is sized for the budget");
            let change = format!(r#"{{"p":"{}"}}"#, "c".repeat(700));
            let run = |set: &crate::policy::PreDeleteRead| {
                let events = serde_json::json!([
                    ["wk/rs/d", "onDelete", "{}", false, set.encode()],
                    ["wk/rs/c", "onChange", change, false]
                ]);
                let (mut pe, _dir) = stub_worker(&events_reply(events));
                pe.set_lifecycle_limit(3000);
                let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
                replay_names(&pe, "wk/rs/c")
            };
            assert_eq!(run(&small), vec!["onChange"], "control: a small set leaves room for the onChange");
            assert!(run(&big).is_empty(), "the large read set was not counted toward the total");
        }
        /// odi_own_delete_keeps_a_later_oncreate: a topic the run deleted and re-created keeps its onCreate, since a
        /// later event is measured against the run's own boundary and not the spawn mark.
        fn odi_own_delete_keeps_a_later_oncreate() {
            let set = the_set("alice");
            let events = serde_json::json!([
                ["wk/own/t", "onDelete", "{}", false, set.encode()],
                ["wk/own/t", "onCreate", "{}", false]
            ]);
            let (pe, _dir) = stub_worker(&events_reply(events));
            let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            assert_eq!(replay_names(&pe, "wk/own/t"), vec!["onDelete", "onCreate"]);
        }
        /// odi_another_delete_after_the_own_one_still_drops_later_events: a delete past the run's own boundary is
        /// still a delete past the mark its later events are measured against.
        fn odi_another_delete_after_the_own_one_still_drops_later_events() {
            let set = the_set("alice");
            let events = serde_json::json!([
                ["wk/own/t", "onDelete", "{}", false, set.encode()],
                ["wk/own/t", "onCreate", "{}", false]
            ]);
            let kept = with_transport(events.clone(), 7, false);
            assert_eq!(kept, vec!["wk/own/t:onDelete", "wk/own/t:onCreate"], "control: nothing deleted it again");
            let dropped = with_transport(events, 7, true);
            assert_eq!(dropped, vec!["wk/own/t:onDelete"], "an event after a later delete was published");
        }
        /// odi_an_unrecorded_own_boundary_skips_the_rest_of_the_topic: a boundary the transport did not record
        /// (seq 0) leaves nothing after it on that topic, while another topic's events still go.
        fn odi_an_unrecorded_own_boundary_skips_the_rest_of_the_topic() {
            let set = the_set("alice");
            let events = serde_json::json!([
                ["wk/own/t", "onDelete", "{}", false, set.encode()],
                ["wk/own/t", "onCreate", "{}", false],
                ["wk/own/u", "onCreate", "{}", false]
            ]);
            let got = with_transport(events, 0, false);
            assert_eq!(got, vec!["wk/own/t:onDelete", "wk/own/u:onCreate"], "got {got:?}");
        }
        /// odi_recreated_topic_still_gets_a_plain_gap: a run that deletes and re-creates a withheld path tells the
        /// new object's readers, whom the old delete's read set does not name, with a gap of their own, also when the
        /// old delete sent its own gap for a set it could not read.
        fn odi_recreated_topic_still_gets_a_plain_gap() {
            for set in [the_set("alice").encode().to_string(), "{not a set".to_string()] {
                recreated_topic_gets_a_plain_gap(&set);
            }
        }
        fn recreated_topic_gets_a_plain_gap(set: &str) {
            let events =
                serde_json::json!([["wk/anc/x", "onDelete", "{}", false, set], ["wk/anc/x", "onCreate", "{}", false]]);
            let reply = serde_json::json!({
                "ok": true, "output_b64": "", "consumed_fuel": 0, "events": events, "pending_marks": ["wk/anc"]
            });
            let (mut pe, _dir) = stub_worker(&reply.to_string());
            pe.inner.set_policy_inheritance(true);
            let bus = pe.inner.event_bus();
            bus.publish("wk/anc/x", "onCreate", "{}");
            let epoch = bus.replay_mark().expect("an in-process bus has a mark").0;
            let mut attrs = crate::store::Attrs::new();
            attrs.insert(
                crate::replay_floor::ATTR.to_string(),
                format!("{}{epoch}", crate::replay_floor::PENDING_PREFIX).into(),
            );
            pe.inner.store().put_attrs(&crate::replay_floor::tombstone_key("wk/anc"), &attrs).unwrap();
            let (_, mut rx) = bus.subscribe("wk/anc/x", 0);
            let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            let evs = live_events(&mut rx);
            assert!(
                evs.iter().any(|e| e.floor_gap && e.pre_delete_read.is_none()),
                "the re-created object's withheld events produced no plain gap (the delete's gap deduped it): {evs:?}"
            );
        }
        /// odi_http_breach_still_records_the_delete_boundary: a reply whose events are not allowed (an HTTP answer
        /// the parent's record refuses) still records the host's own `onDelete`, with a set that admits no one;
        /// every other event of the reply is dropped.
        fn odi_http_breach_still_records_the_delete_boundary() {
            let set = the_set("alice");
            let events = serde_json::json!([
                ["wk/hb/gone", "onDelete", "{}", false, set.encode()],
                ["wk/hb/gone", "onCreate", "{}", false],
                ["wk/hb/other", "onChange", "{}", false],
                ["wk/hb/verb", "say", "{}", true]
            ]);
            let (pe, _dir) = stub_worker(&events_reply(events));
            let bus = pe.inner.event_bus();
            let (_, mut rx) = bus.subscribe("wk/hb/gone", 0);
            let mut run = HttpRun {
                wire: WireHttpEntry {
                    method: "POST".into(),
                    kind: "http".into(),
                    mark: None,
                    cost_account: None,
                    pin: None,
                    redirect_origins: Vec::new(),
                    target: String::new(),
                    fields: Vec::new(),
                    query: Vec::new(),
                },
                rules: Some(crate::http_verb::frame::FrameRules {
                    kind: VerbKind::Action,
                    verb_name: None,
                    grant: crate::http_verb::response::RedirectGrant::None,
                    listed_origins: Vec::new(),
                    declared_types: Vec::new(),
                    request_headers: Vec::new(),
                    request_query: Vec::new(),
                }),
                produces: None,
                refusal: None,
                target: String::new(),
                answer: None,
                sender: None,
                bare_read: false,
                operator_unchosen: false,
            };
            // The stub answers with no HTTP response, which the parent's rules refuse as a worker-integrity breach.
            let (dv, _) = pe.inner.resolve_call("any:thing").unwrap();
            let _ = pe.run_in_worker(
                "any:thing",
                &dv,
                Some(VerbKind::Action),
                &Principal::anonymous(),
                Vec::new(),
                Some(&mut run),
            );
            assert!(run.answer.is_none(), "control: the reply was refused, so its events are not allowed");
            assert_eq!(
                replay_names(&pe, "wk/hb/gone"),
                vec!["onDelete"],
                "the boundary is recorded and nothing after it"
            );
            for t in ["wk/hb/other", "wk/hb/verb"] {
                assert!(replay_names(&pe, t).is_empty(), "{t}: another event of a refused reply was forwarded");
            }
            let evs = live_events(&mut rx);
            assert_eq!(evs.iter().filter(|e| e.floor_gap).count(), 1, "one gap for the narrowed delete: {evs:?}");
            let del: Vec<_> = evs.iter().filter(|e| e.name == "onDelete").collect();
            assert_eq!(del.len(), 1, "{evs:?}");
            let got = del[0].pre_delete_read.as_deref().expect("with a set");
            assert!(!got.admits(&alice()), "a refused reply's read set admits no one: {evs:?}");
        }
        crate::tests::test_support::run_cases!(
            odi_http_breach_still_records_the_delete_boundary,
            odi_recreated_topic_still_gets_a_plain_gap,
            odi_children_then_anchor_records_both_boundaries,
            odi_a_childs_ondelete_reaches_the_global_tap,
            odi_own_ondelete_is_delivered_past_a_floor_moved_by_another_change,
            odi_own_ondelete_is_delivered_when_the_sequence_reservation_fails,
            odi_the_runs_other_events_stay_withheld_beside_its_ondelete,
            odi_only_the_hosts_ondelete_of_an_object_passes_a_floor,
            odi_a_bad_read_set_admits_no_one_with_one_gap,
            odi_ondelete_boundary_survives_another_delete_during_the_run,
            odi_ondelete_is_not_dropped_by_the_lifecycle_total,
            odi_children_then_anchor_with_an_unreported_pending_mark,
            odi_unmarked_ondelete_on_a_non_addressable_topic_is_refused,
            odi_absent_or_oversized_read_set_admits_no_one,
            odi_read_set_bytes_count_toward_the_lifecycle_total,
            odi_own_delete_keeps_a_later_oncreate,
            odi_another_delete_after_the_own_one_still_drops_later_events,
            odi_an_unrecorded_own_boundary_skips_the_rest_of_the_topic,
            odi_unreported_pending_tombstone_withholds_and_is_not_swept,
            odi_captured_ondelete_carries_read_set_roundtrip,
            odi_parent_accepts_unmarked_worker_ondelete,
            odi_parent_still_refuses_other_unmarked_events,
            odi_parent_bad_read_set_fails_closed,
            odi_worker_tombstone_reports_pending_and_parent_replaces,
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_parent_drops_worker_cases() {
        /// One reply may carry at most the invocation total: past it the rest is dropped, whichever topics
        /// the events name (so the per-topic ring cannot be what holds the line).
        fn the_parent_drops_worker_events_past_the_invocation_total() {
            let data = format!(r#"{{"p":"{}"}}"#, "t".repeat(60 * 1024));
            let events: Vec<_> = (0..80).map(|i| serde_json::json!([format!("wk/inv/{i}"), "e", data, true])).collect();
            let reply =
                serde_json::json!({ "ok": true, "output_b64": "", "consumed_fuel": 0, "events": events }).to_string();
            let (pe, _dir) = stub_worker(&reply);
            let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            let forwarded: usize = (0..80).map(|i| replay_names(&pe, &format!("wk/inv/{i}")).len()).sum();
            assert!(forwarded > 0 && forwarded < 80, "{forwarded} events forwarded");
            assert!(forwarded * 60 * 1024 <= 4 * 1024 * 1024, "{forwarded} events forwarded");
        }
        /// A reply longer than the parent will read is a failed worker, and nothing in it is recorded.
        fn a_worker_reply_past_the_stdout_limit_is_a_failed_worker_and_records_nothing() {
            let reply = serde_json::json!({
                "ok": true, "output_b64": "", "consumed_fuel": 0,
                "events": [["wk/lim", "e", format!(r#"{{"p":"{}"}}"#, "l".repeat(8 * 1024)), true]]
            })
            .to_string();
            let (mut pe, _dir) = stub_worker(&reply);
            pe.set_stdout_limit(4 * 1024);
            let err = pe
                .invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
                .expect_err("an over-long reply is a worker failure");
            assert!(matches!(&err, InvokeError::Remote { code, .. } if code == "internal"), "got {err:?}");
            assert!(replay_names(&pe, "wk/lim").is_empty(), "nothing from the over-long reply is recorded");
        }
        /// A worker that never stops writing is cut at the limit: the parent stops reading and fails the
        /// worker, instead of waiting out the deadline holding everything the worker wrote.
        fn the_parent_stops_reading_a_worker_that_never_stops_writing() {
            let pad = "x".repeat(1024);
            // A reply frame header that claims a megabyte, then padding for as long as the pipe stays open.
            let dir = tempfile::tempdir().unwrap();
            let header = dir.path().join("header.bin");
            let mut head = (1u32 + 1024 * 1024).to_be_bytes().to_vec();
            head.push(crate::frames::FrameType::Reply.byte());
            std::fs::write(&header, head).unwrap();
            let (mut pe, _dir) = stub_worker_sh(
                dir,
                &format!("cat '{}'; while :; do printf '%s' '{pad}' || exit 1; sleep 0.01; done", header.display()),
            );
            pe.set_stdout_limit(4 * 1024);
            pe.set_worker_timeout_ms(4000);
            let start = Instant::now();
            let err = pe
                .invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
                .expect_err("an endless reply is a worker failure");
            assert!(matches!(&err, InvokeError::Remote { code, .. } if code == "internal"), "got {err:?}");
            assert!(
                start.elapsed() < Duration::from_millis(3500),
                "the parent waited out the deadline: {:?}",
                start.elapsed()
            );
        }
        /// A worker is not trusted to have validated an event name: an empty, control-character or over-long name never
        /// reaches the bus, while the valid events around it still do.
        fn the_parent_drops_a_worker_event_with_an_invalid_name() {
            let events = serde_json::json!([
                ["wk/nm/empty", "", "{}", true],
                ["wk/nm/newline", "say\nhi", "{}", true],
                ["wk/nm/nul", format!("say{}", char::from(0u8)), "{}", true],
                ["wk/nm/long", "n".repeat(129), "{}", true],
                ["wk/nm/ok", "say", "{}", true],
                ["wk/nm/edge", "n".repeat(128), "{}", true]
            ]);
            let reply =
                serde_json::json!({ "ok": true, "output_b64": "", "consumed_fuel": 0, "events": events }).to_string();
            let (pe, _dir) = stub_worker(&reply);
            let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            for t in ["wk/nm/empty", "wk/nm/newline", "wk/nm/nul", "wk/nm/long"] {
                assert!(replay_names(&pe, t).is_empty(), "{t}: an event with an invalid name was forwarded");
            }
            assert_eq!(replay_names(&pe, "wk/nm/ok"), vec!["say"], "control: a valid sibling arrives");
            assert_eq!(replay_names(&pe, "wk/nm/edge"), vec!["n".repeat(128)], "control: a 128-byte name is valid");
        }
        crate::tests::test_support::run_cases!(
            the_parent_drops_a_worker_event_with_an_invalid_name,
            the_parent_drops_worker_events_past_the_invocation_total,
            a_worker_reply_past_the_stdout_limit_is_a_failed_worker_and_records_nothing,
            the_parent_stops_reading_a_worker_that_never_stops_writing,
        );
    }

    // ---- the lifecycle events of one reply are bounded by the worker ----

    /// The bytes of encoded lifecycle events one reply may carry.
    fn lifecycle_budget() -> usize {
        crate::events::total_max_bytes()
    }

    fn lifecycle(topic: &str, name: &str, data: &str, set: Option<String>) -> crate::events::CapturedEvent {
        crate::events::CapturedEvent(topic.into(), name.into(), data.into(), false, set, false)
    }

    fn bare_delete(topic: &str) -> crate::events::CapturedEvent {
        lifecycle(topic, "onDelete", "", None)
    }

    fn encoded(e: &crate::events::CapturedEvent) -> usize {
        serde_json::to_string(e).unwrap().len()
    }

    fn encoded_total(events: &[crate::events::CapturedEvent]) -> usize {
        events.iter().map(encoded).sum()
    }

    fn a_set(len: usize) -> String {
        crate::policy::PreDeleteRead::from_atoms(vec![crate::policy::ReadAtom::Sub("s".repeat(len))])
            .encode()
            .to_string()
    }

    #[test]
    fn the_stdout_limit_has_room_for_a_maximal_lifecycle_load() {
        let (memory, ring, budget) = (1024 * 1024, 64 * 1024, lifecycle_budget());
        let mut events =
            vec![crate::events::CapturedEvent("t".into(), "e".into(), "\u{1}".repeat(ring), true, None, false)];
        let one = lifecycle("big/x", "onDelete", "{}", Some(a_set(60_000)));
        let fits = (budget - encoded(&bare_delete(""))) / encoded(&one);
        events.extend(std::iter::repeat_n(one.clone(), fits));
        let rest = budget - fits * encoded(&one) - encoded(&bare_delete(""));
        events.push(bare_delete(&"p".repeat(rest)));
        assert_eq!(encoded_total(&events[1..]), budget, "control: the lifecycle load is maximal");
        let resp = WireResponse {
            ok: true,
            output_b64: Some(b64(&vec![0u8; memory])),
            status: None,
            code: None,
            detail: None,
            consumed_fuel: u64::MAX,
            fuel_audience: None,
            events,
            pending_marks: Vec::new(),
            outcome: None,
            hook_usage: Vec::new(),
            unlinkable: Vec::new(),
            ran_produces: None,
            http: None,
            superseded: false,
            unknown_outcome: false,
            property_refused: false,
            store_fault: None,
            busy_retry_after: None,
            failure: None,
        };
        let wire = serde_json::to_vec(&resp).unwrap().len();
        let limit = worker_stdout_limit(memory, ring, budget);
        assert!(wire < limit, "a worker-bounded reply of {wire} bytes against the limit of {limit}");
        // The budget counts encoded bytes already, so it is added once and not scaled for escaping.
        let empty = worker_stdout_limit(0, 0, budget);
        assert!(empty < budget + 4 * 1024 * 1024, "{empty}");
    }

    #[test]
    fn the_reply_lifecycle_bounding_cases() {
        fn events_within_the_budget_are_left_alone() {
            let events = vec![
                lifecycle("a/1", "onDelete", r#"{"event":"onDelete"}"#, Some(a_set(100))),
                lifecycle("a/2", "onCreate", r#"{"event":"onCreate"}"#, None),
                lifecycle("a/3", "onChange", r#"{"event":"onChange"}"#, None),
            ];
            let total = encoded_total(&events);
            assert_eq!(bound_lifecycle_events(events.clone(), total), events);
        }
        fn a_delete_past_the_budget_keeps_its_boundary_and_loses_data_and_read_set() {
            let data = r#"{"event":"onDelete"}"#;
            let events: Vec<_> =
                (0..3).map(|i| lifecycle(&format!("a/{i}"), "onDelete", data, Some(a_set(1000)))).collect();
            let bare: usize = (0..3).map(|i| encoded(&bare_delete(&format!("a/{i}")))).sum();
            // Room for every boundary and one full one.
            let budget = bare + encoded(&events[0]);
            let out = bound_lifecycle_events(events.clone(), budget);
            assert!(encoded_total(&out) <= budget, "{} bytes against {budget}", encoded_total(&out));
            assert_eq!(out, vec![events[0].clone(), bare_delete("a/1"), bare_delete("a/2")]);
        }
        fn a_large_read_set_is_given_up_before_a_later_boundary() {
            let events: Vec<_> =
                (0..20).map(|i| lifecycle(&format!("a/{i}"), "onDelete", "{}", Some(a_set(5000)))).collect();
            let bare: Vec<_> = (0..20).map(|i| bare_delete(&format!("a/{i}"))).collect();
            assert_eq!(bound_lifecycle_events(events, encoded_total(&bare) + 100), bare);
        }
        fn bare_boundaries_are_never_left_out() {
            let events: Vec<_> =
                (0..5).map(|i| lifecycle(&format!("a/{i}"), "onDelete", "{}", Some(a_set(10)))).collect();
            let out = bound_lifecycle_events(events, 0);
            assert_eq!(out, (0..5).map(|i| bare_delete(&format!("a/{i}"))).collect::<Vec<_>>());
        }
        fn a_create_or_change_past_the_budget_is_left_out() {
            let big = "d".repeat(500);
            for name in ["onCreate", "onChange"] {
                let small = lifecycle("a/small", "onChange", "{}", None);
                let later = lifecycle("a/later", name, &big, None);
                // The later boundary's room is held back from the event before it.
                let events = vec![small.clone(), later.clone(), bare_delete("a/gone")];
                let budget = encoded(&small) + encoded(&later) + encoded(&bare_delete("a/gone")) - 1;
                let out = bound_lifecycle_events(events, budget);
                assert_eq!(out, vec![small, bare_delete("a/gone")], "{name}");
            }
        }
        fn guest_events_are_neither_reduced_nor_counted() {
            let guest =
                |name: &str| crate::events::CapturedEvent("g".into(), name.into(), "v".repeat(4000), true, None, false);
            let host = lifecycle("a/1", "onChange", "{}", None);
            let events = vec![guest("say"), guest("onDelete"), host.clone()];
            assert_eq!(bound_lifecycle_events(events.clone(), encoded(&host)), events);
            assert_eq!(bound_lifecycle_events(events, 0), vec![guest("say"), guest("onDelete")]);
        }
        crate::tests::test_support::run_cases!(
            events_within_the_budget_are_left_alone,
            a_delete_past_the_budget_keeps_its_boundary_and_loses_data_and_read_set,
            a_large_read_set_is_given_up_before_a_later_boundary,
            bare_boundaries_are_never_left_out,
            a_create_or_change_past_the_budget_is_left_out,
            guest_events_are_neither_reduced_nor_counted,
        );
    }

    fn a_reply(output: usize, events: Vec<crate::events::CapturedEvent>) -> WireResponse {
        WireResponse {
            ok: true,
            output_b64: Some(b64(&vec![0u8; output])),
            status: None,
            code: None,
            detail: None,
            consumed_fuel: u64::MAX,
            fuel_audience: None,
            events,
            pending_marks: (0..50).map(|i| format!("marked/{i}")).collect(),
            outcome: None,
            hook_usage: Vec::new(),
            unlinkable: Vec::new(),
            ran_produces: None,
            http: None,
            superseded: false,
            unknown_outcome: false,
            property_refused: false,
            store_fault: None,
            busy_retry_after: None,
            failure: None,
        }
    }

    #[test]
    fn the_reply_fitting_cases() {
        fn a_reply_that_fits_is_not_reduced_even_past_the_lifecycle_budget() {
            let one = lifecycle("big/x", "onDelete", "{}", Some(a_set(60_000)));
            let events = vec![one; lifecycle_budget() / 60_000 + 10];
            assert!(encoded_total(&events) > lifecycle_budget(), "control: past the parent's budget");
            let mut reply = a_reply(16, events.clone());
            let whole = serde_json::to_vec(&reply).unwrap();
            assert!(fit_reply(&mut reply, whole.len()).unwrap() == whole);
            assert!(reply.events == events, "a reply at the limit keeps every read set");
        }
        fn a_reply_over_the_limit_is_reduced_just_enough_to_fit() {
            let guest = crate::events::CapturedEvent("g".into(), "say".into(), "v".repeat(4000), true, None, false);
            let mut events = vec![guest.clone(), lifecycle("a/new", "onCreate", "{}", None)];
            events.extend(
                (0..40).map(|i| lifecycle(&format!("a/{i}"), "onDelete", r#"{"event":"onDelete"}"#, Some(a_set(5000)))),
            );
            let full = events.last().map(encoded).unwrap();
            let mut reply = a_reply(3000, events.clone());
            let limit = serde_json::to_vec(&reply).unwrap().len() / 2;
            let sent = fit_reply(&mut reply, limit).unwrap();
            assert!(sent == serde_json::to_vec(&reply).unwrap(), "what is sent is the reduced reply");
            let len = sent.len();
            assert!(len <= limit, "{len} bytes against {limit}");
            assert!(len + full + 100 > limit, "no more is given up than it takes: {len} bytes against {limit}");
            assert_eq!(reply.events[0], guest);
            let boundaries = |e: &[crate::events::CapturedEvent]| -> Vec<String> {
                e.iter().filter(|e| e.1 == "onDelete").map(|e| e.0.clone()).collect()
            };
            assert_eq!(boundaries(&reply.events), boundaries(&events), "every boundary is kept");
        }
        fn a_reply_that_cannot_fit_keeps_every_boundary_and_stays_over() {
            let events: Vec<_> = (0..20)
                .map(|i| lifecycle(&format!("a/{i}"), "onDelete", "{}", Some(a_set(500))))
                .chain([lifecycle("a/new", "onCreate", "{}", None)])
                .collect();
            let bare: Vec<_> = (0..20).map(|i| bare_delete(&format!("a/{i}"))).collect();
            let floor = serde_json::to_vec(&a_reply(16, bare.clone())).unwrap().len();
            for limit in [floor - 1, 0] {
                let mut reply = a_reply(16, events.clone());
                let sent = fit_reply(&mut reply, limit).unwrap();
                assert_eq!(reply.events, bare);
                // Over the limit, so the parent refuses it.
                assert!(sent.len() > limit, "{} bytes against {limit}", sent.len());
            }
        }
        fn the_rest_of_the_reply_counts_toward_the_limit() {
            let events: Vec<_> =
                (0..10).map(|i| lifecycle(&format!("a/{i}"), "onDelete", "{}", Some(a_set(1000)))).collect();
            let mut reply = a_reply(16, events.clone());
            reply.pending_marks = (0..200).map(|i| format!("marked/{i:0>100}")).collect();
            let marks = serde_json::to_vec(&reply.pending_marks).unwrap().len();
            let excess = 3 * encoded(&events[0]);
            assert!(marks > 4 * excess, "control: a size without the marks would be under the limit");
            let limit = serde_json::to_vec(&reply).unwrap().len() - excess;
            let sent = fit_reply(&mut reply, limit).unwrap();
            assert!(sent.len() <= limit, "{} bytes against {limit}", sent.len());
            assert_eq!(reply.pending_marks.len(), 200);
        }
        crate::tests::test_support::run_cases!(
            a_reply_that_fits_is_not_reduced_even_past_the_lifecycle_budget,
            a_reply_over_the_limit_is_reduced_just_enough_to_fit,
            a_reply_that_cannot_fit_keeps_every_boundary_and_stays_over,
            the_rest_of_the_reply_counts_toward_the_limit,
        );
    }

    /// A boundary the worker reduced reaches subscribers with the usual body, to no reader, with one gap.
    #[cfg(unix)]
    #[test]
    fn the_parent_rebuilds_the_body_of_a_reduced_ondelete() {
        let reply = events_reply(serde_json::json!([["wk/red", "onDelete", "", false, null]]));
        let (pe, _dir) = stub_worker(&reply);
        let (_, mut rx) = pe.inner.event_bus().subscribe("wk/red", 0);
        let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
        let evs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(evs.iter().filter(|e| e.floor_gap).count(), 1, "{evs:?}");
        let ev = evs.iter().find(|e| e.name == "onDelete").expect("the boundary is published");
        let body: serde_json::Value = serde_json::from_str(&ev.data)
            .unwrap_or_else(|e| panic!("the onDelete body is not JSON ({e}): {:?}", ev.data));
        assert_eq!(body, serde_json::json!({ "event": "onDelete", "object": "wk/red" }));
        let set = ev.pre_delete_read.as_deref().expect("a read set");
        assert!(!set.admits(&Principal::anonymous()), "a reduced boundary admits no one");
    }

    /// A real worker deletes objects whose read policies make a large reply: every boundary arrives, and the
    /// deleted object's readers hear of it unless the reply itself could not carry their read set.
    #[cfg(unix)]
    #[test]
    fn a_worker_that_deletes_many_objects_with_large_read_policies_answers_like_in_process() {
        use crate::executors::Executor;
        type Published = (String, String, String, Option<bool>);
        /// Records every publish with whether its read set admits the one reader. Live receivers cannot: the
        /// window charges a read set many times over and would evict most of this run before the test reads it.
        struct Recorder {
            reader: Principal,
            log: Arc<std::sync::Mutex<Vec<Published>>>,
        }
        impl crate::events::EventTransport for Recorder {
            fn publish(&self, t: &str, n: &str, d: &str, p: Option<&crate::policy::PreDeleteRead>) -> u64 {
                let mut log = self.log.lock().unwrap();
                log.push((t.into(), n.into(), d.into(), p.map(|s| s.admits(&self.reader))));
                log.len() as u64
            }
            fn replay(&self, _t: &str, _a: u64, _e: usize, _b: usize) -> (Vec<crate::events::Event>, bool) {
                (Vec::new(), false)
            }
            fn replay_mark(&self) -> Option<(String, u64)> {
                Some(("const".to_string(), 0))
            }
            fn deleted_since(&self, _t: &[String], _m: u64) -> Option<Vec<String>> {
                Some(Vec::new())
            }
            fn deleted_after(&self, _t: &str, _s: u64) -> bool {
                false
            }
        }
        const N: usize = 300;
        // The lifecycle budget of the second isolated host: the deletes pass it, and the reply still fits its limit.
        const SMALL: usize = 16 * 1024 * 1024;
        // The third host's limit is low enough that the reply cannot carry every read set.
        const LOW_MEMORY_MB: usize = 4;
        const LOW_RING: usize = 256 * 1024;
        const LOW_TOTAL: usize = 4 * 1024 * 1024;
        let probe = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("examples/obj-remove-probe/target/wasm32-wasip1/release/obj_remove_probe.wasm");
        let Ok(probe) = std::fs::read(probe) else {
            crate::tests::require_artifact::missing(
                crate::tests::require_artifact::Artifact::Demo,
                "obj_remove_probe.wasm",
            );
            return;
        };
        let bin = crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary");
        // One reader whose name makes each boundary about 62 KiB, under the per-event data cap.
        let reader = "r".repeat(62_000);
        let may_read = Principal { subject: Some(reader.clone()), ..Default::default() };
        let alice = Principal { subject: Some("alice".into()), ..Default::default() };
        const {
            assert!(N * 62_000 > SMALL, "control: the deletes pass the small budget");
            assert!(N * 63_000 < crate::events::DEFAULT_EVENT_TOTAL_MAX_BYTES, "control: and not the default");
        };
        let stranger = Principal { subject: Some("mallory".into()), ..Default::default() };
        let policy = format!(r#"{{"read":["owner","sub:{reader}"],"write":["owner"],"delete":["owner"]}}"#);
        // Each delete's event is its read set, over 62,000 bytes, and a little more: the whole run is at least
        // `N * 62_000` bytes of reply.
        let low_limit = worker_stdout_limit(LOW_MEMORY_MB * 1024 * 1024, LOW_RING, LOW_TOTAL);
        assert!(N * 62_000 > low_limit + low_limit / 4, "control: the reply passes {low_limit} by a quarter");

        let dirs: [_; 4] = std::array::from_fn(|_| tempfile::tempdir().unwrap());
        let open = |d: &tempfile::TempDir| Arc::new(FsStore::open(crate::store::fs_store_root(d.path())).unwrap());
        let mut inproc = WasmtimeExecutor::new(open(&dirs[0])).unwrap();
        inproc.set_events_enabled(true);
        let isolated = |dir: &tempfile::TempDir| {
            let mut inner = WasmtimeExecutor::new(open(dir)).unwrap();
            inner.set_events_enabled(true);
            let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
            pe.set_confinement(None);
            open(dir).page_token_key(&[7u8; 32]).unwrap();
            pe.with_test_compile_child();
            pe.set_exe(bin.clone());
            pe.set_worker_timeout_ms(120_000);
            pe
        };
        let pe = isolated(&dirs[1]);
        let mut past_budget = isolated(&dirs[2]);
        past_budget.set_lifecycle_limit(SMALL);
        past_budget.set_worker_env("RESTACT_EVENT_TOTAL_MAX_BYTES", SMALL);
        past_budget.set_stdout_limit(worker_stdout_limit(
            crate::wasm_exec::max_verb_memory_bytes(),
            crate::events::ring_max_bytes(),
            SMALL,
        ));
        // The parent keeps its default budget here, so only the worker's reduction narrows anything.
        let mut past_limit = isolated(&dirs[3]);
        past_limit.set_worker_env("RESTACT_MAX_VERB_MEMORY_MB", LOW_MEMORY_MB);
        past_limit.set_worker_env("RESTACT_EVENT_RING_MAX_BYTES", LOW_RING);
        past_limit.set_worker_env("RESTACT_EVENT_TOTAL_MAX_BYTES", LOW_TOTAL);
        past_limit.set_stdout_limit(low_limit);

        let mut answers = Vec::new();
        for (backend, exec, bus, dir) in [
            ("in-process", &inproc as &dyn Executor, inproc.event_bus(), &dirs[0]),
            ("process-isolation", &pe as &dyn Executor, pe.inner.event_bus(), &dirs[1]),
            ("past the budget", &past_budget as &dyn Executor, past_budget.inner.event_bus(), &dirs[2]),
            ("past the reply limit", &past_limit as &dyn Executor, past_limit.inner.event_bus(), &dirs[3]),
        ] {
            let store = open(dir);
            let log: Arc<std::sync::Mutex<Vec<Published>>> = Arc::default();
            bus.set_transport(Arc::new(Recorder { reader: may_read.clone(), log: log.clone() }));
            let mut o = crate::tests::link_at_deploy_tests::opts(VerbKind::Action, true, true);
            o.policy = crate::policy::Policy::default_for("alice");
            o.deployed_by = Some("alice".to_string());
            o.limits.fuel = 10_000_000_000;
            o.limits.wall_clock_ms = 60_000;
            exec.deploy("big/{id}:wrun", &probe, o).unwrap_or_else(|e| panic!("{backend}: deploy: {e:?}"));

            // A run that succeeds, and one that fails after its deletes committed.
            for (batch, tail) in [("ok", ""), ("err", "fail\n")] {
                let paths: Vec<String> = (0..N).map(|i| format!("big/{batch}{i:04}")).collect();
                for p in paths.iter().chain([&format!("big/home{batch}")]) {
                    let mut attrs = crate::store::Attrs::new();
                    attrs.insert("$owner".into(), "alice".into());
                    attrs.insert("$policy".into(), policy.clone().into());
                    store.put_attrs(p, &attrs).expect("seed");
                }
                let mut rxs: Vec<_> = paths.iter().map(|p| bus.subscribe(p, 0).1).collect();
                let ops: String = paths.iter().map(|p| format!("delat {p}\n")).collect::<String>() + tail;
                let out =
                    exec.invoke(&format!("big/home{batch}:wrun"), Some(VerbKind::Action), &alice, ops.into_bytes());
                let answer = match out {
                    Ok(o) => String::from_utf8_lossy(&o).into_owned(),
                    Err(e) => {
                        let (status, code, detail) = crate::http_util::invoke_error_parts(e);
                        format!("{status} {code} {detail}")
                    }
                };
                let left = paths.iter().filter(|p| !store.get_attrs(p).expect("read").is_empty()).count();
                assert_eq!(left, 0, "{backend}/{batch}: control: every object was deleted; answer: {answer}");

                let published = std::mem::take(&mut *log.lock().unwrap());
                let deletes: std::collections::HashMap<&str, (&str, Option<bool>)> = published
                    .iter()
                    .filter(|p| p.1 == "onDelete")
                    .map(|p| (p.0.as_str(), (p.2.as_str(), p.3)))
                    .collect();
                let missing = paths.iter().filter(|p| !deletes.contains_key(p.as_str())).count();
                assert_eq!(missing, 0, "{backend}/{batch}: onDelete events lost; answer: {answer}");
                // `told` counts the gaps the deleted object's reader may see.
                let (mut admitted, mut told) = (0, 0);
                for (p, rx) in paths.iter().zip(&mut rxs) {
                    let (data, admits) = deletes[p.as_str()];
                    let body: serde_json::Value = serde_json::from_str(data).expect("a JSON body");
                    assert_eq!((&body["event"], &body["object"]), (&"onDelete".into(), &p.as_str().into()));
                    let admits = admits.expect("a read set");
                    admitted += usize::from(admits);
                    let gaps: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).filter(|e| e.floor_gap).collect();
                    assert_eq!(gaps.len(), usize::from(!admits), "{backend}/{batch}: {p}: one gap iff narrowed");
                    for gap in &gaps {
                        let gate = |who| crate::registrations::event_read_gate(exec, gap, who);
                        told += usize::from(gate(&may_read).is_ok());
                        assert!(gate(&stranger).is_err(), "{backend}/{batch}: {p}: a stranger is told");
                    }
                }
                let counts = format!("{backend}/{batch}: {admitted} admitted and {told} told of {N}");
                match backend {
                    "past the budget" => {
                        assert!(admitted > N / 2 && admitted < N, "{counts}");
                        assert_eq!(told, N - admitted, "{counts}: every former reader hears of the gap");
                    }
                    "past the reply limit" => {
                        assert!(admitted < N && admitted * 63_000 > low_limit * 3 / 4, "{counts}");
                        assert_eq!(told, 0, "{counts}: a read set the reply could not carry tells no one");
                    }
                    _ => assert_eq!(admitted, N, "{counts}"),
                }
                answers.push((batch, answer));
            }
        }
        let (inproc_answers, iso_answers) = answers.split_at(2);
        for iso in iso_answers.chunks(2) {
            assert_eq!(iso, inproc_answers, "the call answers as in process");
        }
    }

    #[test]
    fn a_refused_worker_reply_is_charged_the_fuel_limit_like_a_kill() {
        let over = Err(over_limit_err(10));
        assert!(matches!(&over, Err(InvokeError::Remote { code, .. }) if code == "internal"));
        assert_eq!(charged_fuel(&over, 0, Some(777)), 777);
        assert_eq!(charged_fuel(&Err(InvokeError::Timeout), 0, Some(777)), 777);
        assert_eq!(charged_fuel(&Err(InvokeError::Timeout), 5, Some(777)), 782, "a kill adds the forfeits it reported");
        assert_eq!(charged_fuel(&Err(InvokeError::Timeout), u64::MAX, Some(777)), u64::MAX, "and the sum saturates");
        assert_eq!(
            charged_fuel(&Err(InvokeError::Timeout), 5, None),
            5,
            "no deployed verb, no limit: only what was reported"
        );
        assert_eq!(charged_fuel(&over, 5, Some(777)), 777, "an over-limit reply is charged the limit alone");
        assert_eq!(
            charged_fuel(&Err(host_err("worker wait: x".into())), 5, Some(777)),
            5,
            "other failures keep what was measured"
        );
        assert_eq!(charged_fuel(&over, 0, None), 0, "no deployed verb, no limit to charge");
    }

    /// A `mark` frame as a worker writes it: type 6, the object's path. Written raw so the stub prints the wire's bytes.
    #[cfg(unix)]
    fn mark_wire(path: &str) -> Vec<u8> {
        let mut v = ((path.len() + 1) as u32).to_be_bytes().to_vec();
        v.push(6);
        v.extend_from_slice(path.as_bytes());
        v
    }

    /// Runs a stub worker that prints `wire` and then runs `tail`, over a store where `wk/named`, its tombstone and
    /// `wk/unnamed` hold a worker's `pending` mark and `wk/newer` a real one. Returns the call's result and whether
    /// each of the four is still pending; `wk/newer` must keep its exact mark.
    #[cfg(unix)]
    fn marks_after(wire: &[u8], tail: &str) -> (Result<Vec<u8>, InvokeError>, [bool; 3]) {
        let dir = tempfile::tempdir().unwrap();
        let bytes = dir.path().join("wire.bin");
        std::fs::write(&bytes, wire).unwrap();
        let (mut pe, _dir) = stub_worker_sh(dir, &format!("cat '{}'\n{tail}", bytes.display()));
        pe.set_worker_timeout_ms(500);
        pe.set_stdout_limit(4 * 1024);
        let epoch = pe.inner.event_bus().replay_mark().expect("an in-process bus has a mark").0;
        let put = |key: &str, mark: String| {
            let mut attrs = crate::store::Attrs::new();
            attrs.insert(crate::replay_floor::ATTR.to_string(), mark.into());
            pe.inner.store().put_attrs(key, &attrs).unwrap();
        };
        let mark = |key: &str| {
            let attrs = pe.inner.store().get_attrs(key).unwrap();
            attrs.get(crate::replay_floor::ATTR).and_then(|v| v.as_str()).expect("a mark stays").to_string()
        };
        let pending = format!("{}{epoch}", crate::replay_floor::PENDING_PREFIX);
        let tomb = crate::replay_floor::tombstone_key("wk/named");
        for key in ["wk/named", tomb.as_str(), "wk/unnamed"] {
            put(key, pending.clone());
        }
        let newer = format!("{epoch}:7");
        put("wk/newer", newer.clone());
        let r = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
        assert_eq!(mark("wk/newer"), newer, "a mark that is no longer pending is left alone");
        (r, ["wk/named", tomb.as_str(), "wk/unnamed"].map(|k| crate::replay_floor::is_pending(&mark(k))))
    }

    /// ADR-0158 D11: a worker that ends with no usable reply has its named marks replaced, however it ended.
    #[cfg(unix)]
    #[test]
    fn the_marks_a_lost_worker_named_are_replaced() {
        let reply = |body: &[u8]| crate::frames::reply_frame(body);
        let long = "x".repeat(8 * 1024);
        for (what, after, tail) in [
            ("killed at the deadline", Vec::new(), "exec sleep 30"),
            ("closed its stdout and was killed at the deadline", Vec::new(), "exec sleep 30 >&-"),
            ("died of a signal", Vec::new(), "kill -9 $$"),
            ("exited with no reply", Vec::new(), "exit 0"),
            ("an undecodable reply", reply(b"{"), "exit 0"),
            ("an undecodable reply, then killed at the deadline", reply(b"{"), "exec sleep 30"),
            ("a reply over the limit", reply(long.as_bytes()), "exit 0"),
            ("an unknown frame type", vec![0, 0, 0, 1, 99], "exec sleep 30"),
        ] {
            let mut wire = mark_wire("wk/named");
            wire.extend(mark_wire("wk/newer"));
            wire.extend(after);
            let (r, pending) = marks_after(&wire, tail);
            assert!(r.is_err(), "{what}: control: the run has no usable reply: {r:?}");
            assert_eq!(pending, [false, false, true], "{what}: named, its tombstone, and one it never named");
        }
    }

    /// An ephemeral event dropped where it takes its number, for a delete that landed after the verdicts, is counted.
    #[cfg(unix)]
    #[test]
    fn an_ephemeral_event_dropped_for_a_late_delete_is_counted() {
        use tracing_subscriber::layer::SubscriberExt as _;
        /// Answers the verdicts "not deleted" and then drops what is sent on a topic ending in `/gone`.
        struct Late;
        impl crate::events::EventTransport for Late {
            fn publish(&self, _t: &str, _n: &str, _d: &str, _p: Option<&crate::policy::PreDeleteRead>) -> u64 {
                1
            }
            fn publish_ephemeral(&self, t: &str, _n: &str, _d: &str, _m: Option<u64>) -> bool {
                !t.ends_with("/gone")
            }
            fn replay(&self, _t: &str, _a: u64, _e: usize, _b: usize) -> (Vec<crate::events::Event>, bool) {
                (Vec::new(), false)
            }
            fn replay_mark(&self) -> Option<(String, u64)> {
                Some(("const".to_string(), 0))
            }
            fn deleted_since(&self, _t: &[String], _m: u64) -> Option<Vec<String>> {
                Some(Vec::new())
            }
            fn deleted_after(&self, _t: &str, _s: u64) -> bool {
                false
            }
        }
        let logs = crate::telemetry::test_capture::CaptureLayer::new();
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()));
        tracing::callsite::rebuild_interest_cache();
        let events = serde_json::json!([
            ["wk/late/gone", "typing", "{}", true, null, true],
            ["wk/late/kept", "typing", "{}", true, null, true]
        ]);
        let (pe, _dir) = stub_worker(&events_reply(events));
        pe.inner.event_bus().set_transport(Arc::new(Late));
        let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
        let lines: Vec<String> = logs.events().into_iter().filter_map(|e| e.fields.get("message").cloned()).collect();
        let counted = "dropped 1 worker events on topics deleted while the worker ran";
        assert!(lines.iter().any(|l| l.ends_with(counted)), "{lines:?}");
    }

    /// The mark the parent dates a worker's `prop:` change with is past the ephemeral numbers, and a restart
    /// resumes at or above it.
    #[cfg(unix)]
    #[test]
    fn a_parent_dated_mark_past_ephemeral_numbers_survives_a_restart() {
        let (mut pe, _dir) = stub_worker(
            &serde_json::json!({
                "ok": true, "output_b64": "", "consumed_fuel": 0, "events": [], "pending_marks": ["wk/named"]
            })
            .to_string(),
        );
        let log = Arc::new(crate::store::MemStore::new());
        pe.inner.set_event_bus(Arc::new(crate::events::EventBus::with_store(log.clone())));
        let bus = pe.inner.event_bus();
        bus.publish("wk/named", "note", "{}");
        let _stream = bus.subscribe_ephemeral("wk/named");
        for _ in 0..1000 {
            bus.publish_ephemeral("wk/named", "typing", "{}", None);
        }
        let epoch = bus.floor_basis().expect("an in-process bus has an epoch").0;
        let mut attrs = crate::store::Attrs::new();
        let pending = format!("{}{epoch}", crate::replay_floor::PENDING_PREFIX);
        attrs.insert(crate::replay_floor::ATTR.to_string(), pending.into());
        pe.inner.store().put_attrs("wk/named", &attrs).unwrap();
        let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
        let stored = pe.inner.store().get_attrs("wk/named").unwrap();
        let mark = stored.get(crate::replay_floor::ATTR).and_then(|v| v.as_str()).expect("a mark stays");
        let mark: u64 = mark.rsplit(':').next().and_then(|n| n.parse().ok()).expect("a dated mark");
        assert!(mark > 1001, "control: the mark is past the ephemeral numbers: {mark}");
        let next = crate::events::EventBus::with_store(log);
        assert!(next.replay_mark().expect("mark").1 >= mark, "the counter resumes below the mark {mark}");
    }

    /// The overrun line names the killed worker, so an operator can match it to that worker's other lines.
    #[test]
    fn the_commit_overrun_line_names_the_worker() {
        use tracing_subscriber::layer::SubscriberExt as _;
        let logs = crate::telemetry::test_capture::CaptureLayer::new();
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()));
        tracing::callsite::rebuild_interest_cache();
        let grace = Duration::from_secs(5);
        let kill_at = crate::frames::ExchangeDeadline::with_commit_grace(Instant::now() + grace, grace, grace * 2);
        log_commit_overrun(4242, &kill_at);
        assert!(kill_at.grant_commit(Instant::now()));
        log_commit_overrun(4243, &kill_at);
        let events = logs.events();
        let lines: Vec<&String> = events.iter().filter_map(|e| e.fields.get("message")).collect();
        assert_eq!(lines.len(), 1, "no line without a grant: {lines:?}");
        assert!(lines[0].starts_with("worker-commit-overrun: "), "{lines:?}");
        assert!(lines[0].ends_with("; worker=4243"), "{lines:?}");
    }

    /// A failing store costs a lost worker's clean-up one fault, not one for each name, and a warning counts the
    /// objects left, the one that failed included.
    #[test]
    fn a_store_fault_ends_the_replacement_of_named_marks() {
        use tracing_subscriber::layer::SubscriberExt as _;
        let logs = crate::telemetry::test_capture::CaptureLayer::new();
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()));
        tracing::callsite::rebuild_interest_cache();
        let left = || -> Vec<(String, String)> {
            let line = |e: &crate::telemetry::test_capture::CapturedEvent| e.fields.get("message").cloned();
            let events = logs.events().into_iter();
            events
                .filter_map(|e| Some((e.level.clone(), line(&e)?)))
                .filter(|(_, m)| m.contains("objects left"))
                .collect()
        };
        let fault = crate::tests::fault_store_tests::FaultStore::new(Arc::new(crate::store::MemStore::new()));
        let inner = WasmtimeExecutor::new(fault.clone()).unwrap();
        let pe = ProcessExecutor::new(inner, None).unwrap();
        let named = || {
            let d = crate::frames::ExchangeDeadline::from(Instant::now());
            for p in ["wk/a", "wk/b", "wk/c"] {
                d.add_mark(p.to_string());
            }
            d
        };
        let read = |from: usize| -> Vec<String> {
            fault.get_attrs_log().split_off(from).into_iter().filter(|p| p.starts_with("wk/")).collect()
        };
        let start = fault.get_attrs_log().len();
        pe.replace_named_marks(&named());
        assert_eq!(read(start), ["wk/a", "wk/b", "wk/c"], "control: every name is tried on a healthy store");
        assert_eq!(left(), [], "control: a full replacement leaves none");
        fault.fail_get_attrs("wk/b");
        let start = fault.get_attrs_log().len();
        pe.replace_named_marks(&named());
        assert_eq!(read(start), ["wk/a", "wk/b"]);
        let left = left();
        assert_eq!(left.len(), 1, "one line gives the count: {left:?}");
        assert_eq!(left[0].0, "WARN");
        assert!(left[0].1.ends_with("objects left: 2"), "wk/b and wk/c: {}", left[0].1);
    }

    /// The names are untrusted: one that is no object path replaces nothing and does not stop the others.
    #[cfg(unix)]
    #[test]
    fn a_marked_name_that_is_no_object_path_replaces_nothing() {
        let mut wire = mark_wire(&crate::replay_floor::tombstone_key("wk/unnamed"));
        wire.extend(mark_wire("../wk/unnamed"));
        wire.extend(mark_wire("wk/named"));
        let (r, pending) = marks_after(&wire, "kill -9 $$");
        assert!(r.is_err(), "control: the worker is lost: {r:?}");
        assert_eq!(pending, [false, false, true]);
    }

    /// A forfeit frame as a worker writes it: type 5, one big-endian u64 (the fuel a trapped frame left unmeasured).
    /// Written raw so the stub prints the bytes the wire carries, whatever the encoder is called.
    #[cfg(unix)]
    fn forfeit_wire(fuel: u64) -> Vec<u8> {
        let mut v = 9u32.to_be_bytes().to_vec();
        v.push(5);
        v.extend_from_slice(&fuel.to_be_bytes());
        v
    }

    /// One call of a stub worker that prints `wire` and then runs `tail`, under a 500 ms worker timeout and a
    /// 10M root limit. Returns the call's result and the fuel its principal's ledger was charged.
    #[cfg(unix)]
    fn stub_call_charge(wire: &[u8], tail: &str) -> (Result<Vec<u8>, InvokeError>, u64) {
        use crate::http_verb::webhook::account::CostAccount;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bytes = dir.path().join("wire.bin");
        std::fs::write(&bytes, wire).unwrap();
        let script = dir.path().join("stub-worker.sh");
        std::fs::write(&script, format!("#!/bin/sh\ncat '{}'\n{tail}\n", bytes.display())).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
        let mut inner = WasmtimeExecutor::new(store).unwrap();
        // A cap no call reaches turns the ledger on, so the tally is kept.
        inner.set_quotas(Some(u64::MAX / 2), None);
        let quotas = inner.ctx().quotas().clone();
        let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
        pe.set_confinement(None);
        pe.set_exe(script);
        pe.set_worker_timeout_ms(500);
        let mut o = opts();
        o.grant_compose = false;
        o.grant_data = false;
        o.grant_event = false;
        o.grant_llm = false;
        o.limits = Limits { fuel: KILL_LIMIT, ..Limits::default() };
        pe.deploy("charge:kill", &const_globals_component(0), o).expect("deploy");
        let r = pe.invoke("charge:kill", Some(VerbKind::Action), &tenant("killed"), Vec::new());
        (r, quotas.account_usage(&CostAccount::principal("killed")).0)
    }

    #[cfg(unix)]
    const KILL_LIMIT: u64 = 10_000_000;

    #[cfg(unix)]
    #[test]
    fn an_over_limit_worker_cases() {
        /// The metering guard for the error-code table: a worker whose reply is over the
        /// stdout limit is charged the root verb's whole fuel limit, whatever code the refusal carries.
        /// This goes through `invoke` and the tenant's ledger, so it pins the charge and not the name
        /// of the code the over-limit refusal happens to use.
        fn an_over_limit_worker_reply_debits_the_verbs_whole_fuel_limit_on_the_ledger() {
            let pad = "x".repeat(8 * 1024);
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("stub-worker.sh");
            let (flood_file, quiet_file) = (dir.path().join("flood.bin"), dir.path().join("quiet.bin"));
            write_framed(&flood_file, pad.as_bytes());
            write_framed(&quiet_file, br#"{"ok":true,"output_b64":"","consumed_fuel":0}"#);
            let flood = format!("#!/bin/sh\ncat '{}'\n", flood_file.display());
            let quiet = format!("#!/bin/sh\ncat '{}'\n", quiet_file.display());
            let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
            let mut inner = WasmtimeExecutor::new(store).unwrap();
            inner.set_quotas(Some(500), None); // far below the verb's fuel limit
            let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
            pe.set_confinement(None);
            pe.set_exe(script.clone());
            pe.set_stdout_limit(4 * 1024);
            let write_script = |body: &str| {
                use std::os::unix::fs::PermissionsExt;
                std::fs::write(&script, body).unwrap();
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            };

            let mut o = opts();
            o.grant_compose = false;
            o.grant_data = false;
            o.grant_event = false;
            o.grant_llm = false;
            o.limits = Limits { fuel: 10_000_000, ..Limits::default() };
            pe.deploy("charge:flood", &const_globals_component(0), o).expect("deploy");
            let who = tenant("flooder");

            // Control: a worker that answers within the limit and reports no fuel is charged nothing.
            write_script(&quiet);
            let _ = pe.invoke("charge:flood", Some(VerbKind::Action), &who, Vec::new());
            assert!(
                pe.quota_exceeded("flooder").is_none(),
                "control: a reply within the limit is charged what it measured"
            );

            // A reply the parent refuses to read in full is a failure, and it is charged the whole limit.
            write_script(&flood);
            let err = pe
                .invoke("charge:flood", Some(VerbKind::Action), &who, Vec::new())
                .expect_err("an over-long reply is a worker failure");
            assert!(matches!(err, InvokeError::Remote { status: 500, .. }), "got {err:?}");
            assert!(
                pe.quota_exceeded("flooder").is_some(),
                "an over-limit worker reply must debit the verb's whole fuel limit, or flooding is free"
            );
        }
        /// A killed worker is charged the root limit plus the forfeits it sent before the kill.
        fn a_killed_workers_call_is_charged_its_limit_plus_the_forfeits_it_reported() {
            let mut wire = forfeit_wire(1_000_000);
            wire.extend(forfeit_wire(2_500_000));
            let (r, charged) = stub_call_charge(&wire, "exec sleep 30");
            assert!(matches!(r, Err(InvokeError::Timeout)), "the worker is killed at its timeout: {r:?}");
            assert_eq!(charged, KILL_LIMIT + 3_500_000, "limit plus the two forfeits the worker reported");
        }
        /// The control and the floor: a kill with no forfeit, or one that reports zero, is charged the limit exactly,
        /// so a worker cannot lower its bill and a kill is not charged a flat extra.
        fn a_killed_worker_that_reported_no_forfeit_is_charged_exactly_its_limit() {
            for (what, wire) in [("no frame", Vec::new()), ("a zero forfeit", forfeit_wire(0))] {
                let (r, charged) = stub_call_charge(&wire, "exec sleep 30");
                assert!(matches!(r, Err(InvokeError::Timeout)), "{what}: killed at the timeout: {r:?}");
                assert_eq!(charged, KILL_LIMIT, "{what}");
            }
        }
        crate::tests::test_support::run_cases!(
            an_over_limit_worker_reply_debits_the_verbs_whole_fuel_limit_on_the_ledger,
            a_killed_workers_call_is_charged_its_limit_plus_the_forfeits_it_reported,
            a_killed_worker_that_reported_no_forfeit_is_charged_exactly_its_limit,
        );
    }

    #[cfg(unix)]
    #[test]
    fn forfeits_a_killed_worker_cases() {
        /// The worker's figures are untrusted: forfeits add with saturation, so no pair of them wraps the charge
        /// back down to a small number.
        fn forfeits_a_killed_worker_reported_saturate_instead_of_wrapping() {
            let mut wire = forfeit_wire(u64::MAX);
            wire.extend(forfeit_wire(u64::MAX - 3));
            wire.extend(forfeit_wire(7));
            let (r, charged) = stub_call_charge(&wire, "exec sleep 30");
            assert!(matches!(r, Err(InvokeError::Timeout)), "killed at the timeout: {r:?}");
            assert_eq!(charged, u64::MAX, "the sum saturates at the top");
        }
        /// A worker that reports a forfeit and then answers is charged the figure its reply measured. That figure
        /// already carries the frame's forfeit (run_tree folds it in), so adding the frame again would charge it twice.
        fn a_forfeit_before_a_normal_reply_is_not_charged_twice() {
            let reply = |fuel: u64| {
                crate::frames::reply_frame(
                    format!(r#"{{"ok":true,"output_b64":"","consumed_fuel":{fuel}}}"#).as_bytes(),
                )
            };
            let mut with = forfeit_wire(4_000_000);
            with.extend(reply(9_000_000));
            let (r, charged) = stub_call_charge(&with, "");
            assert!(r.is_ok(), "the reply is the answer: {r:?}");
            assert_eq!(charged, 9_000_000, "the reply's measure, not the measure plus the forfeit");
            let (r, control) = stub_call_charge(&reply(9_000_000), "");
            assert!(r.is_ok(), "{r:?}");
            assert_eq!(control, 9_000_000, "control: the same reply with no forfeit frame");
        }
        crate::tests::test_support::run_cases!(
            forfeits_a_killed_worker_reported_saturate_instead_of_wrapping,
            a_forfeit_before_a_normal_reply_is_not_charged_twice,
        );
    }

    #[test]
    fn an_error_detail_cases() {
        fn an_error_detail_is_cut_to_a_fixed_size_on_a_character_boundary() {
            let cut = truncate_to("é".repeat(5000), WORKER_DETAIL_MAX_BYTES);
            assert!(cut.len() <= WORKER_DETAIL_MAX_BYTES && cut.len() > WORKER_DETAIL_MAX_BYTES - 2);
            assert_eq!(truncate_to("short".into(), 4096), "short");
        }
        /// The code and detail are inside the stdout limit: a worker's largest legitimate error reply fits.
        fn the_stdout_limit_covers_a_maximal_error_reply() {
            let resp = WireResponse {
                ok: false,
                output_b64: None,
                status: Some(500),
                code: Some("\u{1}".repeat(WORKER_CODE_MAX_BYTES)),
                detail: Some("\u{1}".repeat(WORKER_DETAIL_MAX_BYTES)),
                consumed_fuel: u64::MAX,
                fuel_audience: None,
                events: Vec::new(),
                pending_marks: Vec::new(),
                outcome: None,
                hook_usage: Vec::new(),
                unlinkable: Vec::new(),
                ran_produces: None,
                http: None,
                superseded: false,
                unknown_outcome: false,
                property_refused: false,
                store_fault: None,
                busy_retry_after: None,
                failure: Some(WireFailure {
                    kind: "script-error".into(),
                    message: "\u{1}".repeat(WORKER_DETAIL_MAX_BYTES),
                    position: Some((u32::MAX, Some(u32::MAX))),
                    frames: vec![(Some("\u{1}".repeat(128)), u32::MAX, Some(u32::MAX)); 32],
                    route: "r".repeat(1024),
                    code_sha: "0".repeat(64),
                    lent: true,
                    owner: "\u{1}".repeat(4096),
                    log_text: "\u{1}".repeat(WORKER_DETAIL_MAX_BYTES),
                }),
            };
            let wire = serde_json::to_vec(&resp).unwrap().len();
            assert!(wire < worker_stdout_limit(0, 0, 0), "{wire} bytes of reply against the limit");
        }
        /// The fixed allowance must not be what lets a maximal failed frame fit: it pays for punctuation only.
        fn the_stdout_limit_has_room_for_a_maximal_failed_frame() {
            use crate::failure::{CODE_SHA_MAX_BYTES, FRAMES_MAX, NAME_MAX_BYTES, ROUTE_MAX_BYTES, TEXT_MAX_BYTES};
            let worst = |n: usize| "\x01".repeat(n);
            let failure = WireFailure {
                kind: "script-error".into(),
                message: worst(TEXT_MAX_BYTES),
                position: Some((u32::MAX, Some(u32::MAX))),
                frames: vec![(Some(worst(NAME_MAX_BYTES)), u32::MAX, Some(u32::MAX)); FRAMES_MAX],
                route: worst(ROUTE_MAX_BYTES),
                code_sha: worst(CODE_SHA_MAX_BYTES),
                lent: true,
                owner: worst(crate::failure::OWNER_MAX_BYTES),
                log_text: worst(TEXT_MAX_BYTES),
            };
            // Charge the largest compute evidence too, so neither part borrows the other's allowance.
            let definitions = (0..256).map(|i| (format!("{i:03}{}", worst(189)), worst(64))).collect();
            let audience = crate::request::FuelAudience::Delegated(definitions);
            let reply = serde_json::json!({
                "code": worst(WORKER_CODE_MAX_BYTES), "detail": worst(WORKER_DETAIL_MAX_BYTES), "failure": failure, "fuel_audience": audience,
            });
            let wire = serde_json::to_vec(&reply).unwrap().len();
            let (allowance, punctuation) = (1024 * 1024, 16 * 1024);
            assert!(wire + allowance <= worker_stdout_limit(0, 0, 0) + punctuation, "{wire} bytes of reply");
        }
        fn the_stdout_limit_covers_the_output_the_events_and_an_envelope() {
            let l = worker_stdout_limit(1024 * 1024, 4 * 1024 * 1024, 0);
            assert!(l > 1024 * 1024 * 4 / 3 + 4 * 1024 * 1024, "{l}");
            assert!(l < 1024 * 1024 * 1024, "{l}");
        }
        crate::tests::test_support::run_cases!(
            an_error_detail_is_cut_to_a_fixed_size_on_a_character_boundary,
            the_stdout_limit_covers_a_maximal_error_reply,
            the_stdout_limit_has_room_for_a_maximal_failed_frame,
            the_stdout_limit_covers_the_output_the_events_and_an_envelope,
        );
    }

    /// The registrants a worker may charge come from the STORE: a hook a peer node stored, absent
    /// from this node's registry, is listed in the spawn-time allowance, and the usage the worker
    /// reports for it is debited.
    #[test]
    #[cfg(unix)]
    fn the_spawn_allowance_lists_a_peers_stored_hook_and_its_usage_is_charged() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let reply = r#"{"ok":true,"output_b64":"","consumed_fuel":0,"hook_usage":[["peer",1000]]}"#;
        let script = dir.path().join("stub-worker.sh");
        let reply_file = dir.path().join("reply.bin");
        write_framed(&reply_file, reply.as_bytes());
        std::fs::write(&script, format!("#!/bin/sh\ncat '{}'\n", reply_file.display())).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
        let mut inner = WasmtimeExecutor::new(store.clone()).unwrap();
        inner.set_quotas(Some(500), None);
        crate::tests::test_support::register_stub_route(&inner, "any:thing");
        let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
        pe.set_confinement(None);
        pe.set_exe(script);

        // The peer's record goes straight into the store, behind this node's registry.
        let rec = serde_json::from_value(serde_json::json!({
            "route": "x/{id}:onChange", "kind": "action", "sha256": "deadbeef", "owner": "peer",
            "fuel": 1, "memory_bytes": 1, "wall_clock_ms": 1
        }))
        .unwrap();
        store.put_deployment(&rec).unwrap();

        let allowances = pe.inner.hook_allowances().expect("a cap is set");
        assert!(
            allowances.iter().any(|a| a.owner == "peer"),
            "the peer's stored hook registrant is allowed: {allowances:?}"
        );
        assert!(pe.quota_exceeded("peer").is_none(), "control: the peer starts within quota");
        let _ = pe.invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
        assert!(pe.quota_exceeded("peer").is_some(), "the hook compute the worker reported for the peer is debited");
    }

    // ---- wasmtime pre-bump pins (N2-N4): the sandbox invariants a bump must not move -------

    /// Reusable tail of a verb component: the world's `invocation-error` type and the `invoke`
    /// export, lifted from core instance `$i` with `memory`/`realloc` taken from `$mem_inst`.
    fn lift_invoke(mem_inst: &str) -> String {
        format!(
            r#"(type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory {mem_inst} "memory"))
      (realloc (core func {mem_inst} "realloc"))))"#
        )
    }

    /// Both executor backends over one fresh data dir each, with `bytes` deployed at `route`
    /// (generous wall clock: these are not timing tests). The process backend is NOT skippable
    /// here: a missing worker binary is a failure, because a skipped worker leg would pass
    /// vacuously.
    type PinBackends = (WasmtimeExecutor, tempfile::TempDir, ProcessExecutor, tempfile::TempDir);

    fn pin_backends(route: &str, bytes: &[u8]) -> PinBackends {
        let mut o = opts();
        o.limits = Limits { wall_clock_ms: 30_000, ..Limits::default() };
        o.grant_compose = false;
        o.grant_data = false;
        o.grant_event = false;
        o.grant_llm = false;
        let in_dir = tempfile::tempdir().unwrap();
        // One pooled slot in total: every later instantiation lands on the slot the previous
        // invocation released, so the in-process N3 leg cannot pass without reusing a slot.
        let inproc = WasmtimeExecutor::new_single_slot_pool(Arc::new(FsStore::open(in_dir.path()).unwrap())).unwrap();
        inproc.deploy(route, bytes, o.clone()).expect("deploy in-process");
        let (pe, pe_dir) = process_executor_with_host()
            .expect("the restactd worker binary must build: a skipped worker leg is a vacuous pass");
        pe.deploy(route, bytes, o).expect("deploy under process isolation");
        (inproc, in_dir, pe, pe_dir)
    }

    fn tenant(name: &str) -> Principal {
        Principal { subject: Some(name.to_string()), ..Default::default() }
    }

    /// N2 (wasmtime 50 drops `cap-primitives`; the filesystem sandbox becomes wasmtime's own
    /// code): a verb that calls `wasi:filesystem/preopens.get-directories` is handed an EMPTY
    /// list. The verb replies with the list length as one ASCII digit, so a preopen shows up
    /// as "1" and a trap or link failure as an error, never as a vacuous pass.
    const PREOPENS_PROBE: &str = r#"(component
  (import "wasi:filesystem/types@0.2.6" (instance $types
    (export "descriptor" (type (sub resource)))))
  (alias export $types "descriptor" (type $desc))
  (import "wasi:filesystem/preopens@0.2.6" (instance $pre
    (alias outer 1 $desc (type $d))
    (export "get-directories" (func (result (list (tuple (own $d) string)))))))
  (core module $libc
    (memory (export "memory") 2)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 16384))
  (core instance $libc (instantiate $libc))
  (core func $gd (canon lower (func $pre "get-directories")
    (memory (core memory $libc "memory")) (realloc (core func $libc "realloc"))))
  (core module $m
    (import "libc" "memory" (memory 2))
    (import "host" "get-directories" (func $gd (param i32)))
    (func (export "invoke") (param i32 i32) (result i32)
      (call $gd (i32.const 2048))
      (i32.store (i32.const 4096) (i32.const 0))
      (i32.store (i32.const 4100) (i32.const 4200))
      (i32.store (i32.const 4104) (i32.const 1))
      (i32.store8 (i32.const 4200) (i32.add (i32.const 48) (i32.load (i32.const 2052))))
      (i32.const 4096)))
  (core instance $host (export "get-directories" (func $gd)))
  (core instance $i (instantiate $m (with "libc" (instance $libc)) (with "host" (instance $host))))
  LIFT)"#;

    /// N3 (wasmtime 50 fixes a pooling-allocator reset bug that could leak a previous
    /// instance's bytes through a swapped-out dirty page): linear memory handed to a new
    /// invocation is all zero, whatever the previous tenant wrote into the slot.
    ///
    /// Core ops, all on the first input byte (little-endian u32 fields):
    ///   'P' off(4) val(1) len(4) grow(4)  grow, `memory.fill(off, val, len)`, reply the byte at `off`
    ///   'K' off(4) grow(4)                grow, reply the byte at `off`
    /// `grow` pages are added first so the canary also lands in grown memory, above the 3
    /// initial pages and the data segment at 8192.
    const POKE_PEEK: &str = r#"(component
  (core module $m
    (memory (export "memory") 3)
    (data (i32.const 8192) "segment")
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 1024)
    (func (export "invoke") (param $p i32) (param $l i32) (result i32)
      (local $op i32)
      (local.set $op (i32.load8_u (local.get $p)))
      (i32.store (i32.const 4096) (i32.const 0))
      (i32.store (i32.const 4100) (i32.const 4200))
      (i32.store (i32.const 4104) (i32.const 1))
      (if (i32.eq (local.get $op) (i32.const 80))
        (then
          (drop (memory.grow (i32.load offset=10 (local.get $p))))
          (memory.fill (i32.load offset=1 (local.get $p))
                       (i32.load8_u offset=5 (local.get $p))
                       (i32.load offset=6 (local.get $p)))
          (i32.store8 (i32.const 4200) (i32.load8_u (i32.load offset=1 (local.get $p))))))
      (if (i32.eq (local.get $op) (i32.const 75))
        (then
          (drop (memory.grow (i32.load offset=5 (local.get $p))))
          (i32.store8 (i32.const 4200) (i32.load8_u (i32.load offset=1 (local.get $p))))))
      (i32.const 4096)))
  (core instance $i (instantiate $m))
  LIFT)"#;

    fn poke(off: u32, val: u8, len: u32, grow: u32) -> Vec<u8> {
        let mut v = vec![b'P'];
        v.extend(off.to_le_bytes());
        v.push(val);
        v.extend(len.to_le_bytes());
        v.extend(grow.to_le_bytes());
        v
    }

    fn peek(off: u32, grow: u32) -> Vec<u8> {
        let mut v = vec![b'K'];
        v.extend(off.to_le_bytes());
        v.extend(grow.to_le_bytes());
        v
    }

    /// Drive A (tenant 1) then B (tenant 2) `rounds` times through `invoke`. Every A run must
    /// read its own canary back (so the write demonstrably landed); every B run, a brand new
    /// instance on whatever slot A just released, must read zero at every canary offset.
    type InvokeFn<'a> = dyn Fn(&Principal, Vec<u8>) -> Result<Vec<u8>, crate::InvokeError> + 'a;

    fn assert_no_slot_residue(backend: &str, rounds: usize, invoke: &InvokeFn<'_>) {
        let (a, b) = (tenant("n3-tenant-1"), tenant("n3-tenant-2"));
        // (offset, grown pages needed). The initial offsets all lie inside A's fill [70_000, 160_000); the grown ones inside its grown-memory fill.
        let in_initial: [u32; 3] = [70_000, 105_000, 150_000];
        let in_grown: [u32; 2] = [3 * 65_536 + 64, 3 * 65_536 + 4_000];
        for round in 0..rounds {
            let canary = 0xA0 + (round as u8 % 16);
            let r = invoke(&a, poke(70_000, canary, 90_000, 0)).expect("A: poke initial memory");
            assert_eq!(r, vec![canary], "{backend} round {round}: A's canary must land");
            let r = invoke(&a, poke(3 * 65_536 + 64, canary, 4_096, 2)).expect("A: poke grown memory");
            assert_eq!(r, vec![canary], "{backend} round {round}: A's grown-memory canary must land");
            // A control the runtime would fail loudly if it broke: the data segment is present.
            let r = invoke(&b, peek(8192, 0)).expect("B: peek data segment");
            assert_eq!(r, vec![b's'], "{backend} round {round}: control, B sees its own data segment");
            for off in in_initial {
                let r = invoke(&b, peek(off, 0)).expect("B: peek initial memory");
                assert_eq!(r, vec![0], "{backend} round {round}: B read tenant 1's residue at {off}");
            }
            for off in in_grown {
                let r = invoke(&b, peek(off, 2)).expect("B: peek grown memory");
                assert_eq!(r, vec![0], "{backend} round {round}: B read tenant 1's residue at {off} (grown)");
            }
        }
    }

    /// N4: instantiating a module charges fuel for each operator of its extended-const global
    /// initializers, even with no start function. The probe is the fuel DIFFERENCE between two
    /// otherwise identical verbs, one with `N4_GLOBALS` such globals and one with none, so the
    /// (equal) cost of `invoke` itself cancels.
    const N4_GLOBALS: usize = 300;
    /// Operators in the initializer expression below.
    const N4_OPS: u64 = 5;
    fn const_globals_component(globals: usize) -> Vec<u8> {
        let g = r#"(global i32 (i32.add (i32.mul (i32.const 3) (i32.const 4)) (i32.const 5)))"#;
        let src = format!(
            r#"(component
  (core module $m
    (memory (export "memory") 1)
    {}
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 1024)
    (func (export "invoke") (param i32 i32) (result i32) i32.const 0))
  (core instance $i (instantiate $m))
  {})"#,
            g.repeat(globals),
            lift_invoke("$i")
        );
        wat::parse_str(src).expect("const-globals component is valid WAT")
    }

    #[test]
    fn n2_a_verb_sees_cases() {
        fn n2_a_verb_sees_no_preopened_directories_in_process_and_in_a_worker() {
            let bytes = wat::parse_str(PREOPENS_PROBE.replace("LIFT", &lift_invoke("$libc")))
                .expect("preopens probe is valid WAT");
            let (inproc, _d1, pe, _d2) = pin_backends("pin:preopens", &bytes);
            let who = tenant("n2-tenant");

            let out = inproc
                .invoke("pin:preopens", Some(VerbKind::Action), &who, Vec::new())
                .expect("in-process invoke must link and run the preopens call");
            assert_eq!(out, b"0", "in-process: get-directories must return an empty list");

            let out = pe
                .invoke("pin:preopens", Some(VerbKind::Action), &who, Vec::new())
                .expect("worker invoke must link and run the preopens call");
            assert_eq!(out, b"0", "under process isolation: get-directories must return an empty list");
        }
        fn n3_a_pooled_slot_is_zeroed_between_tenants_in_process_and_in_a_worker() {
            // In-process leg: the engine's pooling allocator holds exactly ONE component instance
            // and ONE linear memory (`new_single_slot_pool`), so every instantiation, tenant B's
            // included, runs on the slot tenant A just released; after the run that memory sits
            // warm in the pool, which is asserted. Process leg: each invocation is its own worker
            // process with no pool, so it proves cross-process zeroing (B reads zero), not
            // slot reuse.
            let bytes = wat::parse_str(POKE_PEEK.replace("LIFT", &lift_invoke("$i"))).expect("poke/peek is valid WAT");
            let (inproc, _d1, pe, _d2) = pin_backends("pin:pokepeek", &bytes);

            assert_no_slot_residue("in-process", 12, &|who, input| {
                inproc.invoke("pin:pokepeek", Some(VerbKind::Action), who, input)
            });
            assert_eq!(inproc.unused_warm_memories(), 1, "the one pooled memory slot was used and released warm");
            assert_no_slot_residue("process", 2, &|who, input| {
                pe.invoke("pin:pokepeek", Some(VerbKind::Action), who, input)
            });
        }
        fn n4_instantiation_of_extended_const_globals_is_metered() {
            let mut o = opts();
            o.grant_compose = false;
            o.grant_data = false;
            o.grant_event = false;
            o.grant_llm = false;
            let dir = tempfile::tempdir().unwrap();
            let exec = WasmtimeExecutor::new(Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap()))
                .unwrap();
            exec.deploy("pin:noglobals", &const_globals_component(0), o.clone()).expect("deploy light");
            exec.deploy("pin:manyglobals", &const_globals_component(N4_GLOBALS), o).expect("deploy heavy");
            let who = tenant("n4");
            let fuel = |route: &str| {
                let (r, f, _) = exec.invoke_metered(route, Some(VerbKind::Action), &who, Vec::new());
                r.expect("invoke");
                f
            };
            let (light, heavy) = (fuel("pin:noglobals"), fuel("pin:manyglobals"));
            eprintln!("N4 fuel light={light} heavy={heavy}");
            assert!(light > 0, "control: an invocation always costs something");
            // Each global's initializer costs one fuel per operator: the globals' share is 1501
            // (heavy - light) and the heavy total is 1505, which clears N4_GLOBALS * N4_OPS = 1500.
            let globals = u64::try_from(N4_GLOBALS).unwrap();
            assert!(
                heavy.saturating_sub(light) >= globals * N4_OPS,
                "{N4_GLOBALS} multi-op const-expr globals must cost instantiation fuel: light={light} heavy={heavy}"
            );
        }
        fn the_worker_command_removes_every_compile_variable() {
            // A worker compiles nothing and holds no cache (ADR-0180), so the environment carries none. It starts from
            // a cleared environment, so none of them is set on the command, whatever the test's own environment holds.
            let tmp = tempfile::tempdir().unwrap();
            let store = Arc::new(FsStore::open(crate::store::fs_store_root(tmp.path())).unwrap());
            let inner = WasmtimeExecutor::new_with_compile_cache(store, None).unwrap();
            let mut pe = ProcessExecutor::new(inner, Some(tmp.path().to_string_lossy().into_owned())).unwrap();
            pe.set_confinement(None);
            let cmd = pe.worker_command();
            let envs: Vec<_> = cmd.get_envs().collect();
            for name in [
                "RESTACT_COMPILE_MAX_MEMORY_MB",
                "RESTACT_COMPILE_CPU_SECONDS",
                "RESTACT_COMPILE_CONCURRENCY",
                "RESTACT_COMPILE_ALLOW_UNENFORCED",
                "RESTACT_COMPILE_CACHE_DIR",
                "RESTACT_COMPILE_CACHE_KEY_FILE",
                "RESTACT_COMPILE_CACHE_MAX_BYTES",
            ] {
                assert!(
                    !envs.iter().any(|(k, v)| *k == name && v.is_some()),
                    "{name} reaches the worker's environment"
                );
            }
            for (k, v) in &envs {
                if k.to_string_lossy().starts_with("RESTACT_COMPILE_") {
                    assert!(v.is_none(), "{k:?} reaches the worker with a value");
                }
            }
        }
        crate::tests::test_support::run_cases!(
            n2_a_verb_sees_no_preopened_directories_in_process_and_in_a_worker,
            n3_a_pooled_slot_is_zeroed_between_tenants_in_process_and_in_a_worker,
            n4_instantiation_of_extended_const_globals_is_metered,
            the_worker_command_removes_every_compile_variable,
        );
    }

    // ---- the worker's environment is an allowlist ------------------------------------
    //
    // Observed by running the real command builder against `/usr/bin/env`, which prints the
    // environment the child actually received (`Command::get_envs` cannot show inheritance). The
    // parent's variables come in through `worker_command_from`, so no test mutates the process
    // environment.

    /// The environment `worker_command_from` hands a child, as `NAME -> value`. The parent's variables are
    /// the test process's own (minus what the lib tests scrub) plus `extra`.
    fn env_seen_by_worker(
        postgres_parent: bool,
        extra: &[(&str, &str)],
    ) -> Option<(std::collections::BTreeMap<String, String>, String)> {
        let env_bin = std::path::PathBuf::from("/usr/bin/env");
        if !env_bin.exists() {
            eprintln!("skipped: /usr/bin/env is absent");
            return None;
        }
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(FsStore::open(tmp.path()).unwrap());
        let inner = WasmtimeExecutor::new(store).unwrap();
        let data_dir = tmp.path().to_string_lossy().into_owned();
        // `data_dir: None` is how the parent says "I run the PostgreSQL backend".
        let mut pe = ProcessExecutor::new(inner, (!postgres_parent).then(|| data_dir.clone())).unwrap();
        pe.set_exe(env_bin);
        let vars =
            std::env::vars_os().filter(|(k, _)| inheritable(k)).chain(extra.iter().map(|(k, v)| (k.into(), v.into())));
        let out = pe.worker_command_from(vars).stdin(Stdio::null()).output().expect("run env as the worker");
        assert!(out.status.success(), "env ran");
        let seen = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
            .collect();
        Some((seen, data_dir))
    }

    const SECRET_CANARIES: &[(&str, &str)] = &[
        ("AWS_SECRET_ACCESS_KEY", "canary-aws"),
        ("AWS_SESSION_TOKEN", "canary-aws-session"),
        ("FOO_TOKEN", "canary-foo"),
        ("OIDC_CLIENT_SECRET", "canary-oidc"),
        ("GITHUB_TOKEN", "canary-gh"),
        ("KUBECONFIG", "/canary/kubeconfig"),
        ("SSL_CERT_FILE", "/canary/ca.pem"),
        ("SSL_CERT_DIR", "/canary/certs"),
        ("SSH_AUTH_SOCK", "/canary/agent.sock"),
        ("RESTACT_JWT_SECRET", "canary-jwt"),
        ("RESTACT_OIDC_AUDIENCE", "canary-aud"),
        ("RESTACT_SECRETS_URL", "file:/canary/secrets.json"),
        ("RESTACT_SECRETS_TOKEN_FILE", "/canary/secrets-token"),
        ("RESTACT_EGRESS_ALLOW", "canary.example:443"),
        ("RESTACT_EGRESS_CONNECTOR_PREFIX", "ws/{ws}/connectors"),
    ];

    #[test]
    fn the_worker_environment_is_cleared_of_every_unlisted_variable() {
        let Some((seen, _)) = env_seen_by_worker(false, SECRET_CANARIES) else { return };
        assert_eq!(
            seen.get("RESTACT_WORKER").map(String::as_str),
            Some("1"),
            "control: this is the worker command: {:?}",
            seen.keys().collect::<Vec<_>>()
        );
        for (k, v) in SECRET_CANARIES {
            assert!(
                !seen.contains_key(*k),
                "{k}={v} reached the worker: the environment must be rebuilt from an allowlist: {:?}",
                seen.keys().collect::<Vec<_>>()
            );
        }
        // `env_clear` itself: variables every test process already holds must not come through.
        let ambient: Vec<_> = ["HOME", "PATH", "USER"].into_iter().filter(|k| std::env::var_os(k).is_some()).collect();
        assert!(!ambient.is_empty(), "control: the test process holds none of HOME, PATH, USER");
        for k in ambient {
            assert!(!seen.contains_key(k), "{k} reached the worker: the environment was not cleared");
        }
        // A filesystem parent's worker has no business with PostgreSQL settings.
        assert!(
            !seen.keys().any(|k| k.starts_with("PG")),
            "a filesystem parent's worker carries a PG* variable: {:?}",
            seen.keys().collect::<Vec<_>>()
        );
    }

    /// A worker decides creations itself, so it reads the creation list; only the server takes registrations.
    #[test]
    fn the_worker_gets_the_creation_list_and_not_the_registration_list() {
        let vars = [("RESTACT_CREATION_ALLOW", "role:editor"), ("RESTACT_REGISTRATION_ALLOW", "role:editor")];
        let Some((seen, _)) = env_seen_by_worker(false, &vars) else { return };
        assert_eq!(seen.get("RESTACT_WORKER").map(String::as_str), Some("1"), "control: the worker command");
        assert_eq!(seen.get("RESTACT_CREATION_ALLOW").map(String::as_str), Some("role:editor"));
        assert!(!seen.contains_key("RESTACT_REGISTRATION_ALLOW"));
    }

    /// A worker judges each frame itself, so it reads the list of trusted authors.
    #[test]
    fn trusted_authors_reach_a_worker() {
        let Some((seen, _)) = env_seen_by_worker(false, &[("RESTACT_TRUSTED_AUTHORS", "sub:ci,seeded")]) else {
            return;
        };
        assert_eq!(seen.get("RESTACT_WORKER").map(String::as_str), Some("1"), "control: the worker command");
        assert_eq!(seen.get("RESTACT_TRUSTED_AUTHORS").map(String::as_str), Some("sub:ci,seeded"));
    }

    #[test]
    fn no_otel_spelling_the_parent_holds_reaches_a_worker() {
        fn check_no_otel_spelling() {
            // Spelled out here, apart from WORKER_NEVER, so a misspelt or dropped entry there fails the test.
            const NINE: [&str; 9] = [
                "OTEL_EXPORTER_OTLP_ENDPOINT",
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
                "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
                "OTEL_EXPORTER_OTLP_HEADERS",
                "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
                "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
                "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
                "OTEL_SDK_DISABLED",
            ];
            for name in NINE {
                assert!(WORKER_NEVER.contains(&name), "{name} is missing from WORKER_NEVER");
            }
            for name in WORKER_INHERITED.iter().chain(WORKER_INHERITED_PG) {
                assert!(!name.starts_with("OTEL"), "{name} is on an allowlist: a worker must hold no OTEL name");
            }
            let spellings: Vec<(&str, &str)> = NINE.iter().map(|n| (*n, "canary-otel")).collect();
            let Some((seen, _)) = env_seen_by_worker(false, &spellings) else { return };
            assert_eq!(
                seen.get("RESTACT_WORKER").map(String::as_str),
                Some("1"),
                "control: this is the worker command"
            );
            for (k, _) in &spellings {
                assert!(!seen.contains_key(*k), "{k} reached the worker: {:?}", seen.keys().collect::<Vec<_>>());
            }
            // The test process cannot hold an OTEL name safely (no env mutation in parallel tests), so the
            // inheritance path is observed through a variable it does hold: a command that inherits shows it.
            assert!(std::env::var_os("PATH").is_some(), "control: the test process holds no PATH");
            assert!(
                !seen.contains_key("PATH"),
                "the worker inherited the parent's environment, so any OTEL name the parent holds would reach it"
            );
        }
        fn a_postgres_parents_worker_is_cleared_too_but_keeps_the_connection_settings() {
            let mut vars: Vec<(&str, &str)> = SECRET_CANARIES.to_vec();
            vars.push(("RESTACT_DATABASE_URL", "postgres://canary-user@canary-host/db"));
            vars.push(("PGSSLROOTCERT", "/canary/root.crt"));
            vars.push(("PGPASSWORD", "canary-pg"));
            let Some((seen, _)) = env_seen_by_worker(true, &vars) else { return };
            for (k, _) in SECRET_CANARIES {
                assert!(
                    !seen.contains_key(*k),
                    "{k} reached a PostgreSQL parent's worker: {:?}",
                    seen.keys().collect::<Vec<_>>()
                );
            }
            // The worker opens its own connection and the URL may leave these out.
            for (k, v) in [
                ("RESTACT_DATABASE_URL", "postgres://canary-user@canary-host/db"),
                ("PGSSLROOTCERT", "/canary/root.crt"),
                ("PGPASSWORD", "canary-pg"),
            ] {
                assert_eq!(seen.get(k).map(String::as_str), Some(v), "{k}: {:?}", seen.keys().collect::<Vec<_>>());
            }
        }
        fn the_worker_keeps_what_it_needs_and_nothing_else_is_added() {
            let Some((seen, data_dir)) = env_seen_by_worker(
                false,
                &[("RUST_LOG", "warn"), ("RUST_BACKTRACE", "0"), ("TZ", "UTC"), ("RESTACT_DEMO_NATIVE", "1")],
            ) else {
                return;
            };
            for (k, v) in [
                ("RUST_LOG", "warn"),
                ("RUST_BACKTRACE", "0"),
                ("TZ", "UTC"),
                ("RESTACT_DEMO_NATIVE", "1"),
                ("RESTACT_WORKER", "1"),
                ("RESTACT_DATA_DIR", data_dir.as_str()),
            ] {
                assert_eq!(
                    seen.get(k).map(String::as_str),
                    Some(v),
                    "{k} must reach the worker: {:?}",
                    seen.keys().collect::<Vec<_>>()
                );
            }
            // Every hand-over `worker_command` makes explicitly.
            for k in [
                "RESTACT_DELEGATION",
                "RESTACT_ANCESTRY_GUARD",
                "RESTACT_OBJECT_BINDING",
                "RESTACT_QUOTA_OBJECTS",
                "RESTACT_QUOTA_STORAGE_BYTES",
            ] {
                assert!(
                    seen.contains_key(k),
                    "{k} is handed to the worker explicitly: {:?}",
                    seen.keys().collect::<Vec<_>>()
                );
            }
            // The whole environment is the allowlist and the hand-overs: nothing else, whatever the host holds.
            let stray: Vec<_> = seen
                .keys()
                .filter(|k| {
                    !(WORKER_INHERITED.contains(&k.as_str())
                        || HANDED_OVER.contains(&k.as_str())
                        || k.as_str() == "TRACEPARENT")
                })
                .collect();
            assert!(stray.is_empty(), "variables outside the allowlist reached the worker: {stray:?}");
        }
        crate::tests::test_support::run_cases!(
            check_no_otel_spelling,
            a_postgres_parents_worker_is_cleared_too_but_keeps_the_connection_settings,
            the_worker_keeps_what_it_needs_and_nothing_else_is_added,
        );
    }

    /// A worker decides a publish itself, so it needs the operator's default for topics without a list (ADR-0223 D5).
    #[test]
    fn the_worker_gets_the_publish_default_from_its_parent() {
        let value = r#"["owner",{"code":"sub:ops","verb":"rooms/{id}:say"}]"#;
        for postgres_parent in [false, true] {
            let vars = [("RESTACT_DISABLE_EVENTS", "0"), ("RESTACT_EVENT_PUBLISH_DEFAULT", value)];
            let Some((seen, _)) = env_seen_by_worker(postgres_parent, &vars) else { return };
            assert_eq!(seen.get("RESTACT_DISABLE_EVENTS").map(String::as_str), Some("0"), "control: a listed variable");
            assert_eq!(
                seen.get("RESTACT_EVENT_PUBLISH_DEFAULT").map(String::as_str),
                Some(value),
                "postgres parent {postgres_parent}: {:?}",
                seen.keys().collect::<Vec<_>>()
            );
        }
    }

    // ---- the allowlist's selection, and the classification guard --------------------

    fn os(vars: &[(&str, &str)]) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
        vars.iter().map(|(k, v)| (k.into(), v.into())).collect()
    }

    fn inherited_names(vars: &[(&str, &str)], pg_parent: bool) -> Vec<String> {
        let mut names: Vec<String> = worker_inherited_vars(os(vars).into_iter(), pg_parent)
            .into_iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn the_allowlist_selects_by_name_and_by_backend() {
        let mut vars = vec![
            ("RESTACT_CONSISTENCY", "atomic-invocation"),
            ("RESTACT_GUEST_LOG_BURST", "5"),
            ("RESTACT_DEMO_NATIVE", "1"),
            ("RESTACT_FUTURE_SECRET_TOKEN", "x"),
            ("RESTACT_SECRETS_URL", "file:/x/secrets.json"),
            ("OTEL_EXPORTER_OTLP_HEADERS", "authorization=x"),
            ("HOME", "/home/x"),
            ("PATH", "/usr/bin"),
            ("USER", "x"),
            ("RESTACT_DATABASE_URL", "postgres://x"),
            ("RESTACT_PG_POOL_SIZE", "4"),
            ("RESTACT_PG_FUTURE_KNOB", "4"),
            ("PGPASSWORD", "x"),
            ("PGP_PASSPHRASE", "x"),
            ("RUST_LOG", "warn"),
        ];
        vars.extend_from_slice(SECRET_CANARIES);
        assert_eq!(
            inherited_names(&vars, false),
            ["RESTACT_CONSISTENCY", "RESTACT_DEMO_NATIVE", "RESTACT_GUEST_LOG_BURST", "RUST_LOG"],
            "a filesystem parent's worker takes the engine switches and nothing PostgreSQL"
        );
        assert_eq!(
            inherited_names(&vars, true),
            [
                "PGPASSWORD",
                "RESTACT_CONSISTENCY",
                "RESTACT_DATABASE_URL",
                "RESTACT_DEMO_NATIVE",
                "RESTACT_GUEST_LOG_BURST",
                "RESTACT_PG_POOL_SIZE",
                "RUST_LOG"
            ],
            "a PostgreSQL parent's worker adds the connection settings, never an unlisted PG-looking name"
        );
    }

    /// What `worker_command_with` hands a PostgreSQL parent's worker for `PGPASSFILE` and `HOME`, given the
    /// parent's variables and the home directory sqlx would find (`home`, `None` when it finds none).
    fn pg_worker_passfile(vars: &[(&str, &str)], home: Option<&str>) -> (Option<String>, bool) {
        let dir = tempfile::tempdir().unwrap();
        let inner = WasmtimeExecutor::new(Arc::new(FsStore::open(dir.path()).unwrap())).unwrap();
        let pg = ProcessExecutor::new(inner, None).unwrap();
        let cmd = pg.worker_command_with(os(vars).into_iter(), || home.map(std::path::PathBuf::from));
        let env = |name: &str| {
            cmd.get_envs()
                .find(|(k, _)| *k == std::ffi::OsStr::new(name))
                .and_then(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
        };
        (env("PGPASSFILE"), env("HOME").is_some())
    }

    #[test]
    fn a_filesystem_parents_worker_cases() {
        fn a_filesystem_parents_worker_does_not_inherit_the_database_url() {
            // The store is the parent's decision: a worker holding the URL would open PostgreSQL instead of the
            // parent's directory and see a different store.
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(FsStore::open(dir.path()).unwrap());
            let inner = WasmtimeExecutor::new(store).unwrap();
            let pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
            let vars = || os(&[("RESTACT_DATABASE_URL", "postgres://x/db"), ("PGHOST", "db")]).into_iter();
            assert_eq!(
                database_url_in(&pe.worker_command_from(vars())),
                None,
                "a filesystem parent's worker must hold no RESTACT_DATABASE_URL"
            );
            let inner = WasmtimeExecutor::new(Arc::new(FsStore::open(dir.path()).unwrap())).unwrap();
            let pg = ProcessExecutor::new(inner, None).unwrap();
            assert_eq!(
                database_url_in(&pg.worker_command_from(vars())).as_deref(),
                Some("postgres://x/db"),
                "a PostgreSQL parent's worker takes the URL"
            );
        }
        /// sqlx finds the default password file through the home directory, which a worker does not hold, so the
        /// parent hands over the path it resolved: the file the confinement plan grants.
        fn a_postgres_workers_default_passfile_is_handed_over_resolved_and_home_is_not() {
            let url = "postgres://u@db/d";
            let (file, home) = pg_worker_passfile(&[("HOME", "/x"), ("RESTACT_DATABASE_URL", url)], Some("/x"));
            assert_eq!(file.as_deref(), Some("/x/.pgpass"));
            assert!(!home, "HOME stays off the worker");
            let held = pg_worker_passfile(
                &[("HOME", "/x"), ("RESTACT_DATABASE_URL", url), ("PGPASSFILE", "/run/secrets/pgpass")],
                Some("/x"),
            )
            .0;
            assert_eq!(held.as_deref(), Some("/run/secrets/pgpass"), "a PGPASSFILE the parent holds is left as it is");
            // sqlx asks the platform for the home directory: an unset or empty HOME falls back to the passwd entry.
            for (why, vars) in [
                ("an empty HOME", vec![("HOME", ""), ("RESTACT_DATABASE_URL", url)]),
                ("no HOME", vec![("RESTACT_DATABASE_URL", url)]),
                (
                    "an empty PGPASSFILE, which sqlx skips before the default file",
                    vec![("RESTACT_DATABASE_URL", url), ("PGPASSFILE", "")],
                ),
            ] {
                assert_eq!(
                    pg_worker_passfile(&vars, Some("/pw")).0.as_deref(),
                    Some("/pw/.pgpass"),
                    "{why}: the home sqlx finds"
                );
            }
            for (why, vars, home) in [
                (
                    "a password in the URL",
                    vec![("HOME", "/x"), ("RESTACT_DATABASE_URL", "postgres://u:pw@db/d")],
                    Some("/x"),
                ),
                (
                    "a password query parameter",
                    vec![("HOME", "/x"), ("RESTACT_DATABASE_URL", "postgres://u@db/d?password=pw")],
                    Some("/x"),
                ),
                (
                    "an empty password query parameter, which sqlx also counts as set",
                    vec![("HOME", "/x"), ("RESTACT_DATABASE_URL", "postgres://u@db/d?password=")],
                    Some("/x"),
                ),
                ("PGPASSWORD", vec![("HOME", "/x"), ("RESTACT_DATABASE_URL", url), ("PGPASSWORD", "pw")], Some("/x")),
                (
                    "an empty PGPASSWORD, which sqlx counts as set",
                    vec![("HOME", "/x"), ("RESTACT_DATABASE_URL", url), ("PGPASSWORD", "")],
                    Some("/x"),
                ),
                ("no home directory at all", vec![("RESTACT_DATABASE_URL", url)], None),
                ("no URL", vec![("HOME", "/x")], Some("/x")),
            ] {
                assert_eq!(
                    pg_worker_passfile(&vars, home).0,
                    None,
                    "{why}: no passfile is looked up, so none is handed over"
                );
            }
        }
        fn a_filesystem_workers_environment_never_carries_a_passfile() {
            let dir = tempfile::tempdir().unwrap();
            let inner = WasmtimeExecutor::new(Arc::new(FsStore::open(dir.path()).unwrap())).unwrap();
            let fs = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
            let cmd = fs
                .worker_command_from(os(&[("HOME", "/x"), ("RESTACT_DATABASE_URL", "postgres://u@db/d")]).into_iter());
            assert!(cmd
                .get_envs()
                .all(|(k, _)| k != std::ffi::OsStr::new("PGPASSFILE") && k != std::ffi::OsStr::new("HOME")));
        }
        crate::tests::test_support::run_cases!(
            a_filesystem_parents_worker_does_not_inherit_the_database_url,
            a_postgres_workers_default_passfile_is_handed_over_resolved_and_home_is_not,
            a_filesystem_workers_environment_never_carries_a_passfile,
        );
    }

    #[test]
    fn nothing_the_worker_must_never_hold_is_on_the_allowlist() {
        for name in WORKER_NEVER {
            assert!(!WORKER_INHERITED.contains(name), "{name} is both on an allowlist and in WORKER_NEVER");
            assert!(!WORKER_INHERITED_PG.contains(name), "{name} is both on an allowlist and in WORKER_NEVER");
        }
    }

    /// Variables `worker_command` sets itself, whatever the operator's environment holds.
    const HANDED_OVER: &[&str] = &[
        "RESTACT_WORKER",
        "RESTACT_DATA_DIR",
        "RESTACT_DELEGATION",
        "RESTACT_ANCESTRY_GUARD",
        "RESTACT_OBJECT_BINDING",
        "RESTACT_QUOTA_OBJECTS",
        "RESTACT_QUOTA_STORAGE_BYTES",
        "RESTACT_WASI_MAX_BLOCKING_WRITE_BYTES",
        "RESTACT_WASI_MAX_HANDLES",
        "RESTACT_WASI_MAX_POLL_LIST",
        "RESTACT_WASI_MAX_RANDOM_BYTES",
        "RESTACT_WASI_MAX_STREAM_WRITE_BYTES",
        "RESTACT_WASM_MAX_TABLE_ELEMENTS",
        // Set only when the parent's debugging opt-out is on; the test below supplies it.
        "RESTACT_WORKER_DUMPABLE",
    ];

    /// Every documented variable no worker acts on: the server's listener, authentication, admin and
    /// registration settings, the mediated-egress and LLM plane, bootstrap paths, and the knobs the parent
    /// resolves before it hands anything to a worker.
    const PARENT_ONLY: &[&str] = &[
        "RESTACT_ACCESS_LOG",
        "RESTACT_ACCESS_LOG_INVOCATIONS",
        "RESTACT_ACCESSOR_DISPATCH",
        "RESTACT_ADMIN_CHECKPOINT",
        "RESTACT_ADMIN_REOWN",
        "RESTACT_ADMIN_RESET",
        "RESTACT_ALLOWED_HOSTS",
        "RESTACT_ALLOW_UNAUTHENTICATED_BIND",
        "RESTACT_BIND",
        "RESTACT_CHECKPOINT_DIR",
        "RESTACT_CHECKPOINT_INTERVAL_SECS",
        "RESTACT_CHECKPOINT_KEEP",
        "RESTACT_CORS_ALLOW_ORIGIN",
        "RESTACT_DISABLE_SCHEDULES",
        // Only a serving parent opens the durable event log.
        "RESTACT_DURABLE_EVENTS",
        "RESTACT_EGRESS_ALLOW",
        "RESTACT_EGRESS_ALLOW_LOOPBACK",
        "RESTACT_EGRESS_CONNECTOR_PREFIX",
        "RESTACT_EGRESS_MAX_INFLIGHT",
        "RESTACT_EGRESS_MAX_REQUEST_BYTES",
        "RESTACT_EGRESS_MAX_REQUEST_HEADER_BYTES",
        "RESTACT_EGRESS_MAX_REQUEST_HEADERS",
        "RESTACT_EGRESS_MAX_RESPONSE_BYTES",
        "RESTACT_EGRESS_MAX_WALL_MS",
        "RESTACT_EXTERNAL_SUBJECT_ALLOW",
        "RESTACT_HEADER_READ_TIMEOUT_MS",
        "RESTACT_IDENTITY_CLAIMS",
        "RESTACT_IDENTITY_DISCLOSE_REAL",
        "RESTACT_JS_RUNNER_SHA",
        "RESTACT_JS_RUNNER_WASM",
        "RESTACT_JWT_MAX_TTL_SECS",
        "RESTACT_MAX_BLOCKING_READS",
        "RESTACT_MAX_BLOCKING_READS_ANONYMOUS",
        "RESTACT_MAX_COMPONENT_FUNCTIONS",
        "RESTACT_MAX_CONNECTIONS",
        "RESTACT_MAX_CONNECTIONS_PER_SOURCE",
        "RESTACT_MAX_INFLIGHT",
        "RESTACT_MAX_INFLIGHT_ANONYMOUS",
        "RESTACT_MAX_INFLIGHT_BODY_BYTES",
        "RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS",
        "RESTACT_MAX_INFLIGHT_RESPONSE_BYTES",
        "RESTACT_MAX_REGISTRATION_WRITES_PER_PRINCIPAL",
        "RESTACT_MAX_ROUTE_BYTES",
        "RESTACT_MAX_SCHEDULES",
        "RESTACT_MAX_SSE_STREAMS",
        "RESTACT_MAX_SSE_STREAMS_ANONYMOUS",
        "RESTACT_MAX_SSE_STREAMS_PER_PRINCIPAL",
        "RESTACT_MAX_SUBSCRIPTIONS",
        "RESTACT_MAX_VERB_FUEL",
        "RESTACT_MAX_VERB_WALL_MS",
        "RESTACT_MAX_WASM_INFLIGHT",
        "RESTACT_MAX_WASM_INFLIGHT_ANONYMOUS",
        "RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL",
        "RESTACT_MCP",
        "RESTACT_OIDC_AUDIENCE",
        "RESTACT_OIDC_GROUPS_CLAIM",
        "RESTACT_OIDC_ISSUER",
        "RESTACT_OIDC_JWKS_TTL_SECS",
        "RESTACT_OIDC_JWKS_URL",
        "RESTACT_OIDC_JWT_HEADER",
        "RESTACT_OIDC_ROLES_CLAIM",
        "RESTACT_OIDC_SUBJECT_CLAIM",
        "RESTACT_OPENAPI_SPEC",
        "RESTACT_PARENT_DUMPABLE",
        "RESTACT_PROBE_BIND",
        "RESTACT_PUBLIC_ORIGIN",
        "RESTACT_PY_RUNNER_SHA",
        "RESTACT_PY_RUNNER_WASM",
        "RESTACT_QUOTA_EGRESS_BYTES",
        "RESTACT_QUOTA_EGRESS_CALLS",
        "RESTACT_QUOTA_EGRESS_WALL_MS",
        "RESTACT_QUOTA_VERBS",
        "RESTACT_QUOTA_WINDOW_SECS",
        "RESTACT_REGISTRATION_ALLOW",
        "RESTACT_REQUEST_TIMEOUT_MS",
        "RESTACT_REQUIRE_SCRIPT_TIERS",
        "RESTACT_RESERVED_SUBJECT_PREFIXES",
        "RESTACT_SCHEDULE_MIN_INTERVAL_SECS",
        // The secrets backend's location and credential, and the retired mount, whose setting refuses boot.
        "RESTACT_SECRETS_MOUNT",
        "RESTACT_SECRETS_TOKEN_FILE",
        "RESTACT_SECRETS_URL",
        "RESTACT_SEED_DIRS",
        "RESTACT_SEND_BUFFER_BYTES",
        "RESTACT_SEND_TIMEOUT_MS",
        "RESTACT_SOURCE_VALIDATE_WALL_MS",
        "RESTACT_SSE_MAX_SECS",
        "RESTACT_SUB_MIN_GAP_MS",
        "RESTACT_SUB_TOKENS",
        "RESTACT_TRUSTED_GROUPS_HEADER",
        "RESTACT_TRUSTED_IDENTITY_HEADER",
        "RESTACT_TRUSTED_ROLES_HEADER",
        "RESTACT_TRUSTED_SCOPES_HEADER",
        "RESTACT_VERB_HTTP_HANDLERS",
        "RESTACT_VERB_HTTP_REDIRECT_ORIGINS",
        "RESTACT_VERB_HTTP_REQUEST_HEADERS",
        "RESTACT_WEBHOOK_MAX_BODY_BYTES",
        "RESTACT_WEBHOOK_MAX_REPLAY_IDS",
        "RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER",
        "RESTACT_WEBHOOK_VERIFICATION",
        "RESTACT_WORKER_CONFINEMENT",
        "RESTACT_WORKER_TIMEOUT_MS",
    ];

    /// The `RESTACT_*` names in the first column of `docs/configuration.md`'s variable tables, which end at
    /// the build-time section. That page is the one list of what an operator can set.
    fn documented_variables() -> Vec<String> {
        let doc = include_str!("../../docs/configuration.md");
        let mut names = Vec::new();
        for line in doc.lines().take_while(|l| !l.starts_with("## Build-time variables")) {
            let Some(rest) = line.strip_prefix('|') else { continue };
            let cell = rest.split('|').next().unwrap_or("");
            let mut from = 0;
            while let Some(at) = cell[from..].find("RESTACT_") {
                let start = from + at;
                let len = cell[start..]
                    .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
                    .unwrap_or(cell.len() - start);
                names.push(cell[start..start + len].to_string());
                from = start + len;
            }
        }
        names.sort();
        names.dedup();
        names
    }

    fn classes_of(name: &str) -> Vec<&'static str> {
        let mut classes = Vec::new();
        if WORKER_INHERITED.contains(&name) || WORKER_INHERITED_PG.contains(&name) {
            classes.push("inherited");
        }
        if HANDED_OVER.contains(&name) {
            classes.push("handed over");
        }
        if WORKER_NEVER.contains(&name) {
            classes.push("never");
        }
        if PARENT_ONLY.contains(&name) {
            classes.push("parent-only");
        }
        classes
    }

    #[test]
    fn every_documented_variable_cases() {
        /// A variable added to the configuration page has to be decided: inherited, handed over by
        /// `worker_command`, or parent-only. Otherwise a worker silently loses a setting it reads, or a secret
        /// is one edit from reaching it.
        fn every_documented_variable_is_classified_for_the_worker_exactly_once() {
            let documented = documented_variables();
            assert!(
                documented.len() > 100,
                "the configuration page's tables were not parsed: {} names",
                documented.len()
            );
            let unclassified: Vec<_> = documented.iter().filter(|n| classes_of(n).is_empty()).collect();
            assert!(
                unclassified.is_empty(),
                "classify these for the worker: add each to WORKER_INHERITED (the worker reads it), \
                 the hand-overs in `worker_command` and HANDED_OVER, or PARENT_ONLY: {unclassified:?}"
            );
            let twice: Vec<_> =
                documented.iter().filter(|n| classes_of(n).len() > 1).map(|n| (n, classes_of(n))).collect();
            assert!(twice.is_empty(), "a variable has two classes: {twice:?}");
            // A name classified but no longer documented is stale, so the lists cannot grow past the page.
            let stale: Vec<_> = PARENT_ONLY
                .iter()
                .chain(HANDED_OVER)
                .chain(WORKER_INHERITED)
                .chain(WORKER_NEVER)
                .filter(|n| n.starts_with("RESTACT_") && !documented.iter().any(|d| d == *n))
                .collect();
            // `RESTACT_WORKER*` and the debug-only test hooks are not operator settings.
            let stale: Vec<_> = stale
                .into_iter()
                .filter(|n| !n.starts_with("RESTACT_WORKER") && !n.starts_with("RESTACT_TEST_"))
                .collect();
            assert!(stale.is_empty(), "classified but not on the configuration page: {stale:?}");
        }
        fn worker_command_sets_each_hand_over_it_lists() {
            let tmp = tempfile::tempdir().unwrap();
            let store = Arc::new(FsStore::open(tmp.path()).unwrap());
            let inner = WasmtimeExecutor::new(store).unwrap();
            let pe = ProcessExecutor::new(inner, Some(tmp.path().to_string_lossy().into_owned())).unwrap();
            let opt_out = [(std::ffi::OsString::from(crate::boot::PARENT_DUMPABLE), std::ffi::OsString::from("1"))];
            let cmd = pe.worker_command_from(opt_out.into_iter());
            let set: Vec<String> =
                cmd.get_envs().filter(|(_, v)| v.is_some()).map(|(k, _)| k.to_string_lossy().into_owned()).collect();
            for name in HANDED_OVER {
                assert!(
                    set.iter().any(|k| k == name),
                    "{name} is listed as handed over but worker_command does not set it: {set:?}"
                );
            }
        }
        /// A worker is non-dumpable unless the parent opted out, and a `RESTACT_WORKER_DUMPABLE` the parent merely
        /// holds never reaches it.
        fn a_worker_is_dumpable_only_when_the_parent_opted_out() {
            let tmp = tempfile::tempdir().unwrap();
            let store = Arc::new(FsStore::open(tmp.path()).unwrap());
            let pe = ProcessExecutor::new(
                WasmtimeExecutor::new(store).unwrap(),
                Some(tmp.path().to_string_lossy().into_owned()),
            )
            .unwrap();
            let held = |parent: &str| {
                let vars = vec![
                    (std::ffi::OsString::from(crate::boot::PARENT_DUMPABLE), std::ffi::OsString::from(parent)),
                    (std::ffi::OsString::from(crate::boot::WORKER_DUMPABLE), std::ffi::OsString::from("1")),
                ];
                let cmd = pe.worker_command_from(vars.into_iter());
                cmd.get_envs()
                    .find(|(k, _)| *k == std::ffi::OsStr::new(crate::boot::WORKER_DUMPABLE))
                    .and_then(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
            };
            assert_eq!(held("1"), Some("1".to_string()));
            assert_eq!(held("true"), Some("1".to_string()));
            assert_eq!(held("0"), None, "a false opt-out leaves the worker non-dumpable");
            assert_eq!(held("junk"), None, "an unparsable opt-out is not an opt-out");
        }
        crate::tests::test_support::run_cases!(
            every_documented_variable_is_classified_for_the_worker_exactly_once,
            worker_command_sets_each_hand_over_it_lists,
            a_worker_is_dumpable_only_when_the_parent_opted_out,
        );
    }

    // ---- every environment read on the worker path is classified ---------------------

    /// Production sources that only the serving parent (or an operator command) runs. Every other
    /// non-test file under `host/src` is a worker-path module and is scanned, so a new file is covered
    /// without a list edit and joins this one only with a reason.
    const SERVER_ONLY_SOURCES: &[(&str, &str)] = &[
        ("main.rs", "the binary's entry"),
        ("read_limiter.rs", "the serving parent's blocking-read limiter: permits are taken only in its HTTP, SSE, discovery, OpenAPI and MCP handlers, never in a worker"),
        ("process_exec.rs", "the parent's spawner: its environment reads build the worker's environment"),
        ("server/access_log.rs", "the serving parent's access log"),
        ("server/inflight.rs", "the serving parent's request slots"),
        ("server/listen.rs", "the serving parent's listeners"),
        ("server/serve.rs", "the serving parent's boot; it resolves every setting and hands a worker what it needs"),
        ("cli.rs", "an operator subcommand, never run as a worker"),
        ("cli/audit.rs", "an operator subcommand, never run as a worker"),
        ("cli/checkpoint.rs", "an operator subcommand, never run as a worker"),
        ("cli/reown.rs", "an operator subcommand, never run as a worker"),
        ("admin.rs", "the serving parent's admin handlers"),
        ("bootstrap.rs", "the serving parent registers the runners and applies the seeds at boot"),
        ("body_budget.rs", "the serving parent's request-body budget"),
        ("checkpoint.rs", "the serving parent's checkpoint timer"),
        ("management.rs", "the serving parent's management handlers"),
        ("mcp_facet.rs", "the serving parent's router"),
        ("origin_guard.rs", "the serving parent's transport guard"),
        ("claim_limiter.rs", "the serving parent's claim limiter: permits are taken only in its HTTP handlers, never in a worker"),
        ("principal_inflight.rs", "the serving parent's per-principal slots"),
        ("registrations.rs", "the serving parent's schedule and subscription timers"),
        ("response_budget.rs", "the serving parent's response-byte budget"),
        ("seed.rs", "the serving parent's startup seeding: it reads RESTACT_SEED_DIRS and writes the seeds; a worker finds them in the store"),
        ("write_rules.rs", "the serving parent's shared write checks: the constructor reads the per-verb ceilings from the environment; a worker checks a verb's writes through `check_object_write`, not through these deploy and member rules, and the `$policy` rule its write core shares reads no variable"),
    ];

    /// Calls of `env::var`/`var_os` whose argument is not a literal, each with where the name comes from.
    /// The names are literals at the call sites, which the scan reads, so a dynamic read stays covered.
    const DYNAMIC_ENV_READS: &[(&str, &str, &str)] = &[
        ("boot.rs", "std::env::var(key)", "the boot parsers take each name as a literal from `serve`, and `pg_raw_env` is asked only for the literal `PG*` names sqlx reads"),
        ("boot.rs", "std::env::var_os(key)", "the boot parsers take each name as a literal from `serve`"),
        ("boot.rs", "std::env::var(WORKER_DUMPABLE)", "the constant holds `RESTACT_WORKER_DUMPABLE`, which the scan reads"),
        ("compile_child.rs", "std::env::var_os(crate::worker::TEST_PROBE_VAR)", "the constant holds `RESTACT_TEST_WORKER_PROBE`, which the scan reads"),
        ("confine.rs", "std::env::var_os(crate::worker::TEST_PROBE_VAR)", "the constant holds `RESTACT_TEST_WORKER_PROBE`, which the scan reads"),
        ("confine.rs", "std::env::var(TEST_SEAM_VAR)", "the constant holds `RESTACT_TEST_CONFINEMENT_UNAVAILABLE`, which the scan reads"),
        ("confine.rs", "std::env::var_os(TEST_SEAM_VAR)", "the constant holds `RESTACT_TEST_CONFINEMENT_UNAVAILABLE`, which the scan reads"),
        ("events.rs", "std::env::var(var)", "the caller passes the one literal name it reads"),
        ("guest_log.rs", "std::env::var(key)", "the caller passes a literal `RESTACT_GUEST_LOG_*` name"),
        ("lib.rs", "var_os(crate::compile_child::CHILD_MARKER)", "the constant holds `RESTACT_COMPILE_CHILD`, which the scan reads"),
        ("lib.rs", "var_os(crate::confine::PROBE_MARKER)", "the constant holds `RESTACT_CONFINE_PROBE_CHILD`, which the scan reads"),
        ("pg/mod.rs", "std::env::var(key)", "the caller passes a literal `RESTACT_PG_*` name"),
        ("pg/mod.rs", "std::env::var(var)", "the caller passes a literal `RESTACT_PG_*` name"),
                ("policy.rs", "std::env::var(env_key)", "the caller passes the literal `RESTACT_ADMIN_*` name"),
        ("quota.rs", "std::env::var(k)", "the lookup serves the literal `RESTACT_QUOTA_*` names `from_lookup` asks for"),
        ("secrets.rs", "std::env::var(key)", "the caller passes a literal `RESTACT_SECRETS_*` name"),
        ("store.rs", "std::env::var_os(var)", "the debug-only test pause hook; its callers pass literal `RESTACT_TEST_*` names"),
        ("telemetry.rs", "std::env::var(key)", "the caller passes a literal `OTEL_*` or `RESTACT_LOG*` name"),
        ("telemetry.rs", "std::env::var_os(var)", "it walks the literal `OTEL_*` header names"),
        ("wasi_limits.rs", "std::env::var_os(k)", "the lookup serves the literal `RESTACT_WASI_*` names the limits ask for"),
        ("worker.rs", "std::env::var_os(TEST_PROBE_VAR)", "the constant holds `RESTACT_TEST_WORKER_PROBE`, which the scan reads"),
        ("webhook_replay.rs", "std::env::var(v).is_ok()", "the names are the literal webhook constants the boot check lists"),
        ("webhook_replay.rs", "std::env::var(k).ok()", "the names are the literal webhook constants the boot check lists"),
    ];

    /// A test-only source: a `tests/` or `*_tests/` directory, or a `*_tests.rs`/`tests.rs`/`test_support.rs` file.
    fn is_test_source(rel: &str) -> bool {
        let mut parts = rel.split('/').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_some() {
                if part == "tests" || part.ends_with("_tests") {
                    return true;
                }
            } else {
                let stem = part.trim_end_matches(".rs");
                return stem == "tests"
                    || stem == "test_support"
                    || stem == "test_capture"
                    || stem.ends_with("_tests")
                    || stem.ends_with("_test");
            }
        }
        false
    }

    /// Every non-test source under `host/src` as (relative path, text), in path order.
    fn host_sources() -> Vec<(String, String)> {
        fn walk(dir: &std::path::Path, root: &std::path::Path, out: &mut Vec<(String, String)>) {
            let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
            entries.sort();
            for path in entries {
                if path.is_dir() {
                    walk(&path, root, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let rel = path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
                    if !is_test_source(&rel) {
                        out.push((rel, std::fs::read_to_string(&path).unwrap()));
                    }
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut out = Vec::new();
        walk(&root, &root, &mut out);
        out
    }

    /// The sources a worker's code can run in: everything not listed server-only.
    fn worker_path_sources() -> Vec<(String, String)> {
        host_sources().into_iter().filter(|(rel, _)| !SERVER_ONLY_SOURCES.iter().any(|(n, _)| n == rel)).collect()
    }

    /// Names these modules read that a worker must NOT receive, each with the reason it is safe: the worker's
    /// own read finds nothing, because the parent decides and hands over the result (or the read is the
    /// server's).
    const READ_BUT_PARENT_ONLY: &[(&str, &str)] = &[
        ("RESTACT_BAKED_JS_RUNNER_SHA", "a build-time constant of the binary, not read at run time"),
        ("RESTACT_BAKED_PY_RUNNER_SHA", "a build-time constant of the binary, not read at run time"),
        ("RESTACT_BIND", "only the serving parent binds; a worker serves no HTTP"),
        ("RESTACT_CHECKPOINT_DIR", "only the serving parent checkpoints"),
        ("RESTACT_COMPILE_ALLOW_UNENFORCED", "only the parent compiles; a worker asks it for components (ADR-0180 D5)"),
        ("RESTACT_COMPILE_CACHE_DIR", "only the parent holds a cache root; a worker holds none (ADR-0180 D3)"),
        ("RESTACT_COMPILE_CACHE_KEY_FILE", "only the parent reads the cache key; a worker holds none (ADR-0180 D3)"),
        ("RESTACT_COMPILE_CACHE_MAX_BYTES", "only the parent bounds the cache"),
        ("RESTACT_COMPILE_CHILD", "marks a compile child, which the parent starts with its own cleared environment; a worker must never carry it"),
        ("RESTACT_COMPILE_CONCURRENCY", "only the parent has a compile pool"),
        ("RESTACT_COMPILE_CPU_SECONDS", "only the parent compiles"),
        ("RESTACT_COMPILE_MAX_MEMORY_MB", "only the parent compiles"),
        ("RESTACT_CONFINE_PROBE_CHILD", "the parent sets it on its boot probe child alone, whose environment is otherwise empty; a worker never holds it"),
        ("RESTACT_DURABLE_EVENTS", "only the serving parent opens the durable event log"),
        ("RESTACT_REQUEST_TIMEOUT_MS", "only the serving parent claims Idempotency-Keys; a worker takes its wall limit from the request"),
        ("RESTACT_EGRESS_ALLOW", "the worker's own read finds nothing; the parent hands over the resolved connector prefix"),
        ("RESTACT_EGRESS_ALLOW_LOOPBACK", "mediated_call runs only in the server"),
        ("RESTACT_EGRESS_CONNECTOR_PREFIX", "the parent hands over the resolved prefix in the request"),
        ("RESTACT_EGRESS_MAX_INFLIGHT", "mediated_call runs only in the server"),
        ("RESTACT_EGRESS_MAX_REQUEST_BYTES", "mediated_call runs only in the server"),
        ("RESTACT_EGRESS_MAX_REQUEST_HEADERS", "mediated_call runs only in the server"),
        ("RESTACT_EGRESS_MAX_REQUEST_HEADER_BYTES", "mediated_call runs only in the server"),
        ("RESTACT_EGRESS_MAX_RESPONSE_BYTES", "mediated_call runs only in the server"),
        ("RESTACT_EGRESS_MAX_WALL_MS", "mediated_call runs only in the server"),
        ("RESTACT_IDENTITY_CLAIMS", "the parent resolves the identity settings at boot; a worker takes them from its request"),
        ("RESTACT_IDENTITY_DISCLOSE_REAL", "the parent resolves the identity settings at boot; a worker takes them from its request"),
        ("RESTACT_ISOLATION", "the parent's switch; a worker's cache comes from the request"),
        ("RESTACT_JS_RUNNER_SHA", "the runner pin is resolved by the parent at boot; a worker loads the runner it is told"),
        ("RESTACT_JS_RUNNER_WASM", "the runner location is resolved by the parent at boot"),
        ("RESTACT_JWT_MAX_TTL_SECS", "authentication settings; only the parent verifies tokens"),
        ("RESTACT_JWT_SECRET", "a credential; only the parent authenticates, and a worker runs as the caller the request names"),
        ("RESTACT_LOADED_COMPONENTS_MAX_BYTES", "the parent resolves the bound at boot; a worker takes it from its request"),
        ("RESTACT_MAX_WASM_INFLIGHT", "sizes the server's instance pool; a worker has no pool"),
        ("RESTACT_MAX_VERB_WALL_MS", "the wall limit is enforced by the parent and travels in the request; this read is the boot check"),
        ("RESTACT_OIDC_AUDIENCE", "authentication settings; only the parent verifies tokens"),
        ("RESTACT_OIDC_GROUPS_CLAIM", "authentication settings; only the parent verifies tokens"),
        ("RESTACT_OIDC_ISSUER", "authentication settings; only the parent verifies tokens"),
        ("RESTACT_OIDC_JWKS_TTL_SECS", "authentication settings; only the parent verifies tokens"),
        ("RESTACT_OIDC_JWKS_URL", "authentication settings; only the parent verifies tokens"),
        ("RESTACT_OIDC_JWT_HEADER", "authentication settings; only the parent verifies tokens"),
        ("RESTACT_OIDC_ROLES_CLAIM", "authentication settings; only the parent verifies tokens"),
        ("RESTACT_OIDC_SUBJECT_CLAIM", "authentication settings; only the parent verifies tokens"),
        ("RESTACT_PY_RUNNER_SHA", "the runner pin is resolved by the parent at boot; a worker loads the runner it is told"),
        ("RESTACT_PY_RUNNER_WASM", "the runner location is resolved by the parent at boot"),
        ("RESTACT_PARENT_DUMPABLE", "the parent's debugging opt-out; a worker is handed RESTACT_WORKER_DUMPABLE instead"),
        ("RESTACT_QUOTA_CALLS", "the parent owns the ledger; a worker's quotas are the ephemeral default"),
        ("RESTACT_QUOTA_EGRESS_BYTES", "the parent owns the ledger"),
        ("RESTACT_QUOTA_EGRESS_CALLS", "the parent owns the ledger"),
        ("RESTACT_QUOTA_EGRESS_WALL_MS", "the parent owns the ledger"),
        ("RESTACT_QUOTA_FUEL", "the parent owns the ledger and debits the fuel a worker reports"),
        ("RESTACT_QUOTA_VERBS", "the parent owns the ledger"),
        ("RESTACT_QUOTA_WINDOW_SECS", "the parent owns the ledger"),
        ("RESTACT_SECRETS_MOUNT", "retired; the server's boot refuses it"),
        ("RESTACT_SECRETS_TOKEN_FILE", "the backend credential is opened only by the server"),
        ("RESTACT_SECRETS_URL", "the backend is opened only by the server; the location can name the credentials file"),
        ("RESTACT_SSE_MAX_SECS", "the serving parent bounds one SSE stream; a worker serves none"),
        ("RESTACT_TEST_CHECKPOINT_PAUSE_DIR", "a test hook in the checkpoint, which only the server runs"),
        ("RESTACT_TEST_COMPILE_CHILD", "a debug-only seam the parent sets on a compile child it builds; the child's environment is otherwise empty, so no worker holds it"),
        ("RESTACT_TEST_COMPILE_HANDOFF_PAUSE_DIR", "a debug-only pause in the parent's compile hand-off; a worker compiles nothing"),
        ("RESTACT_TEST_COMPILE_HIT_PAUSE_DIR", "a debug-only pause in the parent's cache hit; a worker holds no cache"),
        ("RESTACT_TEST_COMPILE_PROBE_FAIL", "a debug-only hook in the parent's boot probe"),
        ("RESTACT_TEST_READ_PAUSE_DIR", "a debug-only pause inside the parent's covered reads, which hold their permit in the request path"),
        ("RESTACT_TRUSTED_GROUPS_HEADER", "only the parent reads request headers; a worker is handed the caller's identity"),
        ("RESTACT_TRUSTED_IDENTITY_HEADER", "only the parent reads request headers; a worker is handed the caller's identity"),
        ("RESTACT_TRUSTED_ROLES_HEADER", "only the parent reads request headers; a worker is handed the caller's identity"),
        ("RESTACT_TRUSTED_SCOPES_HEADER", "only the parent reads request headers; a worker is handed the caller's identity"),
        ("RESTACT_VERB_HTTP_HANDLERS", "the parent resolves the HTTP-handler switches; a worker is handed the verb's HTTP entry"),
        ("RESTACT_VERB_HTTP_REDIRECT_ORIGINS", "the parent resolves the HTTP-handler switches; a worker is handed the verb's HTTP entry"),
        ("RESTACT_VERB_HTTP_REQUEST_HEADERS", "the parent resolves the HTTP-handler switches; a worker is handed the verb's HTTP entry"),
        ("RESTACT_WEBHOOK_MAX_BODY_BYTES", "the parent enforces the body cap before a worker runs"),
        ("RESTACT_WEBHOOK_MAX_REPLAY_IDS", "the replay ledger is the parent's"),
        ("RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER", "the replay ledger is the parent's"),
        ("RESTACT_WEBHOOK_VERIFICATION", "the parent verifies a webhook before a worker runs"),
        ("RESTACT_WORKER_CONFINEMENT", "the parent decides at boot and hands each worker the resolved plan in its request"),
    ];

    /// `src` without comment lines and without its `#[cfg(test)] mod x { .. }` blocks. A block ends at the
    /// next line that is a bare `}` in column 0, so production code after a mid-file test module still counts.
    fn production_lines(src: &str) -> String {
        let lines: Vec<&str> = src.lines().collect();
        let mut out = Vec::new();
        let mut i = 0;
        while i < lines.len() {
            if lines[i] == "#[cfg(test)]" {
                // Attributes may stack between the cfg and the item.
                let mut j = i + 1;
                while lines.get(j).is_some_and(|l| l.starts_with("#[")) {
                    j += 1;
                }
                let header = lines.get(j).copied().unwrap_or("");
                let is_mod = ["mod ", "pub mod ", "pub(crate) mod "].iter().any(|p| header.starts_with(p));
                if is_mod && header.ends_with('{') {
                    i = (j..lines.len()).find(|&k| lines[k] == "}").map_or(lines.len(), |k| k + 1);
                    continue;
                }
            }
            if !lines[i].trim_start().starts_with("//") {
                out.push(lines[i]);
            }
            i += 1;
        }
        out.join("\n")
    }

    /// The `"RESTACT_..."` string literals of `src`, whole-literal only.
    fn env_literals(src: &str) -> std::collections::BTreeSet<String> {
        let src = production_lines(src);
        let mut names = std::collections::BTreeSet::new();
        let mut from = 0;
        while let Some(at) = src[from..].find("\"RESTACT_") {
            let start = from + at + 1;
            let len = src[start..]
                .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
                .unwrap_or(src.len() - start);
            if src[start + len..].starts_with('"') {
                names.insert(src[start..start + len].to_string());
            }
            from = start + len;
        }
        names
    }

    /// A worker reads exactly what it is given. Any environment name a worker-path module reads has to be
    /// decided here: allowlisted, handed over by the parent, or read-but-parent-only with its reason. A new
    /// read that is none of them is how the two backends split silently.
    #[test]
    fn every_environment_name_a_worker_path_module_reads_is_classified() {
        let mut unclassified: std::collections::BTreeMap<String, Vec<String>> = Default::default();
        for (file, src) in worker_path_sources() {
            for name in env_literals(&src) {
                let known = WORKER_INHERITED.contains(&name.as_str())
                    || WORKER_INHERITED_PG.contains(&name.as_str())
                    || HANDED_OVER.contains(&name.as_str())
                    || READ_BUT_PARENT_ONLY.iter().any(|(n, _)| *n == name);
                if !known {
                    unclassified.entry(name).or_default().push(file.clone());
                }
            }
        }
        assert!(
            unclassified.is_empty(),
            "a worker-path module reads these and no list decides them: allowlist each in WORKER_INHERITED, hand it over \
             in `worker_command`, or list it with a reason in READ_BUT_PARENT_ONLY: {unclassified:?}"
        );
    }

    /// A read the literal scan cannot see by name: the whole environment, a name assembled at run time, or a
    /// `var` call on a non-literal that is not a listed lookup seam.
    fn opaque_environment_reads(file: &str, src: &str) -> Vec<String> {
        let src = production_lines(src);
        let mut found = Vec::new();
        for line in src.lines() {
            let t = line.trim();
            for pat in ["env::vars(", "env::vars_os(", "concat!(\"RESTACT"] {
                if t.contains(pat) {
                    found.push(format!("{file}: {t}"));
                }
            }
            for call in ["env::var(", "env::var_os("] {
                let mut from = 0;
                while let Some(at) = t[from..].find(call) {
                    let arg = &t[from + at + call.len()..];
                    from += at + call.len();
                    if !arg.starts_with('"')
                        && !DYNAMIC_ENV_READS.iter().any(|(f, frag, _)| *f == file && t.contains(frag))
                    {
                        found.push(format!("{file}: {t}"));
                    }
                }
            }
            // A name left open for the rest to be appended: a prefix (`"RESTACT_X_"`) or a format string (`"RESTACT_{..}"`).
            let mut from = 0;
            while let Some(at) = t[from..].find("\"RESTACT_") {
                let start = from + at + 1;
                let len = t[start..]
                    .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
                    .unwrap_or(t.len() - start);
                let rest = &t[start + len..];
                if t[start..start + len].ends_with('_') && (rest.starts_with('"') || rest.starts_with('{')) {
                    found.push(format!("{file}: {t}"));
                }
                from = start + len;
            }
        }
        found
    }

    #[test]
    fn no_worker_path_module_reads_the_environment_opaquely() {
        let opaque: Vec<String> =
            worker_path_sources().iter().flat_map(|(f, s)| opaque_environment_reads(f, s)).collect();
        assert!(
            opaque.is_empty(),
            "these reads hide a RESTACT_ name from the scan: read a literal name, or list the call in DYNAMIC_ENV_READS \
             with where its names come from: {opaque:#?}"
        );
    }

    #[test]
    fn the_server_only_list_names_real_files_with_reasons() {
        let all = host_sources();
        for (file, reason) in SERVER_ONLY_SOURCES {
            assert!(!reason.is_empty(), "{file} needs a reason");
            assert!(
                all.iter().any(|(rel, _)| rel == file),
                "{file} is listed server-only but is not a source file: drop it"
            );
        }
        for (file, frag, reason) in DYNAMIC_ENV_READS {
            assert!(!reason.is_empty(), "{file} needs a reason");
            let src = worker_path_sources();
            let text = src.iter().find(|(rel, _)| rel == file).map(|(_, t)| production_lines(t));
            assert!(
                text.is_some_and(|t| t.contains(frag)),
                "{file}: `{frag}` is listed but no longer appears: drop it"
            );
        }
    }

    #[test]
    fn the_read_but_parent_only_list_stays_true() {
        let read: std::collections::BTreeSet<String> =
            worker_path_sources().iter().flat_map(|(_, src)| env_literals(src)).collect();
        for (name, reason) in READ_BUT_PARENT_ONLY {
            assert!(!reason.is_empty(), "{name} needs a reason");
            assert!(read.contains(*name), "{name} is listed as read but no worker-path module reads it: drop it");
            assert!(
                !WORKER_INHERITED.contains(name) && !WORKER_INHERITED_PG.contains(name) && !HANDED_OVER.contains(name),
                "{name} is both parent-only and given to the worker"
            );
        }
    }

    // ---- the worker holds no compile-cache key: what its stdin carries and how it answers ----

    /// Writes a reply as a worker does: one `reply` frame.
    fn write_framed(path: &std::path::Path, reply: &[u8]) {
        std::fs::write(path, crate::frames::reply_frame(reply)).unwrap();
    }

    /// A `#!/bin/sh` worker stand-in: the shell script `body` under `dir`. The worker environment is cleared,
    /// so the script uses absolute paths only.
    fn fake_worker(dir: &std::path::Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("fake-worker.sh");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn abs_cat() -> &'static str {
        ["/usr/bin/cat", "/bin/cat"].into_iter().find(|p| std::path::Path::new(p).exists()).expect("a cat binary")
    }

    /// Invokes the deployed demo against a worker that copies its stdin to a file, and returns those bytes.
    /// The worker is killed at the short deadline, so a parent that keeps stdin open still yields a capture.
    fn capture_worker_stdin(mut pe: ProcessExecutor, dir: &std::path::Path, demo: &[u8]) -> Option<Vec<u8>> {
        let out = dir.join("captured");
        pe.set_exe(fake_worker(dir, &format!("exec {} > {}", abs_cat(), out.display())));
        pe.set_worker_timeout_ms(2000);
        if pe.deploy("ccw:echo", demo, opts()).is_err() {
            eprintln!("SKIP: the deploy did not complete here");
            return None;
        }
        let _ = pe.invoke("ccw:echo", Some(VerbKind::Action), &Principal::anonymous(), b"echo hi".to_vec());
        Some(std::fs::read(&out).expect("the fake worker captured its stdin"))
    }

    fn contains(hay: &[u8], needle: &[u8]) -> bool {
        !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
    }

    #[test]
    fn the_worker_request_cases() {
        fn the_worker_request_on_stdin_carries_no_cache_key() {
            use base64::Engine as _;
            let Some(demo) = demo_bytes() else {
                crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "demo.wasm");
                return;
            };
            let dir = tempfile::tempdir().unwrap();
            let cfg = cc_tiny_cfg(dir.path());
            let Some(pe) = cc_process_executor(dir.path(), &cfg) else {
                require_llm_test_artifacts_or_skip("restactd binary not built");
                return;
            };
            let key = std::fs::read(cfg.root().join("key")).unwrap();
            assert_eq!(key.len(), 32);
            let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
            let needles: Vec<Vec<u8>> = vec![
                key.clone(),
                hex.into_bytes(),
                base64::engine::general_purpose::STANDARD.encode(&key).into_bytes(),
                base64::engine::general_purpose::STANDARD_NO_PAD.encode(&key).into_bytes(),
                base64::engine::general_purpose::URL_SAFE.encode(&key).into_bytes(),
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&key).into_bytes(),
            ];
            let Some(bytes) = capture_worker_stdin(pe, dir.path(), &demo) else { return };
            assert!(!bytes.is_empty(), "the capture saw the request (so the check below is not vacuous)");
            assert!(contains(&bytes, b"\"root\""), "the capture holds the request's members");
            for n in &needles {
                assert!(!contains(&bytes, n), "the request carries the compile-cache key");
            }
            for member in [
                "compile_cache_root",
                "compile_cache_key_b64",
                "compile_cache_max_bytes",
                "compile_cache_pins",
                "compile_cache_read_only",
            ] {
                assert!(!contains(&bytes, member.as_bytes()), "the request carries `{member}`");
            }
        }
        fn the_worker_request_carries_no_compile_hand_off() {
            let Some(demo) = demo_bytes() else {
                crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "demo.wasm");
                return;
            };
            let Some(host) = host_binary() else {
                require_llm_test_artifacts_or_skip("restactd binary not built");
                return;
            };
            let dir = tempfile::tempdir().unwrap();
            let cfg = cc_tiny_cfg(dir.path());
            let store = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
            let mut inner = WasmtimeExecutor::new_with_compile_cache(store, Some(cfg)).unwrap();
            inner.set_compile_mode(crate::compile_child::CompileMode::Child(crate::compile_child::ChildConfig::new(
                host.clone(),
            )));
            inner.set_compile_scheduler(crate::compile_cache::sched::Scheduler::new(1, 60));
            let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
            pe.set_confinement(None);
            let Some(bytes) = capture_worker_stdin(pe, dir.path(), &demo) else { return };
            assert!(contains(&bytes, b"\"root\""), "the capture holds the request's members");
            assert!(!contains(&bytes, b"\"compile\""), "the request carries a compile hand-off");
            assert!(
                !contains(&bytes, host.to_string_lossy().as_bytes()),
                "the request names the compile child's binary"
            );
        }
        fn the_worker_request_is_one_request_frame() {
            let Some(demo) = demo_bytes() else {
                crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "demo.wasm");
                return;
            };
            let dir = tempfile::tempdir().unwrap();
            let cfg = cc_tiny_cfg(dir.path());
            let Some(pe) = cc_process_executor(dir.path(), &cfg) else {
                require_llm_test_artifacts_or_skip("restactd binary not built");
                return;
            };
            let Some(b) = capture_worker_stdin(pe, dir.path(), &demo) else { return };
            assert!(b.len() > 5, "the capture holds a frame header and a payload: {} bytes", b.len());
            let len = u32::from_be_bytes(b[..4].try_into().unwrap()) as usize;
            assert_eq!(len, b.len() - 4, "the length prefix counts the type byte and the payload, and nothing follows");
            assert_eq!(b[4], crate::frames::FrameType::Request.byte(), "the first frame is a request");
            let v: serde_json::Value = serde_json::from_slice(&b[5..]).expect("the payload is the request JSON");
            assert!(v.is_object(), "{v}");
        }
        crate::tests::test_support::run_cases!(
            the_worker_request_on_stdin_carries_no_cache_key,
            the_worker_request_carries_no_compile_hand_off,
            the_worker_request_is_one_request_frame,
        );
    }

    /// Runs the demo against a worker that prints `reply` (a file the test wrote) and exits.
    fn invoke_against_canned_reply(reply: &[u8]) -> Option<Result<Vec<u8>, InvokeError>> {
        let demo = demo_bytes().or_else(|| {
            crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "demo.wasm");
            None
        })?;
        let dir = tempfile::tempdir().unwrap();
        let cfg = cc_tiny_cfg(dir.path());
        let Some(mut pe) = cc_process_executor(dir.path(), &cfg) else {
            require_llm_test_artifacts_or_skip("restactd binary not built");
            return None;
        };
        let canned = dir.path().join("canned-reply");
        std::fs::write(&canned, reply).unwrap();
        pe.set_exe(fake_worker(dir.path(), &format!("exec {} {}", abs_cat(), canned.display())));
        pe.set_worker_timeout_ms(5000);
        pe.deploy("ccw:echo", &demo, opts()).expect("deploy");
        Some(pe.invoke("ccw:echo", Some(VerbKind::Action), &Principal::anonymous(), b"echo hi".to_vec()))
    }

    fn canned_response() -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "ok": true, "output_b64": b64(b"framed ok"), "status": null, "code": null, "detail": null,
        }))
        .unwrap()
    }

    #[test]
    fn an_unframed_worker_reply_cases() {
        fn an_unframed_worker_reply_fails_internal() {
            // Only a typed reply frame is a reply: a worker that writes bare JSON is a
            // protocol fault, never a success.
            let Some(r) = invoke_against_canned_reply(&canned_response()) else { return };
            match r {
                Err(InvokeError::Remote { status: 500, code, .. }) => assert_eq!(code, "internal"),
                other => panic!("an unframed reply must fail 500 internal, got {other:?}"),
            }
        }
        fn a_reply_frame_from_the_worker_is_accepted() {
            let Some(r) = invoke_against_canned_reply(&crate::frames::reply_frame(&canned_response())) else { return };
            let out = r.expect("a reply frame around a valid response is the worker's answer");
            assert_eq!(out, b"framed ok");
        }
        crate::tests::test_support::run_cases!(
            an_unframed_worker_reply_fails_internal,
            a_reply_frame_from_the_worker_is_accepted,
        );
    }

    // ---- the frames on the pipes, with no query kind enabled ----

    #[cfg(unix)]
    #[test]
    fn a_worker_that_stalls_cases() {
        fn a_worker_that_stalls_before_replying_is_cut_at_the_worker_timeout() {
            let (mut pe, _dir) = stub_worker_sh(tempfile::tempdir().unwrap(), "exec sleep 30");
            pe.set_worker_timeout_ms(500);
            let t0 = Instant::now();
            let err = pe
                .invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
                .expect_err("a worker that never replies is a failure");
            assert!(matches!(err, InvokeError::Timeout), "{err:?}");
            assert!(t0.elapsed() < Duration::from_secs(10), "cut at the deadline: {:?}", t0.elapsed());
        }
        fn a_worker_that_dies_mid_reply_fails_internal() {
            // A complete, valid reply under a header that claims 100 more bytes than it carries: the worker is
            // gone before the rest arrives, so only a short read can make this fail.
            let dir = tempfile::tempdir().unwrap();
            let reply = br#"{"ok":true,"output_b64":"","consumed_fuel":0}"#;
            let mut bytes = (u32::try_from(reply.len() + 100 + 1).unwrap()).to_be_bytes().to_vec();
            bytes.push(crate::frames::FrameType::Reply.byte());
            bytes.extend_from_slice(reply);
            let partial = dir.path().join("partial.bin");
            std::fs::write(&partial, bytes).unwrap();
            let (pe, _dir) = stub_worker_sh(dir, &format!("cat '{}'; kill -9 $$", partial.display()));
            let err = pe
                .invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
                .expect_err("half a reply is a failure");
            assert!(matches!(&err, InvokeError::Remote { status: 500, code, .. } if code == "internal"), "{err:?}");
        }
        fn a_reply_after_a_refused_query_is_never_accepted() {
            // The query ends the exchange: the valid reply right behind it is not read.
            let dir = tempfile::tempdir().unwrap();
            let mut bytes = Vec::new();
            let json =
                crate::frames::encode_query(1, crate::frames::QueryKind::Pairwise, &serde_json::json!({})).unwrap();
            crate::frames::write_frame(&mut bytes, crate::frames::FrameType::Query, &json).unwrap();
            bytes.extend(crate::frames::reply_frame(br#"{"ok":true,"output_b64":"","consumed_fuel":0}"#));
            let both = dir.path().join("both.bin");
            std::fs::write(&both, bytes).unwrap();
            let (pe, _dir) = stub_worker_sh(dir, &format!("cat '{}'", both.display()));
            let err = pe
                .invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
                .expect_err("a reply behind a refused query is not an answer");
            assert!(matches!(&err, InvokeError::Remote { status: 500, code, .. } if code == "internal"), "{err:?}");
        }
        fn a_query_from_a_worker_is_refused_and_ends_the_invocation_at_once() {
            for kind in [crate::frames::QueryKind::Pairwise, crate::frames::QueryKind::Artifact] {
                let dir = tempfile::tempdir().unwrap();
                let query = dir.path().join("query.bin");
                let mut bytes = Vec::new();
                let json = crate::frames::encode_query(1, kind, &serde_json::json!({})).unwrap();
                crate::frames::write_frame(&mut bytes, crate::frames::FrameType::Query, &json).unwrap();
                std::fs::write(&query, bytes).unwrap();
                // The worker asks and then waits for its answer, as a real one does.
                let (mut pe, dir) = stub_worker_sh(dir, &format!("cat '{}'; exec sleep 30", query.display()));
                pe.set_worker_timeout_ms(20_000);
                let t0 = Instant::now();
                let err = pe
                    .invoke("any:thing", Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
                    .expect_err("no query kind is enabled, so none is answered");
                assert!(
                    matches!(&err, InvokeError::Remote { status: 500, code, .. } if code == "internal"),
                    "{kind:?}: {err:?}"
                );
                assert!(
                    t0.elapsed() < Duration::from_secs(10),
                    "{kind:?}: the refusal ended the worker, not the deadline: {:?}",
                    t0.elapsed()
                );
                drop(dir);
            }
        }
        crate::tests::test_support::run_cases!(
            a_worker_that_stalls_before_replying_is_cut_at_the_worker_timeout,
            a_worker_that_dies_mid_reply_fails_internal,
            a_reply_after_a_refused_query_is_never_accepted,
            a_query_from_a_worker_is_refused_and_ends_the_invocation_at_once,
        );
    }

    // ---- ADR-0229: under isolation the parent runs the hooks and holds the root reply to them -----------------------

    #[cfg(unix)]
    mod site_exchange {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;

        use super::*;
        use crate::frames::site::{
            decode_checked_request, encode_judge, encode_prepare, prepare_answer, read_judge_answer,
            read_prepare_answer, HookCaller, JudgeHead, PrepareHead, PrepareVerdict, Verdict, SITE_FRAME_CAP,
            SITE_HEAD_CAP,
        };
        use crate::frames::{decode_answer, encode_answer, write_frame, ExchangeError, FrameType};
        use crate::registry::DeployedVerb;
        use crate::site_checks::judge::Judge;
        use crate::site_checks::parent::{Asked, ParentSite};
        use crate::site_checks::registry::{Served, SiteRegistry};
        use crate::site_checks::{Hook, Preparation, PrepareCall, Scope, SiteKind, SiteResult, Skip};
        use crate::tests::fault_store_tests::FaultStore;
        use crate::tests::test_support::uploaded;
        use crate::HostBuilder;

        const OCTETS: &str = "application/octet-stream";
        type Frame = (FrameType, Vec<u8>);

        fn registry(b: &HostBuilder) -> Arc<SiteRegistry> {
            let served = Served { process_isolation: true };
            SiteRegistry::build(&b.site_checks, served).expect("a valid list").expect("a registry")
        }

        /// A stub-worker executor whose parent holds `b`'s checks. The worker runs `script`, in which `{frames}` is the
        /// file holding `frames`. `any:thing` is a stub action.
        fn sited(b: &HostBuilder, frames: &[Frame], script: &str) -> (ProcessExecutor, tempfile::TempDir) {
            let dir = tempfile::tempdir().unwrap();
            let mut out = Vec::new();
            for (ty, payload) in frames {
                write_frame(&mut out, *ty, payload).unwrap();
            }
            let body = dir.path().join("frames.bin");
            std::fs::write(&body, out).unwrap();
            let script = script.replace("{frames}", &body.display().to_string());
            let (mut pe, dir) = stub_worker_sh(dir, &script);
            pe.inner.set_site_checks(Some(registry(b)));
            (pe, dir)
        }

        /// The script of a worker that stays up to take its answers.
        const STAY: &str = "cat '{frames}'\nsleep 1";
        /// A worker that is still running when its time is up.
        const OUTLIVE: &str = "cat '{frames}'\nexec sleep 30";

        fn head(kind: SiteKind, media_type: &str) -> JudgeHead {
            JudgeHead {
                id: 1,
                route: "any:thing".to_string(),
                root: true,
                kind,
                media_type: media_type.to_string(),
                status: None,
                headers: None,
                location: None,
                code: None,
                caller: HookCaller::Request,
                left_ms: 20_000,
                ticket: None,
            }
        }

        fn judge(head: &JudgeHead, result: &[u8]) -> Frame {
            (FrameType::Judge, [&encode_judge(head, result).unwrap()[..], result].concat())
        }

        fn reply() -> Frame {
            (FrameType::Reply, canned_response())
        }

        fn run(pe: &ProcessExecutor) -> Result<Vec<u8>, InvokeError> {
            call(pe, "any:thing", VerbKind::Action)
        }

        fn call(pe: &ProcessExecutor, route: &str, kind: VerbKind) -> Result<Vec<u8>, InvokeError> {
            let caller = Principal { subject: Some("alice".to_string()), ..Principal::anonymous() };
            pe.invoke(route, Some(kind), &caller, b"in".to_vec())
        }

        /// Puts an uploaded verb, an action until `shape` says otherwise, at `any:<verb>` in the parent's registry.
        fn stored(pe: &ProcessExecutor, verb: &str, shape: impl FnOnce(&mut DeployedVerb)) {
            let mut dv = uploaded(Vec::new());
            shape(&mut dv);
            pe.inner.registry().insert("any", verb, dv);
        }

        /// A function a preparation may cover.
        fn a_function(dv: &mut DeployedVerb) {
            dv.kind = VerbKind::Function;
            dv.produces = Some("application/json".to_string());
        }

        fn ok_reply(body: &[u8], media_type: &str) -> Frame {
            let ok = serde_json::json!({
                "ok": true, "output_b64": b64(body), "status": null, "code": null, "detail": null,
                "ran_produces": media_type,
            });
            (FrameType::Reply, serde_json::to_vec(&ok).unwrap())
        }

        fn asked(route: &str, kind: SiteKind) -> Asked {
            Asked {
                route: route.to_string(),
                bare_read: false,
                principal: Principal::anonymous(),
                sender: None,
                http: None,
                kind,
                preparable: false,
            }
        }

        /// The verdict as the worker reads it.
        fn verdict_of(answer: crate::frames::Answer) -> Verdict {
            let sent = encode_answer(answer, SITE_FRAME_CAP).unwrap().to_vec();
            read_judge_answer(decode_answer(sent).unwrap()).unwrap()
        }

        fn soon() -> std::time::Instant {
            std::time::Instant::now() + Duration::from_secs(20)
        }

        fn is_500(r: &Result<Vec<u8>, InvokeError>) -> bool {
            matches!(r, Err(InvokeError::Internal(_) | InvokeError::Remote { status: 500, .. }))
        }

        /// The subjects a check at everything was shown.
        type Seen = Arc<Mutex<Vec<Option<String>>>>;

        fn checked(seen: &Seen, accept: bool) -> HostBuilder {
            let seen = seen.clone();
            HostBuilder::new().register_site_check(
                Scope::under("/"),
                "v1",
                Hook::new(move |r: &SiteResult<'_>| {
                    seen.lock().unwrap().push(r.caller().subject.clone());
                    accept
                }),
            )
        }

        #[test]
        fn a_reply_the_checks_did_not_accept_cases() {
            fn the_accepted_reply_is_returned_and_the_hook_sees_the_requests_caller() {
                let seen = Seen::default();
                let frames = [judge(&head(SiteKind::Action, OCTETS), b"framed ok"), reply()];
                let (pe, _d) = sited(&checked(&seen, true), &frames, STAY);
                assert_eq!(run(&pe).expect("accepted"), b"framed ok");
                assert_eq!(*seen.lock().unwrap(), vec![Some("alice".to_string())]);
            }
            fn other_bytes_or_another_media_type_fail() {
                for (what, media, bytes) in [("bytes", OCTETS, &b"framed no"[..]), ("type", "text/plain", b"framed ok")]
                {
                    let frames = [judge(&head(SiteKind::Action, media), bytes), reply()];
                    let (pe, _d) = sited(&checked(&Seen::default(), true), &frames, STAY);
                    let got = run(&pe);
                    assert!(is_500(&got), "{what}: {got:?}");
                }
            }
            fn a_refused_result_the_worker_returns_anyway_fails() {
                let frames = [judge(&head(SiteKind::Action, OCTETS), b"framed ok"), reply()];
                let (pe, _d) = sited(&checked(&Seen::default(), false), &frames, STAY);
                let got = run(&pe);
                assert!(is_500(&got), "{got:?}");
            }
            fn a_covered_reply_with_no_verdict_fails_and_an_uncovered_one_passes() {
                let (pe, _d) = sited(&checked(&Seen::default(), true), &[reply()], STAY);
                let got = run(&pe);
                assert!(is_500(&got), "{got:?}");
                let elsewhere = HostBuilder::new().register_site_check(
                    Scope::route("other:thing"),
                    "v1",
                    Hook::new(|_: &SiteResult<'_>| false),
                );
                let (pe, _d) = sited(&elsewhere, &[reply()], STAY);
                assert_eq!(run(&pe).expect("no rule covers it"), b"framed ok");
            }
            fn an_error_reply_needs_no_verdict() {
                let failed = serde_json::to_vec(&serde_json::json!({
                    "ok": false, "output_b64": null, "status": 404, "code": "not-found", "detail": "gone",
                }))
                .unwrap();
                let (pe, _d) = sited(&checked(&Seen::default(), true), &[(FrameType::Reply, failed)], STAY);
                let got = run(&pe);
                assert!(!is_500(&got) && got.is_err(), "{got:?}");
            }
            crate::tests::test_support::run_cases!(
                the_accepted_reply_is_returned_and_the_hook_sees_the_requests_caller,
                other_bytes_or_another_media_type_fail,
                a_refused_result_the_worker_returns_anyway_fails,
                a_covered_reply_with_no_verdict_fails_and_an_uncovered_one_passes,
                an_error_reply_needs_no_verdict,
            );
        }

        #[test]
        fn the_parent_names_the_caller_cases() {
            fn a_hooks_frame_runs_as_its_registrant() {
                let Some(demo) = demo_bytes() else {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Demo,
                        "demo.wasm",
                    );
                    return;
                };
                let seen = Seen::default();
                let below = JudgeHead {
                    route: "hk:onChange".to_string(),
                    root: false,
                    caller: HookCaller::Registrant { hook: "hk:onChange".to_string() },
                    ..head(SiteKind::Action, OCTETS)
                };
                let frames = [judge(&below, b"x"), judge(&head(SiteKind::Action, OCTETS), b"framed ok"), reply()];
                let (pe, _d) = sited(&checked(&seen, true), &frames, STAY);
                let carols = DeployOptions { policy: Policy::default_for("carol"), ..opts() };
                pe.deploy("hk:onChange", &demo, carols).expect("deploy");
                assert_eq!(run(&pe).expect("accepted"), b"framed ok");
                assert_eq!(*seen.lock().unwrap(), vec![Some("carol".to_string()), Some("alice".to_string())]);
            }
            fn a_native_hooks_frame_runs_as_its_registrant() {
                let seen = Seen::default();
                let b = checked(&seen, true).register_native_verb(
                    "nh:onChange",
                    crate::NativeVerbSpec::new(VerbKind::Action, Policy::default_for("carol")),
                    Arc::new(|_: &mut crate::NativeCtx| Ok(Vec::new())),
                );
                let below = JudgeHead {
                    route: "nh:onChange".to_string(),
                    root: false,
                    caller: HookCaller::Registrant { hook: "nh:onChange".to_string() },
                    ..head(SiteKind::Action, OCTETS)
                };
                let frames = [judge(&below, b"x"), judge(&head(SiteKind::Action, OCTETS), b"framed ok"), reply()];
                let (pe, _d) = sited(&b, &frames, STAY);
                b.apply(&pe.inner);
                assert_eq!(run(&pe).expect("accepted"), b"framed ok");
                assert_eq!(*seen.lock().unwrap(), vec![Some("carol".to_string()), Some("alice".to_string())]);
            }
            fn a_hook_with_no_registrant_fails_its_frame_and_the_call_goes_on() {
                let seen = Seen::default();
                let below = JudgeHead {
                    route: "gone:onChange".to_string(),
                    root: false,
                    caller: HookCaller::Registrant { hook: "gone:onChange".to_string() },
                    ..head(SiteKind::Action, OCTETS)
                };
                let frames = [judge(&below, b"x"), judge(&head(SiteKind::Action, OCTETS), b"framed ok"), reply()];
                let (pe, _d) = sited(&checked(&seen, true), &frames, STAY);
                assert_eq!(run(&pe).expect("the call is served"), b"framed ok");
                assert_eq!(*seen.lock().unwrap(), vec![Some("alice".to_string())]);
            }
            fn a_store_that_cannot_read_the_hooks_record_changes_nothing() {
                let store = FaultStore::new(Arc::new(crate::store::MemStore::new()));
                let exec = WasmtimeExecutor::new(store.clone()).unwrap();
                let mut dv = uploaded(Vec::new());
                dv.policy = Policy::default_for("carol");
                exec.registry().insert("sf", "onChange", dv);
                store.fail_deployment_read("sf:onChange");
                let seen = Seen::default();
                let asked = asked("any:thing", SiteKind::Action);
                let mut site = ParentSite::new(registry(&checked(&seen, true)), &exec, asked);
                let below = JudgeHead {
                    route: "sf:onChange".to_string(),
                    root: false,
                    caller: HookCaller::Registrant { hook: "sf:onChange".to_string() },
                    ..head(SiteKind::Action, OCTETS)
                };
                let (_, payload) = judge(&below, b"x");
                let answer = site.answer(FrameType::Judge, payload, soon()).expect("answered");
                assert_eq!(verdict_of(answer), Verdict::Accepted);
                assert_eq!(*seen.lock().unwrap(), vec![Some("carol".to_string())]);
            }
            fn a_frame_the_parent_cannot_place_runs_no_hook() {
                let below = |hook: &str| JudgeHead {
                    root: false,
                    caller: HookCaller::Registrant { hook: hook.to_string() },
                    ..head(SiteKind::Action, OCTETS)
                };
                let bad = [
                    ("a hook route with no record", below("gone:onChange")),
                    ("a route that is no hook", below("any:thing")),
                    (
                        "a root on another route",
                        JudgeHead { route: "other:thing".into(), ..head(SiteKind::Action, OCTETS) },
                    ),
                    (
                        "a root under a registrant",
                        JudgeHead {
                            caller: HookCaller::Registrant { hook: "hk:onChange".into() },
                            ..head(SiteKind::Action, OCTETS)
                        },
                    ),
                ];
                for (what, head) in bad {
                    let seen = Seen::default();
                    let (pe, _d) = sited(&checked(&seen, true), &[judge(&head, b"framed ok"), reply()], STAY);
                    let got = run(&pe);
                    assert!(is_500(&got), "{what}: {got:?}");
                    assert!(seen.lock().unwrap().is_empty(), "{what}: a hook ran");
                }
            }
            crate::tests::test_support::run_cases!(
                a_hooks_frame_runs_as_its_registrant,
                a_native_hooks_frame_runs_as_its_registrant,
                a_hook_with_no_registrant_fails_its_frame_and_the_call_goes_on,
                a_store_that_cannot_read_the_hooks_record_changes_nothing,
                a_frame_the_parent_cannot_place_runs_no_hook,
            );
        }

        #[test]
        fn a_result_the_servers_record_does_not_allow_fails_cases() {
            fn a_root_of_another_kind_than_its_route() {
                let seen = Seen::default();
                let frames = [judge(&head(SiteKind::Function, OCTETS), b"framed ok"), reply()];
                let (pe, _d) = sited(&checked(&seen, true), &frames, STAY);
                let got = run(&pe);
                assert!(is_500(&got), "{got:?}");
                assert!(seen.lock().unwrap().is_empty(), "a hook ran");
            }
            fn the_control_a_composed_result_of_a_kind_its_route_had_before_a_redeploy() {
                let below = JudgeHead { root: false, ..head(SiteKind::Function, OCTETS) };
                let frames = [judge(&below, b"x"), judge(&head(SiteKind::Action, OCTETS), b"framed ok"), reply()];
                let seen = Seen::default();
                let (pe, _d) = sited(&checked(&seen, true), &frames, STAY);
                assert_eq!(run(&pe).expect("only the root's kind is held to the record"), b"framed ok");
                assert_eq!(seen.lock().unwrap().len(), 2, "both results are judged");
            }
            fn a_root_that_every_check_leaves_out() {
                let b = HostBuilder::new().register_site_check(
                    Scope::under("/"),
                    "v1",
                    Hook::new(|_: &SiteResult<'_>| true).skip([Skip::Actions]),
                );
                let frames = [judge(&head(SiteKind::Action, OCTETS), b"framed ok"), reply()];
                let (pe, _d) = sited(&b, &frames, STAY);
                let got = run(&pe);
                assert!(is_500(&got), "{got:?}");
                let (pe, _d) = sited(&b, &[reply()], STAY);
                assert_eq!(run(&pe).expect("the control: nothing to ask"), b"framed ok");
            }
            fn an_ok_reply_where_a_preparation_covers_an_action() {
                let b = HostBuilder::new().register_site_prepare("any:thing", "v1", |_: &mut PrepareCall<'_>| {
                    Some(Preparation::accept(|_| true))
                });
                let (pe, _d) = sited(&b, &[reply()], STAY);
                let got = run(&pe);
                assert!(is_500(&got), "{got:?}");
            }
            crate::tests::test_support::run_cases!(
                a_root_of_another_kind_than_its_route,
                the_control_a_composed_result_of_a_kind_its_route_had_before_a_redeploy,
                a_root_that_every_check_leaves_out,
                an_ok_reply_where_a_preparation_covers_an_action,
            );
        }

        #[test]
        fn a_redeploy_while_the_call_runs_changes_nothing() {
            let b = HostBuilder::new().register_site_check(
                Scope::under("/"),
                "v1",
                Hook::new(|_: &SiteResult<'_>| false).skip([Skip::Actions]),
            );
            // The worker answers only once the test says so.
            let script = "touch \"$0.started\"\nwhile [ ! -e \"$0.go\" ]; do sleep 0.01; done\ncat '{frames}'";
            let (pe, dir) = sited(&b, &[reply()], script);
            stored(&pe, "redo", |_| {});
            let pe = Arc::new(pe);
            let running = {
                let pe = pe.clone();
                std::thread::spawn(move || call(&pe, "any:redo", VerbKind::Action))
            };
            let started = dir.path().join("stub-worker.sh.started");
            let until = soon();
            while !started.exists() {
                assert!(std::time::Instant::now() < until, "the worker started");
                std::thread::sleep(Duration::from_millis(10));
            }
            stored(&pe, "redo", a_function);
            std::fs::write(dir.path().join("stub-worker.sh.go"), b"").unwrap();
            let got = running.join().unwrap();
            assert_eq!(got.expect("judged as the route was when the call started"), b"framed ok");
        }

        #[test]
        fn an_http_verb_called_with_no_http_entry_is_held_to_its_bytes_cases() {
            /// The reply, and the type recorded for it. The hooks are shown `a,b` as `text/csv`.
            fn ran(kind: SiteKind, body: &[u8], says: &str) -> (Result<Vec<u8>, InvokeError>, Option<String>) {
                let mut shown = head(kind, "text/csv");
                shown.route = "any:hv".to_string();
                if kind == SiteKind::Response {
                    (shown.status, shown.headers) = (Some(200), Some(Vec::new()));
                }
                let frames = [judge(&shown, b"a,b"), ok_reply(body, says)];
                let (pe, _d) = sited(&checked(&Seen::default(), true), &frames, STAY);
                stored(&pe, "hv", |dv| {
                    dv.http = Some(Default::default());
                    dv.produces = Some("text/plain".to_string());
                });
                let ctx = Arc::new(crate::request::RequestContext::new("POST", Vec::new()));
                let got = crate::request::with_request(ctx.clone(), || call(&pe, "any:hv", VerbKind::Action));
                (got, ctx.ran_produces())
            }
            fn the_type_is_the_one_the_hooks_were_shown() {
                // A worker reports the declared type; no word of its own is recorded either.
                for says in ["text/plain", "text/html"] {
                    let (got, recorded) = ran(SiteKind::Response, b"a,b", says);
                    assert_eq!(got.expect("accepted"), b"a,b", "{says}");
                    assert_eq!(recorded.as_deref(), Some("text/csv"), "{says}");
                }
            }
            fn other_bytes_fail() {
                let (got, _) = ran(SiteKind::Response, b"a,c", "text/plain");
                assert!(is_500(&got), "{got:?}");
            }
            fn a_frame_of_the_verbs_method_kind_fails() {
                let (got, _) = ran(SiteKind::Action, b"a,b", "text/csv");
                assert!(is_500(&got), "{got:?}");
            }
            crate::tests::test_support::run_cases!(
                the_type_is_the_one_the_hooks_were_shown,
                other_bytes_fail,
                a_frame_of_the_verbs_method_kind_fails,
            );
        }

        #[test]
        fn a_worker_that_ends_while_a_hook_runs_is_500() {
            let (release, held) = std::sync::mpsc::channel::<()>();
            let held = Mutex::new(held);
            let b = HostBuilder::new().register_site_check(
                Scope::under("/"),
                "v1",
                Hook::new(move |_: &SiteResult<'_>| {
                    let _ = held.lock().unwrap().recv_timeout(Duration::from_secs(30));
                    true
                }),
            );
            let frames = [judge(&head(SiteKind::Action, OCTETS), b"framed ok")];
            let (mut pe, _d) = sited(&b, &frames, "cat '{frames}'");
            pe.set_worker_timeout_ms(2000);
            let got = run(&pe);
            assert!(is_500(&got), "{got:?}");
            release.send(()).unwrap();
        }

        #[test]
        fn a_call_holds_a_bounded_number_of_preparations() {
            let b = HostBuilder::new().register_site_prepare("any:thing", "v1", |_: &mut PrepareCall<'_>| {
                Some(Preparation::accept(|_| true))
            });
            let exec = WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).unwrap();
            let asked = Asked { preparable: true, ..asked("any:thing", SiteKind::Function) };
            let mut site = ParentSite::new(registry(&b), &exec, asked);
            let ask = PrepareHead {
                id: 1,
                route: "any:thing".to_string(),
                root: true,
                caller: HookCaller::Request,
                left_ms: 20_000,
            };
            let payload = encode_prepare(&ask, b"").unwrap();
            let most = crate::wasm_exec::MAX_DEPTH * crate::wasm_exec::MAX_FANOUT as usize;
            for n in 0..most {
                let got = site.answer(FrameType::Prepare, payload.clone(), soon());
                assert!(got.is_ok(), "preparation {n}");
            }
            let over = site.answer(FrameType::Prepare, payload, soon());
            assert!(matches!(over, Err(ExchangeError::Violation(_))), "one past {most}");
        }

        #[test]
        fn a_preparation_ticket_cases() {
            const JSON: &str = "application/json";
            const BODY: &[u8] = b"{\"a\":1}";
            fn prepared(judged: &Arc<AtomicUsize>) -> HostBuilder {
                let judged = judged.clone();
                HostBuilder::new().register_site_prepare(
                    "any:prep",
                    "v1",
                    move |_: &mut crate::site_checks::PrepareCall<'_>| {
                        let judged = judged.clone();
                        Some(Preparation::accept(move |_| {
                            judged.fetch_add(1, Ordering::SeqCst);
                            true
                        }))
                    },
                )
            }
            fn prepare() -> Frame {
                let head = PrepareHead {
                    id: 1,
                    route: "any:prep".to_string(),
                    root: true,
                    caller: HookCaller::Request,
                    left_ms: 20_000,
                };
                (FrameType::Prepare, encode_prepare(&head, b"").unwrap())
            }
            fn with_ticket(ticket: Option<u64>) -> Frame {
                let route = "any:prep".to_string();
                judge(&JudgeHead { ticket, route, ..head(SiteKind::Function, JSON) }, BODY)
            }
            fn answered() -> Frame {
                ok_reply(BODY, JSON)
            }
            fn prepared_run(judged: &Arc<AtomicUsize>, frames: &[Frame]) -> Result<Vec<u8>, InvokeError> {
                let (pe, _d) = sited(&prepared(judged), frames, STAY);
                stored(&pe, "prep", a_function);
                call(&pe, "any:prep", VerbKind::Function)
            }
            fn a_held_ticket_judges_once() {
                let judged = Arc::default();
                let frames = [prepare(), with_ticket(Some(1)), answered()];
                assert_eq!(prepared_run(&judged, &frames).expect("accepted"), BODY);
                assert_eq!(judged.load(Ordering::SeqCst), 1);
            }
            fn an_unknown_reused_or_missing_ticket_fails() {
                let bad: [(&str, Vec<Frame>, usize); 3] = [
                    ("unknown", vec![prepare(), with_ticket(Some(7)), answered()], 0),
                    ("missing", vec![prepare(), with_ticket(None), answered()], 0),
                    ("reused", vec![prepare(), with_ticket(Some(1)), with_ticket(Some(1)), answered()], 1),
                ];
                for (what, frames, ran) in bad {
                    let judged = Arc::default();
                    let got = prepared_run(&judged, &frames);
                    assert!(is_500(&got), "{what}: {got:?}");
                    assert_eq!(judged.load(Ordering::SeqCst), ran, "{what}");
                }
            }
            crate::tests::test_support::run_cases!(
                a_held_ticket_judges_once,
                an_unknown_reused_or_missing_ticket_fails
            );
        }

        #[test]
        fn a_site_frame_the_parent_refuses_cases() {
            fn a_bad_frame_ends_the_call_and_runs_no_hook() {
                let mut wide = u32::try_from(SITE_HEAD_CAP + 1).unwrap().to_be_bytes().to_vec();
                wide.resize(SITE_HEAD_CAP + 5, b' ');
                let bad = [
                    ("no head", (FrameType::Judge, b"junk".to_vec())),
                    ("a head over its cap", (FrameType::Judge, wide)),
                    ("a stored object", judge(&head(SiteKind::Object, OCTETS), b"framed ok")),
                    ("an event", judge(&head(SiteKind::Event, OCTETS), b"framed ok")),
                    (
                        "a shape of no kind",
                        judge(&JudgeHead { status: Some(200), ..head(SiteKind::Action, OCTETS) }, b"framed ok"),
                    ),
                ];
                for (what, frame) in bad {
                    let seen = Seen::default();
                    let (pe, _d) = sited(&checked(&seen, true), &[frame, reply()], STAY);
                    let got = run(&pe);
                    assert!(is_500(&got), "{what}: {got:?}");
                    assert!(seen.lock().unwrap().is_empty(), "{what}: a hook ran");
                }
            }
            fn a_worker_that_exits_on_its_frame_fails_and_the_hook_is_not_run_again() {
                let calls = Arc::new(AtomicUsize::new(0));
                let ran = calls.clone();
                let b = HostBuilder::new().register_site_check(
                    Scope::under("/"),
                    "v1",
                    Hook::new(move |_: &SiteResult<'_>| {
                        ran.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(300));
                        true
                    }),
                );
                let frames = [judge(&head(SiteKind::Action, OCTETS), b"framed ok")];
                let (pe, _d) = sited(&b, &frames, "cat '{frames}'");
                let got = run(&pe);
                assert!(is_500(&got), "{got:?}");
                assert_eq!(calls.load(Ordering::SeqCst), 1);
            }
            fn the_request_names_the_scopes_ahead_of_itself() {
                let (pe, dir) = sited(&checked(&Seen::default(), true), &[], "exec cat > \"$0.in\"");
                let mut pe = pe;
                pe.set_worker_timeout_ms(1000);
                assert!(run(&pe).is_err());
                let sent = std::fs::read(dir.path().join("stub-worker.sh.in")).unwrap();
                assert_eq!(sent[4], FrameType::CheckedRequest.byte());
                let (scopes, time_ms, request) = decode_checked_request(sent[5..].to_vec()).expect("a checked request");
                assert_eq!(scopes.len(), 1);
                assert_eq!(time_ms, 0);
                let request: serde_json::Value = serde_json::from_slice(&request).unwrap();
                assert_eq!(request["root"], "any:thing");
            }
            crate::tests::test_support::run_cases!(
                a_bad_frame_ends_the_call_and_runs_no_hook,
                a_worker_that_exits_on_its_frame_fails_and_the_hook_is_not_run_again,
                the_request_names_the_scopes_ahead_of_itself,
            );
        }

        #[test]
        fn a_hook_past_the_kill_time_is_504_and_keeps_the_wasm_permit() {
            let (release, held) = std::sync::mpsc::channel::<()>();
            let held = Mutex::new(held);
            let calls = AtomicUsize::new(0);
            let b = HostBuilder::new().register_site_check(
                Scope::under("/"),
                "v1",
                Hook::new(move |_: &SiteResult<'_>| {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        let _ = held.lock().unwrap().recv_timeout(Duration::from_secs(30));
                    }
                    true
                }),
            );
            let frames = [judge(&head(SiteKind::Action, OCTETS), b"framed ok"), reply()];
            let (mut pe, _d) = sited(&b, &frames, OUTLIVE);
            pe.set_worker_timeout_ms(3000);
            let pe = Arc::new(pe);
            let limiter = Arc::new(tokio::sync::Semaphore::new(1));
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                let worker = pe.clone();
                let got = crate::invoke::run_wasm_blocking(&limiter, move || run(&worker)).await.unwrap();
                assert!(matches!(got, Err(InvokeError::Timeout)), "{got:?}");
                assert_eq!(limiter.available_permits(), 0, "the running hook holds the permit");
                release.send(()).unwrap();
                let freed = tokio::time::timeout(Duration::from_secs(10), limiter.acquire()).await;
                assert!(freed.is_ok(), "the permit returns with the hook");
                drop(freed);
                let worker = pe.clone();
                let next = crate::invoke::run_wasm_blocking(&limiter, move || run(&worker)).await.unwrap();
                assert_eq!(next.expect("the next call is served"), b"framed ok");
            });
        }

        #[test]
        fn a_hook_that_outlives_the_exchange_keeps_the_principal_slot() {
            let (release, held) = std::sync::mpsc::channel::<()>();
            let held = Mutex::new(held);
            let b = HostBuilder::new().register_site_check(
                Scope::under("/"),
                "v1",
                Hook::new(move |_: &SiteResult<'_>| {
                    let _ = held.lock().unwrap().recv_timeout(Duration::from_secs(30));
                    true
                }),
            );
            let frames = [judge(&head(SiteKind::Action, OCTETS), b"framed ok"), reply()];
            let (mut pe, _d) = sited(&b, &frames, OUTLIVE);
            pe.set_worker_timeout_ms(3000);
            let exec = WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).unwrap();
            let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
            let slots = Arc::new(crate::principal_inflight::PrincipalInflight::new(Some(1), None));
            let alice = Principal { subject: Some("alice".to_string()), ..Principal::anonymous() };
            let slot = slots.try_slot(&st, &alice).expect("the one slot");
            {
                let _lent = crate::invoke::lend_slot(&slot);
                let got = run(&pe);
                assert!(matches!(got, Err(InvokeError::Timeout)), "{got:?}");
            }
            drop(slot);
            assert!(slots.try_slot(&st, &alice).is_err(), "the running hook holds the slot");
            release.send(()).unwrap();
            let until = std::time::Instant::now() + Duration::from_secs(10);
            while slots.try_slot(&st, &alice).is_err() {
                assert!(std::time::Instant::now() < until, "the slot returns with the hook");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        /// What the worker answers its caller with, from the parent's verdict as it crosses the pipe.
        fn over_the_pipe(answer: crate::frames::Answer) -> InvokeError {
            let sent = encode_answer(answer, SITE_FRAME_CAP).unwrap().to_vec();
            match read_prepare_answer(decode_answer(sent).unwrap()).unwrap() {
                PrepareVerdict::Fault(kind) => kind.refusal(),
                _ => panic!("no fault in the answer"),
            }
        }

        #[test]
        fn a_read_refusal_crosses_the_pipe_unchanged() {
            use crate::wasm_exec::{list_fault_error, store_fault_answer, POLICY_UNRESOLVED_DETAIL};
            let read = |e: std::io::Error| store_fault_answer("read", &e);
            let refusals = [
                read(std::io::Error::other("disk")),
                read(crate::store::object_index_error(std::io::ErrorKind::Other, "objects.log".to_string())),
                InvokeError::Unavailable(POLICY_UNRESOLVED_DETAIL.to_string()),
                InvokeError::from(crate::registry::Unready::Rebuilding),
                list_fault_error(),
            ];
            for want in refusals {
                let kind = StoreFaultKind::of_read_fault(&want).expect("a kind");
                let got = over_the_pipe(prepare_answer(1, PrepareVerdict::Fault(kind)));
                assert_eq!(format!("{got:?}"), format!("{want:?}"));
            }
        }

        #[test]
        fn a_preparations_store_fault_is_answered_as_in_process() {
            use crate::store::{MemStore, Store};
            let store = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
            // The catalog states no policy of its own, so its read walks to `team`.
            let team = [("$owner", "admin"), ("$policy", r#"{"inherit":true,"read":["sub:alice"]}"#)];
            let below = [("$owner", "admin"), ("games", "cay")];
            for (path, attrs) in [("team", team), ("team/catalog", below)] {
                let attrs: crate::store::Attrs = attrs.into_iter().map(|(k, v)| (k.to_string(), v.into())).collect();
                store.put_attrs(path, &attrs).unwrap();
            }
            let b = HostBuilder::new().register_site_prepare("any:thing", "v1", |call: &mut PrepareCall<'_>| {
                let _ = call.read("team/catalog", "games", "admin");
                Some(Preparation::accept(|_| true))
            });
            let registry = registry(&b);
            let mut exec = WasmtimeExecutor::new(store.clone()).unwrap();
            exec.set_policy_inheritance(true);
            let alice = Principal { subject: Some("alice".to_string()), ..Principal::anonymous() };
            let deadline = || std::time::Instant::now() + Duration::from_secs(20);
            let in_process = || {
                let covering = registry.covering("any:thing", false).expect("covered");
                let judge = Judge { covering, route: "any:thing", caller: &alice, sender: None, asking: None };
                judge.prepare(&exec.site_ctx(), deadline()).map(|_| ())
            };
            in_process().expect("the control: the member is readable");
            for faulted in ["team/catalog", "team"] {
                store.fail_get_attrs(faulted);
                let want = in_process().expect_err(faulted);
                let asked = Asked { principal: alice.clone(), ..asked("any:thing", SiteKind::Action) };
                let mut site = ParentSite::new(registry.clone(), &exec, asked);
                let ask = PrepareHead {
                    id: 1,
                    route: "any:thing".to_string(),
                    root: true,
                    caller: HookCaller::Request,
                    left_ms: 20_000,
                };
                let payload = encode_prepare(&ask, b"").unwrap();
                let got = over_the_pipe(site.answer(FrameType::Prepare, payload, deadline()).expect("answered"));
                assert_eq!(format!("{got:?}"), format!("{want:?}"), "{faulted}");
                assert!(matches!(got, InvokeError::Unavailable(_)), "{faulted}: {got:?}");
                store.heal();
            }
        }

        #[test]
        fn an_http_answer_is_held_by_status_and_header_fields() {
            let b = checked(&Seen::default(), true);
            let exec = WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).unwrap();
            let rules = crate::http_verb::frame::FrameRules {
                kind: VerbKind::Action,
                verb_name: None,
                grant: crate::http_verb::response::RedirectGrant::None,
                listed_origins: Vec::new(),
                declared_types: Vec::new(),
                request_headers: Vec::new(),
                request_query: Vec::new(),
            };
            let http = Some((rules, "/act/any:thing".to_string()));
            let asked = |http| Asked { http, ..asked("/any:thing", SiteKind::Response) };
            let mut site = ParentSite::new(registry(&b), &exec, asked(http.clone()));
            let fields = vec![("content-language".to_string(), "en".to_string())];
            let answer = JudgeHead {
                status: Some(201),
                headers: Some(fields.clone()),
                ..head(SiteKind::Response, "text/plain")
            };
            let (_, payload) = judge(&answer, b"made");
            let kill_at = std::time::Instant::now() + Duration::from_secs(20);
            site.answer(FrameType::Judge, payload, kill_at).expect("judged");
            let check = |status: u16, fields: &[(String, String)], body: &[u8], media: &str| {
                site.check_reply(body, Some(media), Some((status, fields))).is_ok()
            };
            assert!(check(201, &fields, b"made", "text/plain"));
            assert!(!check(200, &fields, b"made", "text/plain"), "another status");
            assert!(!check(201, &[], b"made", "text/plain"), "a field dropped");
            let other = vec![("content-language".to_string(), "fr".to_string())];
            assert!(!check(201, &other, b"made", "text/plain"), "another value");
            assert!(!check(201, &fields, b"mad", "text/plain"), "other bytes");
            assert!(!check(201, &fields, b"made", "text/html"), "another type");
            assert!(site.check_reply(b"made", Some("text/plain"), None).is_err(), "no status at all");

            // A field the header rules refuse: no hook is shown the answer and no reply is served.
            let seen = Seen::default();
            let mut site = ParentSite::new(registry(&checked(&seen, true)), &exec, asked(http));
            let refused = JudgeHead {
                status: Some(200),
                headers: Some(vec![("set-cookie".to_string(), "a=b".to_string())]),
                ..head(SiteKind::Response, "text/plain")
            };
            let (_, payload) = judge(&refused, b"made");
            let answer = site.answer(FrameType::Judge, payload, soon()).expect("answered");
            assert_eq!(verdict_of(answer), Verdict::Failed);
            assert!(seen.lock().unwrap().is_empty(), "a hook ran");
            assert!(site.check_reply(b"made", Some("text/plain"), Some((200, &[]))).is_err());
        }
    }
}
