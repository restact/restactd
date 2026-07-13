//! `GET /app` — the tabularasa SPA, a no-build single-page app served by this binary.
//! Assets are compiled in (`include_str!` from `ui/`); setting `TABULARASA_UI_DIR` serves
//! them from that directory instead (the dev loop: edit `ui/*`, reload — no rebuild). The
//! app routes client-side with `#/…` fragments, so the server surface is just the shell page
//! and two assets. `/` itself belongs to the embedded host's own site.

use std::sync::Arc;

use restact_host::{RouteContext, RouteError, RouteHandler, RouteResponse};

const INDEX_HTML: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/ui/index.html"));
const APP_JS: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/ui/app.js"));
const APP_CSS: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/ui/app.css"));

/// The served assets, whitelisted by name (a dev-dir read never escapes this set, so
/// `TABULARASA_UI_DIR` cannot become a directory-traversal surface).
fn asset(name: &str) -> Option<(&'static str, &'static str)> {
    match name {
        "" | "index.html" => Some(("text/html; charset=utf-8", INDEX_HTML)),
        "app.js" => Some(("application/javascript; charset=utf-8", APP_JS)),
        "app.css" => Some(("text/css; charset=utf-8", APP_CSS)),
        _ => None,
    }
}

/// Serve the SPA. Unknown subpaths serve the shell too — the app's client-side router owns
/// them. A `TABULARASA_UI_DIR` override reads the whitelisted file live, falling back to the
/// embedded copy on any read error.
pub fn handler() -> RouteHandler {
    Arc::new(move |rc: RouteContext| {
        let rest = rc.path.strip_prefix("/app").unwrap_or("").trim_matches('/');
        let (ctype, embedded) = asset(rest).unwrap_or(("text/html; charset=utf-8", INDEX_HTML));

        let body = match (std::env::var("TABULARASA_UI_DIR").ok(), asset(rest).is_some()) {
            (Some(dir), true) => {
                let file = if rest.is_empty() { "index.html" } else { rest };
                std::fs::read(std::path::Path::new(&dir).join(file))
                    .unwrap_or_else(|_| embedded.as_bytes().to_vec())
            }
            _ => embedded.as_bytes().to_vec(),
        };
        if body.is_empty() {
            return Err(RouteError::new(404, "no such asset"));
        }
        Ok(RouteResponse::ok(ctype, body).with_header("cache-control", "no-cache"))
    })
}
