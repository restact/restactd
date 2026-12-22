//! The library never ends the process itself: a boot refusal is a typed error `run` returns, so an
//! embedder decides what to do with it. Only the binary (`host/src/main.rs`) may call
//! `std::process::exit`, plus the allowlisted sites below, each with its reason.
//!
//! Comments are blanked before matching, so a doc line that mentions `process::exit` is not a site.

use std::path::{Path, PathBuf};

/// (file relative to `host/src`, the line's trimmed text, why the process must end there).
/// Empty on purpose: add an entry only when returning an error cannot work, and say why.
const ALLOWED: &[(&str, &str, &str)] = &[
    // The compile child is a re-exec entry like the RESTACT_WORKER path: it is its own process and reports
    // to its parent through an exit code the parent classifies (ADR-0164 D1), so there is no caller to return to.
    (
        "compile_child.rs",
        "std::process::exit(0)",
        "the child's panic hook: an out-of-memory panic answered as a refusal",
    ),
    ("compile_child.rs", "std::process::exit(EXIT_PANIC)", "the child's panic hook: any other panic"),
    ("compile_child.rs", "std::process::exit(code)", "child_main: the code run_child chose"),
    ("compile_child.rs", "std::process::exit(EXIT_WATCHDOG)", "the child's wall watchdog thread"),
    // The confinement boot probe is a re-exec entry as well: it reports to its parent through one stdout line and
    // an exit code, so there is no caller to return to.
    ("confine.rs", "std::process::exit(0)", "the boot probe child: the plan applied and was reported"),
    ("confine.rs", "std::process::exit(1)", "the boot probe child: the plan could not be applied"),
    // A worker is a re-exec entry too. A returned error would reach the guest, which could catch it and write.
    (
        "worker.rs",
        "std::process::exit(1)",
        "the artifact ask: a broken exchange ends the worker before the guest sees it (ADR-0180 D4)",
    ),
];

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            rs_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

fn code_part(line: &str) -> &str {
    let t = line.trim_start();
    if t.starts_with("//") {
        return "";
    }
    line.split(" //").next().unwrap_or(line)
}

fn is_exit_call(code: &str) -> bool {
    if code.contains("process::exit") {
        return true;
    }
    // A bare `exit(..)` after `use std::process::exit` or `use std::process::{.., exit}`.
    let b = code.as_bytes();
    code.match_indices("exit(").any(|(i, _)| {
        let prev = if i == 0 { b' ' } else { b[i - 1] };
        let ident_or_path = prev.is_ascii_alphanumeric() || matches!(prev, b'_' | b'.' | b':');
        !ident_or_path && !code[..i].ends_with("fn ")
    })
}

fn no_process_exit_in_host_src_outside_the_binary() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rs_files(&src, &mut files);
    files.sort();
    let mut sites: Vec<String> = Vec::new();
    let mut allowed_hits = vec![0usize; ALLOWED.len()];
    for f in files {
        let rel = f.strip_prefix(&src).unwrap().to_string_lossy().replace('\\', "/");
        if rel == "main.rs" {
            continue;
        }
        let text = std::fs::read_to_string(&f).unwrap();
        for (n, line) in text.lines().enumerate() {
            let code = code_part(line);
            if !is_exit_call(code) {
                continue;
            }
            let trimmed = code.trim();
            if let Some(i) = ALLOWED.iter().position(|(f2, frag, _)| *f2 == rel && trimmed.contains(frag)) {
                allowed_hits[i] += 1;
                continue;
            }
            sites.push(format!("host/src/{rel}:{}: {trimmed}", n + 1));
        }
    }
    for (i, (f, frag, _)) in ALLOWED.iter().enumerate() {
        assert_eq!(allowed_hits[i], 1, "allowlist entry {f}: {frag:?} must match exactly one site");
    }
    assert!(
        sites.is_empty(),
        "{} process-exit site(s) in the library; return a BootError instead:\n{}",
        sites.len(),
        sites.join("\n")
    );
}

fn every_allowlist_entry_states_a_reason() {
    for (f, frag, why) in ALLOWED {
        assert!(!why.trim().is_empty(), "{f}: {frag:?} has no reason");
    }
}

#[test]
fn no_process_exit_in_lib_844_batch_01() {
    batch!(no_process_exit_in_host_src_outside_the_binary, every_allowlist_entry_states_a_reason,);
}
