//! The one place the integration tests write a secret's value.

/// Puts `value` at `/secrets/<name>`; returns the status and body.
pub(crate) fn put_secret(base: &str, name: &str, value: &str, headers: &[(&str, &str)]) -> (u16, String) {
    let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into();
    let mut req = agent.put(&format!("{base}/secrets/{name}")).header("Content-Type", "application/json");
    for (header, v) in headers {
        req = req.header(*header, *v);
    }
    match req.send(&serde_json::json!({ "value": value }).to_string()) {
        Ok(resp) => (resp.status().as_u16(), resp.into_body().read_to_string().unwrap_or_default()),
        Err(e) => panic!("the PUT of the secret {name} got no status: {e}"),
    }
}
