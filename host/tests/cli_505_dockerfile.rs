//! restact#505: the runtime image probes with `restactd healthcheck` and carries no `curl`
//! (design cli.md 4.1: one less tool for anyone who gets code execution in the container).
//! A static read of the repo `Dockerfile`; the builder stage keeps curl (the JS runner's WASI SDK
//! download needs it).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

fn runtime_stage() -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("Dockerfile");
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let start = text
        .lines()
        .position(|l| l.starts_with("FROM ") && l.to_ascii_lowercase().ends_with(" as runtime"))
        .expect("a `FROM ... AS runtime` stage");
    text.lines().skip(start).collect::<Vec<_>>().join("\n")
}

fn code_lines(stage: &str) -> Vec<&str> {
    stage
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect()
}

#[test]
fn runtime_image_healthcheck_runs_restactd_healthcheck() {
    let stage = runtime_stage();
    let joined = code_lines(&stage).join("\n");
    assert!(
        joined.contains("HEALTHCHECK"),
        "runtime stage has a HEALTHCHECK"
    );
    assert!(
        joined.contains(r#"CMD ["restactd", "healthcheck"]"#),
        "HEALTHCHECK must be exec-form `CMD [\"restactd\", \"healthcheck\"]`:\n{joined}"
    );
}

#[test]
fn runtime_image_has_no_curl() {
    let stage = runtime_stage();
    let hits: Vec<&str> = code_lines(&stage)
        .into_iter()
        .filter(|l| l.to_ascii_lowercase().contains("curl"))
        .collect();
    assert!(
        hits.is_empty(),
        "the runtime stage must not install or call curl: {hits:?}"
    );
    assert!(
        code_lines(&stage).join("\n").contains("ca-certificates"),
        "ca-certificates stays for outbound TLS"
    );
}
