//! Every process a host or cli test starts is owned by `common/kill_on_drop.rs` from the moment of spawn, so a
//! panic leaves no orphan. `.output()` and `.status()` wait at once and are not spawns here.
//!
//! Comments and literals are blanked first, so a spawn inside a fixture string is not a site.
//! A `Command` imported under another name and spawned by path (`Cmd::spawn(&mut c)`) is not seen.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

use crate::kill_on_drop::SpawnOwned;
use crate::rust_source::blank_source;

/// The trees scanned, relative to the repository root. The `src` trees hold unit tests beside production code.
const TREES: &[&str] = &["host/tests", "host/src", "cli/tests", "cli/src"];

/// (file relative to the repository root, why its one spawn needs no other owner).
const ALLOWED: &[(&str, &str)] = &[
    ("host/tests/common/kill_on_drop.rs", "the owner's own spawn"),
    ("host/src/compile_child.rs", "production: the compile child"),
    ("host/src/confine.rs", "production: the boot probe"),
    ("host/src/process_exec.rs", "production: the isolation worker"),
];

fn ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Line numbers of `.spawn()` calls and `Command::spawn` paths in `text`. A thread or task spawn takes an
/// argument, so the empty parentheses tell a process spawn apart.
fn spawn_sites(text: &str) -> Vec<usize> {
    let code = blank_source(text, false);
    let mut out = Vec::new();
    for (at, _) in code.match_indices("spawn") {
        let (before, after) = (code[..at].trim_end(), &code[at + "spawn".len()..]);
        if after.starts_with(ident) || code[..at].ends_with(ident) {
            continue;
        }
        let method = before.ends_with('.')
            && after.trim_start().strip_prefix('(').is_some_and(|rest| rest.trim_start().starts_with(')'));
        let path = before
            .strip_suffix("::")
            .is_some_and(|head| head.trim_end().rsplit(|c: char| !ident(c)).next() == Some("Command"));
        if method || path {
            out.push(code[..at].matches('\n').count() + 1);
        }
    }
    out
}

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

fn every_process_spawn_in_a_test_goes_through_the_shared_owner() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for tree in TREES {
        let before = files.len();
        rs_files(&root.join(tree), &mut files);
        assert!(files.len() > before, "{tree} holds no .rs file");
    }
    files.sort();
    let mut sites = Vec::new();
    let mut allowed_hits = vec![0usize; ALLOWED.len()];
    for f in &files {
        let rel = f.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
        let found = spawn_sites(&std::fs::read_to_string(f).unwrap());
        match ALLOWED.iter().position(|(a, _)| *a == rel) {
            Some(i) => allowed_hits[i] += found.len(),
            None => sites.extend(found.into_iter().map(|n| format!("{rel}:{n}"))),
        }
    }
    assert!(
        sites.is_empty(),
        "{} process spawn(s) not owned by host/tests/common/kill_on_drop.rs; a panic would leave the process \
         running. Use `cmd.spawn_owned()` (`use crate::kill_on_drop::SpawnOwned`, in host/src \
         `crate::tests::kill_on_drop::SpawnOwned`):\n{}",
        sites.len(),
        sites.join("\n")
    );
    for ((file, why), hits) in ALLOWED.iter().zip(allowed_hits) {
        assert_eq!(hits, 1, "allowlist entry {file} ({why}) must match exactly one spawn");
    }
}

fn the_scan_flags_every_shape_of_a_bare_spawn() {
    for bad in [
        "fn s() { Command::new(\"x\").spawn().unwrap(); }",
        "fn s() {\n    cmd.stdin(Stdio::null())\n        .spawn()\n        .expect(\"x\");\n}",
        "fn s() { cmd . spawn ( ) ; }",
        "fn s() { let c = std::process::Command::spawn(&mut cmd); }",
        "fn s() { let f: fn(&mut Command) -> _ = Command::spawn; }",
        "fn s() { let u = \"http://x\"; cmd.spawn(); }",
    ] {
        assert_eq!(spawn_sites(bad).len(), 1, "not flagged: {bad:?}");
    }
    assert_eq!(spawn_sites("\n\nfn s() { c.spawn(); }"), [3]);
}

fn the_scan_passes_owned_spawns_threads_and_text() {
    for good in [
        "fn s() { cmd.spawn_owned().expect(\"x\"); }",
        "fn s() { std::thread::spawn(move || run()); tokio::spawn(async {}); }",
        "fn s() { Builder::new().name(n).spawn(|| {}); scope.spawn(move || {}); }",
        "fn s() { thread::spawn(work); set.spawn(task()); }",
        "const BAD: &str = \"fn s() { c.spawn(); }\";",
        "const BAD: &str = r#\"c.spawn() Command::spawn\"#;",
        "// c.spawn()\n/* Command::spawn */ fn respawn() { x.respawn(); }",
        "fn s() { cmd.output(); cmd.status(); }",
    ] {
        assert_eq!(spawn_sites(good), Vec::<usize>::new(), "flagged: {good:?}");
    }
}

/// Whether `pid` names a process, a zombie included.
fn exists(pid: u32) -> bool {
    Command::new("kill").args(["-0", &pid.to_string()]).stderr(Stdio::null()).status().expect("run kill -0").success()
}

fn a_panic_after_spawn_leaves_no_process() {
    let pid = AtomicU32::new(0);
    let unwound = catch_unwind(AssertUnwindSafe(|| {
        let child = Command::new("sleep").arg("60").spawn_owned().expect("spawn sleep");
        pid.store(child.id(), Ordering::Relaxed);
        assert!(exists(child.id()), "the program must be running for this case to mean anything");
        panic!("the boot line never came");
    }));
    assert!(unwound.is_err());
    let pid = pid.load(Ordering::Relaxed);
    assert_ne!(pid, 0, "the spawn was never reached");
    assert!(!exists(pid), "process {pid} outlived the panic");
}

fn a_consumed_child_still_yields_its_output() {
    // Still running when consumed, so a consumer that killed it first would read nothing.
    let mut cmd = Command::new("sh");
    let child = cmd.args(["-c", "sleep 1; echo out"]).stdout(Stdio::piped()).spawn_owned().expect("spawn sh");
    let output = child.wait_with_output().expect("wait_with_output");
    assert!(output.status.success());
    assert_eq!(output.stdout, b"out\n");
}

#[test]
fn spawn_owner_2078_batch_01() {
    batch!(
        every_process_spawn_in_a_test_goes_through_the_shared_owner,
        the_scan_flags_every_shape_of_a_bare_spawn,
        the_scan_passes_owned_spawns_threads_and_text,
        a_panic_after_spawn_leaves_no_process,
        a_consumed_child_still_yields_its_output,
    );
}
