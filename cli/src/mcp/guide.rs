//! The `restact-mcp:guide/authoring` MCP resource (M5 cold-start affordance): a static
//! Markdown guide covering the forge workflow, the input/output contract, verb-name
//! grammar, and worked examples — everything a cold-start agent needs to author and
//! deploy its own verbs without first reading the draft or the host's docs. Served by
//! `bridge.rs`'s `read_resource_impl`/`list_resources_impl`, hinted at from
//! `forge.rs`'s 422 tool errors and from `tools.rs`'s `deploy_verb` description, and
//! named in `bridge.rs`'s `get_info` instructions — see each of those for the exact
//! pinned surface the sibling black-box suite asserts against.
//!
//! Content lives in two `include_str!`ed Markdown files rather than inline Rust
//! strings: `guide/authoring-core.md` (host-uniform — the forge loop, the IO contract,
//! the name grammar; true regardless of which source language a host accepts) and
//! `guide/authoring-js.md` (the JavaScript reference tier: `js-runner`'s globals table,
//! gotchas, worked examples). `render` decides whether the JS section belongs in a
//! given bridge's guide.

/// The MCP resource URI for the authoring guide — pinned literal string the black-box
/// suite greps for verbatim (see the M5-A brief's pinned surface contract). Referenced
/// from `bridge.rs` (resource listing/reading), `forge.rs` (the 422 hint), and
/// `tools.rs` (`deploy_verb`'s description) so all four places share one literal.
pub(crate) const GUIDE_URI: &str = "restact-mcp:guide/authoring";

const CORE: &str = include_str!("guide/authoring-core.md");
const JS: &str = include_str!("guide/authoring-js.md");

/// The MCP `Resource` entry for the guide (uri/name/mimeType/description) — what
/// `list_resources_impl` prepends to every `resources/list` result. `text/markdown`,
/// not rmcp's `ResourceContents::text` default of plain `"text"` (see `bridge.rs`'s
/// `read_guide_impl`, which sets the same mime type on the actual contents).
pub(crate) fn resource() -> rmcp::model::Resource {
    rmcp::model::Resource::new(GUIDE_URI, "restact-mcp-authoring-guide")
        .with_mime_type("text/markdown")
        .with_description(
            "How to author, deploy, and call REST:ACT verbs through this bridge: the \
             forge workflow, the input/output contract, verb-name grammar, and worked \
             JavaScript examples.",
        )
}

/// Render the full guide text for the configured host(s). `hosts` is `(name, accepted
/// source languages)` per configured host, in the same declaration order as
/// everywhere else in the bridge — `None` for a host whose discovery document
/// couldn't be fetched (tolerate failures; the guide degrades rather than errors, see
/// `bridge.rs`'s `read_guide_impl`).
///
/// The core section is always included. The JavaScript reference section is included
/// when:
/// - any host CONFIRMED (`Some(langs)` containing `"text/javascript"`) accepts it —
///   named in multi-host mode, so a caller knows which host(s) it actually applies to;
/// - OR discovery is unknown for EVERY configured host — the JS section is included
///   as a best-effort default with a one-line caveat, since guessing "probably JS" is
///   more useful to a cold-start agent than guessing nothing.
///
/// Otherwise (every host's discovery IS known, and none of them accept JavaScript) the
/// JS section is omitted; a short note lists whatever source languages ARE accepted
/// instead, so the guide doesn't silently claim a language nothing here actually
/// supports.
pub(crate) fn render(hosts: &[(&str, Option<&[String]>)]) -> String {
    let mut out = String::from(CORE);

    match js_status(hosts) {
        JsStatus::Confirmed(js_hosts) => {
            out.push_str("\n\n");
            if hosts.len() > 1 {
                out.push_str(&format!(
                    "_(JavaScript verbs are confirmed available on: {}.)_\n\n",
                    js_hosts.join(", ")
                ));
            }
            out.push_str(JS);
        }
        JsStatus::UnknownEverywhere => {
            out.push_str(
                "\n\n> **Note:** this host's accepted verb source languages could not \
                 be confirmed (discovery was unavailable when this guide was \
                 rendered). The JavaScript reference below is included as a \
                 best-effort default — check `acceptedSourceLanguages` in the host's \
                 `/.well-known/restact` discovery document once it's reachable.\n\n",
            );
            out.push_str(JS);
        }
        JsStatus::NotConfirmed(accepted) => {
            if accepted.is_empty() {
                out.push_str(
                    "\n\nNo accepted verb source languages could be determined for the \
                     configured host(s); check the host's discovery document.\n",
                );
            } else {
                out.push_str(&format!(
                    "\n\nJavaScript is not among the accepted verb source languages on \
                     the configured host(s); accepted language(s): {}.\n",
                    accepted.join(", ")
                ));
            }
        }
    }

    out
}

enum JsStatus {
    /// Names of every host confirmed to accept `text/javascript`.
    Confirmed(Vec<String>),
    /// No host's discovery could be fetched at all.
    UnknownEverywhere,
    /// Every host's discovery IS known, and none accept JavaScript — the deduped,
    /// sorted union of whatever they DO accept (possibly empty).
    NotConfirmed(Vec<String>),
}

fn js_status(hosts: &[(&str, Option<&[String]>)]) -> JsStatus {
    let js_hosts: Vec<String> = hosts
        .iter()
        .filter(|(_, langs)| {
            langs.is_some_and(|list| list.iter().any(|lang| lang == "text/javascript"))
        })
        .map(|(name, _)| (*name).to_string())
        .collect();
    if !js_hosts.is_empty() {
        return JsStatus::Confirmed(js_hosts);
    }

    if hosts.iter().all(|(_, langs)| langs.is_none()) {
        return JsStatus::UnknownEverywhere;
    }

    let mut accepted: Vec<String> = hosts
        .iter()
        .filter_map(|(_, langs)| *langs)
        .flatten()
        .cloned()
        .collect();
    accepted.sort();
    accepted.dedup();
    JsStatus::NotConfirmed(accepted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_content_is_always_present() {
        let text = render(&[("default", Some(&["application/wasm".to_string()]))]);
        assert!(text.contains("forge workflow") || text.contains("forge"));
        assert!(text.contains("invoke(input)"));
    }

    #[test]
    fn single_host_with_js_includes_the_js_section_unnamed() {
        let langs = vec!["text/javascript".to_string()];
        let text = render(&[("default", Some(&langs))]);
        assert!(text.contains("shapeAt"));
        // Single-host mode doesn't need to name which host — there's only one.
        assert!(!text.contains("confirmed available on"));
    }

    #[test]
    fn single_host_without_js_notes_what_is_accepted_instead() {
        let langs = vec!["application/wasm".to_string()];
        let text = render(&[("default", Some(&langs))]);
        assert!(!text.contains("shapeAt"));
        assert!(text.contains("application/wasm"));
    }

    #[test]
    fn single_host_unknown_discovery_includes_js_with_a_caveat() {
        let text = render(&[("default", None)]);
        assert!(text.contains("shapeAt"));
        assert!(text.contains("could not"));
    }

    #[test]
    fn multi_host_js_on_one_host_names_which_host() {
        let alpha_langs = vec!["text/javascript".to_string()];
        let beta_langs = vec!["application/wasm".to_string()];
        let text = render(&[("alpha", Some(&alpha_langs)), ("beta", Some(&beta_langs))]);
        assert!(text.contains("shapeAt"));
        assert!(text.contains("alpha"));
        assert!(!text.contains("beta.)"));
    }

    #[test]
    fn multi_host_no_js_anywhere_lists_accepted_languages_from_all_hosts() {
        let alpha_langs = vec!["application/wasm".to_string()];
        let beta_langs = vec!["text/python".to_string()];
        let text = render(&[("alpha", Some(&alpha_langs)), ("beta", Some(&beta_langs))]);
        assert!(!text.contains("shapeAt"));
        assert!(text.contains("application/wasm"));
        assert!(text.contains("text/python"));
    }

    #[test]
    fn multi_host_all_unknown_includes_js_with_a_caveat() {
        let text = render(&[("alpha", None), ("beta", None)]);
        assert!(text.contains("shapeAt"));
        assert!(text.contains("could not"));
    }

    #[test]
    fn guide_resource_has_the_pinned_uri_name_and_mime_type() {
        let resource = resource();
        assert_eq!(resource.uri, GUIDE_URI);
        assert_eq!(resource.mime_type.as_deref(), Some("text/markdown"));
        assert!(resource.description.is_some());
    }
}
