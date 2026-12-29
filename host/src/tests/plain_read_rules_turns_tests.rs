//! A plain read reads its row again after each declaration change, and after three changes in a row is refused
//! `unavailable` (`503`, `Retry-After: 1` over HTTP).

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::tests::grants_tests::{backends, token};
use crate::tests::plain_read_rules_tests::{got, reader, reads, set_up, stop, Got, Place, Set, OWNER, PUBLIC};
use crate::tests::running_read_rules_case_tests::declare;
use crate::tests::running_read_rules_tests::{Cfg, Fx, MEMBER};

/// Whether the reader got to its hold, waiting while it is still running.
pub(super) fn held<T>(reached: &Receiver<()>, reader: &JoinHandle<T>) -> bool {
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        match reached.recv_timeout(Duration::from_millis(50)) {
            Ok(()) => return true,
            Err(RecvTimeoutError::Disconnected) => return false,
            Err(RecvTimeoutError::Timeout) => {
                if reader.is_finished() {
                    return reached.try_recv().is_ok();
                }
                assert!(Instant::now() < until, "the reader neither stopped nor ended");
            }
        }
    }
}

/// Runs `read`, stopped after each of its first `changes.len()` reads of the row while the declaration is replaced.
/// Returns its answer and how many holds it reached.
fn under_changes<T: Send + 'static>(
    s: &Set,
    changes: &[&[&str]],
    read: impl FnOnce() -> T + Send + 'static,
) -> (T, usize) {
    let (mut reached, mut go, hook) = stop();
    s.fx.fault.after_next_get_attrs(&s.row, hook);
    let thread = std::thread::spawn(read);
    let mut made = 0;
    for (i, list) in changes.iter().enumerate() {
        if !held(&reached, &thread) {
            break;
        }
        made += 1;
        declare(&s.fx, &s.keep, "instance", false, list, OWNER);
        let release = go.clone();
        if i + 1 < changes.len() {
            let (next_reached, next_go, hook) = stop();
            s.fx.fault.after_next_get_attrs(&s.row, hook);
            (reached, go) = (next_reached, next_go);
        }
        let _ = release.send(());
    }
    (thread.join().expect("reader thread"), made)
}

pub(super) struct Turns {
    pub(super) name: &'static str,
    /// The read list before the first change, then each list in turn.
    pub(super) read: &'static [&'static str],
    pub(super) changes: &'static [&'static [&'static str]],
    pub(super) want: Got,
}

pub(super) const CAROL: &[&str] = &["sub:carol"];

pub(super) const TURNS: [Turns; 4] = [
    Turns { name: "two changes ending open", read: OWNER, changes: &[CAROL, PUBLIC], want: Got::Value },
    Turns { name: "two changes ending closed", read: OWNER, changes: &[PUBLIC, OWNER], want: Got::Nothing },
    Turns { name: "three changes ending open", read: OWNER, changes: &[CAROL, OWNER, PUBLIC], want: Got::Unavailable },
    Turns {
        name: "three changes ending closed",
        read: OWNER,
        changes: &[PUBLIC, CAROL, OWNER],
        want: Got::Unavailable,
    },
];

#[tokio::test]
async fn a_read_is_refused_after_three_changes_in_a_row() {
    let mut wrong = Vec::new();
    for b in backends() {
        for place in [Place::Checked, Place::Withheld, Place::ForUse, Place::Repr, Place::GetAt] {
            for t in &TURNS {
                let fx = Fx::new(b.store.clone(), Cfg::default()).await;
                let s = set_up(fx, place, t.read).await;
                let read = reader(&s);
                let (out, made) = under_changes(&s, t.changes, read);
                if out != t.want || made != t.changes.len() {
                    wrong.push(format!(
                        "[{}] {place:?} {}: {out:?} after {made} holds, want {:?}",
                        b.name, t.name, t.want
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// A `GET` of `path` as bob: the status, `Retry-After` and what the body gave for the member.
pub(super) fn get(st: Arc<AppState>, path: String) -> impl FnOnce() -> (StatusCode, Option<String>, Got) {
    move || {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async move {
            let req = Request::builder()
                .method("GET")
                .uri(format!("/act/{path}"))
                .header(header::AUTHORIZATION, format!("Bearer {}", token("bob")))
                .body(Body::empty())
                .expect("request");
            let resp = crate::grants::test_router(&st).oneshot(req).await.expect("response");
            let status = resp.status();
            let after = resp.headers().get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()).map(String::from);
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
            let body: Value = serde_json::from_slice(&body).unwrap_or_default();
            (status, after, got(body.get(MEMBER)))
        })
    }
}

#[tokio::test]
async fn an_http_get_is_refused_503_after_three_changes_in_a_row() {
    let mut wrong = Vec::new();
    for b in backends() {
        for t in &TURNS {
            let fx = Fx::new(b.store.clone(), Cfg::default()).await;
            let s = set_up(fx, Place::Repr, t.read).await;
            let read = get(s.fx.st.clone(), s.asked.clone());
            let ((status, after, member), made) = under_changes(&s, t.changes, read);
            let right = match t.want {
                Got::Unavailable => status == StatusCode::SERVICE_UNAVAILABLE && after.as_deref() == Some("1"),
                want => status == StatusCode::OK && member == want,
            };
            if !right || made != t.changes.len() {
                wrong.push(format!("[{}] {}: {status} {member:?} after {made} holds", b.name, t.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[tokio::test]
async fn an_http_get_with_no_declaration_change_reads_the_row_once() {
    let mut wrong = Vec::new();
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Cfg::default()).await;
        let s = set_up(fx, Place::Repr, PUBLIC).await;
        let before = reads(&s.fx, &s.row);
        let read = get(s.fx.st.clone(), s.asked.clone());
        let (status, _, member) = std::thread::spawn(read).join().expect("reader thread");
        assert!(status == StatusCode::OK && member == Got::Value, "[{}] control", b.name);
        let made = reads(&s.fx, &s.row) - before;
        if made != 1 {
            wrong.push(format!("[{}] {made} reads of the row", b.name));
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}
