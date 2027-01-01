//! Server-sent event subscriptions and framing.

use crate::site_checks::judge::Judge;
use crate::*;

/// Is this request the SSE subscribe path (M2.1)? Only a `GET` on a BARE object
/// path (`/act/<obj>`, no `:verb`) with `Accept: text/event-stream` is content-
/// negotiated into a long-lived event stream (`sse_subscribe`, checked before any
/// accessor dispatch), and only that is exempt from the request timeout. A colon
/// (raw `:` or percent-encoded `%3a`) in the path means a verb invocation, which is
/// NOT a stream and MUST stay bounded — so a spoofed `Accept` on a slow verb can no
/// longer bypass the deadline.
pub(crate) fn is_sse_subscribe(req: &axum::extract::Request) -> bool {
    if req.method() != Method::GET {
        return false;
    }
    let accepts_stream = req
        .headers()
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.contains("text/event-stream"))
        .unwrap_or(false);
    if !accepts_stream {
        return false;
    }
    match req.uri().path().strip_prefix("/act/") {
        Some(rest) => !rest.contains(':') && !rest.to_ascii_lowercase().contains("%3a"),
        None => false,
    }
}

/// Does the request accept an SSE stream (ADR-0039 event subscription)?
pub(crate) fn wants_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.contains("text/event-stream"))
        .unwrap_or(false)
}

/// The SSE replay cursor: the `Last-Event-ID` header (set automatically by a
/// reconnecting `EventSource`) or an `?after=` query fallback; 0 (replay all
/// retained) if absent or unparsable.
pub(crate) fn last_event_id(headers: &HeaderMap, params: &HashMap<String, String>) -> u64 {
    headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .or_else(|| params.get("after").cloned())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

/// The `503` for a stream whose log head could not be read at subscribe.
fn head_unavailable_problem(topic: &str) -> Response {
    problem(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "the event log could not be read; retry".into(), topic)
}

/// The `gap` frame's data: the host's stamp and nothing else. No gap names a count: any figure could include
/// events the authorization floor hid from the subscriber (ADR-0169).
fn gap_data() -> String {
    crate::events::with_host_publisher(serde_json::json!({})).to_string()
}

/// Render one bus event as an SSE frame (id = seq, event = name, data = payload).
///
/// ADR-0065 (amending ADR-0039/ADR-0059): a frame MUST always carry a `data:` line.
/// Per the WHATWG EventSource dispatch algorithm, a frame whose data buffer is empty
/// is silently undeliverable — the browser drops it before ever invoking a listener.
/// axum's `Event::data("")` writes zero bytes for an empty string, so a bare
/// `event.publish(topic, name, "")` (the anchor-topic idiom every downstream
/// `event-subscriptions` consumer uses to mean "something changed, refetch") used to
/// reach the wire as `id: N\nevent: onChange\n\n` — no `data:` field at all — and
/// never fired on any listener, in any browser. The event-publish capability's data
/// argument is spec'd as an "opaque payload" ({{event-publish}}): a non-empty payload
/// is still carried byte-for-byte, unchanged from before this fix. Only the empty
/// case is substituted, with an empty JSON object (valid, minimal, and consistent
/// with auto-publish's own JSON-envelope convention) so the invariant "every frame
/// has a `data:` line" holds unconditionally.
pub(crate) fn event_to_sse(
    ev: crate::events::Event,
) -> Option<Result<axum::response::sse::Event, std::convert::Infallible>> {
    if !crate::events::event_name_is_valid(&ev.name) {
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_EVENTS,
            "warning: skipping an SSE event with an unframeable name (topic {}, seq {})",
            crate::egress::escape_field(&ev.topic),
            ev.seq
        );
        return None;
    }
    // A `gap` the bus signals itself (seq 0) is no part of the topic's history, so it carries no id and
    // leaves the client's resume cursor where it was.
    if ev.name == "gap" && ev.seq == 0 {
        return event_to_sse_no_id(ev);
    }
    Some(Ok(axum::response::sse::Event::default().id(ev.seq.to_string()).event(ev.name).data(wire_data(&ev.data))))
}

/// The payload as a frame carries it, and as a site check sees it: never empty (ADR-0065).
fn wire_data(data: &str) -> &str {
    if data.is_empty() {
        "{}"
    } else {
        data
    }
}

/// Render a SUBTREE-DELIVERED frame (ADR-0083 half 2): identical to [`event_to_sse`]
/// except the `id:` line is OMITTED — a correctness requirement, not a nicety. The
/// bus's event ids are process-global (`events.rs`'s single `fetch_add` counter
/// across all topics), so a descendant's frame typically carries a HIGHER seq than
/// the subscribed topic's own pending events; per WHATWG `EventSource` semantics,
/// an `id:` field updates the browser's `Last-Event-ID` buffer, and the next
/// reconnect would replay the topic's OWN ring past its own undelivered events —
/// silently, no `gap`. Omitting `id:` keeps the reconnect cursor tracking the
/// subscribed topic's own stream exclusively; subtree deliveries are therefore
/// never replayed (real and bounded, priced in the ADR — a reconnect does one
/// coarse refresh, then resumes targeted mode).
pub(crate) fn event_to_sse_no_id(
    ev: crate::events::Event,
) -> Option<Result<axum::response::sse::Event, std::convert::Infallible>> {
    if !crate::events::event_name_is_valid(&ev.name) {
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_EVENTS,
            "warning: skipping an SSE event with an unframeable name (topic {}, seq {})",
            crate::egress::escape_field(&ev.topic),
            ev.seq
        );
        return None;
    }
    Some(Ok(axum::response::sse::Event::default().event(ev.name).data(wire_data(&ev.data))))
}

#[cfg(test)]
mod event_to_sse_frame_tests {
    use super::*;
    use axum::response::sse::{KeepAlive, Sse};
    use axum::response::IntoResponse;
    use futures_util::stream;

    /// Render `event_to_sse`'s output through axum's REAL SSE body encoder, so the
    /// assertion is on the actual bytes that would hit the wire (the WHATWG
    /// EventSource dispatch algorithm operates on those bytes) rather than on
    /// axum internals this crate doesn't own.
    async fn wire_bytes(ev: crate::events::Event) -> Vec<u8> {
        let sse_ev = event_to_sse(ev).unwrap().unwrap();
        let stream = stream::once(async move { Ok::<_, std::convert::Infallible>(sse_ev) });
        let resp = Sse::new(stream).keep_alive(KeepAlive::default()).into_response();
        axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap().to_vec()
    }

    /// restact#669: the gap the bus signals itself (seq 0) is no part of any topic's history, so its frame
    /// carries NO `id:`. An `id: 0` would make the client reconnect with `Last-Event-ID: 0`, which means
    /// "no cursor", i.e. silence. A real event still carries its id (the control).
    #[tokio::test]
    async fn the_bus_signalled_gap_frame_carries_no_id() {
        let gap = crate::events::Event {
            seq: 0,
            topic: "room/1".to_string(),
            name: "gap".to_string(),
            data: r#"{}"#.to_string(),
            ..Default::default()
        };
        let bytes = wire_bytes(gap).await;
        let frame = String::from_utf8_lossy(&bytes);
        assert!(frame.contains("event: gap"), "{frame:?}");
        assert!(!frame.contains("id:"), "a seq-0 gap must not set the client's Last-Event-ID: {frame:?}");
        let real = crate::events::Event {
            seq: 7,
            topic: "room/1".into(),
            name: "onChange".into(),
            data: "{}".into(),
            ..Default::default()
        };
        let frame = String::from_utf8_lossy(&wire_bytes(real).await).to_string();
        assert!(frame.contains("id: 7"), "control: an ordinary event carries its id: {frame:?}");
    }

    /// No gap frame names a count: it could include events the authorization floor hid from the subscriber
    /// (ADR-0169).
    #[test]
    fn the_gap_data_never_carries_missed() {
        let v: serde_json::Value = serde_json::from_str(&gap_data()).expect("json");
        assert!(v.get("missed").is_none(), "a gap names no count: {v}");
        assert_eq!(v, serde_json::json!({ "$publisher": { "kind": "host" } }));
    }

    /// The defect this pins: `event.publish(topic, "onChange", "")` (empty data —
    /// the anchor-topic idiom every downstream verb uses to say "something
    /// changed, go re-fetch") must still produce a wire frame carrying a `data:`
    /// line. Per the WHATWG EventSource dispatch algorithm ("If the data buffer is
    /// an empty string, [...] return"), a frame with NO data field at all is
    /// silently undeliverable — it never fires on ANY listener, in any browser.
    /// Red before the fix: axum's `Event::data("")` writes zero bytes, so a frame
    /// built from an explicit empty-data publish carries no `data:` line at all.
    #[tokio::test]
    async fn empty_data_publish_still_carries_a_data_line() {
        let ev = crate::events::Event {
            seq: 7,
            topic: "docs/pages/1".to_string(),
            name: "onChange".to_string(),
            data: String::new(),
            ..Default::default()
        };
        let bytes = wire_bytes(ev).await;
        let frame = String::from_utf8_lossy(&bytes);
        assert!(
            frame.contains("data:"),
            "an explicit empty-data publish must still emit a `data:` line \
             (WHATWG dispatch drops a frame with none entirely): {frame:?}"
        );
        // Sanity: id/event fields are unaffected by the fix.
        assert!(frame.contains("id: 7"), "frame: {frame:?}");
        assert!(frame.contains("event: onChange"), "frame: {frame:?}");
    }
}

/// Subscribe to a topic's events as an SSE stream (ADR-0039): replay the retained
/// events past `after`, then live-tail. Read-ACL gated like the data-plane GET —
/// a topic whose object the caller can't read 404s (indistinguishable from
/// absent), so a stream can never reveal what `GET /act/<obj>` would withhold.
/// A long-lived stream is bounded by `RESTACT_SSE_MAX_SECS` (`take_until`, M5) — NOT
/// the request timeout, which exempts the subscribe path (M2.1). When the stream
/// ends (the cap, or a dropped connection), a browser `EventSource` reconnects with
/// `Last-Event-ID` and the ring buffer replays the gap, so delivery is seamless.
///
/// `subtree_scope` (ADR-0083 half 2, `?scope=subtree`) additionally merges in
/// deliveries for writes/deletes under `topic` (not just `topic` itself), via the
/// ancestor-walk mechanism (`events.rs`'s `subscribe_subtree`). Those frames omit
/// `id:` ([`event_to_sse_no_id`]) and are individually gated on read and list against the
/// WRITTEN descendant path — never against `topic` — because subscribe authority
/// on an anchor does not imply read authority on every descendant (a workspace's
/// tight-policy secret under a shared root is exactly this shape). `false` (the
/// parameter absent) is byte-identical to pre-ADR-0083 behavior: nothing new is
/// computed, no extra channel is subscribed.
///
/// `ephemeral` (ADR-0233, `?ephemeral=1`) also merges in `topic`'s own ephemeral events, from now on and with no
/// `id:`. One the gate refuses is left out with no `gap`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn sse_subscribe(
    state: &Arc<AppState>,
    topic: &str,
    principal: &crate::auth::Principal,
    after: u64,
    subtree_scope: bool,
    ephemeral: bool,
    has_precondition: bool,
    is_head: bool,
) -> Response {
    use axum::response::sse::{KeepAlive, Sse};
    use axum::response::IntoResponse;
    use tokio_stream::StreamExt;
    // The read permit, kept across every blocking hop of the subscribe below (ADR-0175).
    let read_permit: crate::read_limiter::ReadPermit;
    if crate::wasm_exec::is_host_topic(topic) {
        // The host-reserved `@host/…` namespace (ADR-0048): no backing object,
        // so the read-ACL gate cannot apply — consume-only lifecycle
        // announcements, admitted for any AUTHENTICATED principal. Anonymous
        // may listen only on an intentionally open (no-auth) deployment.
        if state.auth_configured() && principal.is_anonymous() {
            return problem(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                format!("authentication required to subscribe to '{topic}'"),
                topic,
            );
        }
        // The head and floor reads below park a thread on a shared-store transport, so a host topic takes
        // a permit too, after the 401 so an unauthenticated caller learns nothing of how busy the node is.
        read_permit = match state.acquire_read(principal, topic).await {
            Ok(p) => p,
            Err(resp) => return resp,
        };
    } else {
        // One read and one walk decide both the answer and whether it was a store fault, so a
        // fault is a 503 and never the denial's 404. The read parks its thread on PostgreSQL, so it runs
        // on the blocking pool under a read permit (ADR-0175).
        let permit = match state.acquire_read(principal, topic).await {
            Ok(p) => p,
            Err(resp) => return resp,
        };
        let (exec, who, t) = (state.exec.clone(), principal.clone(), topic.to_string());
        let verdict = match crate::invoke::run_blocking_read_keeping(permit, move || {
            exec.object_directly_readable_checked(&t, &who)
        })
        .await
        {
            Ok((v, p)) => {
                read_permit = p;
                v
            }
            Err(j) => {
                return problem(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    crate::http_util::task_failed!(telemetry::facade::TARGET_EVENTS, "subscribe gate", j).to_string(),
                    topic,
                )
            }
        };
        match verdict {
            Ok(true) => {}
            Ok(false) => {
                return problem(StatusCode::NOT_FOUND, "not-found", format!("no readable topic at '{topic}'"), topic)
            }
            Err(e) => return data_plane::read_fault_problem(topic, e),
        }
    }
    // A stream has no entity-tag to compare, so a precondition is refused, after the
    // read gate above (a caller who can't read the topic is answered as without it).
    if has_precondition {
        return problem(
            StatusCode::BAD_REQUEST,
            "invalid-input",
            format!("an event subscription to /act/{topic} does not accept If-Match or If-None-Match"),
            topic,
        );
    }
    // ADR-0100 D4: "SSE subscriptions get an event ... never a long-lived
    // span" — a span open for the stream's whole lifetime would never export
    // until it closes (lost outright on `SIGKILL`), so an authorized subscribe
    // is recorded as ONE point-in-time event instead. Deliberately carries no
    // field naming the concrete topic/object path (D4's never-list) — a bare,
    // static message naming the event class only.
    tracing::debug!(target: telemetry::facade::TARGET_SSE, "sse subscribe");
    // M5: bound concurrent subscriptions. The permit is held for the stream's
    // lifetime (captured in the stream below) and released when it ends; past the
    // cap a new subscribe is refused rather than accumulating long-lived streams.
    // The caller's own share comes first (ADR-0144), and after the read gate, so an unreadable topic is a 404 at any
    // count.
    let share = match crate::principal_inflight::stream_slot(&state.sse_shares, state, principal, topic) {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let permit = match state.sse_limiter.clone().try_acquire_owned() {
        Ok(p) => p,
        Err(_) => {
            let mut resp = problem(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "too many concurrent event subscriptions".into(),
                topic,
            );
            resp.headers_mut().insert(axum::http::header::RETRY_AFTER, axum::http::HeaderValue::from_static("1"));
            return resp;
        }
    };
    // ADR-0100 review B4: `restact.events.subscribers` (D5: a host-wide
    // total, no label) is kept current here, ONE increment per live
    // subscription — never sampled from a topic's own receiver count at
    // publish time (the prior mechanism). `subscriber_guard` is held for the
    // stream's lifetime exactly like `permit` below and decrements on drop,
    // covering a graceful stream end and a dropped/aborted connection alike.
    let subscriber_guard = telemetry::facade::note_subscriber_connect();
    // M5: bound the stream's lifetime — `take_until` ends it after the max duration
    // (default 1 h) so a stream is never truly unbounded (it was also exempt from the
    // request timeout). A client reconnects with `Last-Event-ID` to resume.
    let max = std::time::Duration::from_secs(env_u64("RESTACT_SSE_MAX_SECS", 3600));
    // The snapshot reads the shared log's head (and its replay) on a cross-node transport, and the check and
    // the floor read the store, so all of it runs on the blocking pool under the permit (ADR-0175); a
    // `?scope=subtree` stream's own head read follows under the same one.
    // ADR-0158 D6/D7: nothing published before the latest authorization change on this topic is replayed. The
    // snapshot fixes the replay's event set, so the read check runs again after it and the floor after that. The
    // ADR-0156 deletion floor is applied inside the snapshot (ADR-0158 D8). One judged pass covers all three.
    let (exec, bus, who, t) = (state.exec.clone(), state.event_bus.clone(), principal.clone(), topic.to_string());
    let host_topic = crate::wasm_exec::is_host_topic(topic);
    // Which step a failed task was in, for its detail.
    let subscribed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let taken = subscribed.clone();
    let (checked, read_permit) = match crate::invoke::run_blocking_read_keeping(read_permit, move || {
        let mut live = None;
        let reader = (!host_topic).then_some(&who);
        let read = exec.judged_topic_read(&t, reader, true, &mut || {
            live = Some(bus.subscribe_live(&t, after));
            taken.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        (read, live)
    })
    .await
    {
        Ok(r) => r,
        Err(j) => {
            let detail = if subscribed.load(std::sync::atomic::Ordering::Relaxed) {
                crate::http_util::task_failed!(telemetry::facade::TARGET_EVENTS, "subscribe floor", j).to_string()
            } else {
                crate::http_util::task_failed!(telemetry::facade::TARGET_EVENTS, "subscribe", j).to_string()
            };
            return problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", detail, topic);
        }
    };
    // A refused pass drops the live subscription and both permits unused.
    let (read, live) = checked;
    let read = match read {
        Ok(r) => r,
        Err(e) => return data_plane::read_fault_problem(topic, e),
    };
    let Some(Ok(crate::events::LiveSubscription { replay, rx, gap, head: snapshot_head, pre_head })) = live else {
        return head_unavailable_problem(topic);
    };
    match read.readable {
        Ok(true) => {}
        Ok(false) => {
            return problem(StatusCode::NOT_FOUND, "not-found", format!("no readable topic at '{topic}'"), topic)
        }
        Err(e) => return data_plane::read_fault_problem(topic, e),
    }
    let floor = match read.floor {
        Ok(f) => f,
        Err(_) => return data_plane::store_fault_problem(topic),
    };
    let start_seq = crate::replay_floor::replay_start(after, &[floor]);
    // A resume the floor cut is told so, as every gap is, without a count (ADR-0169). A cursorless subscribe has
    // nothing to repair.
    let floor_withheld = after > 0 && start_seq > after && (gap || replay.iter().any(|e| e.seq <= start_seq));
    let replay: Vec<crate::events::Event> = replay.into_iter().filter(|e| e.seq > start_seq).collect();
    // Each live event's gate reads the store (a `get_attrs` per non-delete event, plus the ancestor walk under
    // inheritance), so it runs on the blocking pool under a read permit, one event at a time (ADR-0175).
    let gate = Arc::new(EventGate {
        exec: state.exec.clone(),
        who: principal.clone(),
        host_topic: crate::wasm_exec::is_host_topic(topic),
        subtree: false,
        limiter: state.read_limiter.clone(),
        anonymous: state.is_anonymous_under_auth(principal),
        checks: state.site_checks.clone(),
    });
    let sse_admits = |ev: &crate::events::Event| gate.decide_in_memory(ev).is_ok();
    // A resume whose cursor predates the oldest retained event is told the ring evicted some, ahead of the replay.
    // When the replay holds an onCreate/onDelete boundary, everything the ring evicted predates it and belongs
    // to an earlier incarnation, which replay never includes, so no gap is reported (restact#983).
    let held_boundary = crate::events::has_incarnation_boundary(&replay);
    let start = crate::events::current_incarnation_start(&replay);
    let gap_frame = ((floor_withheld || gap) && !held_boundary)
        .then(|| Ok(axum::response::sse::Event::default().event("gap").data(gap_data())));
    // A HEAD sends no body, so it is never charged. The ring's retained events are charged now, with room or not
    // at all (ADR-0169 D6), and each event's share returns as it is formatted, one per poll, instead of the whole
    // replay being formatted up front.
    // The replay starts at the object's current incarnation (restact#983), so it holds no `onDelete` of an
    // earlier owner: the `onDelete` re-gate below is defense in depth. An event that no site check covers keeps
    // the read decision made above, since gating each retained one would multiply store reads by the ring size.
    let replay: Vec<crate::events::Event> =
        replay.into_iter().skip(start).filter(|ev| ev.name != "onDelete" || sse_admits(ev)).collect();
    let mut shares: Vec<Option<crate::response_budget::Charge>> = Vec::new();
    if let Some(budget) = state.response_budget.as_ref().filter(|_| !replay.is_empty() && !is_head) {
        let total: usize = replay.iter().map(|ev| crate::events::event_bytes(ev).next_multiple_of(1024)).sum();
        match budget.try_charge(total) {
            // Shares go out from the end, so an oversize replay's uncharged events are the first formatted and the
            // whole budget stays held until the rest fits in it.
            Some(mut charge) => {
                shares.extend(replay.iter().rev().map(|ev| charge.take(crate::events::event_bytes(ev))));
                shares.reverse();
            }
            None => return crate::http_util::response_budget_full_problem(),
        }
    }
    shares.resize_with(replay.len(), || None);
    // A site check judges a replayed event as it is polled, so opening a stream runs no hook (ADR-0221).
    let (replay_gate, replay_bus) = (gate.clone(), state.event_bus.clone());
    let replayed = tokio_stream::iter(replay.into_iter().zip(shares)).then(move |(ev, share)| {
        let (gate, bus) = (replay_gate.clone(), replay_bus.clone());
        async move {
            // The deletion floor alone: the snapshot head bounds what arrives live, not what is replayed.
            let below_floor = move |ev: &crate::events::Event| bus.live_floor_refusal(ev, 0).is_some();
            (gate.gate_replayed(ev, below_floor).await, share)
        }
    });
    // restact#308: an exact-topic stream re-checks read PER EVENT (the subtree branch
    // below already does), so a reader revoked after open stops receiving the topic's
    // events. Host topics have no backing object and were decided at open. A topic's own
    // `onDelete` is gated like any other: on the read set it carries (ADR-0159), and one
    // that carries none is withheld.
    let live_bus = state.event_bus.clone();
    let live_gate = gate.clone();
    let live = rx.into_stream().then(move |r| {
        let (gate, bus) = (live_gate.clone(), live_bus.clone());
        async move {
            match r {
                Ok(ev) => {
                    let below_floor = move |ev: &crate::events::Event| {
                        bus.live_floor_refusal(ev, crate::events::live_head_for(ev, snapshot_head, pre_head)).is_some()
                    };
                    gate.gate_polled(ev, below_floor).await
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => Gated::Lagged(n),
                // `into_stream` ends at close, so this arm is not reached.
                Err(tokio::sync::broadcast::error::RecvError::Closed) => Gated::Skip,
            }
        }
    });
    // A run of events held back by the authorization floor is told as one `gap` without a count
    // (ADR-0158 D7): the subscriber may have missed events it could not have been shown.
    let mut in_floor_gap = false;
    // A replayed event's budget share is returned once its frame is made.
    let gated = replayed.chain(live.map(|g| (g, None))).filter_map(move |(g, share)| {
        let frame = match g {
            Gated::Event(ev, verdict) => match verdict {
                Ok(()) => {
                    in_floor_gap = false;
                    event_to_sse(ev)
                }
                Err(crate::registrations::BELOW_FLOOR) => {
                    if std::mem::replace(&mut in_floor_gap, true) {
                        None
                    } else {
                        Some(Ok(axum::response::sse::Event::default().event("gap").data(gap_data())))
                    }
                }
                // A site check only judges what is at or above the floor, so the floor's run has ended.
                Err(SITE_REFUSED) => {
                    in_floor_gap = false;
                    None
                }
                Err(_) => None,
            },
            // The subscriber fell behind and the bus dropped `n` events. Emit a `gap` signal (instead of
            // silently dropping it) so the client can reconnect with `Last-Event-ID` to replay the ring.
            // The count goes to the operator only: it includes events this stream's gate would have withheld
            // (ADR-0169).
            Gated::Lagged(n) => {
                telemetry::facade::record_events_dropped(n);
                Some(Ok(axum::response::sse::Event::default().event("gap").data(gap_data())))
            }
            // The gate's read task failed: the event is withheld and the client told it missed one.
            Gated::Failed => Some(Ok(axum::response::sse::Event::default().event("gap").data(gap_data()))),
            Gated::Skip => None,
        };
        drop(share);
        frame
    });
    let topic_stream = tokio_stream::iter(gap_frame).chain(gated);
    // ADR-0083 half 2: merge in the subtree (descendant) deliveries, live-only —
    // never replayed (see `event_to_sse_no_id`'s doc). Host topics (`@host/…`) have
    // no backing object and no addressable descendants, so subtree scope is a no-op
    // there (mirrors the read-ACL carve-out above). `false`/absent is the pre-M16
    // path exactly: no extra subscribe, no extra channel, no extra per-event work.
    type SseItem = Result<axum::response::sse::Event, std::convert::Infallible>;
    // The stream's own gate even under `?scope=subtree`: these are the topic's events only (ADR-0233 D4).
    let ephemeral_live: std::pin::Pin<Box<dyn futures_util::Stream<Item = SseItem> + Send>> =
        if ephemeral && !is_head && !crate::wasm_exec::is_host_topic(topic) {
            let (gate, bus) = (gate.clone(), state.event_bus.clone());
            Box::pin(
                state
                    .event_bus
                    .subscribe_ephemeral(topic)
                    .into_stream()
                    .then(move |ev| {
                        let (gate, bus) = (gate.clone(), bus.clone());
                        async move {
                            // Nothing is replayed, so no snapshot head bounds it.
                            let below_floor = move |ev: &crate::events::Event| bus.live_floor_refusal(ev, 0).is_some();
                            gate.gate_polled((*ev).clone(), below_floor).await
                        }
                    })
                    .filter_map(|g| match g {
                        Gated::Event(ev, Ok(())) => event_to_sse_no_id(ev),
                        _ => None,
                    }),
            )
        } else {
            Box::pin(futures_util::stream::empty())
        };
    let subtree_live: std::pin::Pin<Box<dyn futures_util::Stream<Item = SseItem> + Send>> = if subtree_scope
        && !crate::wasm_exec::is_host_topic(topic)
    {
        let (bus, t) = (state.event_bus.clone(), topic.to_string());
        let sub = match crate::invoke::run_blocking_read(read_permit, move || bus.subscribe_subtree_live(&t)).await {
            Ok(r) => r,
            Err(j) => {
                return problem(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    crate::http_util::task_failed!(telemetry::facade::TARGET_EVENTS, "subtree subscribe", j)
                        .to_string(),
                    topic,
                )
            }
        };
        let Ok((subtree_rx, subtree_head)) = sub else {
            return head_unavailable_problem(topic);
        };
        let subtree_bus = state.event_bus.clone();
        // Per-delivery read-gate (ADR-0083's SUPPRESSED disclosure rule): checked against the WRITTEN
        // descendant path (`ev.topic`), never against the subscribed anchor, since subscribe authority
        // on `topic` does not imply read authority on everything under it. A host topic never reaches
        // here, so the stream's gate has no host-topic shortcut to apply.
        let subtree_gate = Arc::new(EventGate { subtree: true, ..(*gate).clone() });
        Box::pin(
            subtree_rx
                .into_stream()
                .then(move |r| {
                    let (gate, bus) = (subtree_gate.clone(), subtree_bus.clone());
                    async move {
                        match r {
                            Ok(ev) => {
                                let below_floor =
                                    move |ev: &crate::events::Event| bus.live_floor_refusal(ev, subtree_head).is_some();
                                gate.gate_polled(ev, below_floor).await
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => Gated::Lagged(n),
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => Gated::Skip,
                        }
                    }
                })
                .filter_map(move |g| match g {
                    Gated::Event(ev, verdict) => {
                        // Suppressed: spec §event-sse's read gate applies per delivered object, so no frame
                        // at all, not a coarsened stand-in (that would itself be a new disclosure channel).
                        verdict.ok().and_then(|()| event_to_sse_no_id(ev))
                    }
                    Gated::Lagged(n) => {
                        telemetry::facade::record_events_dropped(n);
                        Some(Ok(axum::response::sse::Event::default().event("gap").data(gap_data())))
                    }
                    Gated::Failed => Some(Ok(axum::response::sse::Event::default().event("gap").data(gap_data()))),
                    Gated::Skip => None,
                }),
        )
    } else {
        Box::pin(futures_util::stream::empty())
    };
    // The topic's own stream ends the response: a reset closes its channel, but not one subscribed after the clear.
    let merged = futures_util::stream::select(
        topic_stream.map(Some).chain(tokio_stream::once(None)),
        futures_util::stream::select(subtree_live, ephemeral_live).map(Some),
    )
    .map_while(|item| item);
    // `take_until` is from `futures_util::StreamExt` (fully qualified so it does not shadow the in-scope
    // `tokio_stream::StreamExt` used for `chain`/`then`/`filter_map`/`map`).
    let bounded = futures_util::StreamExt::take_until(
        merged,
        Box::pin(futures_util::future::select(
            Box::pin(tokio::time::sleep(max)),
            Box::pin(futures_util::future::select(
                Box::pin(opener_refused(crate::refused_subjects::changes(), principal.subject.clone())),
                Box::pin(crate::server::listen::when_set(state.draining.clone())),
            )),
        )),
    );
    let stream = bounded.map(move |ev| {
        // Hold the subscription permit for the stream's lifetime; dropped with the
        // stream, releasing the slot. Same for `subscriber_guard` (B4): dropped
        // with the stream, decrementing `restact.events.subscribers`.
        let _keep = &permit;
        let _keep2 = &subscriber_guard;
        let _keep3 = &share;
        ev
    });
    let mut resp = Sse::new(stream).keep_alive(KeepAlive::default()).into_response();
    // Its replay is charged above and its live frames are bounded by the bus, so the layer passes it.
    resp.extensions_mut().insert(crate::response_budget::SelfCharged);
    // The stream's content is principal-dependent (read-ACL gated above), so mark
    // it uncacheable-by-identity (spec §HTTP-semantics: `Cache-Control: private` +
    // `Vary: Authorization`) — an intermediary must never serve one subscriber's
    // authenticated stream to another. Browsers don't cache event streams in
    // practice; the headers make the contract explicit for any cache in the path.
    let h = resp.headers_mut();
    h.insert(axum::http::header::CACHE_CONTROL, axum::http::HeaderValue::from_static("private, no-store"));
    h.insert(axum::http::header::VARY, axum::http::HeaderValue::from_static("Authorization"));
    resp
}

/// Resolves once the list refuses `opener`, which ends its stream and no other (ADR-0225 D6). It looks at the set as it
/// stands before it waits, so a refusal since the sign-in is seen.
async fn opener_refused(
    mut changes: tokio::sync::watch::Receiver<crate::refused_subjects::Refused>,
    opener: Option<String>,
) {
    let seen = match opener {
        Some(name) => changes.wait_for(|set| set.contains(&name)).await.is_ok(),
        None => false,
    };
    if !seen {
        std::future::pending::<()>().await;
    }
}

/// One event, live or replayed, after its gate: the event with the gate's verdict, a lag count, a failed read task,
/// or nothing to send.
enum Gated {
    Event(crate::events::Event, Result<(), &'static str>),
    Lagged(u64),
    Failed,
    Skip,
}

impl Gated {
    /// Names no topic: the access log and the event itself carry what an operator needs.
    fn failed() -> Self {
        tracing::warn!(target: crate::telemetry::facade::TARGET_EVENTS, "warning: an SSE event gate task failed; the event is withheld");
        Gated::Failed
    }
}

/// The verdict of an event that a site check refused, or could not judge in time: no frame, and no `gap`.
const SITE_REFUSED: &str = "site-refused";

/// What a stream needs to decide whether each event goes out.
#[derive(Clone)]
struct EventGate {
    exec: Arc<dyn crate::executors::Executor>,
    who: crate::Principal,
    host_topic: bool,
    /// The events of the objects below the subscribed one: each must be listed to the subscriber as well as read.
    subtree: bool,
    limiter: Arc<crate::read_limiter::ReadLimiter>,
    /// The subscribe's class, fixed when the stream opens with `AppState::is_anonymous_under_auth`.
    anonymous: bool,
    checks: Option<Arc<crate::site_checks::registry::SiteRegistry>>,
}

impl EventGate {
    /// Whether deciding `ev` needs no store read: a host topic has no backing object, the trim gap says
    /// nothing about any object (a floor gap does need the read), and an
    /// `onDelete` is decided from the read set it carries (ADR-0159).
    fn needs_no_read(&self, ev: &crate::events::Event) -> bool {
        self.host_topic
            || (ev.name == "gap" && ev.seq == 0 && !ev.floor_gap)
            || ev.name == "onDelete"
            || (ev.floor_gap && ev.pre_delete_read.is_some())
    }

    /// The verdict of an event that [`Self::needs_no_read`], on the calling thread.
    fn decide_in_memory(&self, ev: &crate::events::Event) -> Result<(), &'static str> {
        debug_assert!(self.needs_no_read(ev), "an event that reads the store was decided on the runtime");
        if self.host_topic || (ev.name == "gap" && ev.seq == 0 && !ev.floor_gap) {
            return Ok(());
        }
        self.admits(ev)
    }

    fn admits(&self, ev: &crate::events::Event) -> Result<(), &'static str> {
        if self.subtree {
            crate::registrations::subtree_event_gate(&*self.exec, ev, &self.who)
        } else {
            crate::registrations::event_read_gate(&*self.exec, ev, &self.who)
        }
    }

    /// The site's checks that judge `ev`, decided in memory. The host's `gap` frames and `@host/` topics hold no
    /// verb's text and have no address.
    fn checks_on<'a>(&'a self, ev: &'a crate::events::Event) -> Option<Judge<'a>> {
        let checks = self.checks.as_deref()?;
        if (ev.name == "gap" && ev.seq == 0) || crate::wasm_exec::is_host_topic(&ev.topic) {
            return None;
        }
        Judge::of_event(checks, &ev.topic, &self.who)
    }

    /// The checks' verdict on `ev`. A hook may block, so this runs on the blocking pool.
    fn site_verdict(&self, ev: &crate::events::Event) -> Result<(), &'static str> {
        match self.checks_on(ev) {
            Some(judge) if !judge.event(&ev.name, wire_data(&ev.data).as_bytes()) => Err(SITE_REFUSED),
            _ => Ok(()),
        }
    }

    /// A replayed event. A covered one is gated as a live one is, since its hook can run long after the open decided
    /// the read (ADR-0158 D7); any other keeps that decision and takes no permit.
    async fn gate_replayed(
        self: Arc<Self>,
        ev: crate::events::Event,
        below_floor: impl Fn(&crate::events::Event) -> bool,
    ) -> Gated {
        if self.checks_on(&ev).is_none() {
            return Gated::Event(ev, Ok(()));
        }
        self.gate_polled(ev, below_floor).await
    }

    /// One event through the stream's gate as it is polled: the deletion floor before the wait and again after the
    /// read, a permit wait with no deadline, the read on the blocking pool (ADR-0175). That one closure runs the read
    /// check and then reads the authorization floor (ADR-0158 D7); a failed read withholds the event. A site check
    /// judges only what passed, in the same closure and under the same permit (ADR-0221).
    async fn gate_polled(
        self: Arc<Self>,
        ev: crate::events::Event,
        below_floor: impl Fn(&crate::events::Event) -> bool,
    ) -> Gated {
        if below_floor(&ev) {
            return Gated::Skip;
        }
        let checked = self.checks_on(&ev).is_some();
        // Two questions: an `onDelete` needs no read, yet a check on it still has to leave the runtime thread.
        if self.needs_no_read(&ev) && !checked {
            let v = self.decide_in_memory(&ev);
            return Gated::Event(ev, v);
        }
        let permit = if checked {
            self.limiter.acquire_for_check(self.anonymous).await
        } else {
            self.limiter.acquire_waiting(self.anonymous).await
        };
        let this = self.clone();
        let read = crate::invoke::run_blocking_read(permit, move || {
            let v = this.admits(&ev).and_then(|()| this.site_verdict(&ev));
            (ev, v)
        })
        .await;
        match read {
            Ok((ev, _)) if below_floor(&ev) => Gated::Skip,
            Ok((ev, v)) => Gated::Event(ev, v),
            Err(_) => Gated::failed(),
        }
    }
}

#[cfg(test)]
mod sse_exemption_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header, Request};

    fn req(method: &str, uri: &str, accept: Option<&str>) -> axum::extract::Request {
        let mut b = Request::builder().method(method).uri(uri);
        if let Some(a) = accept {
            b = b.header(header::ACCEPT, a);
        }
        b.body(Body::empty()).unwrap()
    }

    /// M2.1: only a bare-object GET (`/act/<obj>`, no `:verb`) with the event-stream
    /// Accept is the SSE subscribe — and only that is exempt from the request
    /// timeout. A verb invocation (a colon, raw or encoded), a non-GET method, the
    /// collection endpoint, or a missing Accept all stay bounded.
    #[test]
    fn sse_exemption_is_scoped_to_the_subscribe_path() {
        let sse = Some("text/event-stream");
        // The genuine subscribe → exempt.
        assert!(is_sse_subscribe(&req("GET", "/act/room/42", sse)));
        assert!(is_sse_subscribe(&req("GET", "/act/topic", sse)));
        // A verb invocation must NOT be exempt, even with a spoofed Accept.
        assert!(!is_sse_subscribe(&req("GET", "/act/topic:run", sse)));
        assert!(!is_sse_subscribe(&req("GET", "/act/topic%3arun", sse))); // encoded colon
        assert!(!is_sse_subscribe(&req("GET", "/act/topic%3Arun", sse)));
        // Not a GET, no Accept, or the collection endpoint → not exempt.
        assert!(!is_sse_subscribe(&req("POST", "/act/topic", sse)));
        assert!(!is_sse_subscribe(&req("GET", "/act/topic", None)));
        assert!(!is_sse_subscribe(&req("GET", "/act", sse)));
        assert!(!is_sse_subscribe(&req("GET", "/.well-known/restact", sse)));
    }
}
