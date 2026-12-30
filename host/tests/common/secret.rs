//! The one place the integration tests write a secret's value.

/// Puts `value` at `/secrets/<name>`; returns the status and body.
pub(crate) fn put_secret(base: &str, name: &str, value: &str, headers: &[(&str, &str)]) -> (u16, String) {
    put_secret_body(base, name, &serde_json::json!({ "value": value }), headers)
}

/// Puts `members` at `/secrets/<name>`: `value`, `connectors`, `verifiers` or `$policy`.
pub(crate) fn put_secret_body(
    base: &str,
    name: &str,
    members: &serde_json::Value,
    headers: &[(&str, &str)],
) -> (u16, String) {
    let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into();
    let mut req = agent.put(&format!("{base}/secrets/{name}")).header("Content-Type", "application/json");
    for (header, v) in headers {
        req = req.header(*header, *v);
    }
    match req.send(&members.to_string()) {
        Ok(resp) => (resp.status().as_u16(), resp.into_body().read_to_string().unwrap_or_default()),
        Err(e) => panic!("the PUT of the secret {name} got no status: {e}"),
    }
}
