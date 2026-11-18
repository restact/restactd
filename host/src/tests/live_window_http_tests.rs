//! The live window through the router (ADR-0169): an SSE reader the window left behind is told with a
//! `gap` frame, on the exact stream and on the scoped one, which carries one lag per channel.
use crate::app_state::AppState;
use crate::events::EventBus;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use std::sync::Arc;
use std::time::Duration;
use tokio_stream::StreamExt;
use tower::ServiceExt;

const KIB: usize = 1024;
const PUBLISHED: u64 = 64;

fn state() -> Arc<AppState> {
    let exec = crate::wasm_exec::WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("exec");
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.event_bus = Arc::new(EventBus::with_budgets(64 * KIB, 256 * KIB));
    Arc::new(st)
}

/// A subscribe needs a readable object at the topic; the write publishes on the executor's own bus, not the
/// one under test.
async fn create_object(st: &Arc<AppState>, path: &str) {
    let req = Request::builder()
        .method("PUT")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"k":1}"#))
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("router");
    assert!(resp.status().is_success(), "create {path}: {}", resp.status());
}

/// Subscribes through the router; the handler takes its receiver before the response returns, so the stream
/// holds its place without being polled.
async fn open(st: &Arc<AppState>, uri: &str) -> axum::body::BodyDataStream {
    let req = Request::builder().method("GET").uri(uri).header(header::ACCEPT, "text/event-stream").body(Body::empty()).unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("router");
    assert_eq!(resp.status(), StatusCode::OK, "subscribe to {uri}");
    resp.into_body().into_data_stream()
}

/// Reads until the frame with id `last` has arrived (bounded), then drains what is already queued.
async fn read_through(stream: &mut axum::body::BodyDataStream, last: u64) -> String {
    let want = format!("id: {last}\n");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut text = String::new();
    while !text.contains(&want) {
        match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(Some(Ok(chunk))) => text.push_str(&String::from_utf8_lossy(&chunk)),
            _ => break,
        }
    }
    while let Ok(Some(Ok(chunk))) = tokio::time::timeout(Duration::from_millis(300), stream.next()).await {
        text.push_str(&String::from_utf8_lossy(&chunk));
    }
    text
}

struct Frame {
    id: Option<u64>,
    name: String,
    data: String,
}

fn frames(text: &str) -> Vec<Frame> {
    text.split("\n\n")
        .filter_map(|block| {
            let field = |k: &str| block.lines().find_map(|l| l.strip_prefix(k).map(|v| v.trim().to_string()));
            let name = field("event:")?;
            Some(Frame { id: field("id:").and_then(|v| v.parse().ok()), name, data: field("data:").unwrap_or_default() })
        })
        .collect()
}

fn missed(f: &Frame) -> u64 {
    let v: serde_json::Value = serde_json::from_str(&f.data).expect("gap data is JSON");
    v["missed"].as_u64().unwrap_or_else(|| panic!("a counted gap, not a numberless one: {}", f.data))
}

/// What both streams must show of `t`'s own events: the gap(s) first, then a contiguous run ending at the
/// newest, as many as the window kept. Returns that count.
fn check_tail(fs: &[Frame], gap_count: usize, last: u64) -> usize {
    let gaps: Vec<&Frame> = fs.iter().filter(|f| f.name == "gap").collect();
    assert_eq!(gaps.len(), gap_count, "gap frames: {:?}", fs.iter().map(|f| (&f.name, f.id)).collect::<Vec<_>>());
    let ids: Vec<u64> = fs.iter().filter(|f| f.name == "say").filter_map(|f| f.id).collect();
    assert!(ids.windows(2).all(|w| w[1] == w[0] + 1), "the retained events are contiguous: {ids:?}");
    assert_eq!(ids.last().copied(), Some(last), "the newest event arrives");
    assert!((14..=16).contains(&ids.len()), "the window kept {} of t's events", ids.len());
    ids.len()
}

/// R11. Both streams open before any publish, so every `missed` is a number. `t/x` is published first, so
/// the window lets all of it go; then `t`, of which it keeps the last few.
/// Kills: no window (every event is delivered, no gap); a receiver that awaits while it owes a count (the
/// scoped stream, whose subtree channel holds only expired events, would send one gap instead of two).
#[tokio::test]
async fn r11_a_reader_the_window_left_behind_gets_gap_frames() {
    let st = state();
    create_object(&st, "/v1/t").await;
    let mut exact = open(&st, "/v1/t").await;
    let mut scoped = open(&st, "/v1/t?scope=subtree").await;

    let data = "x".repeat(16 * KIB);
    for _ in 0..PUBLISHED {
        st.event_bus.publish("t/x", "child", &data);
    }
    let mut last = 0;
    for _ in 0..PUBLISHED {
        last = st.event_bus.publish("t", "say", &data).seq;
    }

    let ex = frames(&read_through(&mut exact, last).await);
    let kept = check_tail(&ex, 1, last) as u64;
    let own = PUBLISHED - kept;
    let g = ex.iter().find(|f| f.name == "gap").expect("a gap");
    assert_eq!(g.id, None, "a gap carries no id");
    assert_eq!(missed(g), own, "the exact stream's gap counts what the window let go of t");
    assert_eq!(ex.iter().position(|f| f.name == "gap"), Some(0), "the exact stream's gap comes before every event");

    let sc = frames(&read_through(&mut scoped, last).await);
    check_tail(&sc, 2, last);
    let own_gap = sc.iter().position(|f| f.name == "gap" && missed(f) == own).expect("the exact channel's gap");
    let first_say = sc.iter().position(|f| f.name == "say").expect("t's events");
    assert!(own_gap < first_say, "the exact channel's gap comes before t's events on the scoped stream");
    let mut counts: Vec<u64> = sc.iter().filter(|f| f.name == "gap").map(missed).collect();
    counts.sort_unstable();
    let mut want = vec![own, PUBLISHED];
    want.sort_unstable();
    assert_eq!(counts, want, "one gap for t's channel and one for the subtree channel's expired run");
}
