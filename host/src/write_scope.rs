//! The invocation write scope (ADR-0187): the `Restact-Write-Scope` request field bounds what one request may write.
//!
//! The value is an RFC 9651 List of 1 to 16 Strings (no parameters), each an object path as written after `/act/`, or the
//! single Token `none`. The scope only ever turns an allow into a deny: it is parsed here, from the request, and carried by
//! the host, never by a `Principal` or by a guest. This module holds the parser, the two request layers (the gate that
//! refuses a malformed or misplaced field before anything runs, and the layer that echoes an applied scope) and the data
//! plane's refusal of the request's own write.

use crate::*;
use std::sync::{Arc, OnceLock};

/// The request and response field, lowercase as `HeaderMap` keys it.
pub(crate) const FIELD: &str = "restact-write-scope";

/// The most members a scope may name. Fixed by the protocol, so no setting.
pub(crate) const MAX_MEMBERS: usize = 16;

/// The detail of every refusal; it names no stored value, so the answer is the same whatever is at the target.
pub(crate) const REFUSAL: &str = "outside this request's write scope";

/// The detail of the refusal of a typed connector call through a connector another owner holds; fixed, so it names no stored value.
pub(crate) const CONNECTOR_REFUSAL: &str = "a scoped request calls only a connector its caller owns";

/// The detail of the refusal to enter a frame that would run as another owner; fixed, so it names no stored value.
pub(crate) const SWITCH_REFUSAL: &str =
    "a scoped request does not enter a verb that runs with another owner's authority";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Members {
    /// The Token `none`: no write is admitted.
    NoWrites,
    /// Decoded object paths; a target is admitted when it equals one or lies beneath it.
    Prefixes(Vec<String>),
}

/// One parsed scope: its members and the canonical text the response echoes.
#[derive(Debug, Clone)]
pub(crate) struct WriteScope {
    members: Members,
    /// The canonical text of the members as received; the response echoes it and a worker re-parses it.
    pub(crate) echo: HeaderValue,
}

/// The scope one call tree runs under: what the frames beside it carry (ADR-0187). Computed once per tree from the
/// request's field and its root principal, never a field of `Principal` (a `runs_as=owner` switch builds a new one) and
/// never reachable by a guest, so no verb can widen, replace or drop it.
#[derive(Debug)]
pub(crate) struct TreeWriteScope {
    pub(crate) scope: Arc<WriteScope>,
    /// The scoping caller: the tree's root principal's REAL subject, never a pairwise one (ADR-0173).
    subject: Option<String>,
}

impl TreeWriteScope {
    pub(crate) fn new(scope: Arc<WriteScope>, root: &crate::auth::Principal) -> Self {
        Self { scope, subject: root.subject.clone() }
    }

    /// May a frame run with `owner`'s authority? Only the scoping caller's own. An anonymous scoped root has no
    /// subject, so it admits no owner (refuse-only: a host with no auth stores owner "anonymous", which a scoped
    /// anonymous caller still may not enter); it is still bound ([`Self::binds`], where `None` equals `None`).
    pub(crate) fn admits_owner(&self, owner: &str) -> bool {
        self.subject.as_deref() == Some(owner)
    }

    /// Is a frame running as `frame` bound by the scope? Its REAL subject is the scoping caller's. An anonymous root
    /// scopes the anonymous frames under it (`None` equals `None`), so a scoped anonymous caller is bounded as any other.
    pub(crate) fn binds(&self, frame: &crate::auth::Principal) -> bool {
        frame.subject == self.subject
    }

    /// Does the scope admit a write whose target is `path`?
    pub(crate) fn contains(&self, path: &str) -> bool {
        self.scope.contains(path)
    }
}

thread_local! {
    /// The scope of the root frame the next `Executor::invoke` on this thread starts.
    static INVOKE_WRITE_SCOPE: std::cell::RefCell<Option<Arc<WriteScope>>> = const { std::cell::RefCell::new(None) };
}

/// Run `f` (a synchronous `Executor::invoke`) so that the tree it starts carries `scope`. The `Executor` trait takes a
/// `Principal` only, so the scope reaches the executor on this thread, set and restored around the one invoke, as the
/// delegation actor does (ADR-0109 D4). `run_tree` reads it once into the root frame; every later frame, hook and worker
/// takes it from the frame it descends from, never from here.
pub(crate) fn with_invoke_write_scope<R>(scope: Option<Arc<WriteScope>>, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<Arc<WriteScope>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            INVOKE_WRITE_SCOPE.with(|c| *c.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(INVOKE_WRITE_SCOPE.with(|c| c.replace(scope)));
    f()
}

/// The scope the root frame of the invoke now starting on this thread carries.
pub(crate) fn invoke_write_scope() -> Option<Arc<WriteScope>> {
    INVOKE_WRITE_SCOPE.with(|c| c.borrow().clone())
}

/// What the request's field lines said.
#[derive(Debug, Clone)]
pub(crate) enum Parsed {
    Absent,
    Valid(Arc<WriteScope>),
    /// Refused `400 invalid-input`; the text is a fixed sentence that names no member.
    Malformed(&'static str),
}

const BAD_VALUE: &str = "Restact-Write-Scope is not a list of 1 to 16 object paths or the token none";
const BAD_MEMBER: &str = "a Restact-Write-Scope member is not an object path a client can address";
const TOO_MANY: &str = "Restact-Write-Scope names more than 16 paths";

impl WriteScope {
    /// Parse one field value (several field lines already joined with `, `, RFC 9651 4.2).
    pub(crate) fn parse_value(value: &str) -> Result<WriteScope, &'static str> {
        let b = value.as_bytes();
        // RFC 9651 4.2: only SP precedes the first item; OWS is allowed after it.
        let mut i = 0;
        while i < b.len() && b[i] == b' ' {
            i += 1;
        }
        if i == b.len() {
            return Err(BAD_VALUE);
        }
        if b[i] != b'"' {
            // The only bare item the field takes. A longer token, a parameter or a list after it is not `none`.
            return if value[i..].trim_end_matches([' ', '\t']) == "none" {
                Ok(WriteScope { members: Members::NoWrites, echo: HeaderValue::from_static("none") })
            } else {
                Err(BAD_VALUE)
            };
        }
        let mut raw: Vec<String> = Vec::new();
        loop {
            let (member, next) = parse_string(b, i).ok_or(BAD_VALUE)?;
            if raw.len() == MAX_MEMBERS {
                return Err(TOO_MANY);
            }
            raw.push(member);
            i = skip_ows(b, next);
            if i == b.len() {
                break;
            }
            // A parameter, an inner list or any other item after a member is not part of this shape.
            if b[i] != b',' {
                return Err(BAD_VALUE);
            }
            i = skip_ows(b, i + 1);
            if i == b.len() || b[i] != b'"' {
                return Err(BAD_VALUE);
            }
        }
        // The '/' is removed from the member as sent, before it is decoded, so `%2Fx` stays refused. The echo, a
        // worker and a stored record get the members without it.
        let raw: Vec<&str> = raw.iter().map(|m| crate::wasm_exec::without_leading_slash(m)).collect();
        let decoded = raw.iter().map(|m| decode_member(m)).collect::<Option<Vec<_>>>().ok_or(BAD_MEMBER)?;
        let text = raw.iter().map(|m| format!("\"{m}\"")).collect::<Vec<_>>().join(", ");
        let echo = HeaderValue::from_str(&text).map_err(|_| BAD_VALUE)?;
        Ok(WriteScope { members: Members::Prefixes(decoded), echo })
    }

    /// The text the scope crosses to a worker and into a stored record as; [`from_wire`] reads it back.
    pub(crate) fn wire_text(&self) -> String {
        String::from_utf8_lossy(self.echo.as_bytes()).into_owned()
    }

    /// Does the scope admit a write whose target is `path`? Segment-boundary prefix match, the one predicate a path-scoped
    /// sub-token uses (ADR-0092 D4).
    pub(crate) fn contains(&self, path: &str) -> bool {
        match &self.members {
            Members::NoWrites => false,
            Members::Prefixes(ps) => ps.iter().any(|p| crate::sub_tokens::in_scope(path, p)),
        }
    }
}

fn skip_ows(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
        i += 1;
    }
    i
}

/// An sf-string starting at `b[i]` (a double quote): the value and the index after the closing quote. Only the two
/// escapes RFC 9651 defines; a control byte or a byte outside printable ASCII ends the parse.
fn parse_string(b: &[u8], i: usize) -> Option<(String, usize)> {
    let mut out = String::new();
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'"' => return Some((out, j + 1)),
            b'\\' => match b.get(j + 1)? {
                c @ (b'"' | b'\\') => {
                    out.push(*c as char);
                    j += 2;
                }
                _ => return None,
            },
            c @ 0x20..=0x7e => {
                out.push(c as char);
                j += 1;
            }
            _ => return None,
        }
    }
    None
}

/// RFC 3986 `pchar` or `/`: what a path after `/act/` may be spelled with. A space, a brace or a quote is not.
fn is_path_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || b"-._~%!$&'()*+,;=:@/".contains(&c)
}

/// A member as the `/act/{*path}` extractor would see it (one percent-decode), if it names one concrete, addressable
/// object. A verb, a `*` and a `{...}` segment are refused: the scope names objects, as ADR-0108's `readers:` does.
fn decode_member(raw: &str) -> Option<String> {
    if !raw.bytes().all(is_path_byte) {
        return None;
    }
    let decoded = percent_encoding::percent_decode_str(raw).decode_utf8().ok()?;
    let concrete = !decoded.contains([':', '*', '{', '}']);
    (concrete && crate::wasm_exec::is_addressable_object_path(&decoded)).then(|| decoded.into_owned())
}

/// The scope a parent sent a worker, or one a stored record holds: absent, a scope, or text that is no scope. The reader
/// that gets the last refuses to run, so a caller's bound is never dropped for want of a parse.
pub(crate) fn from_wire(text: Option<&str>) -> Result<Option<Arc<WriteScope>>, &'static str> {
    text.map(|t| WriteScope::parse_value(t).map(Arc::new)).transpose()
}

/// Read the field from a request's headers: absent, a scope, or a refusal.
pub(crate) fn parse_headers(headers: &HeaderMap) -> Parsed {
    let mut lines = headers.get_all(FIELD).iter();
    let Some(first) = lines.next() else {
        return Parsed::Absent;
    };
    let mut joined = match first.to_str() {
        Ok(s) => s.to_string(),
        Err(_) => return Parsed::Malformed(BAD_VALUE),
    };
    for line in lines {
        match line.to_str() {
            Ok(s) => {
                joined.push_str(", ");
                joined.push_str(s);
            }
            Err(_) => return Parsed::Malformed(BAD_VALUE),
        }
    }
    match WriteScope::parse_value(&joined) {
        Ok(ws) => Parsed::Valid(Arc::new(ws)),
        Err(m) => Parsed::Malformed(m),
    }
}

/// The scope a reading route has applied, with the slot the response echo is read from. Set by [`gate_layer`].
#[derive(Clone)]
pub(crate) struct RequestWriteScope {
    pub(crate) scope: Arc<WriteScope>,
    slot: Option<EchoSlot>,
}

impl RequestWriteScope {
    /// A scope the `/mcp` facet read from a `tools/call`, echoing through the request's slot (none outside a router).
    pub(crate) fn new(scope: Arc<WriteScope>, slot: Option<EchoSlot>) -> Self {
        Self { scope, slot }
    }

    /// The route reads the field: the response to this request carries the echo from here on. Called before any
    /// outcome that is not the field's own `400`, so a `401`, `404` or `403` echoes too.
    pub(crate) fn applied(&self) {
        if let Some(slot) = &self.slot {
            let _ = slot.0.set(self.scope.echo.clone());
        }
    }
}

/// On a response replayed for an `Idempotency-Key`: the scope the original ran under (`None`: it ran unscoped). The echo
/// layer sends it in place of the replaying request's own, and sends it whether or not that request carried the field.
#[derive(Clone)]
pub(crate) struct ReplayedScope(pub(crate) Option<HeaderValue>);

/// Filled when a scope is applied; read by the outermost [`echo_layer`] once the response exists.
#[derive(Clone, Default)]
pub(crate) struct EchoSlot(Arc<OnceLock<HeaderValue>>);

/// Which kind of route a request matched, as far as the field is concerned.
enum Route {
    /// `/act/{*path}`: the dispatcher decides from the decoded path whether the route reads the field.
    Act,
    /// `/mcp`: the facet reads the field on a tool call.
    Facet,
    /// Every other route, the fallback and an unmatched path: no rule for the field, so it is refused.
    Other,
}

fn classify(req: &axum::extract::Request) -> Route {
    match req.extensions().get::<axum::extract::MatchedPath>().map(|m| m.as_str()) {
        Some("/act/{*path}") => Route::Act,
        _ if crate::server::dispatch::verb_alias_noun(req).is_some() => Route::Act,
        Some(p) if p == "/mcp" || p.starts_with("/mcp/") => Route::Facet,
        _ => Route::Other,
    }
}

fn refuse(detail: &'static str) -> Response {
    problem(StatusCode::BAD_REQUEST, "invalid-input", detail.into(), "")
}

/// A request whose field is malformed, or that carries it on a route that does not read it, is refused `400` before
/// authentication and before any work. Sits inside the transport guards so they keep precedence, and outside the body
/// budget so a refusal charges none.
pub(crate) async fn gate_layer(mut req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    if !req.headers().contains_key(FIELD) {
        return next.run(req).await;
    }
    match (classify(&req), parse_headers(req.headers())) {
        (Route::Other, _) => return refuse("this route does not take Restact-Write-Scope"),
        (Route::Act, Parsed::Malformed(m)) => return refuse(m),
        (Route::Act, Parsed::Valid(scope)) => {
            let slot = req.extensions().get::<EchoSlot>().cloned();
            req.extensions_mut().insert(RequestWriteScope { scope, slot });
        }
        // The facet decides per message; an absent field cannot reach here.
        (Route::Facet, _) | (Route::Act, Parsed::Absent) => {}
    }
    next.run(req).await
}

/// Outermost: stamps the applied scope on the response, and a `Vary` on a cacheable read that carries it. Present twice (the
/// router and the server stack); the outer one makes the slot, so a `504` built outside the router still echoes.
pub(crate) async fn echo_layer(mut req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    // Only a request that carries the field can fill a slot; the rest still meet a replayed record's scope below.
    if req.extensions().get::<EchoSlot>().is_some() {
        return next.run(req).await;
    }
    let slot = req.headers().contains_key(FIELD).then(|| {
        let slot = EchoSlot::default();
        req.extensions_mut().insert(slot.clone());
        slot
    });
    let safe_read = matches!(*req.method(), Method::GET | Method::HEAD);
    let mut resp = next.run(req).await;
    // A replay speaks for the original: its scope, or none, whatever the replaying request said.
    let applied = match resp.extensions().get::<ReplayedScope>() {
        Some(ReplayedScope(None)) => {
            resp.headers_mut().remove(FIELD);
            return resp;
        }
        Some(ReplayedScope(Some(v))) => Some(v.clone()),
        None => slot.and_then(|s| s.0.get().cloned()),
    };
    if let Some(v) = applied {
        resp.headers_mut().insert(FIELD, v);
        if safe_read && !no_store(resp.headers()) {
            vary_on_field(resp.headers_mut());
        }
    }
    resp
}

fn no_store(h: &HeaderMap) -> bool {
    h.get_all(axum::http::header::CACHE_CONTROL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.split(',').any(|d| d.trim().eq_ignore_ascii_case("no-store")))
}

/// Add the field to `Vary` unless it, or `*`, is already listed; other members keep their place.
fn vary_on_field(h: &mut HeaderMap) {
    let listed = h
        .get_all(axum::http::header::VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.split(',').any(|m| m.trim() == "*" || m.trim().eq_ignore_ascii_case(FIELD)));
    if !listed {
        h.append(axum::http::header::VARY, HeaderValue::from_static(FIELD));
    }
}

/// The request's own data-plane write (`PUT`, `PATCH`, `DELETE` of `path`) outside the scope is `403 forbidden`. Decided from the
/// path alone, before any stored state is read, so an existing, an absent and an unreadable object answer alike.
pub(crate) fn refuse_own_write(scope: &WriteScope, path: &str) -> Option<Response> {
    (!admits_write(scope, path)).then(|| invoke_error_to_problem(path, InvokeError::Forbidden(REFUSAL.into())))
}

/// Does the scope hold the request's own write of `path`: the predicate behind [`refuse_own_write`].
pub(crate) fn admits_write(scope: &WriteScope, path: &str) -> bool {
    scope.contains(path)
}

/// `Restact-Write-Scope` on a route that does not read it (a `:verb/<property>` request).
pub(crate) fn refuse_route() -> Response {
    refuse("this route does not take Restact-Write-Scope")
}
