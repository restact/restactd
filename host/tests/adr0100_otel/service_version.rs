//! Every exported signal's resource carries `service.version`, the version that begins the `--version`
//! line, unless the operator names one in `OTEL_RESOURCE_ATTRIBUTES`. The rest of the build information
//! is not exported.

#![cfg(feature = "otel")]
use crate::c7a_host::HostProc;
use crate::otlp_stub::{needle_hits, OtlpStub, Recorded};
use crate::private_tempdir;

use std::collections::BTreeMap;
use std::process::{Command, Stdio};
use std::time::Duration;

const SIGNALS: [&str; 3] = ["resourceSpans", "resourceMetrics", "resourceLogs"];

/// The resource attributes of every exported batch, under the signal's own envelope name.
fn resources(reqs: &[Recorded]) -> BTreeMap<&'static str, Vec<BTreeMap<String, String>>> {
    let mut out: BTreeMap<&'static str, Vec<BTreeMap<String, String>>> = BTreeMap::new();
    for j in reqs.iter().filter_map(|r| r.json.as_ref()) {
        for signal in SIGNALS {
            for batch in j.get(signal).and_then(|v| v.as_array()).into_iter().flatten() {
                let attrs = batch["resource"]["attributes"].as_array().into_iter().flatten();
                let attrs = attrs.filter_map(|a| {
                    Some((a["key"].as_str()?.to_string(), a["value"]["stringValue"].as_str()?.to_string()))
                });
                out.entry(signal).or_default().push(attrs.collect());
            }
        }
    }
    out
}

fn exports(extra_env: &[(&str, &str)]) -> Vec<Recorded> {
    let stub = OtlpStub::start();
    let data = private_tempdir::private_tempdir();
    let url = stub.base_url();
    let mut env = vec![("OTEL_EXPORTER_OTLP_ENDPOINT", url.as_str()), ("RESTACT_ACCESS_LOG", "1")];
    env.extend_from_slice(extra_env);
    let mut host = HostProc::start_in(data.path(), &env);
    assert!((200..300).contains(&host.put("/act/svcver/x", r#"{"k":"v"}"#)));
    host.sigterm();
    assert!(host.wait_exit(Duration::from_secs(15)).is_some(), "host must exit");
    stub.wait_for(Duration::from_secs(20), |r| resources(r).len() == SIGNALS.len());
    stub.requests()
}

fn version_line() -> String {
    let o = Command::new(env!("CARGO_BIN_EXE_restactd"))
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .expect("restactd --version");
    String::from_utf8(o.stdout).expect("utf-8").trim_end().to_string()
}

fn assert_every_batch_has(reqs: &[Recorded], key: &str, want: &str) {
    let got = resources(reqs);
    for signal in SIGNALS {
        let batches = got.get(signal).unwrap_or_else(|| panic!("control: {signal} must export; got {got:?}"));
        for attrs in batches {
            assert_eq!(attrs.get(key).map(String::as_str), Some(want), "{signal}: {key} in {attrs:?}");
        }
    }
}

fn every_signal_carries_the_version() {
    let line = version_line();
    let toks: Vec<&str> = line.split(' ').collect();
    let reqs = exports(&[]);
    assert_every_batch_has(&reqs, "service.version", toks[1]);
    let triple = toks[3].strip_prefix("target=").expect("target= in the line");
    let hits = needle_hits(&reqs, triple);
    assert!(hits.is_empty(), "the boot event's fields and text stay on the host: {hits:?}");
}

fn the_operators_version_wins() {
    let reqs = exports(&[
        ("OTEL_SERVICE_NAME", "svcver"),
        ("OTEL_RESOURCE_ATTRIBUTES", "service.version=op-7,deployment.environment.name=test"),
    ]);
    assert_every_batch_has(&reqs, "service.version", "op-7");
    assert_every_batch_has(&reqs, "service.name", "svcver");
    assert_every_batch_has(&reqs, "deployment.environment.name", "test");
}

#[test]
fn service_version_batch_01() {
    batch!(every_signal_carries_the_version, the_operators_version_wins,);
}
