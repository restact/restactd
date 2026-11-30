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

/// `path` with `pairs` appended as a query string, every value encoded.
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

/// The longest request target hyper accepts; a longer one gets a bare 414 or, from the HTTP
/// client, no request at all.
pub const MAX_REQUEST_TARGET: usize = 65_534;

/// A request target over [`MAX_REQUEST_TARGET`], with the query field that contributes most.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetTooLong {
    pub len: usize,
    pub field: Option<(String, usize)>,
    pub with_origin: bool,
}

impl std::fmt::Display for TargetTooLong {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the request is {} bytes{}, over the {MAX_REQUEST_TARGET}-byte limit on a request target",
            self.len,
            if self.with_origin { " including the host address" } else { "" },
        )?;
        if let Some((name, len)) = &self.field {
            write!(f, "; the largest field is {name} ({len} bytes once encoded)")?;
        }
        write!(f, ". Nothing was sent.")
    }
}

impl std::error::Error for TargetTooLong {}

/// Refuses `path_and_query` (already percent-encoded) when it is over [`MAX_REQUEST_TARGET`].
pub fn check_request_target(path_and_query: &str) -> Result<(), TargetTooLong> {
    check_target(0, path_and_query)
}

/// `base` as the HTTP client serializes it (default port dropped, host in punycode), without a
/// trailing slash, so the origin is measured as sent.
pub fn wire_origin(base: &str) -> String {
    reqwest::Url::parse(base).map_or_else(
        |_| base.trim_end_matches('/').to_string(),
        |u| u.as_str().trim_end_matches('/').to_string(),
    )
}

/// [`check_request_target`] for a request to `origin` (`http://host:port`): the HTTP client counts
/// the origin in the same limit, so a target that fits the server can still be unsendable.
pub fn check_request_url(origin: &str, path_and_query: &str) -> Result<(), TargetTooLong> {
    check_target(wire_origin(origin).len(), path_and_query)
}

fn check_target(origin_len: usize, target: &str) -> Result<(), TargetTooLong> {
    let len = origin_len + target.len();
    if len <= MAX_REQUEST_TARGET {
        return Ok(());
    }
    let field = target.split_once('?').and_then(|(_, q)| {
        q.split('&')
            .max_by_key(|p| p.len())
            .map(|p| {
                let (name, value) = p.split_once('=').unwrap_or((p, ""));
                (name.to_string(), value.len())
            })
    });
    Err(TargetTooLong { len, field, with_origin: origin_len > 0 })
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

#[cfg(test)]
mod wire_origin_tests {
    use super::wire_origin;

    #[test]
    fn the_origin_is_measured_as_the_http_client_serializes_it() {
        assert_eq!(wire_origin("http://Example.COM:80"), "http://example.com");
        assert_eq!(
            wire_origin("https://bücher.example:443/"),
            "https://xn--bcher-kva.example"
        );
        assert_eq!(
            wire_origin("http://[0:0:0:0:0:0:0:1]:9180/prefix/"),
            "http://[::1]:9180/prefix"
        );
    }
}

#[cfg(test)]
mod with_query_tests {
    use super::with_query;

    #[test]
    fn with_query_encodes_a_calls_value_like_any_other() {
        let q = with_query("/p", &[("calls".into(), "a&b#c".into())]);
        assert_eq!(q, "/p?calls=a%26b%23c");
    }
}

/// The most members a `Restact-Write-Scope` list may hold (draft core §Invocation write scope).
pub const MAX_WRITE_SCOPE_MEMBERS: usize = 16;

/// The most bytes of an object path a host addresses.
const MAX_SCOPE_PATH_BYTES: usize = 1024;

/// One write-scope member under the host's rules: an object path as written after `/v1/`, with concrete
/// segments and no verb. A single trailing `/` is dropped, as the other path arguments do.
pub fn write_scope_member(raw: &str) -> Result<String, String> {
    let bad = |why: &str| format!("a --write-scope path ({raw:?}) {why}; nothing was sent");
    let m = raw.strip_suffix('/').unwrap_or(raw);
    if !m.bytes().all(|c| c.is_ascii_alphanumeric() || b"-._~%!$&'()*+,;=:@/".contains(&c)) {
        return Err(bad("holds a character an object path does not"));
    }
    let decoded = percent_decode(m).ok_or_else(|| bad("holds a bad percent-escape"))?;
    if decoded.contains([':', '*', '{', '}', '\0']) {
        return Err(bad("must name concrete objects: no verb, '*' or '{...}'"));
    }
    if decoded.is_empty()
        || decoded.len() > MAX_SCOPE_PATH_BYTES
        || decoded.split('/').any(|s| s.is_empty() || s.starts_with('@') || s == "." || s == "..")
    {
        return Err(bad("is not an object path (no leading '/', no empty, '.', '..' or '@' segment)"));
    }
    Ok(m.to_string())
}

fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The `Restact-Write-Scope` value: an RFC 9651 List of Strings, or the Token `none`. `None` when no
/// scope was asked for.
pub fn write_scope_value(paths: &[String], none: bool) -> Result<Option<String>, String> {
    if none {
        return if paths.is_empty() {
            Ok(Some("none".to_string()))
        } else {
            Err("--write-scope-none cannot be combined with --write-scope".to_string())
        };
    }
    if paths.is_empty() {
        return Ok(None);
    }
    if paths.len() > MAX_WRITE_SCOPE_MEMBERS {
        return Err(format!(
            "--write-scope takes at most {MAX_WRITE_SCOPE_MEMBERS} paths, got {}; nothing was sent",
            paths.len()
        ));
    }
    let members = paths
        .iter()
        .map(|p| write_scope_member(p).map(|m| format!("\"{m}\"")))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(members.join(", ")))
}
