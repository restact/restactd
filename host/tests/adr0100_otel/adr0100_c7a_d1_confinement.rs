//! ADR-0100 C.7a — D1's confinement rule as a structural pin: `telemetry.rs`
//! is the ONE module in `host/src/` that may name an OpenTelemetry crate
//! (`opentelemetry`, `opentelemetry_sdk`, `opentelemetry_otlp`,
//! `tracing_opentelemetry`, …). Every such path contains the lowercase
//! substring `opentelemetry`, so the pin is simply: that substring appears in
//! no other `.rs` file under `host/src/` — comments included, which keeps the
//! rule unambiguous (prose there spells it "OpenTelemetry").
//!
//! Companion to `adr0100_telemetry_boot.rs`'s T6(ii) (no `OTEL_` literal
//! outside `telemetry.rs`). Runs in every build, with or without `otel`.
//!
//! Mutation (run once, restored by writing the bytes back): add
//! `use opentelemetry as _;` to `host/src/lib.rs` → this test RED; the
//! negative control below (the substring IS present in `telemetry.rs` on an
//! `otel`-capable tree) stays green.

use std::path::{Path, PathBuf};

fn visit_rs_files(dir: &Path, f: &mut dyn FnMut(&Path)) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            visit_rs_files(&path, f);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            f(&path);
        }
    }
}

fn adr0100_c7a_d1_opentelemetry_named_only_in_telemetry_rs() {
    let src_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut offenders = Vec::new();
    let mut files = 0usize;
    visit_rs_files(&src_dir, &mut |path| {
        files += 1;
        let rel = path.strip_prefix(&src_dir).unwrap_or(path);
        if rel == Path::new("telemetry.rs") {
            return;
        }
        let text = std::fs::read_to_string(path).unwrap_or_default();
        for (i, line) in text.lines().enumerate() {
            if line.contains("opentelemetry") {
                offenders.push(format!("{}:{}: {}", rel.display(), i + 1, line.trim()));
            }
        }
    });
    assert!(files > 50, "walked only {files} .rs files under host/src — wrong directory?");
    assert!(
        offenders.is_empty(),
        "ADR-0100 D1: only host/src/telemetry.rs may name an OpenTelemetry crate; found:\n{}",
        offenders.join("\n")
    );
}

/// Negative control: the exporter body really lives in `telemetry.rs`, so the
/// pin above is not vacuously green because the name appears nowhere.
fn adr0100_c7a_d1_control_telemetry_rs_does_name_the_crates() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/telemetry.rs");
    let text = std::fs::read_to_string(&path).expect("read host/src/telemetry.rs");
    for needle in ["opentelemetry_sdk::", "opentelemetry_otlp::", "tracing_opentelemetry::"] {
        assert!(
            text.contains(needle),
            "control: telemetry.rs must use `{needle}` (the otel exporter body lives there)"
        );
    }
}

#[test]
fn adr0100_c7a_d1_confinement_batch_01() {
    batch!(
        adr0100_c7a_d1_opentelemetry_named_only_in_telemetry_rs,
        adr0100_c7a_d1_control_telemetry_rs_does_name_the_crates,
    );
}
