//! The parent's end of the site checks under process isolation: every hook runs here, and the root's reply is held to
//! what the hooks accepted (ADR-0221). A worker's frame names no caller and settles no rule.

use std::collections::HashMap;
use std::sync::mpsc::{sync_channel, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::judge::{self, Judge};
use super::prepare::Prepared;
use super::registry::SiteRegistry;
use super::{SiteKind, Skip, RESULT_REFUSED_CODE};
use crate::frames::site::{
    decode_judge, decode_prepare, encode_checked_request, judge_answer, prepare_answer, HookCaller, JudgeHead,
    PrepareVerdict, Verdict,
};
use crate::frames::{Answer, ExchangeError, FrameError, FrameType};
use crate::http_verb::frame::{FrameRules, HttpAnswer};
use crate::process_exec::{accept_response, StoreFaultKind, WireHttp};
use crate::wasm_exec::{registrant_principal, split_route, InvokeError, WasmtimeExecutor};
use crate::Principal;

/// What the parent itself knows of the request whose worker asks.
pub(crate) struct Asked {
    pub(crate) route: String,
    /// A `GET` of the bare object, so `:get` rules cover the accessor's `:list`.
    pub(crate) bare_read: bool,
    pub(crate) principal: Principal,
    /// Who sent the webhook delivery the request serves.
    pub(crate) sender: Option<Arc<Principal>>,
    /// What the reply of an HTTP verb is accepted by: its record's rules and the target a relative `Location`
    /// resolves against. `None` when the request serves no status or header fields.
    pub(crate) http: Option<(FrameRules, String)>,
}

/// The predicates of one preparation, held here since a closure cannot cross the pipe.
struct Ticket {
    route: String,
    root: bool,
    prepared: Prepared,
}

/// What the hooks last said of a root answer.
enum Root {
    Unjudged,
    NotAccepted,
    Accepted(Accepted),
}

/// The root result the hooks accepted.
struct Accepted {
    len: usize,
    sha256: String,
    /// `None` for an HTTP verb's answer that serves no type of its own.
    media_type: Option<String>,
    status: Option<u16>,
    headers: Option<Vec<(String, String)>>,
}

/// What a `judge` frame puts to the hooks.
enum Judged {
    Function,
    Action,
    Response(HttpAnswer),
    Error { code: String, message: String },
}

/// The hooks of one worker exchange.
pub(crate) struct ParentSite<'a> {
    registry: Arc<SiteRegistry>,
    exec: &'a WasmtimeExecutor,
    asked: Asked,
    tickets: HashMap<u64, Ticket>,
    issued: u64,
    root: Root,
}

impl<'a> ParentSite<'a> {
    pub(crate) fn new(registry: Arc<SiteRegistry>, exec: &'a WasmtimeExecutor, mut asked: Asked) -> Self {
        asked.route = asked.route.trim_start_matches('/').to_string();
        Self { registry, exec, asked, tickets: HashMap::new(), issued: 0, root: Root::Unjudged }
    }

    /// The head of the `checked request` frame that `request` follows.
    pub(crate) fn checked_request(&self, request: &[u8]) -> Result<Vec<u8>, FrameError> {
        encode_checked_request(&self.registry.scopes(), self.registry.time_ms(), request)
    }

    /// Answers one `judge` or `prepare`; `kill_at` is when the worker is killed.
    pub(crate) fn answer(
        &mut self,
        ty: FrameType,
        payload: Vec<u8>,
        kill_at: Instant,
    ) -> Result<Answer, ExchangeError> {
        match ty {
            FrameType::Judge => self.judge(payload, kill_at),
            FrameType::Prepare => self.prepare(payload, kill_at),
            _ => Err(violation("not a site frame")),
        }
    }

    fn judge(&mut self, payload: Vec<u8>, kill_at: Instant) -> Result<Answer, ExchangeError> {
        let (head, bytes) = decode_judge(payload).map_err(ExchangeError::Frame)?;
        let (mut judged, bytes) = judged(&head, bytes)?;
        let (caller, sender) = self.who(&head.route, head.root, &head.caller)?;
        let bare_read = head.root && self.asked.bare_read;
        let prepares = match self.registry.covering(&head.route, bare_read) {
            Some(covering) => covering.prepares(),
            None => return Err(violation("no rule covers the frame's route")),
        };
        let prepared = match (head.kind, head.ticket) {
            (SiteKind::Function, ticket) if prepares => {
                let held = ticket.and_then(|n| self.tickets.remove(&n));
                let held = held.filter(|t| t.route == head.route && t.root == head.root);
                held.ok_or_else(|| violation("no preparation holds that ticket"))?.prepared
            }
            (_, None) => Prepared::default(),
            _ => return Err(violation("a ticket on a frame that takes none")),
        };
        let served = crate::invoke::served_media_type(Some(&head.media_type)).to_string();
        // The hooks see the root's fields as the request gets them, built as the reply is accepted.
        if let (true, Judged::Response(answer), Some((rules, target))) = (head.root, &mut judged, &self.asked.http) {
            let told = WireHttp {
                status: answer.status,
                headers: std::mem::take(&mut answer.headers),
                content_type: None,
                location: head.location.clone(),
            };
            let Ok(sent) = accept_response(rules, target, &told, bytes.len()) else {
                self.root = Root::NotAccepted;
                return Ok(judge_answer(head.id, Verdict::Failed));
            };
            answer.headers = shown(&sent.headers, &served);
        }
        // Kept of a root's answer to hold the reply to it.
        let root_answer = head.root.then_some(&judged).and_then(|judged| {
            let (media_type, status, headers) = match judged {
                Judged::Error { .. } => return None,
                Judged::Response(a) if self.asked.http.is_some() => {
                    (Some(served), Some(a.status), Some(a.headers.clone()))
                }
                Judged::Response(_) => (None, None, None),
                Judged::Function | Judged::Action => (Some(served), None, None),
            };
            let (len, sha256) = (bytes.len(), crate::store::sha256_hex(&bytes));
            Some(Accepted { len, sha256, media_type, status, headers })
        });
        let deadline = hook_deadline(head.left_ms, kill_at);
        let registry = self.registry.clone();
        let (route, media_type) = (head.route, head.media_type);
        let verdict = on_helper(kill_at, move || {
            let Some(covering) = registry.covering(&route, bare_read) else { return Verdict::Failed };
            let route = route.trim_start_matches('/');
            let judge = Judge { covering, route, caller: &caller, sender: sender.as_deref(), asking: None };
            let media_type = Some(media_type.as_str());
            verdict(match &judged {
                Judged::Function => judge.function(&bytes, media_type, deadline, prepared),
                Judged::Action => judge.action(&bytes, media_type, deadline).map(drop),
                Judged::Response(answer) => judge.response(&bytes, media_type, answer, deadline).map(drop),
                Judged::Error { code, message } => judge.error(code, message, deadline),
            })
        })?
        .unwrap_or(Verdict::Failed);
        if let Some(answer) = root_answer {
            self.root = if verdict == Verdict::Accepted { Root::Accepted(answer) } else { Root::NotAccepted };
        }
        Ok(judge_answer(head.id, verdict))
    }

    fn prepare(&mut self, payload: Vec<u8>, kill_at: Instant) -> Result<Answer, ExchangeError> {
        // A preparation is not shown the input, so the frame's tail goes unread.
        let (head, _) = decode_prepare(payload).map_err(ExchangeError::Frame)?;
        let (caller, sender) = self.who(&head.route, head.root, &head.caller)?;
        let bare_read = head.root && self.asked.bare_read;
        if !self.registry.covering(&head.route, bare_read).is_some_and(|c| c.prepares()) {
            return Err(violation("no preparation covers the frame's route"));
        }
        let deadline = hook_deadline(head.left_ms, kill_at);
        let registry = self.registry.clone();
        let exec = self.exec.site_ctx();
        let route = head.route.clone();
        let said = on_helper(kill_at, move || {
            let covering = registry.covering(&route, bare_read).ok_or_else(judge::check_failed)?;
            let route = route.trim_start_matches('/');
            let judge = Judge { covering, route, caller: &caller, sender: sender.as_deref(), asking: None };
            judge.prepare(&exec, deadline)
        })?;
        let verdict = match said {
            Some(Ok((input, prepared))) => {
                self.issued += 1;
                let ticket = self.issued;
                let max_bytes = prepared.max_bytes;
                self.tickets.insert(ticket, Ticket { route: head.route, root: head.root, prepared });
                PrepareVerdict::Accepted { input: input.map(Arc::from), max_bytes, ticket }
            }
            Some(Err(InvokeError::Timeout)) => PrepareVerdict::Late,
            Some(Err(InvokeError::Refused { code, .. })) if code == RESULT_REFUSED_CODE => PrepareVerdict::Refused,
            Some(Err(InvokeError::Refused { code, .. })) if code == "payload-too-large" => PrepareVerdict::TooLarge,
            Some(Err(e)) => StoreFaultKind::of_read_fault(&e).map_or(PrepareVerdict::Failed, PrepareVerdict::Fault),
            None => PrepareVerdict::Failed,
        };
        Ok(prepare_answer(head.id, verdict))
    }

    /// The caller and sender the hooks see for a frame. A root claim has to be the request's own frame.
    fn who(
        &self,
        route: &str,
        root: bool,
        caller: &HookCaller,
    ) -> Result<(Principal, Option<Arc<Principal>>), ExchangeError> {
        if root && (route.trim_start_matches('/') != self.asked.route || *caller != HookCaller::Request) {
            return Err(violation("a root frame that is not the request's"));
        }
        match caller {
            HookCaller::Request => Ok((self.asked.principal.clone(), self.asked.sender.clone())),
            HookCaller::Registrant { hook } => Ok((self.registrant(hook)?, None)),
        }
    }

    /// Whose authority the hook at `route` runs under, read from the parent's own record.
    fn registrant(&self, route: &str) -> Result<Principal, ExchangeError> {
        let (_, verb) = split_route(route);
        let hook = matches!(verb, "onCreate" | "onChange" | "onDelete");
        let pinned = hook.then(|| crate::process_exec::deployment_pin(self.exec, route).ok().flatten()).flatten();
        pinned
            .map(|p| registrant_principal(&p.rec.policy().owner))
            .ok_or_else(|| violation("no registrant for the hook route"))
    }

    /// Whether the hooks accepted exactly this reply for the root. `kind` is the parent's reading of the route, and
    /// `http` the status and header fields of an HTTP verb's answer.
    pub(crate) fn check_reply(
        &self,
        kind: SiteKind,
        bytes: &[u8],
        media_type: Option<&str>,
        http: Option<(u16, &[(String, String)])>,
    ) -> Result<(), InvokeError> {
        let served = crate::invoke::served_media_type(media_type);
        let sent_as = media_type.unwrap_or("application/octet-stream");
        let same = match &self.root {
            Root::Accepted(a) => {
                let fields = match (&a.headers, a.status, http) {
                    (None, None, None) => true,
                    (Some(accepted), Some(status), Some((sent, headers))) => {
                        status == sent && accepted.iter().eq(shown(headers, sent_as).iter())
                    }
                    _ => false,
                };
                fields
                    && a.media_type.as_deref().is_none_or(|m| m == served)
                    && a.len == bytes.len()
                    && a.sha256 == crate::store::sha256_hex(bytes)
            }
            Root::Unjudged => !self.judges_root(kind),
            // A refused answer stays refused, whatever the parent reads the route as.
            Root::NotAccepted => false,
        };
        if same {
            return Ok(());
        }
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_WORKER,
            "a worker's reply is not the answer the site checks accepted"
        );
        Err(judge::check_failed())
    }

    /// Whether any hook rules an answer of `kind` at the request's route.
    fn judges_root(&self, kind: SiteKind) -> bool {
        let Some(covering) = self.registry.covering(&self.asked.route, self.asked.bare_read) else { return false };
        let skip = match kind {
            SiteKind::Action => Some(Skip::Actions),
            SiteKind::Response => Some(Skip::Responses),
            _ => None,
        };
        let judged = covering.hooks(kind, skip).next().is_some();
        judged
    }
}

/// The header fields as the hooks were shown them.
fn shown(headers: &[(String, String)], sent_as: &str) -> Vec<(String, String)> {
    let value = |name: &str, value: &str| match name.eq_ignore_ascii_case("content-disposition") {
        true => crate::http_util::sent_disposition(sent_as, value),
        false => value.to_string(),
    };
    headers.iter().map(|(n, v)| (n.clone(), value(n, v))).collect()
}

fn violation(why: &'static str) -> ExchangeError {
    ExchangeError::Violation(why)
}

/// The frame's own time, never past the worker's kill.
fn hook_deadline(left_ms: u64, kill_at: Instant) -> Instant {
    Instant::now().checked_add(Duration::from_millis(left_ms)).map_or(kill_at, |end| end.min(kill_at))
}

/// What the head says is judged; a head that says it in no kind's shape ends the exchange.
fn judged(head: &JudgeHead, bytes: Vec<u8>) -> Result<(Judged, Vec<u8>), ExchangeError> {
    let bad = || violation("a judge frame of no kind's shape");
    let judged = match (head.kind, head.status, &head.headers, &head.code) {
        _ if head.location.is_some() && head.kind != SiteKind::Response => return Err(bad()),
        (SiteKind::Function, None, None, None) => Judged::Function,
        (SiteKind::Action, None, None, None) => Judged::Action,
        (SiteKind::Response, Some(status), Some(headers), None) => {
            Judged::Response(HttpAnswer { status, headers: headers.clone(), location: None })
        }
        (SiteKind::Error, None, None, Some(code)) => {
            let message = String::from_utf8(bytes).map_err(|_| bad())?;
            return Ok((Judged::Error { code: code.clone(), message }, Vec::new()));
        }
        _ => return Err(bad()),
    };
    Ok((judged, bytes))
}

fn verdict(done: Result<(), InvokeError>) -> Verdict {
    match done {
        Ok(()) => Verdict::Accepted,
        Err(InvokeError::Timeout) => Verdict::Late,
        Err(InvokeError::Refused { code, .. }) if code == RESULT_REFUSED_CODE => Verdict::Refused,
        Err(_) => Verdict::Failed,
    }
}

/// Runs `hook` on its own thread and waits until `kill_at` at most. The thread holds the request's wasm permit and
/// principal slot until the hook returns. `None` when the hook's thread gave nothing back.
fn on_helper<R: Send + 'static>(
    kill_at: Instant,
    hook: impl FnOnce() -> R + Send + 'static,
) -> Result<Option<R>, ExchangeError> {
    let holds = crate::invoke::lent();
    let request = crate::request::current();
    let span = tracing::Span::current();
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    let (tx, rx) = sync_channel(1);
    let spawned = std::thread::Builder::new().name("site-hook".into()).spawn(move || {
        tracing::dispatcher::with_default(&dispatch, || {
            let _entered = span.enter();
            let said = match request {
                Some(request) => crate::request::with_request(request, hook),
                None => hook(),
            };
            drop(holds);
            // Nobody listens once the exchange has ended.
            let _ = tx.send(said);
        });
    });
    if spawned.is_err() {
        return Ok(None);
    }
    match rx.recv_timeout(kill_at.saturating_duration_since(Instant::now())) {
        Ok(said) => Ok(Some(said)),
        Err(RecvTimeoutError::Timeout) => Err(ExchangeError::Deadline),
        Err(RecvTimeoutError::Disconnected) => Ok(None),
    }
}
