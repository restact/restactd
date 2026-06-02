//! Static-site and in-repo document serving.
//!
//! The health probe, the fixed-filename static assets under `RESTACT_SITE_DIR`,
//! the use-case detail pages, and the curated read-only access to in-repo docs
//! (rendered draft, OpenAPI extension, ADRs, examples) so the site's relative
//! links resolve same-origin. All read-only, with traversal-proof path handling
//! (fixed names / safelisted dirs / canonicalized containment).

use axum::{
    body::Body,
    extract::Path,
    http::{header::CONTENT_TYPE, HeaderValue, StatusCode, Uri},
    response::Response,
};

use crate::http_util::problem;

pub(crate) async fn healthz() -> &'static str {
    "ok\n"
}

/// Serve a fixed static-site asset from `RESTACT_SITE_DIR` (default `site`).
/// Only the four known filenames are served, so there is no path traversal.
pub(crate) async fn site_asset(name: &'static str, ctype: &'static str) -> Response {
    let dir = std::env::var("RESTACT_SITE_DIR").unwrap_or_else(|_| "site".to_string());
    match std::fs::read(format!("{dir}/{name}")) {
        Ok(bytes) => {
            let mut resp = Response::new(Body::from(bytes));
            resp.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(ctype));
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

/// Serve a curated repository document so the static site's in-repo links
/// resolve same-origin (the rendered Internet-Draft, the OpenAPI extension, the
/// ADRs, the examples and conformance sources). Read-only and confined to a
/// safelist of top-level directories, with a canonicalized containment check —
/// a request can never escape the repo root via `..` or a symlink.
pub(crate) async fn repo_doc(uri: Uri) -> Response {
    const SAFE: &[&str] = &["spec", "openapi", "examples", "conformance", "wit", "docs"];
    let req_path = uri.path();
    let rel = req_path.trim_start_matches('/');
    let first = rel.split('/').next().unwrap_or("");
    let nope = || {
        problem(
            StatusCode::NOT_FOUND,
            "not-found",
            format!("no resource at {req_path}"),
            req_path,
        )
    };
    // Must name a safelisted directory and contain no traversal segments.
    if first.is_empty()
        || !SAFE.contains(&first)
        || rel.split('/').any(|s| s == ".." || s == ".")
    {
        return nope();
    }
    let canon = match std::fs::canonicalize(rel.trim_end_matches('/')) {
        Ok(c) => c,
        Err(_) => return nope(),
    };
    // The resolved path must stay inside the repo root (current working dir).
    match std::env::current_dir() {
        Ok(cwd) if canon.starts_with(&cwd) => {}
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
/// links to a few directory roots, e.g. /openapi/ and /spec/decisions/).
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
<title>/{title} — REST/ACT repo</title><style>\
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
<h1>REST<b>/</b>ACT · /{title}</h1>\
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
    let valid = name.ends_with(".html")
        && !name.contains("..")
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
    if !valid {
        return problem(StatusCode::NOT_FOUND, "not-found", format!("no page '{name}'"), &name);
    }
    let dir = std::env::var("RESTACT_SITE_DIR").unwrap_or_else(|_| "site".to_string());
    match std::fs::read(format!("{dir}/uses/{name}")) {
        Ok(bytes) => {
            let mut resp = Response::new(Body::from(bytes));
            resp.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
            resp
        }
        Err(_) => problem(StatusCode::NOT_FOUND, "not-found", format!("no page '{name}'"), &name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path as FsPath;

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
