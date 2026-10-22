//! ADR-0100 C.9 — request helpers shared by the process-level
//! `adr0100_c9_*.rs` pins. Every helper takes an optional trusted-identity
//! subject (`RESTACT_TRUSTED_IDENTITY_HEADER` is set to [`HEADER`] by each
//! pin), so one host serves anonymous and authenticated traffic alike.
#![allow(dead_code)]

use std::time::Duration;

use super::c7a_host::{status_of, HostProc};
use super::otlp_stub::{latest_metric_points, metrics_requests, MetricPoint, OtlpStub, Recorded};

pub const HEADER: &str = "X-C9-Subject";

fn with_subject(req: ureq::Request, subject: Option<&str>) -> ureq::Request {
    match subject {
        Some(s) => req.set(HEADER, s),
        None => req,
    }
}

pub fn call(host: &HostProc, method: &str, path: &str, subject: Option<&str>, ct: Option<&str>, body: &str) -> u16 {
    let mut req = with_subject(ureq::request(method, &format!("{}{path}", host.base)), subject);
    if let Some(ct) = ct {
        req = req.set("Content-Type", ct);
    }
    status_of(if body.is_empty() && method == "GET" { req.call() } else { req.send_string(body) })
}

pub fn call_body(host: &HostProc, method: &str, path: &str, subject: Option<&str>) -> (u16, String) {
    let req = with_subject(ureq::request(method, &format!("{}{path}", host.base)), subject);
    match req.call() {
        Ok(r) => {
            let st = r.status();
            (st, r.into_string().unwrap_or_default())
        }
        Err(ureq::Error::Status(st, r)) => (st, r.into_string().unwrap_or_default()),
        Err(e) => panic!("{method} {path}: transport error {e}"),
    }
}

/// `POST /v1/modules?verb=..&kind=..&lang=text/javascript` as `subject`.
pub fn deploy_js(host: &HostProc, subject: Option<&str>, route: &str, kind: &str, src: &str) -> u16 {
    let req = with_subject(ureq::post(&format!("{}/v1/modules", host.base)), subject)
        .set("Content-Type", "text/javascript")
        .query("verb", route)
        .query("kind", kind)
        .query("lang", "text/javascript")
        // restact#342: not a timing test; the 2 s default 408s on a loaded runner.
        .query("wall_ms", "30000");
    status_of(req.send_string(src))
}

/// SIGTERM the host (the bounded shutdown flushes the final cumulative
/// metric export), wait for its exit, then return the `/v1/metrics`
/// requests and each metric's latest points.
pub fn stop_and_collect(host: &mut HostProc, stub: &OtlpStub) -> (Vec<Recorded>, Vec<MetricPoint>) {
    host.sigterm();
    assert!(host.wait_exit(Duration::from_secs(15)).is_some(), "host must exit after SIGTERM");
    // The shutdown flush is synchronous before exit; the stub records on its own thread,
    // which a loaded runner may schedule late. Poll to a generous bound (it returns the
    // moment the request is recorded) and fail here, not later, if it never lands (restact#438).
    assert!(
        stub.wait_for(Duration::from_secs(30), |r| r.iter().any(|x| x.path == "/v1/metrics")),
        "the shutdown flush must reach the OTLP stub as a /v1/metrics request"
    );
    let reqs = metrics_requests(&stub.requests());
    let points = latest_metric_points(&reqs);
    (reqs, points)
}

pub fn named<'a>(points: &'a [MetricPoint], name: &str) -> Vec<&'a MetricPoint> {
    points.iter().filter(|p| p.name == name).collect()
}

pub fn sum_where(points: &[MetricPoint], name: &str, pred: impl Fn(&MetricPoint) -> bool) -> f64 {
    points.iter().filter(|p| p.name == name && pred(p)).map(|p| p.value).sum::<f64>() + 0.0
}
