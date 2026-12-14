//! restact#505: the runtime image probes with `restactd healthcheck` and carries no `curl`
//! (design cli.md 4.1: one less tool for anyone who gets code execution in the container).
//! A static read of the repo `Dockerfile`; only the runtime stage is held to it (the build stages
//! may use curl, e.g. the runners stage's WASI SDK download).

fn dockerfile() -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("Dockerfile");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn runtime_stage() -> String {
    let text = dockerfile();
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
    // Outbound TLS roots come from the base image: distroless `cc` ships
    // /etc/ssl/certs/ca-certificates.crt (scripts/ci/image-structure.sh checks the built image).
    assert!(
        stage
            .lines()
            .next()
            .is_some_and(|l| l.starts_with("FROM ${RUNTIME_BASE} ")),
        "the runtime stage builds on ${{RUNTIME_BASE}}"
    );
    let text = dockerfile();
    assert!(
        text.lines().any(|l| l == "ARG RUNTIME_BASE=runtime-base"),
        "RUNTIME_BASE defaults to the runtime-base stage"
    );
    assert!(
        text.lines().any(|l| l.starts_with("FROM gcr.io/distroless/cc-debian")
            && l.ends_with(" AS runtime-base")),
        "runtime-base is distroless cc, which carries the CA bundle for outbound TLS"
    );
}

#[test]
fn cli_505_dockerfile_batch_01() {
    batch!(
        runtime_image_healthcheck_runs_restactd_healthcheck,
        runtime_image_has_no_curl,
    );
}
