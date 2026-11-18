//! Server-sent event subscriptions and framing.

use crate::*;

/// Is this request the SSE subscribe path (M2.1)? Only a `GET` on a BARE object
/// path (`/v1/<obj>`, no `:verb`) with `Accept: text/event-stream` is content-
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
    match req.uri().path().strip_prefix("/v1/") {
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

/// The `gap` frame's data: the host's stamp and how many events the subscriber missed.
/// An unknown count (`u64::MAX`, a failed replay read) leaves `missed` out: it is optional, and the
/// value is past what most clients can hold exactly.
fn gap_data(missed: u64) -> String {
    let payload = if missed == u64::MAX { serde_json::json!({}) } else { serde_json::json!({ "missed": missed }) };
    crate::events::with_host_publisher(payload).to_string()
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
    let data = if ev.data.is_empty() {
        "{}".to_string()
    } else {
        ev.data
    };
    Some(Ok(axum::response::sse::Event::default()
        .id(ev.seq.to_string())
        .event(ev.name)
        .data(data)))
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
    let data = if ev.data.is_empty() {
        "{}".to_string()
    } else {
        ev.data
    };
    Some(Ok(axum::response::sse::Event::default().event(ev.name).data(data)))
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
        let resp = Sse::new(stream)
            .keep_alive(KeepAlive::default())
            .into_response();
        axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec()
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
            data: r#"{"missed":3}"#.to_string(),
            ..Default::default()
        };
        let bytes = wire_bytes(gap).await;
        let frame = String::from_utf8_lossy(&bytes);
        assert!(frame.contains("event: gap"), "{frame:?}");
        assert!(!frame.contains("id:"), "a seq-0 gap must not set the client's Last-Event-ID: {frame:?}");
        let real = crate::events::Event { seq: 7, topic: "room/1".into(), name: "onChange".into(), data: "{}".into(), ..Default::default() };
        let frame = String::from_utf8_lossy(&wire_bytes(real).await).to_string();
        assert!(frame.contains("id: 7"), "control: an ordinary event carries its id: {frame:?}");
    }

    /// restact#669: a gap whose count is unknown (`u64::MAX`, a failed replay read) omits `missed` rather than
    /// print 18446744073709551615, which is past 2^53 and so not a number most clients can hold. A known count
    /// is carried as before.
    #[test]
    fn the_gap_data_omits_missed_when_it_is_unknown() {
        let unknown: serde_json::Value = serde_json::from_str(&gap_data(u64::MAX)).expect("json");
        assert!(unknown.get("missed").is_none(), "{unknown}");
        let known: serde_json::Value = serde_json::from_str(&gap_data(3)).expect("json");
        assert_eq!(known["missed"], 3);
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
/// absent), so a stream can never reveal what `GET /v1/<obj>` would withhold.
/// A long-lived stream is bounded by `RESTACT_SSE_MAX_SECS` (`take_until`, M5) — NOT
/// the request timeout, which exempts the subscribe path (M2.1). When the stream
/// ends (the cap, or a dropped connection), a browser `EventSource` reconnects with
/// `Last-Event-ID` and the ring buffer replays the gap, so delivery is seamless.
///
/// `subtree_scope` (ADR-0083 half 2, `?scope=subtree`) additionally merges in
/// deliveries for writes/deletes under `topic` (not just `topic` itself), via the
/// ancestor-walk mechanism (`events.rs`'s `subscribe_subtree`). Those frames omit
/// `id:` ([`event_to_sse_no_id`]) and are individually read-gated against the
/// WRITTEN descendant path — never against `topic` — because subscribe authority
/// on an anchor does not imply read authority on every descendant (a workspace's
/// tight-policy secret under a shared root is exactly this shape). `false` (the
/// parameter absent) is byte-identical to pre-ADR-0083 behavior: nothing new is
/// computed, no extra channel is subscribed.
pub(crate) async fn sse_subscribe(
    state: &Arc<AppState>,
    topic: &str,
    principal: &crate::auth::Principal,
    after: u64,
    subtree_scope: bool,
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
        let verdict = match crate::invoke::run_blocking_read_keeping(permit, move || exec.object_directly_readable_checked(&t, &who)).await {
            Ok((v, p)) => {
                read_permit = p;
                v
            }
            Err(j) => return problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", format!("subscribe gate task failed: {j}"), topic),
        };
        match verdict {
            Ok(true) => {}
            Ok(false) => {
                return problem(
                    StatusCode::NOT_FOUND,
                    "not-found",
                    format!("no readable topic at '{topic}'"),
                    topic,
                )
            }
            Err(_) => return data_plane::store_fault_problem(topic),
        }
    }
    // A stream has no entity-tag to compare, so a precondition is refused, after the
    // read gate above (a caller who can't read the topic is answered as without it).
    if has_precondition {
        return problem(
            StatusCode::BAD_REQUEST,
            "invalid-input",
            format!("an event subscription to /v1/{topic} does not accept If-Match or If-None-Match"),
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
    let permit = match state.sse_limiter.clone().try_acquire_owned() {
        Ok(p) => p,
        Err(_) => {
            return problem(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "too many concurrent event subscriptions".into(),
                topic,
            )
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
    // The snapshot reads the shared log's head (and its replay) on a cross-node transport, so it takes the
    // permit onto the blocking pool and gets it back for the later reads (ADR-0175).
    let (bus, t) = (state.event_bus.clone(), topic.to_string());
    let (live, read_permit) = match crate::invoke::run_blocking_read_keeping(read_permit, move || bus.subscribe_live(&t, after)).await {
        Ok(r) => r,
        Err(j) => return problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", format!("subscribe task failed: {j}"), topic),
    };
    let Ok(crate::events::LiveSubscription { replay, rx, missed, head: snapshot_head, pre_head }) = live else {
        return head_unavailable_problem(topic);
    };
    // ADR-0158 D6: nothing published before the latest authorization change on this topic is replayed. The
    // ADR-0156 deletion floor is already applied inside the bus snapshot, under its lock, so the replay
    // starts after max(cursor, deletion floor, authorization floor) (ADR-0158 D8).
    // The snapshot fixed the replay's event set, so the read check runs again after it and the floor is read
    // after that (ADR-0158 D7): a change between the open check and the snapshot must not leave the subscriber
    // a replay of what was published after he lost read. Both are store reads, so they take the permit onto
    // the blocking pool; a `?scope=subtree` stream's own head read follows under the same permit.
    let (exec, who, t, host_topic) = (state.exec.clone(), principal.clone(), topic.to_string(), crate::wasm_exec::is_host_topic(topic));
    let (checked, read_permit) = match crate::invoke::run_blocking_read_keeping(read_permit, move || {
        let readable = if host_topic { Ok(true) } else { exec.object_directly_readable_checked(&t, &who) };
        let floor = exec.replay_floor(&t);
        (readable, floor)
    })
    .await
    {
        Ok(r) => r,
        Err(j) => return problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", format!("subscribe floor task failed: {j}"), topic),
    };
    let (readable, floor) = checked;
    match readable {
        Ok(true) => {}
        Ok(false) => return problem(StatusCode::NOT_FOUND, "not-found", format!("no readable topic at '{topic}'"), topic),
        Err(_) => return data_plane::store_fault_problem(topic),
    }
    let floor = match floor {
        Ok(f) => f,
        Err(_) => return data_plane::store_fault_problem(topic),
    };
    let start_seq = crate::replay_floor::replay_start(after, &[floor]);
    // A resume the floor cut is told so, without a count: the number cannot be split at the floor, and it
    // must not include events the subscriber may not have. A cursorless subscribe has nothing to repair.
    let floor_withheld = after > 0 && start_seq > after && (missed > 0 || replay.iter().any(|e| e.seq <= start_seq));
    let replay: Vec<crate::events::Event> = replay.into_iter().filter(|e| e.seq > start_seq).collect();
    // Each live event's gate reads the store (a `get_attrs` per non-delete event, plus the ancestor walk under
    // inheritance), so it runs on the blocking pool under a read permit, one event at a time (ADR-0175).
    let gate = Arc::new(EventGate {
        exec: state.exec.clone(),
        who: principal.clone(),
        host_topic: crate::wasm_exec::is_host_topic(topic),
        limiter: state.read_limiter.clone(),
        anonymous: state.is_anonymous_under_auth(principal),
    });
    let sse_admits = |ev: &crate::events::Event| gate.decide_in_memory(ev).is_ok();
    // A resume whose cursor predates the oldest retained event is told how many events the ring
    // evicted, ahead of the replay.
    // When the replay holds an onCreate/onDelete boundary, everything the ring evicted predates it and belongs
    // to an earlier incarnation, which replay never includes, so no gap is reported (restact#983).
    let held_boundary = crate::events::has_incarnation_boundary(&replay);
    let start = crate::events::current_incarnation_start(&replay);
    let gap_frame = ((floor_withheld || missed > 0) && !held_boundary).then(|| {
        Ok(axum::response::sse::Event::default()
            .event("gap")
            .data(gap_data(if floor_withheld { u64::MAX } else { missed })))
    });
    // A HEAD sends no body, so it is never charged. The ring's retained events are charged now, with room or not
    // at all (ADR-0169 D6), and each event's share returns as it is formatted, one per poll, instead of the whole
    // replay being formatted up front.
    // The replay starts at the object's current incarnation (restact#983), so it holds no `onDelete` of an
    // earlier owner: the `onDelete` re-gate below is defense in depth. The open check above already made the
    // read decision for every other event on this topic, and gating each retained event would multiply
    // store reads by the ring size.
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
    let replay_stream = tokio_stream::iter(gap_frame.into_iter().chain(replay.into_iter().zip(shares).filter_map(
        |(ev, share)| {
            let frame = event_to_sse(ev);
            drop(share);
            frame
        },
    )));
    // restact#308: an exact-topic stream re-checks read PER EVENT (the subtree branch
    // below already does), so a reader revoked after open stops receiving the topic's
    // events. Host topics have no backing object and were decided at open. A topic's own
    // `onDelete` is gated like any other: on the read set it carries (ADR-0159), and one
    // that carries none is withheld.
    let live_bus = state.event_bus.clone();
    // Whether an event past the snapshot head has arrived: before that, a lag count can include rows the
    // replay already delivered, cut or counted, so it cannot be told as a number (ADR-0156 D6).
    let mut past_head = false;
    // A run of events held back by the authorization floor is told as one `gap` without a count
    // (ADR-0158 D7): the subscriber may have missed events it could not have been shown.
    let mut in_floor_gap = false;
    let live_gate = gate.clone();
    let live = rx
        .into_stream()
        .then(move |r| {
            let (gate, bus) = (live_gate.clone(), live_bus.clone());
            async move {
                match r {
                    Ok(ev) => {
                        let below_floor = move |ev: &crate::events::Event| {
                            bus.live_floor_refusal(ev, crate::events::live_head_for(ev, snapshot_head, pre_head)).is_some()
                        };
                        gate.gate_live(ev, below_floor).await
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => Gated::Lagged(n),
                    // `into_stream` ends at close, so this arm is not reached.
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => Gated::Skip,
                }
            }
        })
        .filter_map(move |g| match g {
            Gated::Event(ev, verdict) => {
                past_head |= ev.seq > snapshot_head;
                match verdict {
                    Ok(()) => {
                        in_floor_gap = false;
                        event_to_sse(ev)
                    }
                    Err(crate::registrations::BELOW_FLOOR) => {
                        if std::mem::replace(&mut in_floor_gap, true) {
                            None
                        } else {
                            Some(Ok(axum::response::sse::Event::default().event("gap").data(gap_data(u64::MAX))))
                        }
                    }
                    Err(_) => None,
                }
            }
            // The subscriber fell behind and the bus dropped `n` events. Emit a `gap` signal (instead of
            // silently dropping it) so the client knows it missed events and can reconnect with
            // `Last-Event-ID` to replay the ring.
            Gated::Lagged(n) => {
                telemetry::facade::record_events_dropped(n);
                let count = if snapshot_head > 0 && !past_head { u64::MAX } else { n };
                Some(Ok(axum::response::sse::Event::default().event("gap").data(gap_data(count))))
            }
            // The gate's read task failed: the event is withheld and the client told it missed one.
            Gated::Failed => Some(Ok(axum::response::sse::Event::default().event("gap").data(gap_data(u64::MAX)))),
            Gated::Skip => None,
        });
    // ADR-0083 half 2: merge in the subtree (descendant) deliveries, live-only —
    // never replayed (see `event_to_sse_no_id`'s doc). Host topics (`@host/…`) have
    // no backing object and no addressable descendants, so subtree scope is a no-op
    // there (mirrors the read-ACL carve-out above). `false`/absent is the pre-M16
    // path exactly: no extra subscribe, no extra channel, no extra per-event work.
    type SseItem = Result<axum::response::sse::Event, std::convert::Infallible>;
    let subtree_live: std::pin::Pin<Box<dyn futures_util::Stream<Item = SseItem> + Send>> =
        if subtree_scope && !crate::wasm_exec::is_host_topic(topic) {
            let (bus, t) = (state.event_bus.clone(), topic.to_string());
            let sub = match crate::invoke::run_blocking_read(read_permit, move || bus.subscribe_subtree_live(&t)).await {
                Ok(r) => r,
                Err(j) => return problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", format!("subscribe task failed: {j}"), topic),
            };
            let Ok((subtree_rx, subtree_head)) = sub else {
                return head_unavailable_problem(topic);
            };
            let subtree_bus = state.event_bus.clone();
            let mut subtree_past_head = false;
            // Per-delivery read-gate (ADR-0083's SUPPRESSED disclosure rule): checked against the WRITTEN
            // descendant path (`ev.topic`), never against the subscribed anchor, since subscribe authority
            // on `topic` does not imply read authority on everything under it. A host topic never reaches
            // here, so the stream's gate has no host-topic shortcut to apply.
            let subtree_gate = gate.clone();
            Box::pin(
                subtree_rx
                    .into_stream()
                    .then(move |r| {
                        let (gate, bus) = (subtree_gate.clone(), subtree_bus.clone());
                        async move {
                            match r {
                                Ok(ev) => {
                                    let below_floor = move |ev: &crate::events::Event| bus.live_floor_refusal(ev, subtree_head).is_some();
                                    gate.gate_live(ev, below_floor).await
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => Gated::Lagged(n),
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => Gated::Skip,
                            }
                        }
                    })
                    .filter_map(move |g| match g {
                        Gated::Event(ev, verdict) => {
                            subtree_past_head |= ev.seq > subtree_head;
                            // Suppressed: spec §event-sse's read gate applies per delivered object, so no frame
                            // at all, not a coarsened stand-in (that would itself be a new disclosure channel).
                            verdict.ok().and_then(|()| event_to_sse_no_id(ev))
                        }
                        Gated::Lagged(n) => {
                            telemetry::facade::record_events_dropped(n);
                            let count = if subtree_head > 0 && !subtree_past_head { u64::MAX } else { n };
                            Some(Ok(axum::response::sse::Event::default().event("gap").data(gap_data(count))))
                        }
                        Gated::Failed => Some(Ok(axum::response::sse::Event::default().event("gap").data(gap_data(u64::MAX)))),
                        Gated::Skip => None,
                    }),
            )
        } else {
            Box::pin(futures_util::stream::empty())
        };
    // `take_until` is from `futures_util::StreamExt` (fully qualified so it does not shadow the in-scope
    // `tokio_stream::StreamExt` used for `chain`/`then`/`filter_map`/`map`).
    let bounded = futures_util::StreamExt::take_until(
        futures_util::stream::select(replay_stream.chain(live), subtree_live),
        Box::pin(tokio::time::sleep(max)),
    );
    let stream = bounded.map(move |ev| {
        // Hold the subscription permit for the stream's lifetime; dropped with the
        // stream, releasing the slot. Same for `subscriber_guard` (B4): dropped
        // with the stream, decrementing `restact.events.subscribers`.
        let _keep = &permit;
        let _keep2 = &subscriber_guard;
        ev
    });
    let mut resp = Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response();
    // Its replay is charged above and its live frames are bounded by the bus, so the layer passes it.
    resp.extensions_mut().insert(crate::response_budget::SelfCharged);
    // The stream's content is principal-dependent (read-ACL gated above), so mark
    // it uncacheable-by-identity (spec §HTTP-semantics: `Cache-Control: private` +
    // `Vary: Authorization`) — an intermediary must never serve one subscriber's
    // authenticated stream to another. Browsers don't cache event streams in
    // practice; the headers make the contract explicit for any cache in the path.
    let h = resp.headers_mut();
    h.insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("private, no-store"),
    );
    h.insert(
        axum::http::header::VARY,
        axum::http::HeaderValue::from_static("Authorization"),
    );
    resp
}

/// One live event after its read gate: the event with the gate's verdict, a lag count, a failed read task, or
/// nothing to send.
enum Gated {
    Event(crate::events::Event, Result<(), &'static str>),
    Lagged(u64),
    Failed,
    Skip,
}

/// What a stream needs to decide each live event's read gate.
struct EventGate {
    exec: Arc<dyn crate::executors::Executor>,
    who: crate::Principal,
    host_topic: bool,
    limiter: Arc<crate::read_limiter::ReadLimiter>,
    /// The subscribe's class, fixed when the stream opens with `AppState::is_anonymous_under_auth`.
    anonymous: bool,
}

impl EventGate {
    /// Whether deciding `ev` needs no store read: a host topic has no backing object, the trim gap says
    /// nothing about any object (a floor gap does need the read), and an
    /// `onDelete` is decided from the read set it carries (ADR-0159).
    fn needs_no_read(&self, ev: &crate::events::Event) -> bool {
        self.host_topic || (ev.name == "gap" && ev.seq == 0 && !ev.floor_gap) || ev.name == "onDelete"
    }

    /// The verdict of an event that [`Self::needs_no_read`], on the calling thread.
    fn decide_in_memory(&self, ev: &crate::events::Event) -> Result<(), &'static str> {
        debug_assert!(self.needs_no_read(ev), "an event that reads the store was decided on the runtime");
        if self.host_topic || (ev.name == "gap" && ev.seq == 0 && !ev.floor_gap) {
            return Ok(());
        }
        crate::registrations::event_read_gate(&*self.exec, ev, &self.who)
    }

    /// One live event through the stream's gate: the deletion floor before the wait and again after the read, a
    /// permit wait with no deadline, the read on the blocking pool (ADR-0175). That one closure runs the read
    /// check and then reads the authorization floor (ADR-0158 D7); a failed read withholds the event.
    async fn gate_live(self: Arc<Self>, ev: crate::events::Event, below_floor: impl Fn(&crate::events::Event) -> bool) -> Gated {
        if below_floor(&ev) {
            return Gated::Skip;
        }
        if self.needs_no_read(&ev) {
            let v = self.decide_in_memory(&ev);
            return Gated::Event(ev, v);
        }
        let permit = self.limiter.acquire_waiting(self.anonymous).await;
        let this = self.clone();
        let read = crate::invoke::run_blocking_read(permit, move || {
            let v = crate::registrations::event_read_gate(&*this.exec, &ev, &this.who);
            (ev, v)
        })
        .await;
        match read {
            Ok((ev, _)) if below_floor(&ev) => Gated::Skip,
            Ok((ev, v)) => Gated::Event(ev, v),
            Err(_) => {
                // Names no topic: the access log and the event itself carry what an operator needs.
                tracing::warn!(target: crate::telemetry::facade::TARGET_EVENTS, "warning: an SSE event gate read task failed; the event is withheld");
                Gated::Failed
            }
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

    /// M2.1: only a bare-object GET (`/v1/<obj>`, no `:verb`) with the event-stream
    /// Accept is the SSE subscribe — and only that is exempt from the request
    /// timeout. A verb invocation (a colon, raw or encoded), a non-GET method, the
    /// collection endpoint, or a missing Accept all stay bounded.
    #[test]
    fn sse_exemption_is_scoped_to_the_subscribe_path() {
        let sse = Some("text/event-stream");
        // The genuine subscribe → exempt.
        assert!(is_sse_subscribe(&req("GET", "/v1/room/42", sse)));
        assert!(is_sse_subscribe(&req("GET", "/v1/topic", sse)));
        // A verb invocation must NOT be exempt, even with a spoofed Accept.
        assert!(!is_sse_subscribe(&req("GET", "/v1/topic:run", sse)));
        assert!(!is_sse_subscribe(&req("GET", "/v1/topic%3arun", sse))); // encoded colon
        assert!(!is_sse_subscribe(&req("GET", "/v1/topic%3Arun", sse)));
        // Not a GET, no Accept, or the collection endpoint → not exempt.
        assert!(!is_sse_subscribe(&req("POST", "/v1/topic", sse)));
        assert!(!is_sse_subscribe(&req("GET", "/v1/topic", None)));
        assert!(!is_sse_subscribe(&req("GET", "/v1", sse)));
        assert!(!is_sse_subscribe(&req("GET", "/.well-known/restact", sse)));
    }
}
