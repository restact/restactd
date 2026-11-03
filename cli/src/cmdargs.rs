//! Argument helpers for deploy, call, get, put and rm: source language, call method, URL paths.
//!
//! The helpers are pure. Every URL path goes through [`crate::route`]'s checks first, so a
//! refused route or path is never encoded.

use crate::discovery::VerbKind;
use crate::route::{check_data_path, check_route, drop_empty_segments};

const PATH_HINT: &str = "`restact call` for a verb, `restact ls` for a listing";

/// The source language a file's extension names: `.wasm`, `.js` or `.py` (any case), else `None`.
pub fn language_for_path(path: &str) -> Option<&'static str> {
    let ext = std::path::Path::new(path)
        .extension()?
        .to_str()?
        .to_ascii_lowercase();
    match ext.as_str() {
        "wasm" => Some("application/wasm"),
        "js" => Some("text/javascript"),
        "py" => Some("text/x-python"),
        _ => None,
    }
}

/// The HTTP method for calling a verb: the discovered kind decides (a function is a `GET`, an
/// action a `POST`), and `--get` / `--post` override it. Both flags together, or an unknown kind
/// with neither flag, is an error that names the flags.
pub fn call_method(kind: Option<VerbKind>, get: bool, post: bool) -> Result<&'static str, String> {
    match (get, post, kind) {
        (true, true, _) => Err("--get and --post cannot be used together".to_string()),
        (true, false, _) => Ok("GET"),
        (false, true, _) => Ok("POST"),
        (false, false, Some(VerbKind::Function)) => Ok("GET"),
        (false, false, Some(VerbKind::Action)) => Ok("POST"),
        (false, false, None) => Err(
            "the route is not listed for this caller and the host does not say whether it is a \
             function or an action, so the method is unknown; pass --get for a function or --post \
             for an action"
                .to_string(),
        ),
    }
}

fn encode_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'-' | b'/' | b':') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `/v1/<object>:<verb>` for a verb route, the braces of a `{id}` segment percent-encoded once.
/// A route that [`check_route`] refuses, or one with no `:verb`, is an error.
pub fn route_url_path(route: &str) -> Result<String, String> {
    check_route(route)?;
    let (object, verb) = route.rsplit_once(':').ok_or_else(|| {
        format!("the route '{route}' has no ':verb'; a route is `<object path>:<verb>`")
    })?;
    let object = drop_empty_segments(object);
    Ok(format!("/v1/{}", encode_path(&format!("{object}:{verb}"))))
}

/// `/v1/<path>` for a data-plane path. A verb property is allowed (`docs:summarize/policy`);
/// dot segments, `?`, `#`, `%`, `\`, control characters and a second `:` are refused.
pub fn data_url_path(path: &str) -> Result<String, String> {
    match path.find(':') {
        None => {
            check_data_path("path", path, PATH_HINT)?;
            let p = drop_empty_segments(path);
            if p.is_empty() {
                return Err("the path is empty; name an object".to_string());
            }
            Ok(format!("/v1/{}", encode_path(&p)))
        }
        Some(i) => {
            let (object, rest) = (&path[..i], &path[i + 1..]);
            let (verb, prop) = match rest.split_once('/') {
                Some((v, p)) => (v, Some(p)),
                None => (rest, None),
            };
            check_route(&format!("{object}:{verb}"))?;
            let mut out = format!("{}:{verb}", drop_empty_segments(object));
            if let Some(p) = prop {
                check_data_path("path", p, PATH_HINT)?;
                let p = drop_empty_segments(p);
                if !p.is_empty() {
                    out.push('/');
                    out.push_str(&p);
                }
            }
            Ok(format!("/v1/{}", encode_path(&out)))
        }
    }
}

/// The path `rm` deletes: `<route>:<verb>` removes the verb's code, anything else is an object.
pub fn rm_url_path(path: &str) -> Result<String, String> {
    if path.contains(':') {
        Ok(format!("{}/code", route_url_path(path)?))
    } else {
        data_url_path(path)
    }
}

/// The Content-Type of an upload: the flag, else `application/json` for a `.json` file, else
/// `application/octet-stream`.
pub fn default_content_type(file: Option<&str>, flag: Option<&str>) -> String {
    if let Some(f) = flag {
        return f.to_string();
    }
    let json = file
        .and_then(|f| std::path::Path::new(f).extension())
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("json"));
    if json {
        "application/json"
    } else {
        "application/octet-stream"
    }
    .to_string()
}

/// `s` as one URL query component: everything outside the RFC 3986 unreserved set is escaped,
/// so a value can never add a parameter or end the query.
pub fn query_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'-') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `path` with `pairs` appended as a query string.
pub fn with_query(path: &str, pairs: &[(String, String)]) -> String {
    if pairs.is_empty() {
        return path.to_string();
    }
    let q: Vec<String> = pairs
        .iter()
        .map(|(k, v)| format!("{}={}", query_component(k), query_component(v)))
        .collect();
    format!("{path}?{}", q.join("&"))
}

/// `data` as standard base64 (RFC 4648, `=` padded). It is the encoder behind `bodyBase64`.
pub fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        s.push(T[(n >> 18) as usize & 63] as char);
        s.push(T[(n >> 12) as usize & 63] as char);
        s.push(if c.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        s.push(if c.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    s
}

/// Everything `r` holds when that is at most `max` bytes, else `None`. It reads at most
/// `max + 1` bytes (saturating), so an endless reader is never drained.
pub fn read_capped(r: impl std::io::Read, max: u64) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read as _;
    let mut buf = Vec::new();
    r.take(max.saturating_add(1)).read_to_end(&mut buf)?;
    Ok(if buf.len() as u64 > max {
        None
    } else {
        Some(buf)
    })
}
