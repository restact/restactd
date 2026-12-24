//! ADR-0100 C.9 — request helpers shared by the process-level
//! `adr0100_c9_*.rs` pins. Every helper takes an optional trusted-identity
//! subject (`RESTACT_TRUSTED_IDENTITY_HEADER` is set to [`HEADER`] by each
//! pin), so one host serves anonymous and authenticated traffic alike.
#![allow(dead_code)]

use std::time::Duration;

use super::c7a_host::{status_of, HostProc};
use super::otlp_stub::{latest_metric_points, metrics_requests, MetricPoint, OtlpStub, Recorded};

pub const HEADER: &str = "X-C9-Subject";

/// The test client: 4xx/5xx come back as ordinary responses (ureq 3 would otherwise turn them
/// into an `Err` that drops the body), and no proxy variable is honoured.
pub fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

fn with_subject<B>(req: ureq::RequestBuilder<B>, subject: Option<&str>) -> ureq::RequestBuilder<B> {
    match subject {
        Some(s) => req.header(HEADER, s),
        None => req,
    }
}

fn run(
    host: &HostProc,
    method: &str,
    path: &str,
    subject: Option<&str>,
    ct: Option<&str>,
    body: &str,
) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
    let mut req = ureq::http::Request::builder().method(method).uri(format!("{}{path}", host.base));
    if let Some(s) = subject {
        req = req.header(HEADER, s);
    }
    if let Some(ct) = ct {
        req = req.header("Content-Type", ct);
    }
    http().run(req.body(body.to_string()).expect("a well-formed test request"))
}

pub fn call(host: &HostProc, method: &str, path: &str, subject: Option<&str>, ct: Option<&str>, body: &str) -> u16 {
    status_of(run(host, method, path, subject, ct, body))
}

pub fn call_body(host: &HostProc, method: &str, path: &str, subject: Option<&str>) -> (u16, String) {
    match run(host, method, path, subject, None, "") {
        Ok(r) => {
            let st = r.status().as_u16();
            (st, r.into_body().read_to_string().unwrap_or_default())
        }
        Err(e) => panic!("{method} {path}: transport error {e}"),
    }
}

/// `POST /act/modules?verb=..&kind=..&lang=text/javascript` as `subject`.
pub fn deploy_js(host: &HostProc, subject: Option<&str>, route: &str, kind: &str, src: &str) -> u16 {
    deploy_js_granting(host, subject, route, kind, &[], src)
}

/// [`deploy_js`] for a verb that calls a model: `llm` is granted only when the deployment names it.
#[allow(dead_code)]
pub fn deploy_js_llm(host: &HostProc, subject: Option<&str>, route: &str, kind: &str, src: &str) -> u16 {
    deploy_js_granting(host, subject, route, kind, &["llm"], src)
}

fn deploy_js_granting(
    host: &HostProc,
    subject: Option<&str>,
    route: &str,
    kind: &str,
    grants: &[&str],
    src: &str,
) -> u16 {
    let mut req = with_subject(http().post(&format!("{}/act/modules", host.base)), subject)
        .header("Content-Type", "text/javascript")
        .query("verb", route)
        .query("kind", kind)
        .query("lang", "text/javascript")
        // restact#342: not a timing test; the 2 s default 504s on a loaded runner.
        .query("wall_ms", "30000");
    // A publishing fixture holds `event` only when the deployment names it.
    if kind == "action" {
        req = req.query("event", "allow");
    }
    for g in grants {
        req = req.query(g, "allow");
    }
    status_of(req.send(src))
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
