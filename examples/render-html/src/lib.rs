//! `renderHTML` — a pure FUNCTION verb that renders the bound object's stored
//! `document` (Markdown) to a complete, styled HTML page.
//!
//! It is the first consumer of the object-data capability (ADR-0023): it reads
//! `this`'s `document` property through the gated `object` interface — it does
//! NOT receive the markdown as invocation input — and returns `text/html`
//! (declared at deploy via `?produces=text/html`). Deployed on `docs`, it
//! resolves to every child (`docs/architecture:renderHTML`, …) via the
//! inheritance walk, so the host's own docs are rendered live by a sandboxed
//! REST:ACT verb.
#[rustfmt::skip]
#[allow(warnings)]
mod bindings;

use bindings::rest_act::plugin::host::{log, LogLevel};
use bindings::rest_act::plugin::object;
use bindings::{Guest, InvocationError, Payload};

use pulldown_cmark::{html, CowStr, Event, Options, Parser, Tag};

struct Component;

/// Allow only safe URL schemes in link/image destinations. A scheme-relative,
/// relative, or anchor URL is fine; an explicit dangerous scheme
/// (`javascript:`, `data:`, `vbscript:`, …) is replaced with `#`. Without this,
/// pulldown-cmark passes `[x](javascript:…)` straight through and the rendered
/// `text/html` is a one-click stored-XSS vector (review H-sec2).
fn safe_url(url: CowStr<'_>) -> CowStr<'_> {
    let trimmed = url.trim_start();
    // A scheme is `[a-z][a-z0-9+.-]* ':'` before any '/', '?', '#'.
    let scheme_end = trimmed.find(|c| c == ':' || c == '/' || c == '?' || c == '#');
    if let Some(i) = scheme_end {
        if trimmed.as_bytes().get(i) == Some(&b':') {
            let scheme = trimmed[..i].to_ascii_lowercase();
            let ok = matches!(scheme.as_str(), "http" | "https" | "mailto" | "tel");
            if !ok {
                return CowStr::Borrowed("#");
            }
        }
    }
    url
}

/// Minimal HTML-attribute/text escaper for the values WE interpolate (the page
/// title). Markdown body escaping is handled by pulldown-cmark.
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// Render Markdown (CommonMark + GFM tables/task-lists/strikethrough/footnotes)
/// to an HTML fragment. Raw HTML in the source is **escaped, not passed
/// through**: the verb is sandboxed, but its OUTPUT is injected into a page, so
/// an uploaded document must not be able to inject markup or scripts.
fn render_markdown(md: &str) -> String {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_FOOTNOTES);
    let events = Parser::new_ext(md, opts).map(|e| match e {
        // Raw HTML in the source is escaped, never passed through.
        Event::Html(h) => Event::Text(h),
        Event::InlineHtml(h) => Event::Text(h),
        // Sanitize link/image destinations to safe URL schemes.
        Event::Start(Tag::Link { link_type, dest_url, title, id }) => Event::Start(Tag::Link {
            link_type,
            dest_url: safe_url(dest_url),
            title,
            id,
        }),
        Event::Start(Tag::Image { link_type, dest_url, title, id }) => Event::Start(Tag::Image {
            link_type,
            dest_url: safe_url(dest_url),
            title,
            id,
        }),
        other => other,
    });
    let mut out = String::new();
    html::push_html(&mut out, events);
    out
}

// Dark theme matching the REST:ACT site palette (style.css), so the rendered
// page blends when embedded in the site's docs reader (and reads well stand-alone).
// Self-contained — system fonts only, so it works under the strict CSP the host
// sends on text/html responses (no external font/style fetches).
const STYLE: &str = "\
:root{--ink:#e9ebef;--soft:#9aa1ad;--faint:#636b78;--line:#23272f;--accent:#4fd1c5;--bg:#0a0b0d;--panel:#121419;--code:#1a1d23}\
*{box-sizing:border-box}\
body{margin:0;background:var(--bg);color:var(--ink);font:16px/1.7 \"Hanken Grotesk\",system-ui,-apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,sans-serif}\
.doc{max-width:46rem;margin:0 auto;padding:2.5rem 1.6rem 5rem}\
.doc h1,.doc h2,.doc h3{line-height:1.25;margin:2em 0 .55em;font-weight:600;color:#f4f6f8}\
.doc h1{font-size:2rem;margin-top:.1em}\
.doc h2{font-size:1.4rem;border-bottom:1px solid var(--line);padding-bottom:.3em}\
.doc h3{font-size:1.12rem}\
.doc a{color:var(--accent);text-decoration:none}.doc a:hover{text-decoration:underline}\
.doc p,.doc li{color:#d7dbe2}\
.doc code{background:var(--code);padding:.12em .42em;border-radius:5px;color:var(--accent);font:.88em \"Space Mono\",ui-monospace,SFMono-Regular,Menlo,monospace}\
.doc pre{background:#07080a;color:#d7dbe2;border:1px solid var(--line);padding:1rem 1.1rem;border-radius:12px;overflow-x:auto}\
.doc pre code{background:none;padding:0;color:inherit}\
.doc blockquote{margin:1.2em 0;padding:.2em 1.1em;border-left:3px solid var(--accent);color:var(--soft)}\
.doc table{border-collapse:collapse;width:100%;margin:1.3em 0;font-size:.94em}\
.doc th,.doc td{border:1px solid var(--line);padding:.5em .7em;text-align:left}\
.doc th{background:var(--panel)}\
.doc img{max-width:100%}\
.doc hr{border:none;border-top:1px solid var(--line);margin:2.5em 0}\
.doc ul,.doc ol{padding-left:1.4em}\
.foot{max-width:46rem;margin:0 auto;padding:0 1.6rem 3rem;color:var(--faint);font-size:.82em}\
.foot code{background:var(--code);padding:.1em .35em;border-radius:5px;color:var(--accent)}";

fn page(title: &str, body_html: &str) -> String {
    format!(
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
<title>{title}</title><style>{STYLE}</style></head>\
<body><article class=\"doc\">{body}</article>\
<footer class=\"foot\">Rendered by a sandboxed REST:ACT verb — <code>:renderHTML</code> reading this object's <code>document</code> property (ADR-0023).</footer>\
</body></html>",
        title = escape(title),
        body = body_html,
    )
}

/// The text of a property value of either kind (a string raw, other JSON in canonical form).
fn txt(v: object::PropertyValue) -> String {
    match v {
        object::PropertyValue::Text(s) | object::PropertyValue::Json(s) => s,
    }
}

impl Guest for Component {
    fn invoke(_input: Payload) -> Result<Payload, InvocationError> {
        // Read the markdown from THIS object's data (not from invocation input).
        let md = object::get("document").ok_or(InvocationError {
            code: "not-found".to_string(),
            message: "object has no 'document' property to render".to_string(),
        })?;
        let md = txt(md);
        // Optional human title; falls back to a generic one.
        let title = object::get("title").map_or_else(|| "REST:ACT Documentation".to_string(), txt);
        let body = render_markdown(&md);
        log(LogLevel::Debug, &format!("rendered {} bytes of markdown", md.len()));
        Ok(page(&title, &body).into_bytes())
    }
}

bindings::export!(Component with_types_in bindings);
