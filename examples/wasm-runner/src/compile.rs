//! `FRAME_VALIDATE`, in order: size, section walk, import allowlist (before any compile), compile,
//! restactd's pool limits (`pool_parity.rs`), world check, then serialize and hash.
use sha2::{Digest, Sha256};
use wasmtime::component::Component;

use crate::codes::{err, Failure, DISALLOWED_IMPORT, INVALID_COMPONENT};
use crate::config;
use crate::frame::{self, MAX_COMPONENT_BYTES};
use crate::policy;
use crate::pool_parity;
use crate::stub_host;

/// restactd's `is_format_char`: invisible characters that can spoof or hide text.
fn is_format_char(c: char) -> bool {
    matches!(c as u32,
        0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x0890..=0x0891 | 0x08E2 | 0x180E
        | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F | 0xFEFF
        | 0xFFF9..=0xFFFB | 0x110BD | 0x110CD | 0x13430..=0x1343F | 0x1BCA0..=0x1BCA3
        | 0x1D173..=0x1D17A | 0xE0001 | 0xE0020..=0xE007F)
}

/// The detail restactd's management lead and `context` leave room for (its `invalid_component`).
const DETAIL_CAP: usize = 512;
const LEAD_CHARS: usize = "not a valid WebAssembly component: ".len();

/// `invalid-component` with Wasmtime's text cleaned as restactd cleans it: format characters
/// dropped, control and line separators as one space, runs of spaces collapsed, cut at 512
/// characters with an ellipsis.
fn invalid_with(context: &str, e: impl std::fmt::Display) -> Failure {
    let mut text = String::new();
    for c in format!("{e:#}").chars() {
        if is_format_char(c) || matches!(c as u32, 0x2060..=0x206F | 0xE0000..=0xE007F) {
            continue;
        }
        let c = if c.is_control() || c == '\u{2028}' || c == '\u{2029}' { ' ' } else { c };
        if c == ' ' && text.ends_with(' ') {
            continue;
        }
        text.push(c);
    }
    let budget = DETAIL_CAP.saturating_sub(LEAD_CHARS + context.chars().count());
    if text.chars().count() > budget {
        text = text.chars().take(budget.saturating_sub(1)).collect();
        text.push('\u{2026}');
    }
    err(INVALID_COMPONENT, format!("{context}{text}"))
}

fn invalid(e: impl std::fmt::Display) -> Failure {
    invalid_with("", e)
}

/// restactd's `unlinked_import`: the instance (and member) Wasmtime's linker error names.
fn unlinked_import(text: &str) -> String {
    let quoted = |after: &str| text.find(after).and_then(|i| text[i + after.len()..].strip_prefix(" `")?.split('`').next()).map(str::to_string);
    match quoted("component imports instance") {
        Some(iface) => match quoted("instance export") {
            Some(f) => format!("{iface} (function '{f}')"),
            None => iface,
        },
        None => text.to_string(),
    }
}

pub fn validate(bytes: &[u8]) -> Result<Vec<u8>, Failure> {
    if bytes.len() > MAX_COMPONENT_BYTES {
        return Err(err(INVALID_COMPONENT, format!("component is {} bytes; limit is {MAX_COMPONENT_BYTES}", bytes.len())));
    }
    let walk = policy::walk(bytes)?;
    // The allowlist runs on the names as declared, before Cranelift sees a function body.
    policy::check_imports(&walk.imports)?;

    let engine = config::engine()?;
    let component = Component::new(&engine, bytes).map_err(invalid)?;
    // restactd's pooling allocator refuses some components at compile; this build has no pool.
    pool_parity::check(bytes)?;

    // The linker the runtime build uses: a member or version the host lacks is `disallowed-import`
    // naming the instance, a component without the world's `invoke` is `invalid-component`, as in
    // restactd's `link_check`.
    let linker = stub_host::world_linker(&engine, &component).map_err(invalid)?;
    let pre = linker.instantiate_pre(&component).map_err(|e| {
        err(DISALLOWED_IMPORT, format!("module imports forbidden interface '{}'", unlinked_import(&format!("{e:#}"))))
    })?;
    crate::inner::PluginObjectComposeEventLlmPre::new(pre).map_err(|e| invalid_with("the component does not implement the verb world: ", e))?;

    let artifact = component.serialize().map_err(invalid)?;
    drop(component);
    let sha: [u8; 32] = Sha256::digest(&artifact).into();
    let imports: Vec<String> = walk.imports.into_iter().map(|i| i.name).collect();
    frame::envelope(&sha, &imports, artifact)
}
