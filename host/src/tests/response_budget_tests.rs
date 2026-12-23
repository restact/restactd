//! The per-node byte budget for response bodies held while a client reads slowly: accounting, fairness, the
//! release point, the env parsers and two source scans.
//!
//! Written against the seam `response_budget::{ResponseBudget, Charge, ChargedBody, hold, parse,
//! parse_send_buffer, DEFAULT_BYTES, EXEMPT_BYTES}`. `ResponseBudget::new` takes any cap (no floor), so
//! these cells use KiB-sized budgets; the floor lives in `parse`.
use crate::response_budget::{self, Charge, ChargedBody, ResponseBudget, DEFAULT_BYTES, EXEMPT_BYTES};
use axum::body::{Body, Bytes};
use http_body::Body as _;
use std::sync::Arc;
use std::time::Duration;

const KIB: usize = 1024;
const BUDGET_VAR: &str = "RESTACT_MAX_INFLIGHT_RESPONSE_BYTES";
const SEND_VAR: &str = "RESTACT_SEND_BUFFER_BYTES";

fn budget(cap: usize) -> Arc<ResponseBudget> {
    Arc::new(ResponseBudget::new(cap))
}

fn charges_fill_to_exactly_the_cap_and_the_next_is_refused_untaken() {
    let b = budget(100 * KIB);
    let a = b.try_charge(60 * KIB).expect("60 KiB fits");
    let c = b.try_charge(40 * KIB).expect("the last KiB up to the cap fits");
    assert_eq!(b.used_bytes(), 100 * KIB);
    assert_eq!(b.cap_bytes(), 100 * KIB);
    assert!(b.try_charge(1).is_none(), "one byte over the cap is refused");
    assert_eq!(b.used_bytes(), 100 * KIB, "a refused charge takes nothing");
    drop(a);
    assert_eq!(b.used_bytes(), 40 * KIB, "dropping a charge returns exactly what it took");
    drop(c);
    assert_eq!(b.used_bytes(), 0);
}

fn a_charge_rounds_up_to_the_next_kib() {
    let b = budget(10 * KIB);
    let one = b.try_charge(1).expect("1 byte fits");
    assert_eq!(b.used_bytes(), KIB, "1 byte takes 1 KiB");
    let two = b.try_charge(KIB + 1).expect("1 KiB + 1 byte fits");
    assert_eq!(b.used_bytes(), 3 * KIB, "KiB + 1 byte takes 2 KiB");
    drop((one, two));
    assert_eq!(b.used_bytes(), 0);
}

fn sixteen_threads_never_see_more_than_the_cap_and_end_at_zero() {
    let cap = 256 * KIB;
    let b = budget(cap);
    let over = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let handles: Vec<_> = (0..16u64)
        .map(|t| {
            let (b, over) = (b.clone(), over.clone());
            std::thread::spawn(move || {
                let mut x = 0x9E37_79B9_7F4A_7C15u64 ^ (t + 1).wrapping_mul(0xD6E8_FEB8_6659_FD93);
                let mut held: Vec<Charge> = Vec::new();
                for _ in 0..4000 {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    if x.is_multiple_of(3) && !held.is_empty() {
                        held.swap_remove((x as usize >> 8) % held.len());
                    } else if let Some(c) = b.try_charge(1 + (x as usize >> 16) % (40 * KIB)) {
                        held.push(c);
                    }
                    if b.used_bytes() > cap {
                        over.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                }
            })
        })
        .collect();
    for h in handles {
        h.join().expect("worker thread");
    }
    assert!(!over.load(std::sync::atomic::Ordering::SeqCst), "used_bytes passed the cap");
    assert_eq!(b.used_bytes(), 0, "every charge was returned");
}

async fn a_waiting_charge_is_served_in_order_and_a_later_small_one_cannot_jump_it() {
    let b = budget(100 * KIB);
    let held = b.try_charge(100 * KIB).expect("fill the budget");
    let b2 = b.clone();
    let waiter = tokio::spawn(async move { b2.charge(60 * KIB).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiter.is_finished(), "a full budget queues the waiter");

    // Free the whole budget: the queued waiter is handed its 60 KiB first, so only 40 KiB are left.
    drop(held);
    assert!(
        b.try_charge(41 * KIB).is_none(),
        "the freed KiB went to the queued waiter first, so a later charge cannot take its share"
    );
    let got = tokio::time::timeout(Duration::from_secs(2), waiter).await.expect("the waiter completes").expect("join");
    assert_eq!(b.used_bytes(), 60 * KIB);
    drop(got);
}

async fn freeing_less_than_a_waiter_needs_does_not_let_a_later_try_charge_through() {
    let b = budget(100 * KIB);
    let big = b.try_charge(70 * KIB).expect("70 KiB");
    let small = b.try_charge(30 * KIB).expect("30 KiB");
    let b2 = b.clone();
    let waiter = tokio::spawn(async move { b2.charge(80 * KIB).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiter.is_finished());

    drop(small);
    // 30 KiB is free; the queued 80 KiB request cannot use it, and an atomic counter would let 1 KiB through.
    assert!(b.try_charge(KIB).is_none(), "a queued waiter keeps its place against a later try_charge");
    assert!(!waiter.is_finished(), "30 KiB free is not enough for 80 KiB");

    drop(big);
    let got =
        tokio::time::timeout(Duration::from_secs(2), waiter).await.expect("freeing enough completes it").expect("join");
    assert_eq!(b.used_bytes(), 80 * KIB);
    drop(got);
    assert_eq!(b.used_bytes(), 0);
}

fn a_charge_above_the_cap_takes_the_whole_cap_and_runs_alone() {
    let b = budget(64 * KIB);
    let small = b.try_charge(KIB).expect("1 KiB");
    assert!(b.try_charge(100 * KIB).is_none(), "an oversize charge is not admitted into a busy budget");
    assert_eq!(b.used_bytes(), KIB, "the refusal took nothing");
    drop(small);
    let big = b.try_charge(100 * KIB).expect("an oversize charge is admitted into an empty budget");
    assert_eq!(b.used_bytes(), 64 * KIB, "it takes exactly the cap");
    assert!(b.try_charge(1).is_none(), "and nothing runs beside it");
    drop(big);
    assert_eq!(b.used_bytes(), 0, "it returns in full");
}

async fn a_cancelled_wait_leaves_the_budget_where_it_was_and_a_later_waiter_completes() {
    let b = budget(100 * KIB);
    let held = b.try_charge(100 * KIB).expect("fill");
    let cancelled = tokio::time::timeout(Duration::from_millis(100), b.charge(50 * KIB)).await;
    assert!(cancelled.is_err(), "the wait timed out");
    assert_eq!(b.used_bytes(), 100 * KIB, "the dropped wait took nothing");

    let b2 = b.clone();
    let waiter = tokio::spawn(async move { b2.charge(50 * KIB).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(held);
    let got =
        tokio::time::timeout(Duration::from_secs(2), waiter).await.expect("a later waiter completes").expect("join");
    assert_eq!(b.used_bytes(), 50 * KIB);
    drop(got);
    assert_eq!(b.used_bytes(), 0);
}

fn a_frame_keeps_its_charge_until_the_last_clone_of_its_bytes_drops() {
    let b = budget(512 * KIB);
    let charge = b.try_charge(200 * KIB).expect("200 KiB");
    let frame = response_budget::hold(Bytes::from(vec![7u8; 200 * KIB]), charge);
    assert_eq!(frame.len(), 200 * KIB);
    assert!(frame.iter().all(|x| *x == 7), "hold forwards the bytes unchanged");
    assert_eq!(b.used_bytes(), 200 * KIB, "the charge rides inside the bytes");
    let clone = frame.clone();
    drop(frame);
    assert_eq!(b.used_bytes(), 200 * KIB, "a clone keeps the charge after the original drops");
    let slice = clone.slice(10..20);
    drop(clone);
    assert_eq!(b.used_bytes(), 200 * KIB, "a slice of the frame keeps it too");
    drop(slice);
    assert_eq!(b.used_bytes(), 0, "dropping the last clone returns it");
}

fn the_wrapping_body_forwards_an_exact_size_hint_and_the_bytes() {
    let b = budget(512 * KIB);
    let charge = b.try_charge(200 * KIB).expect("200 KiB");
    let inner = Body::from(vec![1u8; 200 * KIB]);
    let wrapped = ChargedBody::new(inner, charge);
    assert_eq!(wrapped.size_hint().exact(), Some(204_800), "Content-Length survives only if the hint is exact");
    let rt = tokio::runtime::Builder::new_current_thread().build().expect("runtime");
    let bytes = rt.block_on(async { http_body_util::BodyExt::collect(wrapped).await.expect("collect").to_bytes() });
    assert_eq!(bytes.len(), 200 * KIB);
    assert_eq!(b.used_bytes(), 200 * KIB, "the collected bytes still hold the charge");
    drop(bytes);
    assert_eq!(b.used_bytes(), 0);
}

fn the_budget_parser_takes_the_default_off_a_number_in_range_and_refuses_the_rest() {
    assert_eq!(response_budget::parse(None), Ok(Some(268_435_456)));
    for off in ["off", " off ", "0", "000"] {
        assert_eq!(response_budget::parse(Some(off)), Ok(None), "{off:?} switches the budget off");
    }
    assert_eq!(response_budget::parse(Some("12582912")), Ok(Some(12_582_912)), "the floor is accepted");
    assert_eq!(response_budget::parse(Some("4398046510080")), Ok(Some(4_398_046_510_080)), "u32::MAX KiB is accepted");
    let floor = response_budget::parse(Some("12582911")).expect_err("one below the floor");
    assert!(
        floor.contains(BUDGET_VAR) && floor.contains("12582912") && floor.ends_with("refusing to start"),
        "{floor}"
    );
    for bad in ["", " ", "-1", "+1", "1e9", "256MiB", "0x100", "4398046510081", "99999999999999999999999999"] {
        let e = response_budget::parse(Some(bad)).expect_err(bad);
        assert!(e.contains(BUDGET_VAR) && e.ends_with("refusing to start"), "{bad:?}: {e}");
    }
    let e = response_budget::parse(Some("12\u{7}MiB")).expect_err("a control character");
    assert!(!e.contains('\u{7}') && e.contains("\\x07"), "the raw value is echoed escaped: {e:?}");
}

fn the_send_buffer_parser_takes_the_default_off_a_number_in_range_and_refuses_the_rest() {
    assert_eq!(response_budget::parse_send_buffer(None), Ok(Some(65_536)));
    for off in ["off", "0"] {
        assert_eq!(response_budget::parse_send_buffer(Some(off)), Ok(None), "{off:?} leaves the kernel to autotune");
    }
    assert_eq!(response_budget::parse_send_buffer(Some("4096")), Ok(Some(4096)));
    assert_eq!(response_budget::parse_send_buffer(Some("1073741824")), Ok(Some(1_073_741_824)));
    for bad in ["4095", "1073741825", "64KiB", "", "-1"] {
        let e = response_budget::parse_send_buffer(Some(bad)).expect_err(bad);
        assert!(e.contains(SEND_VAR) && e.ends_with("refusing to start"), "{bad:?}: {e}");
    }
}

/// The production text of one source file: `#[cfg(test)] mod x { ... }` blocks removed (each ends at the
/// next line that is exactly `}`), and comment lines dropped.
fn production_lines(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let (mut skip, mut pending) = (false, false);
    for (i, l) in text.lines().enumerate() {
        if skip {
            skip = l != "}";
            continue;
        }
        if pending {
            pending = false;
            let t = l.trim_start_matches("pub(crate) ").trim_start_matches("pub ");
            if t.starts_with("mod ") && l.trim_end().ends_with('{') {
                skip = true;
                continue;
            }
        }
        if l == "#[cfg(test)]" {
            pending = true;
            continue;
        }
        if l.trim_start().starts_with("//") {
            continue;
        }
        out.push((i + 1, l.to_string()));
    }
    out
}

fn rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    for e in std::fs::read_dir(dir).expect("read_dir") {
        let p = e.expect("entry").path();
        if p.is_dir() {
            if p.file_name().is_some_and(|n| n == "tests") {
                continue;
            }
            rust_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs")
            && !p.file_name().is_some_and(|n| n.to_string_lossy().ends_with("tests.rs"))
        {
            out.push(p);
        }
    }
}

/// Every site that builds a streamed or custom response body must be classified, so a new one cannot land
/// charged by nothing. The class of each allowed file is the value.
const STREAM_SITES: &[(&str, &str)] = &[
    ("sse.rs", "SSE, charged by the replay accounting"),
    ("body_budget.rs", "request-side wrapper"),
    ("server/serve.rs", "request-side wrapper"),
    ("server/middleware.rs", "an empty body on a bodyless status, nothing to charge"),
    ("unread_body.rs", "request-side wrapper"),
    ("response_budget.rs", "the response wrapper"),
];

fn every_streamed_body_site_in_production_code_is_classified() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for (file, _) in STREAM_SITES {
        assert!(src.join(file).is_file(), "the allowlist names {file}, which does not exist");
    }
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    let (mut seen_sse, mut unclassified) = (false, Vec::new());
    for f in files {
        let rel = f.strip_prefix(&src).expect("under src").to_string_lossy().replace('\\', "/");
        let text = std::fs::read_to_string(&f).expect("read");
        for (n, l) in production_lines(&text) {
            if ["Body::from_stream(", "Sse::new(", "Body::new("].iter().any(|p| l.contains(p)) {
                seen_sse |= rel == "sse.rs";
                if !STREAM_SITES.iter().any(|(allowed, _)| *allowed == rel) {
                    unclassified.push(format!("{rel}:{n}: {}", l.trim()));
                }
            }
        }
    }
    assert!(seen_sse, "the scan found no SSE site: the scanner is blind");
    assert!(
        unclassified.is_empty(),
        "a streamed response body must be classified for the response budget before it lands:\n{}",
        unclassified.join("\n")
    );
}

fn the_default_budget_fits_every_in_flight_object_and_the_exemption_is_64_kib() {
    // wasm_exec::types::MAX_OBJECT_BYTES (1 MiB), which is private to that module.
    const MAX_OBJECT_BYTES: usize = 1024 * 1024;
    const { assert!(DEFAULT_BYTES >= 256 * MAX_OBJECT_BYTES, "the default holds 256 maximum-size objects at once") };
    assert_eq!(EXEMPT_BYTES, 65_536);
}

/// hyper copies each frame into its own buffer, and drops ours at once, unless its writes are vectored.
fn the_http1_builder_pins_the_queue_strategy() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/server");
    let mut files = Vec::new();
    rust_files(&dir, &mut files);
    let found = files.iter().any(|f| {
        production_lines(&std::fs::read_to_string(f).expect("read")).iter().any(|(_, l)| l.contains("writev(true)"))
    });
    assert!(found, "no production file under src/server/ sets writev(true) on the HTTP/1 builder");
}

fn take_after_exhaustion_is_none_and_take_zero_takes_nothing() {
    let b = budget(10 * KIB);
    let mut c = b.try_charge(3 * KIB).expect("3 KiB");
    assert!(c.take(0).is_none(), "zero bytes take nothing");
    assert_eq!(b.used_bytes(), 3 * KIB);
    let a = c.take(2 * KIB).expect("2 KiB");
    let rest = c.take(10 * KIB).expect("the remaining 1 KiB, never more than is left");
    assert!(c.take(1).is_none(), "an exhausted charge yields nothing");
    assert!(c.take(KIB).is_none());
    drop((a, rest, c));
    assert_eq!(b.used_bytes(), 0);
}

#[tokio::test]
async fn a_charged_multi_frame_body_whose_rounded_frames_exceed_the_charge_does_not_panic() {
    let b = budget(100 * KIB);
    let charge = b.try_charge(4 * KIB).expect("4 KiB");
    let frames: Vec<Result<Bytes, std::io::Error>> = (0..4).map(|_| Ok(Bytes::from(vec![1u8; KIB + 1]))).collect();
    let body = ChargedBody::new(Body::from_stream(futures_util::stream::iter(frames)), charge);
    let mut body = std::pin::pin!(body);
    let mut got = 0;
    while let Some(f) = std::future::poll_fn(|cx| http_body::Body::poll_frame(body.as_mut(), cx)).await {
        got += f.expect("frame").into_data().map(|d| d.len()).unwrap_or(0);
    }
    assert_eq!(got, 4 * (KIB + 1));
}

#[test]
fn response_budget_charge_rounding_and_frame_cases() {
    crate::tests::test_support::run_cases!(
        charges_fill_to_exactly_the_cap_and_the_next_is_refused_untaken,
        a_charge_rounds_up_to_the_next_kib,
        sixteen_threads_never_see_more_than_the_cap_and_end_at_zero,
        a_charge_above_the_cap_takes_the_whole_cap_and_runs_alone,
        a_frame_keeps_its_charge_until_the_last_clone_of_its_bytes_drops,
        the_wrapping_body_forwards_an_exact_size_hint_and_the_bytes,
    );
}

#[test]
fn response_budget_parsers_static_scan_and_take_cases() {
    crate::tests::test_support::run_cases!(
        the_budget_parser_takes_the_default_off_a_number_in_range_and_refuses_the_rest,
        the_send_buffer_parser_takes_the_default_off_a_number_in_range_and_refuses_the_rest,
        every_streamed_body_site_in_production_code_is_classified,
        the_default_budget_fits_every_in_flight_object_and_the_exemption_is_64_kib,
        the_http1_builder_pins_the_queue_strategy,
        take_after_exhaustion_is_none_and_take_zero_takes_nothing,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn response_budget_waiter_fifo_and_cancellation_cases() {
    crate::tests::test_support::run_async_cases!(
        a_waiting_charge_is_served_in_order_and_a_later_small_one_cannot_jump_it,
        freeing_less_than_a_waiter_needs_does_not_let_a_later_try_charge_through,
        a_cancelled_wait_leaves_the_budget_where_it_was_and_a_later_waiter_completes,
    );
}
