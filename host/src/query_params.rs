//! Query parameters on a verb call and on an object path: the decoding of the raw query, the two refusal
//! classes the core draft names, and the admission of declared names. Pure, so both executor backends and
//! every call path share one answer.

use crate::http_verb::HttpDecl;
use crate::wasm_exec::VerbKind;

/// Query names the server answers before it chooses an accessor, so a request that carries one never reaches
/// an accessor verb; an accessor cannot declare them (the listing names are not here and are allowed).
pub(crate) const PRE_DISPATCH_NAMES: [&str; 5] = ["meta", "raw", "scope", "after", "ephemeral"];

/// The most characters of a parameter name a refusal repeats, so a megabyte name cannot echo back.
pub(crate) const NAME_ECHO_CHARS: usize = 64;

/// One decoded query parameter, in request order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QueryParam {
    /// Decoded lossily: a name that is not UTF-8 carries U+FFFD and never equals a declared name.
    pub(crate) name: String,
    pub(crate) value: Vec<u8>,
}

/// Asks an object `DELETE` to remove no verb with the object (ADR-0219).
const CASCADE_PARAM: &str = "_cascade";

/// A raw query, decoded once; repeats keep request order.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct ParsedQuery {
    params: Vec<QueryParam>,
}

// A value may be a credential (a refused `access_token`), so none is printed.
impl std::fmt::Debug for ParsedQuery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ParsedQuery({} params)", self.params.len())
    }
}

/// Why a call's query is refused: a `400 invalid-input` whose problem names `parameter` as its source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QueryRefusal {
    pub(crate) parameter: String,
    pub(crate) detail: String,
}

impl QueryRefusal {
    /// The name escaped in `parameter` too, the form a refused deploy sends.
    pub(crate) fn escaped(self) -> Self {
        Self { parameter: shown(&self.parameter), ..self }
    }
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// `+` is a space, then percent-decoding; a `%` not followed by two hex digits stands for itself.
fn decode(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        match s[i] {
            b'+' => out.push(b' '),
            b'%' => match (s.get(i + 1).copied().and_then(hex), s.get(i + 2).copied().and_then(hex)) {
                (Some(h), Some(l)) => {
                    out.push(h << 4 | l);
                    i += 2;
                }
                _ => out.push(b'%'),
            },
            b => out.push(b),
        }
        i += 1;
    }
    out
}

impl ParsedQuery {
    /// Split at each `&` and then at the first `=`; an empty segment is skipped and a bare name has an
    /// empty value. The query is bounded by the request-head limit, so this is linear and bounded.
    pub(crate) fn parse(raw: &str) -> Self {
        let params = raw
            .split('&')
            .filter(|seg| !seg.is_empty())
            .map(|seg| {
                let (n, v) = seg.split_once('=').unwrap_or((seg, ""));
                QueryParam {
                    name: String::from_utf8_lossy(&decode(n.as_bytes())).into_owned(),
                    value: decode(v.as_bytes()),
                }
            })
            .collect();
        Self { params }
    }

    /// Take `_cascade` out of an object `DELETE`'s query, so nothing after sees it: `true` when it asks that no
    /// verb be removed. Any value but `refuse` is refused.
    pub(crate) fn take_refuse_cascade(&mut self) -> Result<bool, QueryRefusal> {
        let mut refuse = false;
        for p in self.params.iter().filter(|p| p.name == CASCADE_PARAM) {
            if p.value != b"refuse" {
                return Err(refusal(
                    &p.name,
                    format!("query parameter '{CASCADE_PARAM}' takes only the value 'refuse'"),
                ));
            }
            refuse = true;
        }
        self.params.retain(|p| p.name != CASCADE_PARAM);
        Ok(refuse)
    }

    #[cfg(test)]
    pub(crate) fn params(&self) -> &[QueryParam] {
        &self.params
    }

    /// Nothing for an admission to look at: a function's `input` is read elsewhere, but on an action even
    /// `input` alone is refused, so only an empty query is trivial there.
    pub(crate) fn is_trivial_for(&self, kind: VerbKind) -> bool {
        match kind {
            VerbKind::Function => self.params.iter().all(|p| p.name == "input"),
            VerbKind::Action => self.params.is_empty(),
        }
    }
}

/// A name as a refusal shows it: escaped, so a control character cannot forge a log line, and cut.
fn shown(name: &str) -> String {
    name.chars().flat_map(char::escape_default).take(NAME_ECHO_CHARS).collect()
}

fn refusal(name: &str, detail: String) -> QueryRefusal {
    QueryRefusal { parameter: name.chars().take(NAME_ECHO_CHARS).collect(), detail }
}

fn request_only(name: &str) -> Option<QueryRefusal> {
    if name == "access_token" {
        return Some(refusal(
            name,
            "query parameter 'access_token' is refused: send a credential in the Authorization header, never in the URL".into(),
        ));
    }
    name.starts_with('_').then(|| {
        refusal(
            name,
            format!(
                "query parameter '{}' is refused: names that start with '_' are reserved for the protocol, and this request takes none",
                shown(name)
            ),
        )
    })
}

/// The first parameter, in request order, that no verb may take: `access_token` or a `_` name. It needs
/// no resolution, so a caller learns nothing of a verb from it.
pub(crate) fn request_only_refusal(q: &ParsedQuery) -> Option<QueryRefusal> {
    q.params.iter().find_map(|p| request_only(&p.name))
}

/// The refusal for a request the server answers itself: an `access_token` or `_` name first, else the
/// first name not in `allowed`. `takes` says what the request does take.
pub(crate) fn builtin_refusal(allowed: &[&str], takes: &'static str, q: &ParsedQuery) -> Option<QueryRefusal> {
    request_only_refusal(q).or_else(|| {
        q.params
            .iter()
            .find(|p| !allowed.contains(&p.name.as_str()))
            .map(|p| refusal(&p.name, format!("query parameter '{}' is not accepted: {takes}", shown(&p.name))))
    })
}

/// The refusal of any parameter on a verb property: none of them defines one.
pub(crate) fn property_refusal(q: &ParsedQuery) -> Option<QueryRefusal> {
    let mut r = builtin_refusal(&[], "a verb property takes no parameters", q)?;
    if r.parameter == CASCADE_PARAM {
        r.detail = format!(
            "query parameter '{CASCADE_PARAM}' is refused: only the DELETE of an object takes it, and this request addresses a verb property"
        );
    }
    Some(r)
}

/// Admit `q` for a verb of `kind` with declaration `decl` (`None` for a verb that is not an HTTP verb).
/// Returns the declared pairs in request order, repeats kept; `input` on a function is read elsewhere and
/// an undeclared name is dropped only under `*`.
pub(crate) fn admit(
    kind: VerbKind,
    decl: Option<&HttpDecl>,
    q: &ParsedQuery,
) -> Result<Vec<(String, String)>, QueryRefusal> {
    let mut out = Vec::new();
    for p in &q.params {
        if let Some(r) = request_only(&p.name) {
            return Err(r);
        }
        if p.name == "input" {
            if kind == VerbKind::Action {
                return Err(refusal(
                    &p.name,
                    "query parameter 'input' is refused on an action: an action's input is its request content".into(),
                ));
            }
            continue;
        }
        let Some(d) = decl else {
            return Err(refusal(
                &p.name,
                format!("query parameter '{}' is not accepted: this verb declares no query parameters", shown(&p.name)),
            ));
        };
        if d.request_query.contains(&p.name) {
            let Ok(v) = String::from_utf8(p.value.clone()) else {
                return Err(refusal(
                    &p.name,
                    format!("query parameter '{}' has a value that is not UTF-8", shown(&p.name)),
                ));
            };
            out.push((p.name.clone(), v));
        } else if !d.request_query_any {
            return Err(refusal(
                &p.name,
                format!("query parameter '{}' is not declared in this verb's request_query", shown(&p.name)),
            ));
        }
    }
    Ok(out)
}
