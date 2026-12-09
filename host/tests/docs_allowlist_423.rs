//! restact#423 under ADR-0193: the seeded docs are the pages `docs/restact-seed.json` lists, not every `.md` file of a
//! directory.
//!
//! * HTTP cells (black-box, both executor backends): a host seeded from a docs bundle that lists one page and sits
//!   beside pages it does not list serves the first and answers 404 for the others. Needs the render-html example
//!   verb (`RESTACT_REQUIRE_DEMO=1` turns a missing one into a failure).
//! * Drift cells: the manifest's pages, the `DOCS` array of `site/docs.html` name the same pages, each page exists as
//!   `docs/<stem>.md`, and each literal title is the page's first heading plus the site suffix.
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

/// The stems of the `docs/<stem>` object entries of `docs/restact-seed.json`.
fn the_const() -> BTreeSet<String> {
    let manifest: serde_json::Value = serde_json::from_str(&read_repo("docs/restact-seed.json")).expect("docs/restact-seed.json is JSON");
    let set: BTreeSet<String> = manifest["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .map(|e| e["object"].as_str().expect("an object entry").strip_prefix("docs/").expect("a docs/<stem> path").to_string())
        .collect();
    assert!(!set.is_empty(), "docs/restact-seed.json lists no pages");
    set
}

fn diff(what: &str, want: &BTreeSet<String>, got: &BTreeSet<String>) -> String {
    format!(
        "{what} disagrees with docs/restact-seed.json: missing from {what}: {:?}; in {what} but not on the list: {:?}",
        want.difference(got).collect::<Vec<_>>(),
        got.difference(want).collect::<Vec<_>>()
    )
}

#[test]
fn the_manifest_lists_the_expected_set_of_pages() {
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
fn the_site_docs_viewer_names_exactly_the_listed_pages() {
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

/// A literal title in the manifest is the page's first `# ` heading plus the site suffix; editing a heading edits the manifest.
#[test]
fn each_manifest_title_is_the_pages_first_heading_plus_the_suffix() {
    let manifest: serde_json::Value = serde_json::from_str(&read_repo("docs/restact-seed.json")).unwrap();
    for e in manifest["entries"].as_array().unwrap() {
        let stem = e["object"].as_str().unwrap().strip_prefix("docs/").unwrap();
        let md = read_repo(&format!("docs/{stem}.md"));
        let h1 = md.lines().find_map(|l| l.strip_prefix("# ")).unwrap_or(stem).trim();
        let want = format!("{h1} — REST:ACT");
        assert_eq!(e["members"]["title"].as_str(), Some(want.as_str()), "docs/{stem}: the manifest title drifted from the page's heading");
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

fn boot(data: &Path, seed_dirs: &str, extra: &[(&str, &str)]) -> Host {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
    cmd.env("RESTACT_BIND", "127.0.0.1:0")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_ISOLATION")
        .env_remove("RESTACT_JWT_SECRET")
        .env_remove("RESTACT_OBJECT_BINDING")
        .env("RESTACT_SEED_DIRS", seed_dirs)
        .env("RESTACT_DATA_DIR", data)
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
fn a_host_serves_only_the_pages_its_docs_manifest_lists() {
    if example("examples/render-html/target/wasm32-wasip1/release/render_html.wasm").is_none() {
        require_artifact::missing(require_artifact::Artifact::Demo, "render_html.wasm");
        return;
    }
    for (name, backend) in BACKENDS {
        let tmp = private_tempdir::private_tempdir();
        let docs = tmp.path().join("docs");
        std::fs::create_dir(&docs).unwrap();
        std::fs::write(docs.join("architecture.md"), "# Architecture\n\nlisted\n").unwrap();
        for stray in ["deferred-issue-map", "getting-started", "internal-notes"] {
            std::fs::write(docs.join(format!("{stray}.md")), format!("# {stray}\n\nnot on the list\n")).unwrap();
        }
        let manifest = serde_json::json!({"restact_seed": 1, "entries": [
            {"object": "docs/architecture", "text": {"document": "architecture.md"}, "members": {"title": "Architecture"}, "optional": true}
        ]});
        std::fs::write(docs.join("restact-seed.json"), manifest.to_string()).unwrap();
        let data = tmp.path().join("data");
        std::fs::create_dir(&data).unwrap();
        std::fs::set_permissions(&data, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();

        // The examples bundle supplies docs:renderHTML; the docs bundle supplies the page.
        let dirs = std::env::join_paths([repo("examples"), docs.clone()]).unwrap();
        let h = boot(&data, dirs.to_str().unwrap(), backend);
        // Controls: the seed ran, and the listed page renders, so a 404 below is the manifest and not a seed that never happened.
        assert!(text(&h.stdout).lines().any(|l| l.starts_with("seed: ")), "[{name}] the seed ran:\n{}", h.output());
        assert_eq!(h.get("/v1/docs/architecture"), 200, "[{name}] the listed page is served");
        assert_eq!(h.get("/v1/docs/architecture:renderHTML"), 200, "[{name}] the listed page renders");
        for stray in ["deferred-issue-map", "getting-started", "internal-notes"] {
            assert_eq!(h.get(&format!("/v1/docs/{stray}")), 404, "[{name}] docs/{stray} is not in the manifest");
            assert_eq!(h.get(&format!("/v1/docs/{stray}:renderHTML")), 404, "[{name}] docs/{stray} must not render");
        }
        let out = h.output();
        assert!(!out.contains("internal-notes"), "[{name}] the boot output must not list a stray page:\n{out}");
    }
}
