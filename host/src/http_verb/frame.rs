//! The root HTTP frame carrier (ADR-0161 D8, D9): the request one frame sees, the sticky first
//! refusal and its precedence against a trap or limit, and the one content-type channel.
//!
//! The entry is explicit: the root frame reads the request the caller passed to `invoke_http`,
//! never the thread-local, which stays only the tree-wide collector. Every other frame, a
//! lifecycle hook fired inside the call included, sees the synthetic request of its kind.
//!
//! The same state holds what the frame's `response` setters stored. Each setter is checked at the
//! call through the pure rules of `response.rs` (D11) and the whole response again when the root
//! returns; the first refusal is sticky (D9).

use super::response::{self, AssembledResponse, RedirectGrant, ResponseRules};
use super::webhook::account::CostAccount;
use crate::request::RequestContext;
use crate::wasm_exec::{InvokeError, VerbKind};

/// Which request an entry stands for. Only a route entry carries header fields (ADR-0161 D12): the
/// others see the synthetic request whatever the caller passes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EntryKind {
    /// A `:verb` route request.
    Route,
    /// An accessor a data-plane request dispatched to.
    Accessor,
    /// The MCP facet's `call_function` and `call_action`.
    Facet,
}

/// The raw request a route entry carries until the record resolves: the header map and the server's
/// effective ceiling and deny, which `extract` reads (ADR-0161 D12).
#[derive(Clone)]
struct RouteRequest {
    raw: axum::http::HeaderMap,
    ceiling: std::sync::Arc<Vec<String>>,
    deny: std::sync::Arc<std::collections::BTreeSet<String>>,
}

impl std::fmt::Debug for RouteRequest {
    // The map holds credentials, so it is never printed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RouteRequest({} fields)", self.raw.len())
    }
}

/// What the edge hands `invoke_http`: the request's method and the account the quota check and
/// debit use. The header fields a verb sees are only those it declares (ADR-0161 D12): a route
/// entry holds the raw map until `extracted` selects them, after the record resolves.
#[derive(Clone, Debug)]
pub(crate) struct HttpEntry {
    method: String,
    cost_account: Option<CostAccount>,
    kind: EntryKind,
    request: Option<RouteRequest>,
    fields: Vec<(String, String)>,
    /// The request's decoded query, held by a route or accessor entry until `extracted` selects the declared
    /// pairs; the copy that travels no further holds none.
    raw_query: Option<std::sync::Arc<crate::query_params::ParsedQuery>>,
    /// The declared query pairs the root frame reads, in request order. Never the raw query (restactd#2206).
    query: Vec<(String, String)>,
    /// Set by the parent after a delivery passed every verify step (ADR-0161 D18); consumed at the root.
    verified: bool,
    /// The path and query of the request URL, which a route entry's relative `Location` resolves against.
    target: String,
    /// Who sent a verified delivery. Only site checks see it; the delivery runs as anonymous (ADR-0221 D5).
    sender: Option<std::sync::Arc<crate::Principal>>,
    /// An operator's own write that an accessor was handed without `run-accessor` (ADR-0031).
    operator_unchosen: bool,
}

impl HttpEntry {
    pub(crate) fn new(method: &str) -> Self {
        Self {
            method: method.to_string(),
            cost_account: None,
            kind: EntryKind::Route,
            request: None,
            fields: Vec::new(),
            raw_query: None,
            query: Vec::new(),
            verified: false,
            target: String::new(),
            sender: None,
            operator_unchosen: false,
        }
    }

    /// The request's path and query as the client sent them (this host's base-URL prefix is empty, ADR-0163).
    pub(crate) fn with_target(mut self, target: &str) -> Self {
        self.target = target.to_string();
        self
    }

    /// The path and query a route entry's request arrived with; empty for any other kind.
    pub(crate) fn target(&self) -> &str {
        &self.target
    }

    /// The path and query a relative `Location` resolves against in the entry's root frame: the request's own for a
    /// route entry, else the URL a request to `route` would have. The isolation parent resolves with this value, the
    /// unmasked form of its worker's.
    pub(crate) fn frame_target(&self, route: &str) -> String {
        if self.kind == EntryKind::Route {
            self.target.clone()
        } else {
            route_target(route)
        }
    }

    /// The request's decoded query, for `extracted` to admit (a route or accessor entry).
    /// Any other entry sees no query, whatever the caller passes.
    pub(crate) fn with_query(mut self, q: std::sync::Arc<crate::query_params::ParsedQuery>) -> Self {
        if matches!(self.kind, EntryKind::Route | EntryKind::Accessor) {
            self.raw_query = Some(q);
        }
        self
    }

    /// The declared pairs a worker's entry carries from the wire.
    pub(crate) fn with_declared_query(mut self, pairs: &[(String, String)]) -> Self {
        if matches!(self.kind, EntryKind::Route | EntryKind::Accessor) {
            self.query = pairs.to_vec();
        }
        self
    }

    /// The request's decoded query while the entry still holds it: what a gate that answers without running the
    /// verb admits against the record.
    pub(crate) fn raw_query(&self) -> Option<&std::sync::Arc<crate::query_params::ParsedQuery>> {
        self.raw_query.as_ref()
    }

    /// The declared query pairs a root frame reads, to ship to a worker.
    pub(crate) fn query(&self) -> &[(String, String)] {
        &self.query
    }

    /// A route entry carrying the request's raw header map for `extracted`.
    pub(crate) fn with_request(mut self, raw: &axum::http::HeaderMap, cfg: &super::HttpVerbsConfig) -> Self {
        if self.kind == EntryKind::Route {
            self.request =
                Some(RouteRequest { raw: raw.clone(), ceiling: cfg.ceiling.clone(), deny: cfg.deny.clone() });
        }
        self
    }

    /// An accessor a data-plane request dispatched to: the request's own method, the root for the
    /// response, and no route request, so it sees the synthetic request (ADR-0161 D8, D15).
    pub(crate) fn accessor(method: &str) -> Self {
        Self { kind: EntryKind::Accessor, ..Self::new(method) }
    }

    /// Mark an accessor entry as an operator's own write with no choice made (ADR-0031).
    pub(crate) fn with_operator_unchosen(mut self, unchosen: bool) -> Self {
        self.operator_unchosen = unchosen;
        self
    }

    /// The MCP facet's entry: the kind's method and no header fields, whatever a caller passes.
    pub(crate) fn facet(method: &str) -> Self {
        Self { kind: EntryKind::Facet, ..Self::new(method) }
    }

    /// The entry a worker rebuilds from the wire's kind and the pairs the parent extracted. An unknown
    /// kind is refused, never read as a route.
    pub(crate) fn from_wire(method: &str, kind: &str, fields: &[(String, String)]) -> Result<Self, String> {
        match kind {
            "http" => Ok(Self { fields: fields.to_vec(), ..Self::new(method) }),
            "accessor" => Ok(Self::accessor(method)),
            "facet" => Ok(Self::facet(method)),
            _ => Err("the worker received an HTTP entry of an unknown kind".to_string()),
        }
    }

    pub(crate) fn kind(&self) -> EntryKind {
        self.kind
    }

    pub(crate) fn wire_kind(&self) -> &'static str {
        match self.kind {
            EntryKind::Route => "http",
            EntryKind::Accessor => "accessor",
            EntryKind::Facet => "facet",
        }
    }

    /// The pairs a route entry hands its root frame, to ship to a worker.
    pub(crate) fn fields(&self) -> &[(String, String)] {
        &self.fields
    }

    /// A copy with the declared header fields selected from the raw request (ADR-0161 D12) and the query
    /// admitted against the record, which refuses an undeclared name. `kind` is the record's. The copy never
    /// holds the raw map or the raw query, so neither travels further.
    pub(crate) fn extracted(&self, decl: &super::HttpDecl, kind: VerbKind) -> Result<Self, InvokeError> {
        let fields = match (self.kind, &self.request) {
            (EntryKind::Route, Some(r)) => super::request::extract(decl, &r.ceiling, &r.deny, &r.raw)?,
            _ => self.fields.clone(),
        };
        let query = match &self.raw_query {
            Some(q) => crate::query_params::admit(kind, Some(decl), q)
                .map_err(|r| InvokeError::BadParameter { parameter: r.parameter, detail: r.detail })?,
            None => self.query.clone(),
        };
        Ok(Self { fields, query, ..self.unextracted() })
    }

    /// A copy that selected nothing: the entry for a caller the verb's execute policy does not admit, or a refused
    /// extraction, so the raw request and query go no further.
    pub(crate) fn unextracted(&self) -> Self {
        let selects = matches!((self.kind, &self.request), (EntryKind::Route, Some(_)));
        Self {
            method: self.method.clone(),
            cost_account: self.cost_account.clone(),
            kind: self.kind,
            request: None,
            fields: if selects { Vec::new() } else { self.fields.clone() },
            raw_query: None,
            query: if self.raw_query.is_some() { Vec::new() } else { self.query.clone() },
            verified: self.verified,
            target: self.target.clone(),
            sender: self.sender.clone(),
            operator_unchosen: self.operator_unchosen,
        }
    }

    /// The request context the run's tree-wide collector holds: a route entry keeps the request's
    /// header fields, any other entry none.
    pub(crate) fn request_context(&self, headers: Vec<(String, String)>) -> RequestContext {
        let mut ctx =
            RequestContext::new(&self.method, if self.kind == EntryKind::Route { headers } else { Vec::new() });
        ctx.operator_unchosen = self.operator_unchosen;
        ctx
    }

    /// The request's raw header fields, for a route entry that still holds them: what the verifier's
    /// scheme step reads whatever the ceiling says (ADR-0161 D17). Any other entry has none.
    pub(crate) fn raw_headers(&self) -> Option<&axum::http::HeaderMap> {
        self.request.as_ref().map(|r| &r.raw)
    }

    /// Mark the entry as a delivery that passed every verify step (ADR-0161 D18).
    pub(crate) fn with_verified(mut self) -> Self {
        self.verified = true;
        self
    }

    /// Whether the parent verified this delivery.
    pub(crate) fn verified(&self) -> bool {
        self.verified
    }

    /// Record who sent a verified delivery, for site checks alone.
    pub(crate) fn with_sender(mut self, sender: crate::Principal) -> Self {
        self.sender = Some(std::sync::Arc::new(sender));
        self
    }

    /// The sender of a verified delivery, if the edge recorded one.
    pub(crate) fn sender(&self) -> Option<&std::sync::Arc<crate::Principal>> {
        self.sender.as_ref()
    }

    /// Bill `account` instead of the caller's own label.
    pub(crate) fn with_account(mut self, account: CostAccount) -> Self {
        self.cost_account = Some(account);
        self
    }

    pub(crate) fn method(&self) -> &str {
        &self.method
    }

    /// An accessor answering a `GET` of a bare object path.
    pub(crate) fn is_bare_read(&self) -> bool {
        self.kind == EntryKind::Accessor && self.method == "GET"
    }

    /// An operator's own write that accessor dispatch handed over with no choice made.
    pub(crate) fn is_operator_unchosen(&self) -> bool {
        self.operator_unchosen
    }

    /// The entry's account, if the edge set one.
    pub(crate) fn account(&self) -> Option<&CostAccount> {
        self.cost_account.as_ref()
    }

    /// The account the tree pays: the entry's, else the caller's own label.
    pub(crate) fn cost_account(&self, caller_label: &str) -> CostAccount {
        self.cost_account.clone().unwrap_or_else(|| CostAccount::principal(caller_label))
    }
}

/// What `invoke_http` answers: the status, header fields and content type the edge writes, and the body.
#[derive(Clone, Debug)]
pub(crate) struct HttpOutcome {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

/// The status and header fields of one answer, as a site check is shown them.
pub(crate) struct HttpAnswer {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    /// The verb's own `Location` text, told only to the parent of a worker, which resolves it itself.
    pub location: Option<String>,
}

/// What a deployed HTTP verb's record fixes for its responses: kind, accessor, redirect grant,
/// the operator's listed origins and the content types it may set.
#[derive(Clone, Debug)]
pub(crate) struct FrameRules {
    pub kind: VerbKind,
    /// The verb's own name, which the status table keys an accessor's answers on.
    pub verb_name: Option<String>,
    pub grant: RedirectGrant,
    pub listed_origins: Vec<String>,
    pub declared_types: Vec<String>,
    /// The request header names the record declares (lowercased).
    pub request_headers: Vec<String>,
    /// The query parameter names the record declares, exact and case-sensitive.
    pub request_query: Vec<String>,
}

/// A guest-supplied name as an error detail shows it: at most 64 bytes, on a char boundary.
fn shown_name(name: &str) -> &str {
    let mut end = name.len().min(64);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

impl FrameRules {
    fn as_rules<'a>(&'a self, listed: &'a [&'a str], declared: &'a [&'a str]) -> ResponseRules<'a> {
        ResponseRules {
            kind: self.kind,
            accessor: self.verb_name.as_deref(),
            grant: self.grant,
            listed_origins: listed,
            declared_types: declared,
        }
    }
}

/// How the verb's own language spells the calls the frame refuses, so a detail names the call the
/// author wrote (ADR-0161 D6).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Spelling {
    Component,
    JavaScript,
    Python,
}

/// The calls whose refusal details name the caller's spelling.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum HttpCall {
    Method,
    SetStatus,
    SetHeader,
    SetContentType,
    RequestHeader,
    RequestQuery,
    RequestQueryAll,
}

impl Spelling {
    pub(crate) fn call(self, call: HttpCall) -> &'static str {
        use HttpCall::*;
        match (self, call) {
            (Self::Component, SetStatus) => "response.set-status",
            (Self::Component, SetHeader) => "response.set-header",
            (Self::Component, SetContentType) => "response.set-content-type",
            (Self::JavaScript, SetStatus) => "response.setStatus",
            (Self::JavaScript, SetHeader) => "response.setHeader",
            (Self::JavaScript, SetContentType) => "response.setContentType",
            (Self::Python, SetStatus) => "response.set_status",
            (Self::Python, SetHeader) => "response.set_header",
            (Self::Python, SetContentType) => "response.set_content_type",
            (_, Method) => "request.method",
            (_, RequestHeader) => "request.header",
            (Self::Component, RequestQuery) => "request.query",
            (Self::Component, RequestQueryAll) => "request.query-all",
            (Self::JavaScript, RequestQuery) => "request.query",
            (Self::JavaScript, RequestQueryAll) => "request.queryAll",
            (Self::Python, RequestQuery) => "request.query",
            (Self::Python, RequestQueryAll) => "request.query_all",
        }
    }
}

/// An `event.publish` an HTTP frame holds until its commit (ADR-0161 D10).
#[derive(Debug)]
pub(crate) struct BufferedEvent {
    pub topic: String,
    pub name: String,
    pub data: String,
    /// Set where nothing was stored at the topic: who to judge again after the commit (ADR-0223 D9).
    pub second_look: Option<std::sync::Arc<crate::policy::Publishing>>,
}

/// The marks an HTTP frame takes when it starts, so a late publish is judged against the moment the
/// frame began (ADR-0161 D10, ADR-0158 D7): the deletion mark and the reserved dispatch value `S0`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FrameMarks {
    pub deletion: u64,
    pub s0: u64,
}

/// One frame's HTTP state, carried on its `HostState`.
#[derive(Debug)]
pub(crate) struct HttpFrame {
    spelling: Spelling,
    root: bool,
    method: String,
    headers: Vec<(String, String)>,
    /// The declared query pairs of the request; only a route or accessor root holds any.
    query: Vec<(String, String)>,
    refusal: Option<String>,
    content_type: Option<String>,
    /// `None` for a verb deployed without `http=true`: its setters are refused.
    rules: Option<FrameRules>,
    status: Option<u16>,
    /// The fields the verb set, by lowercased name, in the order first set.
    response_headers: Vec<(String, String)>,
    /// The fields to send, as the assembled check stored them.
    sent_headers: Vec<(String, String)>,
    /// The events the verb published, in call order, held until the commit.
    events: Vec<BufferedEvent>,
    /// Taken at frame start for a frame that may publish; `None` for one that cannot.
    marks: Option<FrameMarks>,
    /// The path and query a relative `Location` resolves against: the request's own at a route entry's root,
    /// else the URL a request to the frame's own route would have, with no query.
    target: String,
    /// Whether the frame sees the request (a route entry's root), so its target is the request's.
    sees_request: bool,
}

impl HttpFrame {
    /// The root frame: the entry's request.
    pub(crate) fn root(entry: &HttpEntry) -> Self {
        let headers = if entry.kind == EntryKind::Route { entry.fields.clone() } else { Vec::new() };
        let query =
            if matches!(entry.kind, EntryKind::Route | EntryKind::Accessor) { entry.query.clone() } else { Vec::new() };
        let sees_request = entry.kind == EntryKind::Route;
        let target = if sees_request { entry.target.clone() } else { String::new() };
        Self { root: true, method: entry.method.clone(), headers, query, target, sees_request, ..Self::blank() }
    }

    /// The URL path a request to the frame's own route would have (`/act/<route>`), for a frame that sees
    /// the synthetic request; a route entry's root keeps the request's own target.
    pub(crate) fn with_route(mut self, route_path: &str) -> Self {
        if !self.sees_request {
            self.target = route_path.to_string();
        }
        self
    }

    /// Any other frame: the kind's method.
    pub(crate) fn synthetic(kind: VerbKind) -> Self {
        Self { root: false, method: kind.method().to_string(), ..Self::blank() }
    }

    fn blank() -> Self {
        Self {
            spelling: Spelling::Component,
            root: false,
            method: String::new(),
            headers: Vec::new(),
            query: Vec::new(),
            refusal: None,
            content_type: None,
            rules: None,
            status: None,
            response_headers: Vec::new(),
            sent_headers: Vec::new(),
            events: Vec::new(),
            marks: None,
            target: String::new(),
            sees_request: false,
        }
    }

    /// The deployed record's response rules; absent for a verb that is not an HTTP verb.
    pub(crate) fn with_rules(mut self, rules: Option<FrameRules>) -> Self {
        self.rules = rules;
        self
    }

    pub(crate) fn with_spelling(mut self, spelling: Spelling) -> Self {
        self.spelling = spelling;
        self
    }

    pub(crate) fn spelling(&self) -> Spelling {
        self.spelling
    }

    /// Whether this frame belongs to a verb deployed with `http=true` (ADR-0161 D9).
    pub(crate) fn is_http(&self) -> bool {
        self.rules.is_some()
    }

    /// A status of 400 or more is an error return for the commit: nothing persists and the buffered
    /// events are dropped, while the body is still served (ADR-0161 D9).
    pub(crate) fn discards_commit(&self) -> bool {
        self.is_http() && self.status.is_some_and(|s| s >= 400)
    }

    /// The failure a frame that is not the entry's root answers with a status of 400 or more: the
    /// draft's composition table maps the status to a code, and the header fields and content type
    /// are dropped (ADR-0161 D15). The root keeps its status for the edge.
    pub(crate) fn failed_outcome(&self) -> Option<InvokeError> {
        let status = self.status.filter(|s| *s >= 400 && self.is_http() && !self.root)?;
        let code = match status {
            403 => "forbidden",
            404 | 410 => "not-found",
            409 => "conflict",
            _ => "invalid-input",
        };
        Some(InvokeError::Guest { code: code.to_string(), message: format!("the verb answered {status}") })
    }

    /// The content type the verb set, if it set one.
    pub(crate) fn content_type(&self) -> Option<&str> {
        self.content_type.as_deref()
    }

    /// What a site check is shown of an answer of type `media_type`: the status, and the header fields as they go
    /// out (ADR-0221 D5). A composed frame's fields are not sent, so they are shown as set.
    pub(crate) fn shown_answer(&self, media_type: Option<&str>) -> HttpAnswer {
        let headers = if self.root {
            let sent_as = media_type.unwrap_or("application/octet-stream");
            let shown = |name: &str, value: &str| match name {
                "content-disposition" => crate::http_util::sent_disposition(sent_as, value),
                _ => value.to_string(),
            };
            self.sent_headers.iter().map(|(n, v)| (n.clone(), shown(n, v))).collect()
        } else {
            self.response_headers.clone()
        };
        HttpAnswer { status: self.status.unwrap_or(200), headers, location: None }
    }

    /// What a worker tells its parent of an answer: the fields as stored, which the parent builds the root's sent
    /// fields from as it does the reply's.
    pub(crate) fn told_answer(&self) -> HttpAnswer {
        let (headers, location) = if self.root {
            (self.sent_headers.clone(), self.location_text())
        } else {
            (self.response_headers.clone(), None)
        };
        HttpAnswer { status: self.status.unwrap_or(200), headers, location }
    }

    /// The verb's own text of its `Location`.
    fn location_text(&self) -> Option<String> {
        self.response_headers.iter().find(|(n, _)| n == "location").map(|(_, v)| v.clone())
    }

    pub(crate) fn set_marks(&mut self, marks: FrameMarks) {
        self.marks = Some(marks);
    }

    pub(crate) fn marks(&self) -> Option<FrameMarks> {
        self.marks
    }

    /// Hold an event the call checked, to publish after the commit (ADR-0161 D10).
    pub(crate) fn buffer_event(
        &mut self,
        topic: String,
        name: String,
        data: String,
        second_look: Option<std::sync::Arc<crate::policy::Publishing>>,
    ) {
        self.events.push(BufferedEvent { topic, name, data, second_look });
    }

    pub(crate) fn take_events(&mut self) -> Vec<BufferedEvent> {
        std::mem::take(&mut self.events)
    }

    pub(crate) fn method(&self) -> &str {
        &self.method
    }

    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers.iter().find(|(k, _)| *k == name).map(|(_, v)| v.as_str())
    }

    /// The values the request sent for the declared query parameter `name`, in request order.
    fn query_values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.query.iter().filter(move |(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    /// `request.header`: a declared name reads the pair the root frame was handed, or none (every other
    /// frame holds no pairs); any other name, and every name for a verb that is not an HTTP verb, is an
    /// error naming the call and the declaration it needs, never a request value (ADR-0161 D6, D12).
    pub(crate) fn call_header(&self, name: &str) -> Result<Option<String>, String> {
        let call = self.spelling.call(HttpCall::RequestHeader);
        let shown = shown_name(name);
        match &self.rules {
            None => Err(format!("{call}('{shown}') is available only to a verb deployed with http=true that declares the header in request_headers")),
            Some(r) if !r.request_headers.iter().any(|d| d.eq_ignore_ascii_case(name)) => {
                Err(format!("{call}('{shown}') is available only to a verb that declares the header in request_headers"))
            }
            Some(_) => Ok(self.header(name).map(str::to_string)),
        }
    }

    /// `request.query` (`query-all` with `all`): the values of a declared parameter this frame was handed,
    /// none when it saw no request or the request lacks the name. A name the verb did not declare, and every
    /// name for a verb that is not an HTTP verb, is an error and never a request value (ADR-0161 D6).
    fn query_read<'a>(&'a self, name: &'a str, all: bool) -> Result<impl Iterator<Item = &'a str>, String> {
        let call = self.spelling.call(if all { HttpCall::RequestQueryAll } else { HttpCall::RequestQuery });
        let shown = shown_name(name);
        match &self.rules {
            None => Err(format!("{call}('{shown}') is available only to a verb deployed with http=true that declares the parameter in request_query")),
            Some(r) if !r.request_query.iter().any(|d| d == name) => {
                Err(format!("{call}('{shown}') is available only to a verb that declares the parameter in request_query"))
            }
            Some(_) => Ok(self.query_values(name)),
        }
    }

    pub(crate) fn call_query(&self, name: &str) -> Result<Option<String>, String> {
        self.query_read(name, false).map(|mut v| v.next().map(str::to_string))
    }

    pub(crate) fn call_query_all(&self, name: &str) -> Result<Vec<String>, String> {
        self.query_read(name, true).map(|v| v.map(str::to_string).collect())
    }

    /// Keep the first refusal; a later one never replaces it.
    pub(crate) fn refuse(&mut self, detail: &str) {
        self.refusal.get_or_insert_with(|| detail.to_string());
    }

    pub(crate) fn refusal(&self) -> Option<&str> {
        self.refusal.as_deref()
    }

    /// The frame's result with the refusal applied: a success or the guest's own error becomes
    /// `invalid-verb-response`; a trap or a limit outcome keeps precedence (D9).
    pub(crate) fn settle(&self, r: Result<Vec<u8>, InvokeError>) -> Result<Vec<u8>, InvokeError> {
        match (r, self.refusal.as_ref()) {
            (Ok(_) | Err(InvokeError::Guest { .. }), Some(detail)) => {
                Err(InvokeError::Refused { code: "invalid-verb-response".to_string(), detail: detail.clone() })
            }
            (r, _) => r,
        }
    }

    /// `response.setStatus`: check at the call, store, or refuse (sticky). Returns the detail on refusal.
    pub(crate) fn call_set_status(&mut self, status: u16) -> Result<(), String> {
        let call = self.spelling.call(HttpCall::SetStatus);
        let Some(r) = self.rules.as_ref() else { return Err(self.reject_plain(call)) };
        match response::check_status(r.kind, r.verb_name.as_deref(), r.grant, status) {
            Ok(()) => {
                self.status = Some(status);
                Ok(())
            }
            Err(e) => Err(self.reject(&format!("{call}({status}): {}", e.detail))),
        }
    }

    /// `response.setHeader`: the field is checked at the call and replaces an earlier one by name.
    pub(crate) fn call_set_header(&mut self, name: &str, value: &str) -> Result<(), String> {
        let call = self.spelling.call(HttpCall::SetHeader);
        let Some(r) = self.rules.as_ref() else { return Err(self.reject_plain(call)) };
        let (listed, declared) = (strs(&r.listed_origins), strs(&r.declared_types));
        let base = response::LocationBase::Target(&self.target);
        match response::validate_header_with(&r.as_rules(&listed, &declared), name, value, base) {
            Ok(_) => {
                let lower = name.to_ascii_lowercase();
                match self.response_headers.iter_mut().find(|(n, _)| *n == lower) {
                    Some(slot) => slot.1 = value.to_string(),
                    None => self.response_headers.push((lower, value.to_string())),
                }
                Ok(())
            }
            Err(e) => Err(self.reject(&format!("{call}('{}'): {}", response::printable(name), e.detail))),
        }
    }

    /// `response.setContentType`: must be one the verb declares.
    pub(crate) fn call_set_content_type(&mut self, value: &str) -> Result<(), String> {
        let call = self.spelling.call(HttpCall::SetContentType);
        let Some(r) = self.rules.as_ref() else { return Err(self.reject_plain(call)) };
        let declared = strs(&r.declared_types);
        match response::check_content_type(value, &declared) {
            Ok(()) => {
                self.content_type = Some(value.to_string());
                Ok(())
            }
            Err(e) => Err(self.reject(&format!("{call}: {}", e.detail))),
        }
    }

    fn reject_plain(&mut self, call: &str) -> String {
        self.reject(&format!("{call} is available only to a verb deployed with http=true"))
    }

    /// Record the refusal (the first one stays) and return the detail for the guest.
    fn reject(&mut self, detail: &str) -> String {
        self.refuse(detail);
        detail.to_string()
    }

    /// The root's whole response, checked as the frame returns with `body_len` bytes of payload.
    /// A refusal is recorded; otherwise the stored fields are kept for the outcome.
    pub(crate) fn assemble(&mut self, body_len: usize) {
        let (true, None, Some(r)) = (self.root, &self.refusal, &self.rules) else { return };
        let (listed, declared) = (strs(&r.listed_origins), strs(&r.declared_types));
        let resp = AssembledResponse {
            status: self.status.unwrap_or(200),
            headers: &self.response_headers,
            content_type: self.content_type.as_deref(),
            body_len,
        };
        match response::check_response_with(
            &r.as_rules(&listed, &declared),
            &resp,
            response::LocationBase::Target(&self.target),
        ) {
            Ok(sent) => self.sent_headers = sent,
            Err(e) => self.refuse(&e.detail),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_content_type(&mut self, value: &str) {
        self.content_type = Some(value.to_string());
    }

    /// When the root frame returns successfully, hand its response to the one channel the edge
    /// reads (D8). A failed frame never calls this, so it leaves the channel empty.
    pub(crate) fn finish_root(&self, ctx: &RequestContext) {
        if !self.root {
            return;
        }
        if let Some(ct) = &self.content_type {
            ctx.set_content_type(ct.clone());
        }
        ctx.set_http_response(self.status.unwrap_or(200), self.sent_headers.clone());
        ctx.set_location_text(self.location_text());
    }
}

/// The path of the URL a request to `route` (decoded, as the registry holds it) would have. An object path may hold
/// any character but an `@` segment, so `?`, `#`, `%` and `\` are escaped: left raw they would start a query, a
/// fragment or an escape, and a relative `Location` would resolve against another URL than the client's.
pub(crate) fn route_target(route: &str) -> String {
    // The MCP resource-uri set plus what the WHATWG parser reads as a separator or rewrites.
    const SET: &percent_encoding::AsciiSet =
        &crate::mcp_facet::PATH_SET.add(b'\\').add(b'|').add(b'[').add(b']').add(b'^');
    format!("/act/{}", percent_encoding::utf8_percent_encode(route, SET))
}

fn strs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}
