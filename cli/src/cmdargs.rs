//! Argument helpers for deploy, call, get, put and rm: source language, call method, URL paths.
//!
//! The helpers are pure. Every URL path goes through [`crate::route`]'s checks first, so a
//! refused route or path is never encoded.

use crate::discovery::VerbKind;
use crate::route::{check_data_path, check_route, drop_empty_segments};

const PATH_HINT: &str = "`restact call` for a verb, `restact ls` for a listing";

/// The source language a file's extension names: `.wasm`, `.js` or `.py` (any case), else `None`.
pub fn language_for_path(path: &str) -> Option<&'static str> {
    let ext = std::path::Path::new(path).extension()?.to_str()?.to_ascii_lowercase();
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
        (false, false, None) => {
            Err("the route is not listed for this caller and the host does not say whether it is a \
             function or an action, so the method is unknown; pass --get for a function or --post \
             for an action"
                .to_string())
        }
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

/// `/act/<object>:<verb>` for a verb route, the braces of a `{id}` segment percent-encoded once.
/// A route that [`check_route`] refuses, or one with no `:verb`, is an error.
pub fn route_url_path(route: &str) -> Result<String, String> {
    check_route(route)?;
    let (object, verb) = route
        .rsplit_once(':')
        .ok_or_else(|| format!("the route '{route}' has no ':verb'; a route is `<object path>:<verb>`"))?;
    let object = drop_empty_segments(object);
    Ok(format!("/act/{}", encode_path(&format!("{object}:{verb}"))))
}

/// `/act/<path>` for a data-plane path. A verb property is allowed (`docs:summarize/policy`);
/// dot segments, `?`, `#`, `%`, `\`, control characters and a second `:` are refused.
pub fn data_url_path(path: &str) -> Result<String, String> {
    match path.find(':') {
        None => {
            check_data_path("path", path, PATH_HINT)?;
            let p = drop_empty_segments(path);
            if p.is_empty() {
                return Err("the path is empty; name an object".to_string());
            }
            Ok(format!("/act/{}", encode_path(&p)))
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
            Ok(format!("/act/{}", encode_path(&out)))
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
    if json { "application/json" } else { "application/octet-stream" }.to_string()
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
    let q: Vec<String> = pairs.iter().map(|(k, v)| format!("{}={}", query_component(k), query_component(v))).collect();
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
    reqwest::Url::parse(base)
        .map_or_else(|_| base.trim_end_matches('/').to_string(), |u| u.as_str().trim_end_matches('/').to_string())
}

/// [`check_request_target`] for a request to `origin` (`http://host:port`): the HTTP client counts
/// the origin in the same limit, so a target that fits the server can still be unsendable.
pub fn check_request_url(origin: &str, path_and_query: &str) -> Result<(), TargetTooLong> {
    check_target(wire_origin(origin).len(), path_and_query)
}

/// [`check_request_url`] for a URL a request is about to use, measured as the HTTP client sends it. A URL
/// that does not parse passes: sending it reports why.
pub fn check_sent_url(url: &str) -> Result<(), TargetTooLong> {
    let Ok(url) = reqwest::Url::parse(url) else { return Ok(()) };
    // Everything after the origin, the fragment included, since the client counts it. Userinfo is left out:
    // it leaves the URL as a header.
    let mut target = url.path().to_string();
    for (mark, part) in [('?', url.query()), ('#', url.fragment())] {
        if let Some(part) = part {
            target.push(mark);
            target.push_str(part);
        }
    }
    check_target(url.origin().ascii_serialization().len(), &target)
}

fn check_target(origin_len: usize, target: &str) -> Result<(), TargetTooLong> {
    let len = origin_len + target.len();
    if len <= MAX_REQUEST_TARGET {
        return Ok(());
    }
    // A field is named only when the query is what to shorten. A piece with no `=`, or longer before it than
    // after, may be a bare value (base64 ends in `=`), so it is not shown.
    let sent = target.split_once('#').map_or(target, |(sent, _)| sent);
    let field = sent
        .split_once('?')
        .filter(|(_, q)| q.len() > target.len() - q.len())
        .and_then(|(_, q)| q.split('&').max_by_key(|p| p.len()))
        .and_then(|p| p.split_once('='))
        .filter(|(name, value)| value.len() > name.len())
        .map(|(name, value)| (shown_name(name), value.len()));
    Err(TargetTooLong { len, field, with_origin: origin_len > 0 })
}

/// A query field's name as a message shows it: decoded, on one line, and cut, since the caller chose it.
fn shown_name(name: &str) -> String {
    const MAX: usize = 64;
    let name = crate::output::sanitize_line(percent_decode(name).as_deref().unwrap_or(name));
    match name.char_indices().nth(MAX) {
        Some((end, _)) => format!("{}…", &name[..end]),
        None => name,
    }
}

/// `data` as standard base64 (RFC 4648, `=` padded). It is the encoder behind `bodyBase64`.
pub fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n =
            (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        s.push(T[(n >> 18) as usize & 63] as char);
        s.push(T[(n >> 12) as usize & 63] as char);
        s.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        s.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    s
}

/// Everything `r` holds when that is at most `max` bytes, else `None`. It reads at most
/// `max + 1` bytes (saturating), so an endless reader is never drained.
pub fn read_capped(r: impl std::io::Read, max: u64) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read as _;
    let mut buf = Vec::new();
    r.take(max.saturating_add(1)).read_to_end(&mut buf)?;
    Ok(if buf.len() as u64 > max { None } else { Some(buf) })
}

#[cfg(test)]
mod wire_origin_tests {
    use super::wire_origin;

    #[test]
    fn the_origin_is_measured_as_the_http_client_serializes_it() {
        assert_eq!(wire_origin("http://Example.COM:80"), "http://example.com");
        assert_eq!(wire_origin("https://bücher.example:443/"), "https://xn--bcher-kva.example");
        assert_eq!(wire_origin("http://[0:0:0:0:0:0:0:1]:9180/prefix/"), "http://[::1]:9180/prefix");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod too_long_tests {
    use super::{check_sent_url, MAX_REQUEST_TARGET};

    fn refused(url: &str) -> super::TargetTooLong {
        check_sent_url(url).unwrap_err()
    }

    #[test]
    fn a_field_is_named_only_when_the_query_is_what_is_too_long() {
        let long = "a".repeat(70_000);
        assert_eq!(refused(&format!("http://h/act/demo?{long}")).field, None, "no `=`, so no name");
        assert_eq!(refused(&format!("http://h/act/demo?{long}==")).field, None, "padding is not a value");
        assert_eq!(refused(&format!("http://h/act/{long}?meta=policy")).field, None, "the path is too long");
        assert_eq!(refused(&format!("http://h/act/demo#{long}")).field, None, "the fragment is counted");
        assert_eq!(refused(&format!("http://h/act/demo?a=b#{long}")).field, None);
    }

    #[test]
    fn a_named_field_is_decoded_cleaned_and_cut() {
        let long = "a".repeat(70_000);
        let name = |url: String| refused(&url).field.unwrap().0;
        assert_eq!(name(format!("http://h/p?{long}={long}a")), format!("{}…", "a".repeat(64)));
        assert_eq!(name(format!("http://h/p?b%20c%0A={long}")), "b c\u{fffd}");
    }

    #[test]
    fn the_limit_counts_the_url_as_sent() {
        // (written, serialized)
        for (base, wire) in [
            ("http://Example.COM:80", "http://example.com"),
            ("https://bücher.example:443", "https://xn--bcher-kva.example"),
            ("http://h:9180/prefix", "http://h:9180/prefix"),
            ("http://user:pw@h", "http://h"),
        ] {
            let fits = "a".repeat(MAX_REQUEST_TARGET - wire.len() - "/act/x?a=".len());
            assert!(check_sent_url(&format!("{base}/act/x?a={fits}")).is_ok(), "{base}");
            assert_eq!(refused(&format!("{base}/act/x?a={fits}a")).len, MAX_REQUEST_TARGET + 1, "{base}");
        }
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

/// One write-scope member: an object path as written after `/act/`, in the plain form every other PATH
/// argument takes, with concrete segments and no verb. It is percent-encoded like `put`'s path, so the
/// header holds printable ASCII and the host's one decode yields the path the user named. A trailing `/`
/// is refused, not dropped: the host refuses it, and dropping it would widen the scope to the object itself.
pub fn write_scope_member(raw: &str) -> Result<String, String> {
    let bad = |why: &str| format!("a --write-scope path ({raw:?}) {why}; nothing was sent");
    if raw.is_empty() {
        return Err(bad("is empty"));
    }
    check_data_path("--write-scope", raw, PATH_HINT)?;
    if raw.contains(['*', '{', '}']) {
        return Err(bad("must name concrete objects: no '*' or '{...}'"));
    }
    if raw.len() > MAX_SCOPE_PATH_BYTES {
        return Err(bad("is longer than 1024 bytes"));
    }
    if raw.ends_with('/') {
        let suggested = raw.trim_end_matches('/');
        return Err(bad(&format!(
            "ends with '/', which the host refuses; a scope is a prefix by segment already, so write {suggested:?}"
        )));
    }
    if raw.split('/').any(|s| s.is_empty() || s.starts_with('@')) {
        return Err(bad("is not an object path (no leading '/', no empty or '@' segment)"));
    }
    Ok(encode_path(raw))
}

/// A `Restact-Write-Scope` value as written on the wire, checked with the rules the host applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireScope {
    /// The Token `none`.
    None,
    /// One to 16 object paths. `members` are the decoded paths; `canonical` is the value to send.
    Prefixes { members: Vec<String>, canonical: String },
}

/// RFC 3986 `pchar` or `/`: what a path after `/act/` may be spelled with.
fn is_wire_path_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || b"-._~%!$&'()*+,;=:@/".contains(&c)
}

/// One percent-decoding of `raw`; `None` for an escape that is not two hex digits, or for invalid UTF-8.
pub fn percent_decode(raw: &str) -> Option<String> {
    let b = raw.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = b.get(i + 1..i + 3)?;
            if !hex.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            out.push(u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Parse a write scope the way the host reads the field: the Token `none`, or an RFC 9651 List of 1
/// to 16 Strings without parameters, each a concrete object path (the same rules as
/// [`write_scope_member`], applied to the member once percent-decoded). The error never repeats the value.
pub fn parse_write_scope_wire(value: &str) -> Result<WireScope, String> {
    const SHAPE: &str = "is not a list of 1 to 16 object paths or the token none";
    let b = value.as_bytes();
    let skip_ows = |mut i: usize| {
        while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
            i += 1;
        }
        i
    };
    let mut i = 0;
    while i < b.len() && b[i] == b' ' {
        i += 1;
    }
    if i == b.len() {
        return Err(SHAPE.to_string());
    }
    if b[i] != b'"' {
        return if value[i..].trim_end_matches([' ', '\t']) == "none" {
            Ok(WireScope::None)
        } else {
            Err(SHAPE.to_string())
        };
    }
    let mut raw: Vec<&str> = Vec::new();
    loop {
        // A String is printable ASCII; the escapes RFC 9651 defines never spell a path byte, so a backslash is refused.
        let start = i + 1;
        let mut j = start;
        while j < b.len() && b[j] != b'"' {
            if !(0x20..=0x7e).contains(&b[j]) || b[j] == b'\\' {
                return Err(SHAPE.to_string());
            }
            j += 1;
        }
        if j == b.len() {
            return Err(SHAPE.to_string());
        }
        if raw.len() == MAX_WRITE_SCOPE_MEMBERS {
            return Err(format!("names more than {MAX_WRITE_SCOPE_MEMBERS} paths"));
        }
        raw.push(&value[start..j]);
        i = skip_ows(j + 1);
        if i == b.len() {
            break;
        }
        if b[i] != b',' {
            return Err(SHAPE.to_string());
        }
        i = skip_ows(i + 1);
        if i == b.len() || b[i] != b'"' {
            return Err(SHAPE.to_string());
        }
    }
    let mut members = Vec::with_capacity(raw.len());
    for m in &raw {
        let decoded = m
            .bytes()
            .all(is_wire_path_byte)
            .then(|| percent_decode(m))
            .flatten()
            .ok_or_else(|| "has a member that is not an object path a client can address".to_string())?;
        write_scope_member(&decoded)
            .map_err(|_| "has a member that is not an object path a client can address".to_string())?;
        members.push(decoded);
    }
    let canonical = raw.iter().map(|m| format!("\"{m}\"")).collect::<Vec<_>>().join(", ");
    Ok(WireScope::Prefixes { members, canonical })
}

/// Whether the host's echo of the write scope confirms the `sent` value. Both are compared as parsed scopes, so
/// spacing does not matter and paths are compared exactly; a value that is no scope is compared as text.
pub fn write_scope_echo_confirms(sent: &str, echo: Option<&str>) -> bool {
    let Some(echo) = echo else { return false };
    match (parse_write_scope_wire(sent), parse_write_scope_wire(echo)) {
        (Ok(WireScope::None), Ok(WireScope::None)) => true,
        (Ok(WireScope::Prefixes { members: a, .. }), Ok(WireScope::Prefixes { members: b, .. })) => a == b,
        (Ok(_), Ok(_)) => false,
        _ => sent.trim() == echo.trim(),
    }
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
    let members =
        paths.iter().map(|p| write_scope_member(p).map(|m| format!("\"{m}\""))).collect::<Result<Vec<_>, _>>()?;
    Ok(Some(members.join(", ")))
}

#[cfg(test)]
mod write_scope_echo_tests {
    use super::write_scope_echo_confirms as confirms;

    #[test]
    fn a_percent_escape_is_two_hex_digits() {
        use super::percent_decode;
        assert_eq!(percent_decode("a%2Fb%2e").as_deref(), Some("a/b."));
        for bad in ["%+e", "%-1", "% 1", "%zz", "%4", "%", "%ff"] {
            assert_eq!(percent_decode(bad), None, "{bad}");
        }
    }

    #[test]
    fn an_echo_confirms_only_the_same_scope() {
        assert!(confirms("none", Some(" none ")));
        assert!(confirms("\"a/b\", \"c\"", Some("\"a/b\",\"c\"")));
        assert!(!confirms("\"a/b\"", Some("\"A/b\"")), "paths are case-sensitive");
        assert!(!confirms("\"a/b\"", Some("\"a/b\", \"c\"")));
        assert!(!confirms("none", Some("\"a\"")));
        assert!(!confirms("none", Some("None")));
        assert!(!confirms("\"a/b\"", None));
    }
}
