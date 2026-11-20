//! restact#423: the docs bootstrap seeds an explicit allowlist of pages, not every `.md` file of
//! `RESTACT_DOCS_DIR`.
//!
//! * HTTP cells (black-box, both executor backends): a host booted with `RESTACT_EXAMPLES=1` over a
//!   docs directory holding an allowlisted page and pages that are not on the list serves the first
//!   and answers 404 for the others. Needs the render-html example verb (`RESTACT_REQUIRE_DEMO=1`
//!   turns a missing one into a failure).
//! * Drift cells: the `SEEDED_DOCS` const in `host/src/bootstrap.rs`, the `DOCS` array of
//!   `site/docs.html` and the stems `scripts/seed-docs.sh` loops over name the same pages, and each
//!   page exists as `docs/<stem>.md`.
//!
//! Run: `cargo test -p restactd --test docs_allowlist_423`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

#[path = "common/private_tempdir.rs"]
mod private_tempdir;
#[path = "../src/tests/require_artifact.rs"]
mod require_artifact;

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PROCESS: &[(&str, &str)] = &[("RESTACT_ISOLATION", "process")];
const INPROC: &[(&str, &str)] = &[];
const BACKENDS: [(&str, &[(&str, &str)]); 2] = [("in-process", INPROC), ("process", PROCESS)];

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn repo(rel: &str) -> PathBuf {
    manifest().join("..").join(rel)
}

fn example(rel: &str) -> Option<PathBuf> {
    [manifest().join("..").join(rel), manifest().join("../../../..").join(rel)].into_iter().find(|p| p.exists())
}

fn read_repo(rel: &str) -> String {
    std::fs::read_to_string(repo(rel)).unwrap_or_else(|e| panic!("cannot read {rel}: {e}"))
}

// ---- drift cells ---------------------------------------------------------------------------------

/// Every `"..."` string literal in `s`, in order.
fn quoted(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(a) = rest.find('"') {
        let after = &rest[a + 1..];
        let Some(b) = after.find('"') else { break };
        out.push(after[..b].to_string());
        rest = &after[b + 1..];
    }
    out
}

fn the_const() -> BTreeSet<String> {
    let src = read_repo("host/src/bootstrap.rs");
    let at = src.find("const SEEDED_DOCS").unwrap_or_else(|| {
        panic!("host/src/bootstrap.rs has no `const SEEDED_DOCS`: the docs allowlist is not defined (restact#423)")
    });
    let tail = &src[at..];
    let eq = tail.find('=').expect("SEEDED_DOCS has no initializer");
    let open = tail[eq..].find('[').map(|i| eq + i).expect("SEEDED_DOCS initializer is not an array");
    let close = tail[open..].find(']').map(|i| open + i).expect("SEEDED_DOCS array is not closed");
    let set: BTreeSet<String> = quoted(&tail[open..close]).into_iter().collect();
    assert!(!set.is_empty(), "SEEDED_DOCS is empty");
    set
}

fn diff(what: &str, want: &BTreeSet<String>, got: &BTreeSet<String>) -> String {
    format!(
        "{what} disagrees with SEEDED_DOCS: missing from {what}: {:?}; in {what} but not on the list: {:?}",
        want.difference(got).collect::<Vec<_>>(),
        got.difference(want).collect::<Vec<_>>()
    )
}

#[test]
fn the_allowlist_const_is_the_expected_set_of_pages() {
    let want: BTreeSet<String> =
        ["README", "architecture", "authoring-verbs", "building-applications", "cli", "configuration", "development", "http-api"]
            .into_iter()
            .map(String::from)
            .collect();
    assert_eq!(the_const(), want);
}

#[test]
fn every_allowlisted_page_exists_under_docs() {
    let missing: Vec<String> = the_const().into_iter().filter(|s| !repo(&format!("docs/{s}.md")).is_file()).collect();
    assert!(missing.is_empty(), "allowlisted pages with no docs/<stem>.md file: {missing:?}");
}

#[test]
fn the_site_docs_viewer_names_exactly_the_allowlisted_pages() {
    let want = the_const();
    let html = read_repo("site/docs.html");
    let at = html.find("const DOCS = [").expect("site/docs.html has no `const DOCS = [`");
    let body = &html[at + "const DOCS = [".len()..];
    let end = body.find("];").expect("DOCS array is not closed");
    let mut names = BTreeSet::new();
    // Every row start `["name"` in the array body, however the rows are laid out across lines.
    let arr = &body[..end];
    let mut from = 0;
    while let Some(i) = arr[from..].find('[') {
        let after = arr[from + i + 1..].trim_start();
        if let Some(q) = after.strip_prefix('"') {
            if let Some(b) = q.find('"') {
                names.insert(q[..b].to_string());
            }
        }
        from += i + 1;
    }
    assert_eq!(names, want, "{}", diff("site/docs.html DOCS", &want, &names));
}

#[test]
fn the_seed_script_loops_over_exactly_the_allowlisted_pages() {
    let want = the_const();
    let sh = read_repo("scripts/seed-docs.sh");
    let mut stems = BTreeSet::new();
    let mut found = false;
    let mut in_loop = false;
    for line in sh.lines() {
        let t = line.trim();
        if !in_loop {
            if t.starts_with("for ") && t.contains(" in ") {
                in_loop = true;
                found = true;
                let after = t.split(" in ").nth(1).unwrap();
                collect_words(after, &mut stems, &mut in_loop);
            }
        } else {
            collect_words(t, &mut stems, &mut in_loop);
        }
        if found && !in_loop {
            break;
        }
    }
    assert!(found, "scripts/seed-docs.sh has no `for <var> in <stems>; do` loop");
    assert_eq!(stems, want, "{}", diff("scripts/seed-docs.sh", &want, &stems));
}

/// Words of a `for ... in` list, up to the `do` that ends it (`; do`, or a line that is just `do`).
fn collect_words(s: &str, out: &mut BTreeSet<String>, in_loop: &mut bool) {
    for w in s.split_whitespace() {
        let w = w.trim_end_matches(';');
        if w == "\\" {
            continue;
        }
        if w == "do" {
            *in_loop = false;
            return;
        }
        out.insert(w.trim_end_matches('\\').trim_matches(|c| c == '"' || c == '\'').to_string());
    }
}

// ---- HTTP cells ----------------------------------------------------------------------------------

type Log = Arc<Mutex<Vec<u8>>>;

fn reader(mut s: impl Read + Send + 'static) -> Log {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let l2 = log.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match s.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => l2.lock().unwrap().extend_from_slice(&buf[..n]),
            }
        }
    });
    log
}

fn text(log: &Log) -> String {
    String::from_utf8_lossy(&log.lock().unwrap()).into_owned()
}

struct Host {
    child: Child,
    base: String,
    stdout: Log,
    stderr: Log,
}

impl Host {
    fn output(&self) -> String {
        format!("{}\n{}", text(&self.stdout), text(&self.stderr))
    }
    fn get(&self, path: &str) -> u16 {
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(60)))
            .http_status_as_error(false)
            .build()
            .new_agent()
            .get(format!("{}{path}", self.base))
            .call()
            .expect("request")
            .status()
            .as_u16()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn boot(data: &Path, docs: &Path, render: &Path, extra: &[(&str, &str)]) -> Host {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
    cmd.env("RESTACT_BIND", "127.0.0.1:0")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_ISOLATION")
        .env_remove("RESTACT_JWT_SECRET")
        .env_remove("RESTACT_OBJECT_BINDING")
        .env("RESTACT_EXAMPLES", "1")
        .env("RESTACT_DATA_DIR", data)
        .env("RESTACT_DOCS_DIR", docs)
        .env("RESTACT_RENDER_WASM", render)
        .env("RESTACT_SITE_DIR", repo("site"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn restactd");
    let stdout = reader(child.stdout.take().unwrap());
    let stderr = reader(child.stderr.take().unwrap());
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        if let Some(line) = text(&stdout).lines().find(|l| l.starts_with("REST:ACT host on http://")) {
            let port: u16 = line.rsplit(':').next().unwrap().parse().unwrap();
            let base = format!("http://127.0.0.1:{port}");
            let h = Instant::now() + Duration::from_secs(30);
            while ureq::get(&format!("{base}/healthz")).call().is_err() {
                assert!(Instant::now() < h, "booted host never became healthy");
                std::thread::sleep(Duration::from_millis(30));
            }
            return Host { child, base, stdout, stderr };
        }
        if let Some(st) = child.try_wait().unwrap() {
            std::thread::sleep(Duration::from_millis(100));
            panic!("host exited ({:?}) instead of booting:\n{}", st.code(), text(&stderr));
        }
        assert!(Instant::now() < deadline, "restactd neither booted nor exited in 90s");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_host_serves_only_the_allowlisted_pages_of_its_docs_directory() {
    let Some(render) = example("examples/render-html/target/wasm32-wasip1/release/render_html.wasm") else {
        require_artifact::missing(require_artifact::Artifact::Demo, "render_html.wasm");
        return;
    };
    for (name, backend) in BACKENDS {
        let tmp = private_tempdir::private_tempdir();
        let docs = tmp.path().join("docs");
        std::fs::create_dir(&docs).unwrap();
        std::fs::write(docs.join("architecture.md"), "# Architecture\n\nallowlisted\n").unwrap();
        for stray in ["deferred-issue-map", "getting-started", "internal-notes"] {
            std::fs::write(docs.join(format!("{stray}.md")), format!("# {stray}\n\nnot on the list\n")).unwrap();
        }
        let data = tmp.path().join("data");
        std::fs::create_dir(&data).unwrap();
        std::fs::set_permissions(&data, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();

        let h = boot(&data, &docs, &render, backend);
        // Controls: the docs bootstrap ran, and the allowlisted page renders, so a 404 below is the
        // allowlist and not a bootstrap that never happened.
        assert!(h.output().contains("bootstrapped docs"), "[{name}] the docs bootstrap ran:\n{}", h.output());
        assert_eq!(h.get("/v1/docs/architecture"), 200, "[{name}] the allowlisted page is served");
        assert_eq!(h.get("/v1/docs/architecture:renderHTML"), 200, "[{name}] the allowlisted page renders");
        for stray in ["deferred-issue-map", "getting-started", "internal-notes"] {
            assert_eq!(h.get(&format!("/v1/docs/{stray}")), 404, "[{name}] docs/{stray} is not on the allowlist");
            assert_eq!(h.get(&format!("/v1/docs/{stray}:renderHTML")), 404, "[{name}] docs/{stray} must not render");
        }
        let out = h.output();
        assert!(!out.contains("internal-notes"), "[{name}] the boot line must not list a stray page:\n{out}");
    }
}
