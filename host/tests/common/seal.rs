//! The one place the integration tests write a secrets-mount value, so a change of door is one edit.

/// Writes `value` at `path`; returns the status and body. Assert only on success or the refusal status: a success
/// status depends on the door.
pub(crate) fn seal(base: &str, path: &str, value: &str, headers: &[(&str, &str)]) -> (u16, String) {
    let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into();
    let mut req = agent.post(&format!("{base}/act/{path}:seal")).header("Content-Type", "application/json");
    for (name, v) in headers {
        req = req.header(*name, *v);
    }
    match req.send(&serde_json::json!({ "value": value }).to_string()) {
        Ok(resp) => (resp.status().as_u16(), resp.into_body().read_to_string().unwrap_or_default()),
        Err(e) => panic!("value write at {path} failed to even get a status: {e}"),
    }
}
