//! Static-site and in-repo document serving.
//!
//! The health probe, the fixed-filename static assets under `RESTACT_SITE_DIR`,
//! the use-case detail pages, and the curated read-only access to in-repo docs
//! (OpenAPI extension, ADRs, examples, conformance) so the site's relative
//! links resolve same-origin. All read-only, with traversal-proof path handling
//! (fixed names / safelisted dirs / canonicalized containment).

use axum::{
    body::Body,
    extract::Path,
    http::{
        header::{CACHE_CONTROL, CONTENT_TYPE},
        HeaderValue, StatusCode, Uri,
    },
    response::Response,
    routing::get,
    Router,
};
use std::sync::Arc;

use crate::app_state::AppState;
use crate::http_util::problem;

/// Cache directive for the served static site (HTML/JS/CSS/example sources).
/// `no-cache` lets the browser store the asset but forces it to revalidate with
/// the host before reuse — so an edited `play.js`/`playground.html` is picked up
/// on the next load instead of a stale cached copy silently breaking the
/// playground (the page's buttons can outrun a cached script's functions).
const SITE_CACHE_CONTROL: HeaderValue = HeaderValue::from_static("no-cache");

pub(crate) async fn healthz() -> &'static str {
    "ok\n"
}

/// The shared "no resource" 404 (ADR-0106 D4): `problem+json` naming the
/// request path, byte-for-byte what `repo_doc` already returned for any path
/// outside its safelist. Used directly as the router's fallback when the
/// built-in site is off (`build_router_with`, `server/router.rs`), and by `repo_doc`'s
/// own refusals below, so the two can never drift.
pub(crate) fn not_found_response(req_path: &str) -> Response {
    problem(StatusCode::NOT_FOUND, "not-found", format!("no resource at {req_path}"), req_path)
}

/// Axum-handler form of [`not_found_response`] — mountable directly as
/// `.fallback(site::not_found)`.
pub(crate) async fn not_found(uri: Uri) -> Response {
    not_found_response(uri.path())
}

/// Serve a fixed static-site asset from `RESTACT_SITE_DIR` (default `site`).
/// Only the four known filenames are served, so there is no path traversal.
pub(crate) async fn site_asset(name: &'static str, ctype: &'static str) -> Response {
    let dir = std::env::var("RESTACT_SITE_DIR").unwrap_or_else(|_| "site".to_string());
    site_asset_in(&dir, name, ctype).await
}

/// [`site_asset`] over an explicit site directory (tests call this, restact#1030).
pub(crate) async fn site_asset_in(dir: &str, name: &'static str, ctype: &'static str) -> Response {
    match std::fs::read(format!("{dir}/{name}")) {
        Ok(bytes) => {
            let mut resp = Response::new(Body::from(bytes));
            let h = resp.headers_mut();
            h.insert(CONTENT_TYPE, HeaderValue::from_static(ctype));
            h.insert(CACHE_CONTROL, SITE_CACHE_CONTROL);
            resp
        }
        Err(_) => problem(
            StatusCode::NOT_FOUND,
            "not-found",
            format!("site asset '{name}' not found (set RESTACT_SITE_DIR)"),
            name,
        ),
    }
}

/// [`repo_doc_in`] against the process working directory.
#[cfg(test)]
pub(crate) async fn repo_doc(uri: Uri) -> Response {
    repo_doc_in(None, uri).await
}

/// Serve a curated repository document so the static site's in-repo links
/// resolve same-origin (the OpenAPI extension, the examples, the
/// conformance sources and the WIT). Read-only and confined to a
/// safelist of top-level directories, with a canonicalized containment check:
/// a request can never leave the safelisted directory it names, or the repo
/// root, via `..` or a symlink.
///
/// `root` is the repository root: `None` is the process
/// working directory, which is what the host serves from; `Some(root)` lets a
/// test serve a fixture tree instead of the live repo.
pub(crate) async fn repo_doc_in(root: Option<std::path::PathBuf>, uri: Uri) -> Response {
    const SAFE: &[&str] = &["openapi", "examples", "conformance", "wit", "docs"];
    let req_path = uri.path();
    let rel = req_path.trim_start_matches('/');
    let first = rel.split('/').next().unwrap_or("");
    let nope = || not_found_response(req_path);
    // Must name a safelisted directory and contain no traversal, build-output or dot segment.
    if first.is_empty() || !SAFE.contains(&first) || rel.split('/').any(not_served) {
        return nope();
    }
    let rel = rel.trim_end_matches('/');
    let (target, root_dir, base) = match &root {
        Some(r) => (r.join(rel), std::fs::canonicalize(r), std::fs::canonicalize(r.join(first))),
        None => (std::path::PathBuf::from(rel), std::env::current_dir(), std::fs::canonicalize(first)),
    };
    let canon = match std::fs::canonicalize(&target) {
        Ok(c) => c,
        Err(_) => return nope(),
    };
    // The resolved path must stay inside the safelisted directory it was asked under, so a
    // symlink there cannot reach an unlisted directory or a file at the root, and that
    // directory must itself resolve strictly inside the root (current working dir by default).
    match (root_dir, base) {
        (Ok(root_dir), Ok(base)) if base.starts_with(&root_dir) && base != root_dir && canon.starts_with(&base) => {
            // A symlink must not reach build output or a dot entry under another name either.
            let inner = canon.strip_prefix(&base).unwrap_or(&canon);
            if inner.iter().any(|c| c.to_str().is_none_or(not_served)) {
                return nope();
            }
        }
        _ => return nope(),
    }
    if canon.is_dir() {
        return directory_listing(&canon, req_path);
    }
    // Serve only intended documentation types. Even inside a safelisted dir, a
    // hostile-threat-model host should not hand out lockfiles or build scripts
    // (Cargo.lock, *.sh, *.py); restrict to docs/markup/example-source (SEC-H4).
    const DOC_EXTS: &[&str] = &[
        "md", "txt", "html", "htm", "css", "js", "json", "xml", "yaml", "yml", "svg", "png", "wit",
        "rs", "toml", "wasm",
    ];
    let ext = canon.extension().and_then(|e| e.to_str()).unwrap_or("");
    if !DOC_EXTS.contains(&ext) {
        return nope();
    }
    match std::fs::read(&canon) {
        Ok(bytes) => {
            let mut resp = Response::new(Body::from(bytes));
            resp.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static(content_type_for(&canon)));
            resp
        }
        Err(_) => nope(),
    }
}

/// A path segment the site never serves or lists: traversal, a dot entry, or Cargo build output, whose
/// fingerprints and `.rustc_info.json` name local paths and toolchains.
fn not_served(segment: &str) -> bool {
    segment.starts_with('.') || segment.eq_ignore_ascii_case("target")
}

/// Content type for a repo document, by extension. Source/markup files render
/// inline as text rather than prompting a download.
fn content_type_for(path: &std::path::Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" => "application/javascript; charset=utf-8",
        "json" => "application/json",
        "xml" => "application/xml; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "wasm" => "application/wasm",
        "md" | "txt" | "wit" | "toml" | "rs" | "yaml" | "yml" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// A minimal dark-themed listing for a safelisted repository directory (the site
/// links to a few directory roots, e.g. /openapi/ and /conformance/).
fn directory_listing(dir: &std::path::Path, req_path: &str) -> Response {
    let esc = |s: &str| {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
    };
    let base = if req_path.ends_with('/') {
        req_path.to_string()
    } else {
        format!("{req_path}/")
    };
    let mut entries: Vec<(String, bool)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path().is_dir()))
        .filter(|(name, _)| !not_served(name))
        .collect();
    // Directories first, then files; each group alphabetical.
    entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let rows: String = entries
        .iter()
        .map(|(name, is_dir)| {
            let slash = if *is_dir { "/" } else { "" };
            let icon = if *is_dir { "▸" } else { "·" };
            let n = esc(name);
            format!("<li><a href=\"{base}{n}{slash}\">{icon} {n}{slash}</a></li>")
        })
        .collect();
    let title = esc(req_path.trim_matches('/'));
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<title>/{title} — REST:ACT repo</title><style>\
:root{{color-scheme:dark}}\
body{{margin:0;background:#0a0b0d;color:#e9ebef;font:15px/1.7 ui-monospace,SFMono-Regular,Menlo,monospace;padding:48px 28px}}\
.wrap{{max-width:760px;margin:0 auto}}\
h1{{font-size:18px;letter-spacing:.02em;margin:0 0 4px}}h1 b{{color:#4fd1c5}}\
.crumb{{color:#636b78;font-size:13px;margin:0 0 22px}}\
ul{{list-style:none;margin:0;padding:0;border:1px solid #23272f;border-radius:12px;overflow:hidden}}\
li+li{{border-top:1px solid #1a1d23}}\
li a{{display:block;padding:11px 16px;color:#cdd3dc;text-decoration:none}}\
li a:hover{{background:rgba(79,209,197,.08);color:#4fd1c5}}\
.back{{display:inline-block;margin-top:20px;color:#9aa1ad;text-decoration:none;font-size:13px}}\
.back:hover{{color:#4fd1c5}}\
</style></head><body><div class=\"wrap\">\
<h1>REST<b>:</b>ACT · /{title}</h1>\
<div class=\"crumb\">repository directory listing</div>\
<ul>{rows}</ul><a class=\"back\" href=\"/\">← home</a>\
</div></body></html>"
    );
    let mut resp = Response::new(Body::from(html));
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    resp
}

/// Serve a use-case detail page from `RESTACT_SITE_DIR/uses/<name>`. `name` is
/// validated to a bare `*.html` filename (alnum/dash/dot only), so there is no
/// path traversal.
pub(crate) async fn use_case_page(Path(name): Path<String>) -> Response {
    let dir = std::env::var("RESTACT_SITE_DIR").unwrap_or_else(|_| "site".to_string());
    use_case_page_in(&dir, &name).await
}

/// [`use_case_page`] over an explicit site directory (tests call this, restact#1030).
pub(crate) async fn use_case_page_in(dir: &str, name: &str) -> Response {
    let name = name.to_string();
    let valid = name.ends_with(".html")
        && !name.contains("..")
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
    if !valid {
        return problem(StatusCode::NOT_FOUND, "not-found", format!("no page '{name}'"), &name);
    }
    match std::fs::read(format!("{dir}/uses/{name}")) {
        Ok(bytes) => {
            let mut resp = Response::new(Body::from(bytes));
            let h = resp.headers_mut();
            h.insert(CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
            h.insert(CACHE_CONTROL, SITE_CACHE_CONTROL);
            resp
        }
        Err(_) => problem(StatusCode::NOT_FOUND, "not-found", format!("no page '{name}'"), &name),
    }
}

/// The built-in static site's route block (ADR-0106 D1/D3): the 10 pages,
/// the use-case detail route, the 3 assets and the 6 example sources, kept as ONE
/// contiguous block. Merged into the main router only when
/// [`crate::HostBuilder::with_builtin_site`] turns the switch on
/// (`build_router_with`, `server/router.rs`), BEFORE the custom-route loop, so a
/// site-on collision still panics at the same point it always has.
pub(crate) fn site_routes() -> Router<Arc<AppState>> {
    Router::new()
        // Static site (Phase 6): served same-origin so the playground can call
        // the API without CORS. Fixed filenames only — no path traversal.
        .route(
            "/",
            get(|| site_asset("index.html", "text/html; charset=utf-8")),
        )
        .route(
            "/index.html",
            get(|| site_asset("index.html", "text/html; charset=utf-8")),
        )
        .route(
            "/playground.html",
            get(|| site_asset("playground.html", "text/html; charset=utf-8")),
        )
        .route(
            "/why.html",
            get(|| site_asset("why.html", "text/html; charset=utf-8")),
        )
        .route(
            "/concepts.html",
            get(|| site_asset("concepts.html", "text/html; charset=utf-8")),
        )
        .route(
            "/demos.html",
            get(|| site_asset("demos.html", "text/html; charset=utf-8")),
        )
        .route(
            "/docs.html",
            get(|| site_asset("docs.html", "text/html; charset=utf-8")),
        )
        .route(
            "/use-cases.html",
            get(|| site_asset("use-cases.html", "text/html; charset=utf-8")),
        )
        .route(
            "/history.html",
            get(|| site_asset("history.html", "text/html; charset=utf-8")),
        )
        .route(
            "/reference.html",
            get(|| site_asset("reference.html", "text/html; charset=utf-8")),
        )
        // Use-case detail pages live under site/uses/<name>.html — one handler,
        // name validated to a bare *.html filename (no traversal).
        .route("/uses/{name}", get(use_case_page))
        .route(
            "/style.css",
            get(|| site_asset("style.css", "text/css; charset=utf-8")),
        )
        .route(
            "/play.js",
            get(|| site_asset("play.js", "application/javascript; charset=utf-8")),
        )
        .route(
            "/reference.js",
            get(|| site_asset("reference.js", "application/javascript; charset=utf-8")),
        )
        // The example verb sources, served so the playground editor's "load
        // example" can fetch them — the same files the host bootstraps as the JS
        // example verbs (ADR-0024).
        .route(
            "/examples/hello.js",
            get(|| site_asset("examples/hello.js", "text/javascript; charset=utf-8")),
        )
        .route(
            "/examples/whoami.js",
            get(|| site_asset("examples/whoami.js", "text/javascript; charset=utf-8")),
        )
        .route(
            "/examples/counter.js",
            get(|| site_asset("examples/counter.js", "text/javascript; charset=utf-8")),
        )
        .route(
            "/examples/hello.py",
            get(|| site_asset("examples/hello.py", "text/x-python; charset=utf-8")),
        )
        .route(
            "/examples/whoami.py",
            get(|| site_asset("examples/whoami.py", "text/x-python; charset=utf-8")),
        )
        .route(
            "/examples/counter.py",
            get(|| site_asset("examples/counter.py", "text/x-python; charset=utf-8")),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use std::path::Path as FsPath;

    async fn body_string(resp: Response) -> String {
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        String::from_utf8_lossy(&bytes).to_string()
    }

    #[tokio::test]
    async fn healthz_returns_ok() {
        assert_eq!(healthz().await, "ok\n");
    }

    #[tokio::test]
    async fn site_asset_and_use_case_page_from_site_dir() {
        // A throwaway site dir, passed explicitly: no process-environment mutation (restact#1030).
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), b"<h1>home</h1>").unwrap();
        std::fs::create_dir_all(dir.path().join("uses")).unwrap();
        std::fs::write(dir.path().join("uses/case-1.html"), b"<h1>case</h1>").unwrap();
        let sd = dir.path().to_str().unwrap();

        // A known asset is served with the declared content type and a
        // revalidate-before-reuse cache directive (so an edited play.js/HTML is
        // never served stale and the playground's buttons can't outrun a cached
        // script's functions).
        let resp = site_asset_in(sd, "index.html", "text/html; charset=utf-8").await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(CONTENT_TYPE).unwrap(), "text/html; charset=utf-8");
        assert_eq!(resp.headers().get(CACHE_CONTROL).unwrap(), "no-cache");
        assert!(body_string(resp).await.contains("home"));

        // A missing asset → 404 problem.
        let resp = site_asset_in(sd, "nope.html", "text/html").await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // A valid use-case page name → served, with the same revalidate directive.
        let resp = use_case_page_in(sd, "case-1.html").await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(CACHE_CONTROL).unwrap(), "no-cache");
        assert!(body_string(resp).await.contains("case"));

        // Invalid names (traversal, non-html, bad chars) → 404, never read.
        for bad in ["../secret.html", "nothtml.txt", "bad name.html", "a/b.html"] {
            let resp = use_case_page_in(sd, bad).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "name {bad}");
        }
        // A validly-named but absent page → 404.
        let resp = use_case_page_in(sd, "absent.html").await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    }

    #[tokio::test]
    async fn repo_doc_serves_safelisted_files_and_listings_rejects_escapes() {
        // repo_doc resolves relative to the process CWD; the host runs from the
        // repository root, so point CWD there (other tests use absolute paths).
        let repo_root = FsPath::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf();
        std::env::set_current_dir(&repo_root).unwrap();

        // A real safelisted source file is served inline as text.
        let resp = repo_doc("/wit/world.wit".parse().unwrap()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().get(CONTENT_TYPE).unwrap().to_str().unwrap().starts_with("text/plain"));
        assert!(!body_string(resp).await.is_empty());

        // A safelisted directory renders an HTML listing.
        let resp = repo_doc("/openapi".parse().unwrap()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(CONTENT_TYPE).unwrap(), "text/html; charset=utf-8");
        let listing = body_string(resp).await;
        assert!(listing.contains("directory listing"));

        // Escapes and unknowns are refused.
        for (path, why) in [
            ("/", "empty first segment"),
            ("/src/main.rs", "non-safelisted dir"),
            ("/docs/../Cargo.toml", "traversal segment"),
            ("/docs/does-not-exist.md", "missing file"),
            ("/spec/decisions/README.md", "spec is not safelisted, even for a file that exists"),
        ] {
            let resp = repo_doc(path.parse().unwrap()).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{why}");
        }
    }

    #[tokio::test]
    async fn repo_doc_in_serves_a_fixture_root_and_refuses_symlink_escape() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.md"), "secret").unwrap();
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("docs")).unwrap();
        std::fs::write(root.path().join("docs/a.md"), "fixture").unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret.md"), root.path().join("docs/leak.md")).unwrap();
        let r = Some(root.path().to_path_buf());
        let resp = repo_doc_in(r.clone(), "/docs/a.md".parse().unwrap()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body_string(resp).await, "fixture");
        let resp = repo_doc_in(r, "/docs/leak.md".parse().unwrap()).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    /// A symlink in a safelisted dir that resolves elsewhere inside the root (an unlisted
    /// dir, or a root file) is refused: containment is per safelisted dir, not the root.
    #[tokio::test]
    async fn repo_doc_in_refuses_a_symlink_out_of_its_safelisted_dir() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("spec/decisions")).unwrap();
        std::fs::write(root.path().join("spec/decisions/0001-x.md"), "ADR-FIXTURE-CONTENT").unwrap();
        std::fs::write(root.path().join("Cargo.toml"), "[package]").unwrap();
        std::fs::create_dir(root.path().join("docs")).unwrap();
        std::fs::create_dir(root.path().join("wit")).unwrap();
        std::fs::write(root.path().join("wit/w.wit"), "package x;").unwrap();
        let link = |to: &str, at: &str| std::os::unix::fs::symlink(root.path().join(to), root.path().join(at)).unwrap();
        link("spec/decisions/0001-x.md", "docs/adr.md");
        link("spec", "docs/spec");
        link("Cargo.toml", "docs/cargo.toml");
        link("wit/w.wit", "docs/w.wit");
        let r = Some(root.path().to_path_buf());
        for path in ["/docs/adr.md", "/docs/spec/decisions/0001-x.md", "/docs/spec", "/docs/cargo.toml", "/docs/w.wit"] {
            let resp = repo_doc_in(r.clone(), path.parse().unwrap()).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path} escapes docs/ and must be refused");
            assert!(!body_string(resp).await.contains("ADR-FIXTURE-CONTENT"), "{path} leaked");
        }
        // Control: the target itself is served through its own safelisted dir.
        let resp = repo_doc_in(r, "/wit/w.wit".parse().unwrap()).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// A safelisted dir that is itself a symlink out of the root is refused whole.
    #[tokio::test]
    async fn repo_doc_in_refuses_a_safelisted_dir_that_links_out_of_the_root() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.md"), "OUTSIDE-SECRET").unwrap();
        let root = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("docs")).unwrap();
        let r = Some(root.path().to_path_buf());
        for path in ["/docs/secret.md", "/docs", "/docs/"] {
            let resp = repo_doc_in(r.clone(), path.parse().unwrap()).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path} leaves the root");
            assert!(!body_string(resp).await.contains("OUTSIDE-SECRET"), "{path} leaked");
        }
        // A safelisted dir that resolves to the root itself would reopen every root file.
        let flat = tempfile::tempdir().unwrap();
        std::fs::write(flat.path().join("Cargo.toml"), "[package]").unwrap();
        std::os::unix::fs::symlink(".", flat.path().join("docs")).unwrap();
        let f = Some(flat.path().to_path_buf());
        for path in ["/docs/Cargo.toml", "/docs", "/docs/"] {
            let resp = repo_doc_in(f.clone(), path.parse().unwrap()).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path} resolves to the root");
        }
    }

    /// A symlink that stays inside its own safelisted dir is still served.
    #[tokio::test]
    async fn repo_doc_in_serves_a_symlink_within_its_safelisted_dir() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("docs/sub")).unwrap();
        std::fs::write(root.path().join("docs/sub/a.md"), "INSIDE").unwrap();
        std::os::unix::fs::symlink("sub/a.md", root.path().join("docs/alias.md")).unwrap();
        let resp = repo_doc_in(Some(root.path().to_path_buf()), "/docs/alias.md".parse().unwrap()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body_string(resp).await, "INSIDE");
    }

    /// Build output and dot-files under a safelisted dir are refused like any absent path, and
    /// a listing omits them, so a source checkout does not publish fingerprints, local paths or artifacts.
    #[tokio::test]
    async fn repo_doc_in_refuses_build_output_and_dot_files() {
        let root = tempfile::tempdir().unwrap();
        let x = root.path().join("examples/x");
        for (rel, body) in [
            ("target/debug/.fingerprint/a.json", "FINGERPRINT"),
            ("target/.rustc_info.json", "RUSTC-INFO"),
            ("target/wasm32-wasip2/release/x.wasm", "WASM-ARTIFACT"),
            (".hidden.json", "HIDDEN"),
            ("src/lib.rs", "CONTROL-SOURCE"),
        ] {
            let p = x.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        let r = Some(root.path().to_path_buf());
        let empty = tempfile::tempdir().unwrap();
        let e = Some(empty.path().to_path_buf());
        for path in [
            "/examples/x/target/debug/.fingerprint/a.json",
            "/examples/x/target/.rustc_info.json",
            "/examples/x/target/wasm32-wasip2/release/x.wasm",
            "/examples/x/target/debug",
            "/examples/x/target",
            "/examples/x/target/",
            "/examples/x/.hidden.json",
        ] {
            let resp = repo_doc_in(r.clone(), path.parse().unwrap()).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path} must be refused");
            let body = body_string(resp).await;
            for leak in ["FINGERPRINT", "RUSTC-INFO", "WASM-ARTIFACT", "HIDDEN"] {
                assert!(!body.contains(leak), "{path} leaked {leak}");
            }
            let absent = body_string(repo_doc_in(e.clone(), path.parse().unwrap()).await).await;
            assert_eq!(body, absent, "{path}: the refusal must not differ from an absent path");
        }
        let listing = repo_doc_in(r.clone(), "/examples/x".parse().unwrap()).await;
        assert_eq!(listing.status(), StatusCode::OK);
        let listing = body_string(listing).await;
        assert!(listing.contains("src"), "listing shows src: {listing}");
        assert!(!listing.contains("target"), "listing omits target: {listing}");
        assert!(!listing.contains(".hidden.json"), "listing omits dot-files: {listing}");
        let resp = repo_doc_in(r, "/examples/x/src/lib.rs".parse().unwrap()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body_string(resp).await, "CONTROL-SOURCE");
    }

    /// A symlink under another name does not reach build output or a dot-file, while a name that
    /// only starts like `target` is still served.
    #[tokio::test]
    async fn repo_doc_in_refuses_a_symlink_to_build_output_or_a_dot_file() {
        let root = tempfile::tempdir().unwrap();
        let x = root.path().join("examples/x");
        for (rel, body) in [
            ("target/wasm32-wasip2/release/x.wasm", "WASM-ARTIFACT"),
            ("target/.rustc_info.json", "RUSTC-INFO"),
            (".hidden.json", "HIDDEN"),
            ("targets/a.md", "TARGETS-DOC"),
            ("target-notes.md", "TARGET-NOTES"),
        ] {
            let p = x.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        std::os::unix::fs::symlink("target", x.join("link")).unwrap();
        std::os::unix::fs::symlink("target/wasm32-wasip2/release/x.wasm", x.join("art.wasm")).unwrap();
        std::os::unix::fs::symlink("target/.rustc_info.json", x.join("info.json")).unwrap();
        std::os::unix::fs::symlink(".hidden.json", x.join("shown.json")).unwrap();
        let r = Some(root.path().to_path_buf());
        for path in [
            "/examples/x/link/wasm32-wasip2/release/x.wasm",
            "/examples/x/link",
            "/examples/x/art.wasm",
            "/examples/x/info.json",
            "/examples/x/shown.json",
            "/examples/x/Target/wasm32-wasip2/release/x.wasm",
        ] {
            let resp = repo_doc_in(r.clone(), path.parse().unwrap()).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path} must be refused");
            let body = body_string(resp).await;
            for leak in ["WASM-ARTIFACT", "RUSTC-INFO", "HIDDEN"] {
                assert!(!body.contains(leak), "{path} leaked {leak}");
            }
        }
        for (path, want) in [("/examples/x/targets/a.md", "TARGETS-DOC"), ("/examples/x/target-notes.md", "TARGET-NOTES")] {
            let resp = repo_doc_in(r.clone(), path.parse().unwrap()).await;
            assert_eq!(resp.status(), StatusCode::OK, "{path} is not build output");
            assert_eq!(body_string(resp).await, want);
        }
    }

    /// `spec/` is not a safelisted directory: the ADRs and board transcripts are not served
    /// same-origin, whether or not the file exists, and its listing is refused too.
    #[tokio::test]
    async fn repo_doc_in_refuses_spec_even_when_it_exists() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("spec/decisions")).unwrap();
        std::fs::write(root.path().join("spec/decisions/0001-x.md"), "ADR-FIXTURE-CONTENT").unwrap();
        let r = Some(root.path().to_path_buf());
        // An empty root answers the same paths: the 404 must not differ by whether the file exists.
        let empty = tempfile::tempdir().unwrap();
        let e = Some(empty.path().to_path_buf());
        for path in ["/spec/decisions/0001-x.md", "/spec", "/spec/", "/spec/decisions", "/spec/decisions/"] {
            let resp = repo_doc_in(r.clone(), path.parse().unwrap()).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path} must be refused");
            let body = body_string(resp).await;
            assert!(!body.contains("ADR-FIXTURE-CONTENT"), "{path} leaked: {body}");
            let absent = body_string(repo_doc_in(e.clone(), path.parse().unwrap()).await).await;
            assert_eq!(body, absent, "{path}: the 404 must not reveal that the file exists");
        }
        // Control: a safelisted dir in the same root is still served.
        std::fs::create_dir(root.path().join("wit")).unwrap();
        std::fs::write(root.path().join("wit/w.wit"), "package x;").unwrap();
        let resp = repo_doc_in(r, "/wit/w.wit".parse().unwrap()).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[test]
    fn content_type_for_maps_by_extension() {
        assert_eq!(content_type_for(FsPath::new("a/b.html")), "text/html; charset=utf-8");
        assert_eq!(content_type_for(FsPath::new("style.css")), "text/css; charset=utf-8");
        assert_eq!(content_type_for(FsPath::new("play.js")), "application/javascript; charset=utf-8");
        assert_eq!(content_type_for(FsPath::new("x.json")), "application/json");
        assert_eq!(content_type_for(FsPath::new("render.wasm")), "application/wasm");
        // Source/markup render inline as plain text rather than downloading.
        assert_eq!(content_type_for(FsPath::new("README.md")), "text/plain; charset=utf-8");
        assert_eq!(content_type_for(FsPath::new("world.wit")), "text/plain; charset=utf-8");
        assert_eq!(content_type_for(FsPath::new("lib.rs")), "text/plain; charset=utf-8");
        // No / unknown extension → opaque download type.
        assert_eq!(content_type_for(FsPath::new("Makefile")), "application/octet-stream");
        assert_eq!(content_type_for(FsPath::new("archive.zip")), "application/octet-stream");
    }
}
