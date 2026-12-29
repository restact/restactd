//! The response rules of an HTTP verb, pure (ADR-0161 D11, D23).
//!
//! Every refusal is the host code `invalid-verb-response`; its `detail` names the rule and the
//! field, and never repeats a value the verb supplied.

use crate::http_util::{is_single_media_type, media_base};
use crate::wasm_exec::{accessor_required_kind, VerbKind};

/// The redirect grant a verb's record holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RedirectGrant {
    None,
    SameOrigin,
    ListedOrigins,
}

/// A refused response, answered `500 invalid-verb-response`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub detail: String,
}

/// The fixed origin a path-form `Location` is resolved against (D11).
pub(crate) const PLACEHOLDER_ORIGIN: &str = "https://origin.invalid";

/// The most bytes the header fields a verb sets may total, names and values.
pub(crate) const MAX_HEADER_BYTES: usize = 8192;

/// A verb's response as `invoke_http` assembles it.
pub(crate) struct AssembledResponse<'a> {
    pub status: u16,
    pub headers: &'a [(String, String)],
    pub content_type: Option<&'a str>,
    pub body_len: usize,
}

/// What the verb's record fixes: kind, accessor name, grant, operator-listed origins, content types.
pub(crate) struct ResponseRules<'a> {
    pub kind: VerbKind,
    pub accessor: Option<&'a str>,
    pub grant: RedirectGrant,
    pub listed_origins: &'a [&'a str],
    pub declared_types: &'a [&'a str],
}

fn refuse<T>(detail: impl Into<String>) -> Result<T, Refusal> {
    Err(Refusal { detail: detail.into() })
}

/// A field name safe to print: a verb-chosen name is echoed only when it is a short token.
pub(crate) fn printable(name: &str) -> &str {
    if !name.is_empty() && name.len() <= 64 && name.bytes().all(is_tchar) {
        name
    } else {
        "(unprintable field name)"
    }
}

fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

fn reason(status: u16) -> &'static str {
    match status {
        100..=199 => "an informational status can switch the connection past the server's checks",
        401 | 407 => "a challenge the server did not issue can make a client drop or replace its credential",
        408 | 421 | 425 => "clients repeat the request on their own, which repeats an action",
        429 | 500..=599 => "it claims the server's own quota or failure",
        304 | 412 => "the server evaluates preconditions itself",
        301 | 307 | 308 => "a redirect a client caches or replays with the caller's credential",
        206 | 416 => "range responses are not evaluated by the server",
        _ => "it is not in the baseline for this verb",
    }
}

/// Admit or refuse a status by kind, accessor name and grant.
pub(crate) fn check_status(
    kind: VerbKind,
    accessor: Option<&str>,
    grant: RedirectGrant,
    status: u16,
) -> Result<(), Refusal> {
    if !(100..=599).contains(&status) {
        return refuse(format!("status {status} is outside 100 to 599"));
    }
    let is_accessor = accessor.is_some_and(|n| accessor_required_kind(n).is_some());
    let redirect = match kind {
        VerbKind::Function => 302,
        VerbKind::Action => 303,
    };
    let wrong_redirect = match kind {
        VerbKind::Function => 303,
        VerbKind::Action => 302,
    };
    if is_accessor && (status == 302 || status == 303) {
        return refuse(format!("status {status} is refused: an accessor verb cannot redirect"));
    }
    if status == wrong_redirect {
        return refuse(format!(
            "status {status} is refused from {}; use {redirect}",
            if kind == VerbKind::Action { "an action" } else { "a function" }
        ));
    }
    if status == redirect {
        if grant == RedirectGrant::None {
            return refuse(format!("status {status} needs a redirect grant"));
        }
        return Ok(());
    }
    let baseline: &[u16] = match kind {
        VerbKind::Function => &[200, 204, 400, 403, 404, 409, 410, 415, 422],
        VerbKind::Action => &[200, 201, 202, 204, 400, 403, 404, 409, 410, 415, 422],
    };
    if !baseline.contains(&status) {
        return refuse(format!("status {status} is refused: {}", reason(status)));
    }
    if let Some(name) = accessor.filter(|_| is_accessor) {
        let ok = match status {
            201 => name == "create",
            204 => matches!(name, "create" | "update" | "set" | "delete"),
            _ => true,
        };
        if !ok {
            return refuse(format!("status {status} is not admitted from the {name} accessor"));
        }
    }
    Ok(())
}

/// One field: the name allowlist (case-insensitive) and the value characters. No per-field meaning.
pub(crate) fn check_header_field(name: &str, value: &str) -> Result<(), Refusal> {
    let lower = name.to_ascii_lowercase();
    if !["content-disposition", "cache-control", "content-language", "location"].contains(&lower.as_str()) {
        return refuse(format!("response header field {} is not one a verb may set", printable(name)));
    }
    if !value.bytes().all(|b| b == b'\t' || (0x20..=0x7e).contains(&b)) {
        return refuse(format!(
            "the value of {} holds a character other than visible ASCII, space or tab",
            printable(name)
        ));
    }
    Ok(())
}

/// The whole set: each name at most once, and at most [`MAX_HEADER_BYTES`] of names plus values.
pub(crate) fn check_header_set(fields: &[(String, String)]) -> Result<(), Refusal> {
    let mut seen: Vec<String> = Vec::new();
    let mut total = 0usize;
    for (n, v) in fields {
        let lower = n.to_ascii_lowercase();
        if seen.contains(&lower) {
            return refuse(format!("response header field {} is set more than once", printable(n)));
        }
        seen.push(lower);
        total = total.saturating_add(n.len()).saturating_add(v.len());
        if total > MAX_HEADER_BYTES {
            return refuse(format!(
                "the response header fields total more than {MAX_HEADER_BYTES} bytes (reached at {})",
                printable(n)
            ));
        }
    }
    Ok(())
}

const CD: &str = "Content-Disposition";

fn cd_refuse<T>(why: &str) -> Result<T, Refusal> {
    refuse(format!("{CD}: {why}"))
}

fn hex(b: u8) -> Option<u8> {
    (b as char).to_digit(16).map(|d| d as u8)
}

fn is_attr_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&b)
}

/// A format character can make a name look like another (a right-to-left override turns `fdp.exe`
/// around); Cn makes a host on an older Unicode table refuse a newer character instead of passing it.
fn is_refused_name_char(c: char) -> bool {
    use unicode_properties::{GeneralCategory as G, UnicodeGeneralCategory};
    match c.general_category() {
        G::Control | G::Format | G::Unassigned | G::PrivateUse | G::LineSeparator | G::ParagraphSeparator => true,
        G::SpaceSeparator => c != ' ',
        _ => false,
    }
}

/// A decoded file name: at most 255 bytes, none of `/ \ " %` or a character `is_refused_name_char` names.
fn check_filename(name: &str) -> Result<(), Refusal> {
    if name.len() > 255 {
        return cd_refuse("the file name is longer than 255 bytes");
    }
    if name.chars().any(|c| matches!(c, '/' | '\\' | '"' | '%') || is_refused_name_char(c)) {
        return cd_refuse("the file name holds a character that is not allowed");
    }
    Ok(())
}

fn decode_ext_value(v: &str) -> Result<String, Refusal> {
    let mut parts = v.splitn(3, '\'');
    let (charset, _lang, enc) = match (parts.next(), parts.next(), parts.next()) {
        (Some(c), Some(l), Some(e)) => (c, l, e),
        _ => return cd_refuse("filename* is not charset'language'value"),
    };
    if !charset.eq_ignore_ascii_case("utf-8") {
        return cd_refuse("filename* is not UTF-8");
    }
    let b = enc.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            match (b.get(i + 1).copied().and_then(hex), b.get(i + 2).copied().and_then(hex)) {
                (Some(h), Some(l)) => out.push(h * 16 + l),
                _ => return cd_refuse("filename* holds a malformed percent escape"),
            }
            i += 3;
        } else if is_attr_char(b[i]) {
            out.push(b[i]);
            i += 1;
        } else {
            return cd_refuse("filename* holds a character that must be percent-encoded");
        }
    }
    String::from_utf8(out).or_else(|_| cd_refuse("filename* is not valid UTF-8"))
}

/// A parsed `Content-Disposition`: the type, `filename`, and the decoded name of `filename*`.
struct Disposition {
    ty: String,
    plain: Option<String>,
    ext: Option<String>,
}

/// The decoded name of a `filename*` parameter, which the header as sent holds only percent-encoded.
pub(crate) fn encoded_filename(value: &str) -> Option<String> {
    parse_content_disposition(value).ok().and_then(|d| d.ext)
}

/// Parse a `Content-Disposition` and return the value the host builds from its parts.
pub(crate) fn rebuild_content_disposition(value: &str) -> Result<String, Refusal> {
    let Disposition { ty, plain, ext } = parse_content_disposition(value)?;
    // filename* wins over filename, as RFC 6266 has it.
    let name = ext.filter(|n| !n.is_empty()).or(plain.filter(|n| !n.is_empty()));
    let mut out = ty;
    if let Some(n) = name {
        let fallback: String = n.chars().map(|c| if c.is_ascii() { c } else { '_' }).collect();
        out.push_str(&format!("; filename=\"{fallback}\""));
        if !n.is_ascii() {
            out.push_str("; filename*=UTF-8''");
            for b in n.bytes() {
                if is_attr_char(b) {
                    out.push(b as char);
                } else {
                    out.push_str(&format!("%{b:02X}"));
                }
            }
        }
    }
    Ok(out)
}

fn parse_content_disposition(value: &str) -> Result<Disposition, Refusal> {
    let chars: Vec<char> = value.chars().collect();
    let mut i = 0;
    let skip_ws = |i: &mut usize| {
        while *i < chars.len() && (chars[*i] == ' ' || chars[*i] == '\t') {
            *i += 1;
        }
    };
    skip_ws(&mut i);
    let start = i;
    while i < chars.len() && chars[i].is_ascii() && is_tchar(chars[i] as u8) {
        i += 1;
    }
    let ty: String = chars[start..i].iter().collect::<String>().to_ascii_lowercase();
    if ty != "inline" && ty != "attachment" {
        return cd_refuse("the disposition type is not inline or attachment");
    }
    let mut plain: Option<String> = None;
    let mut ext: Option<String> = None;
    loop {
        skip_ws(&mut i);
        if i == chars.len() {
            break;
        }
        if chars[i] != ';' {
            return cd_refuse("malformed parameter list");
        }
        i += 1;
        skip_ws(&mut i);
        let ns = i;
        while i < chars.len() && chars[i].is_ascii() && is_tchar(chars[i] as u8) {
            i += 1;
        }
        let pname: String = chars[ns..i].iter().collect::<String>().to_ascii_lowercase();
        skip_ws(&mut i);
        if pname.is_empty() || i >= chars.len() || chars[i] != '=' {
            return cd_refuse("malformed parameter");
        }
        i += 1;
        skip_ws(&mut i);
        let mut quoted = false;
        let mut val = String::new();
        if i < chars.len() && chars[i] == '"' {
            quoted = true;
            i += 1;
            loop {
                match chars.get(i) {
                    None => return cd_refuse("an unterminated quoted string"),
                    Some('"') => {
                        i += 1;
                        break;
                    }
                    Some('\\') => match chars.get(i + 1) {
                        Some(c) => {
                            val.push(*c);
                            i += 2;
                        }
                        None => return cd_refuse("an unterminated quoted string"),
                    },
                    Some(c) => {
                        val.push(*c);
                        i += 1;
                    }
                }
            }
        } else {
            while i < chars.len() && chars[i] != ';' && chars[i] != ' ' && chars[i] != '\t' {
                val.push(chars[i]);
                i += 1;
            }
        }
        match pname.as_str() {
            "filename" => {
                if plain.is_some() {
                    return cd_refuse("filename is set twice");
                }
                if !quoted && (val.is_empty() || !val.bytes().all(is_tchar)) {
                    return cd_refuse("an unquoted file name is not a token");
                }
                check_filename(&val)?;
                plain = Some(val);
            }
            "filename*" => {
                if ext.is_some() || quoted {
                    return cd_refuse("filename* is set twice or quoted");
                }
                let decoded = decode_ext_value(&val)?;
                check_filename(&decoded)?;
                ext = Some(decoded);
            }
            _ => return cd_refuse("a parameter other than filename and filename* is not allowed"),
        }
    }
    Ok(Disposition { ty, plain, ext })
}

/// `Cache-Control` from a function: only `no-store` and `must-revalidate`.
pub(crate) fn check_cache_control(kind: VerbKind, value: &str) -> Result<(), Refusal> {
    if kind == VerbKind::Action {
        return refuse("Cache-Control is not set by an action; the server marks an action no-store");
    }
    let ok = !value.is_empty()
        && value.split(',').all(|d| {
            let d = d.trim_matches([' ', '\t']).to_ascii_lowercase();
            d == "no-store" || d == "must-revalidate"
        });
    if !ok {
        return refuse("Cache-Control may hold only the directives no-store and must-revalidate");
    }
    Ok(())
}

/// `Content-Language`: a list of language tags.
pub(crate) fn check_content_language(value: &str) -> Result<(), Refusal> {
    // RFC 5646: a language subtag, or the private-use (`x-`) and grandfathered (`i-`) prefixes.
    let tag_ok = |t: &str| {
        let mut subs = t.split('-');
        let first = subs.next().unwrap_or("");
        let alpha = first.bytes().all(|b| b.is_ascii_alphabetic());
        let singleton = first.eq_ignore_ascii_case("x") || first.eq_ignore_ascii_case("i");
        let rest: Vec<&str> = subs.collect();
        let first_ok = ((2..=8).contains(&first.len()) && alpha) || (singleton && !rest.is_empty());
        first_ok && rest.iter().all(|s| (1..=8).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric()))
    };
    if value.is_empty() || !value.split(',').all(|t| tag_ok(t.trim_matches([' ', '\t']))) {
        return refuse("Content-Language is not a list of language tags");
    }
    Ok(())
}

const MAX_LOCATION_BYTES: usize = 2048;

fn is_uri_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/?#".contains(&b)
}

/// RFC 3986 characters only, every `%` followed by two hex digits, none of the slash escapes a
/// lenient client would read as a separator, at most one `#`, and `[` `]` only inside `host`
/// (the IP-literal span of the absolute form).
fn check_uri_text(v: &str, host: std::ops::Range<usize>) -> Result<(), Refusal> {
    let b = v.as_bytes();
    let mut i = 0;
    let mut hashes = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let (h, l) = (b.get(i + 1).copied().and_then(hex), b.get(i + 2).copied().and_then(hex));
            match (h, l) {
                (Some(h), Some(l)) if !matches!(h * 16 + l, 0x2f | 0x5c) => i += 3,
                (Some(_), Some(_)) => return refuse("Location holds %2F or %5C"),
                _ => return refuse("Location holds a malformed percent escape"),
            }
            continue;
        }
        if b[i] == b'#' {
            hashes += 1;
            if hashes > 1 {
                return refuse("Location holds more than one fragment mark");
            }
        }
        if !(is_uri_char(b[i]) || (matches!(b[i], b'[' | b']') && host.contains(&i))) {
            return refuse(
                "Location holds a character that is not allowed (backslash, space, control, bracket or non-ASCII)",
            );
        }
        i += 1;
    }
    Ok(())
}

/// What a `Location` is checked against: nothing (a relative reference is refused), or the target of the
/// request it resolves against (feature `verb-relative-location`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LocationBase<'a> {
    /// No request to resolve against, so form 3 is refused.
    None,
    /// The path and query of the URL a relative reference resolves against.
    Target(&'a str),
}

/// The `Location` grammar, forms 1 and 2. The grant decides whether form 2 is open; whether a status
/// needs a grant at all is `check_status`. Returns the `url` crate's serialization, which is what is
/// sent, so a `..` segment or an escape cannot reach a client that resolves it differently.
pub(crate) fn check_location(value: &str, grant: RedirectGrant, listed_origins: &[&str]) -> Result<String, Refusal> {
    check_location_with(value, grant, listed_origins, LocationBase::None)
}

/// [`check_location`] with a relative reference (form 3) resolved against `request_target`, the path and
/// query of the request URL.
pub(crate) fn check_location_at(
    value: &str,
    grant: RedirectGrant,
    listed_origins: &[&str],
    request_target: &str,
) -> Result<String, Refusal> {
    check_location_with(value, grant, listed_origins, LocationBase::Target(request_target))
}

/// Form 3: the reference resolved with the WHATWG parser against the fixed origin plus the request's
/// path and query; the result must stay on the origin and not read as a network-path reference.
fn resolve_relative(value: &str, target: &str) -> Result<String, Refusal> {
    let first = &value[..value.find(['/', '?', '#']).unwrap_or(value.len())];
    if first.contains(':') {
        return refuse(
            "Location is a relative reference whose first segment holds ':', which a URL parser reads as a scheme; \
             begin such a reference with ./ (for example ./name:verb)",
        );
    }
    let unresolvable = || Refusal { detail: "Location cannot be resolved against the request".into() };
    if !target.starts_with('/') {
        return Err(unresolvable());
    }
    let base = url::Url::parse(&format!("{PLACEHOLDER_ORIGIN}{target}")).map_err(|_| unresolvable())?;
    match base.join(value) {
        Ok(u) if u.origin() == base.origin() => {
            let out = path_query_fragment(&u);
            if out.starts_with("//") {
                return refuse("Location resolves to a network-path reference (its dot segments leave a leading //)");
            }
            Ok(out)
        }
        _ => refuse("Location does not resolve to the server's origin"),
    }
}

fn path_query_fragment(u: &url::Url) -> String {
    let mut out = u.path().to_string();
    if let Some(q) = u.query() {
        out.push('?');
        out.push_str(q);
    }
    if let Some(f) = u.fragment() {
        out.push('#');
        out.push_str(f);
    }
    out
}

pub(crate) fn check_location_with(
    value: &str,
    grant: RedirectGrant,
    listed_origins: &[&str],
    base_for: LocationBase<'_>,
) -> Result<String, Refusal> {
    if value.is_empty() || value.len() > MAX_LOCATION_BYTES {
        return refuse(format!("Location is empty or longer than {MAX_LOCATION_BYTES} bytes"));
    }
    let absolute = value.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://"));
    // The authority span: an empty one or one with `@` is refused before any parser can read it
    // leniently (RFC 3986 userinfo, RFC 9110 empty host).
    let authority = if absolute {
        let end = value[8..].find(['/', '?', '#']).map_or(value.len(), |n| n + 8);
        8..end
    } else {
        0..0
    };
    if absolute && (authority.is_empty() || value[authority.clone()].contains('@')) {
        return refuse("Location has an empty authority or userinfo");
    }
    check_uri_text(value, authority)?;
    // The placeholder origin makes the url crate's check the same one a browser applies (ADR-0161 D11).
    let base =
        url::Url::parse(PLACEHOLDER_ORIGIN).map_err(|_| Refusal { detail: "Location cannot be resolved".into() })?;
    if value.starts_with('/') {
        if value.as_bytes().get(1) == Some(&b'/') {
            return refuse("Location is a network-path reference (second character is /)");
        }
        return match base.join(value) {
            Ok(u) if u.origin() == base.origin() => {
                let out = path_query_fragment(&u);
                // A dot segment can leave a leading `//`, which a client reads as another host.
                if out.starts_with("//") {
                    return refuse(
                        "Location resolves to a network-path reference (its dot segments leave a leading //)",
                    );
                }
                serialized_within_limit(out, MAX_LOCATION_BYTES)
            }
            _ => refuse("Location does not resolve to the server's origin"),
        };
    }
    if !absolute {
        return match base_for {
            LocationBase::Target(target) => resolve_relative(value, target),
            _ => refuse("Location is neither a path nor an https URL"),
        };
    }
    if grant != RedirectGrant::ListedOrigins {
        return refuse("an absolute Location needs the listed-origins grant");
    }
    let u = url::Url::parse(value).map_err(|_| Refusal { detail: "Location is not a valid URL".into() })?;
    if u.scheme() != "https" || u.host_str().is_none() || !u.username().is_empty() || u.password().is_some() {
        return refuse("Location must be an https URL with a host and no userinfo");
    }
    let origin = u.origin().ascii_serialization();
    if !listed_origins.iter().any(|o| *o == origin) {
        return refuse("Location names an origin the operator has not listed");
    }
    serialized_within_limit(u.to_string(), MAX_LOCATION_BYTES)
}

fn serialized_within_limit(out: String, cap: usize) -> Result<String, Refusal> {
    if out.len() > cap {
        return refuse(format!("Location is longer than {cap} bytes once serialized"));
    }
    Ok(out)
}

/// The media types the server owns: a verb's response never carries one, declared or not.
pub(super) const SERVER_TYPES: [&str; 3] = ["application/problem+json", "application/problem+xml", "text/event-stream"];

/// Parameters after the media type: `name=token` or `name="quoted"`, `;`-separated, none empty.
fn check_media_params(params: &str) -> bool {
    let mut rest = params;
    loop {
        rest = rest.trim_start_matches([' ', '\t']);
        let Some((name, after)) = rest.split_once('=') else { return false };
        if name.is_empty() || !name.bytes().all(is_tchar) {
            return false;
        }
        let tail = if let Some(q) = after.strip_prefix('"') {
            let mut chars = q.char_indices();
            let mut end = None;
            while let Some((i, c)) = chars.next() {
                match c {
                    '\\' => {
                        if chars.next().is_none() {
                            return false;
                        }
                    }
                    '"' => {
                        end = Some(i + 1);
                        break;
                    }
                    _ => {}
                }
            }
            match end {
                Some(n) => &q[n..],
                None => return false,
            }
        } else {
            let n = after.find([';', ' ', '\t']).unwrap_or(after.len());
            if n == 0 || !after[..n].bytes().all(is_tchar) {
                return false;
            }
            &after[n..]
        };
        let tail = tail.trim_start_matches([' ', '\t']);
        match tail.strip_prefix(';') {
            None => return tail.is_empty(),
            Some(r) => rest = r,
        }
    }
}

/// A content type the verb sets: one of the declared types, exactly one media type, parameters
/// included, in visible ASCII with no leading or trailing whitespace.
pub(crate) fn check_content_type(value: &str, declared: &[&str]) -> Result<(), Refusal> {
    let one = "the content type is not exactly one media type";
    if !value.bytes().all(|b| b == b'\t' || (0x20..=0x7e).contains(&b))
        || value.starts_with([' ', '\t'])
        || value.ends_with([' ', '\t'])
        || !is_single_media_type(value)
    {
        return refuse(one);
    }
    if let Some((_, params)) = value.split_once(';') {
        if !check_media_params(params) {
            return refuse(one);
        }
    }
    let base = media_base(value);
    if SERVER_TYPES.contains(&base.as_str()) {
        return refuse("the content type is one the server owns");
    }
    if !declared.iter().any(|d| media_base(d) == base) {
        return refuse("the content type is not one the verb declares");
    }
    Ok(())
}

/// The one setter entry: every check on one header field, in order, returning the exact value to
/// store. A `Content-Disposition` comes back as the host's own build, never the verb's text.
pub(crate) fn validate_header(rules: &ResponseRules<'_>, name: &str, value: &str) -> Result<String, Refusal> {
    validate_header_with(rules, name, value, LocationBase::None)
}

/// [`validate_header`] with the base a `Location` is checked against.
pub(crate) fn validate_header_with(
    rules: &ResponseRules<'_>,
    name: &str,
    value: &str,
    base_for: LocationBase<'_>,
) -> Result<String, Refusal> {
    if name.len().saturating_add(value.len()) > MAX_HEADER_BYTES {
        return refuse(format!("response header field {} alone exceeds {MAX_HEADER_BYTES} bytes", printable(name)));
    }
    check_header_field(name, value)?;
    match name.to_ascii_lowercase().as_str() {
        "content-disposition" => rebuild_content_disposition(value),
        "cache-control" => check_cache_control(rules.kind, value).map(|()| value.trim_matches([' ', '\t']).to_string()),
        "content-language" => check_content_language(value).map(|()| value.to_string()),
        "location" => check_location_with(value, rules.grant, rules.listed_origins, base_for),
        _ => refuse(format!("response header field {} is not one a verb may set", printable(name))),
    }
}

/// Every check on the assembled response, including the cross-field rules. Returns the header
/// fields to emit: the stored values, which the 8192-byte total counts.
pub(crate) fn check_response(
    rules: &ResponseRules<'_>,
    resp: &AssembledResponse<'_>,
) -> Result<Vec<(String, String)>, Refusal> {
    check_response_with(rules, resp, LocationBase::None)
}

/// [`check_response`] with the base a `Location` is checked against.
pub(crate) fn check_response_with(
    rules: &ResponseRules<'_>,
    resp: &AssembledResponse<'_>,
    base_for: LocationBase<'_>,
) -> Result<Vec<(String, String)>, Refusal> {
    let s = resp.status;
    check_status(rules.kind, rules.accessor, rules.grant, s)?;
    // Duplicates and the raw total first, so no field is parsed beyond the draft's limit; the stored
    // total follows, because the host's rebuild can be longer or shorter than the verb's text.
    check_header_set(resp.headers)?;
    let mut stored = Vec::with_capacity(resp.headers.len());
    let mut location = false;
    for (n, v) in resp.headers {
        let out = validate_header_with(rules, n, v, base_for)?;
        if n.eq_ignore_ascii_case("location") {
            if ![201, 302, 303].contains(&s) {
                return refuse(format!("Location comes only with 201, 302 or 303, not {s}"));
            }
            location = true;
        }
        stored.push((n.clone(), out));
    }
    check_header_set(&stored)?;
    if matches!(s, 302 | 303) && !location {
        return refuse(format!("status {s} needs a Location"));
    }
    if s == 204 && resp.body_len > 0 {
        return refuse("status 204 has an empty body");
    }
    if let Some(ct) = resp.content_type {
        check_content_type(ct, rules.declared_types)?;
    }
    Ok(stored)
}
