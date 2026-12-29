//! The guest contracts of the script languages (registries "REST:ACT guest contract for text/javascript" and
//! "... text/x-python"): entry points, input, return mapping, coroutines, queued JavaScript jobs and errors.
//!
//! A language's checks run only where `service.acceptedSourceLanguages` lists it. The `handle` cells also need
//! `verb-http-handler`, and the cells that obtain a refusal from `compose` need `composition`. Bindings are
//! covered by the checks of the features they belong to, and `request`/`response` in a plain verb by
//! `OPT/HTTPV-SCRIPT-NO-HTTP-TRAPS`.

use super::*;
use serde_json::{json, Value};

const JS: &str = "text/javascript";
const PY: &str = "text/x-python";
const HTTP_TOKEN: &str = "verb-http-handler";

/// The message prefix of a refusal, as each language writes the U+0001 delimiters in source.
const TAG: &str = r"\u0001restact-host-error\u0001";

// ---- helpers ----------------------------------------------------------------------------------------------

/// Deploys `src` as a public action on `route`; a rerun against the same host replaces it. A Python server runs a
/// subset of its own and MUST refuse what it detects as outside it, so that refusal leaves the check unavailable.
fn deploy(c: &Client, lang: &str, route: &str, src: &str, extra: &str) -> Result<(), String> {
    let r = upload(c, lang, route, src, extra)?;
    if lang == PY && r.status == 422 && problem_code(&r) == "invalid-source" {
        return Err(format!("{UNAVAILABLE}the server's Python subset refuses this script: {}", truncate(&r.body)));
    }
    deploy_replaced(&r).map_err(|e| format!("deploying {route}: {e}"))
}

/// A script in the contract's own form, which no subset leaves out.
fn deploy_required(c: &Client, lang: &str, route: &str, src: &str) -> Result<(), String> {
    let r = upload(c, lang, route, src, "")?;
    deploy_replaced(&r).map_err(|e| format!("deploying {route}: {e}"))
}

fn upload(c: &Client, lang: &str, route: &str, src: &str, extra: &str) -> Result<Resp, String> {
    let q = format!("/act/modules?verb={route}&kind=action&exec=public&lang={lang}&wall_ms=30000{extra}");
    c.send("POST", &q, &[("content-type", lang)], Some(src.as_bytes()))
}

fn invoke(c: &Client, route: &str, input: &str) -> Result<Resp, String> {
    send(c, route, Some(input.as_bytes()))
}

fn send(c: &Client, route: &str, input: Option<&[u8]>) -> Result<Resp, String> {
    let h: &[(&str, &str)] = if input.is_some() { &[("content-type", "text/plain")] } else { &[] };
    c.send("POST", &format!("/act/{route}"), h, input)
}

/// Sends input that is not UTF-8. A server may refuse ill-formed content declared as text, so it is declared as bytes.
fn send_bytes(c: &Client, route: &str, input: &[u8]) -> Result<Resp, String> {
    c.send("POST", &format!("/act/{route}"), &[("content-type", "application/octet-stream")], Some(input))
}

/// A `200` whose content is exactly `want`.
fn answers(r: &Resp, want: &[u8], what: &str) -> Result<(), String> {
    status(r, 200).map_err(|e| format!("{what}: {e}"))?;
    if r.body_bytes == want {
        Ok(())
    } else {
        Err(format!(
            "{what}: wanted {}, got {}",
            truncate(&want.escape_ascii().to_string()),
            truncate(&r.body_bytes.escape_ascii().to_string())
        ))
    }
}

/// A success with no content; a server may answer `204`.
fn empty(r: &Resp, what: &str) -> Result<(), String> {
    if matches!(r.status, 200 | 204) && r.body_bytes.is_empty() {
        Ok(())
    } else {
        Err(format!("{what}: wanted a success with no content, got {} {}", r.status, truncate(&r.body)))
    }
}

/// Each `(input, output)` of one deployed verb.
fn table(c: &Client, route: &str, rows: &[(&str, &[u8])]) -> Result<(), String> {
    for (input, want) in rows {
        let r = invoke(c, route, input)?;
        if want.is_empty() {
            empty(&r, input)?;
        } else {
            answers(&r, want, input)?;
        }
    }
    Ok(())
}

/// The content is the JSON value `want`, however it is spaced or ordered.
fn json_answers(r: &Resp, want: &Value, what: &str) -> Result<(), String> {
    status(r, 200).map_err(|e| format!("{what}: {e}"))?;
    if serde_json::from_slice::<Value>(&r.body_bytes).ok().as_ref() == Some(want) {
        Ok(())
    } else {
        Err(format!("{what}: wanted the JSON value {want}, got {}", truncate(&r.body)))
    }
}

/// The significant digits and power of ten of a JSON number, read from its text so that no precision is lost.
fn decimal(text: &str) -> Option<(bool, String, i64)> {
    let text = text.trim();
    if !serde_json::from_str::<Value>(text).is_ok_and(|v| v.is_number()) {
        return None;
    }
    let (negative, text) = text.strip_prefix('-').map_or((false, text), |t| (true, t));
    let (mantissa, exponent) = text.split_once(['e', 'E']).unwrap_or((text, "0"));
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fraction}");
    let kept = digits.trim_end_matches('0');
    let power = exponent.parse::<i64>().ok()?.checked_sub(i64::try_from(fraction.len()).ok()?)?;
    let power = power.checked_add(i64::try_from(digits.len() - kept.len()).ok()?)?;
    Some((negative, kept.trim_start_matches('0').to_string(), power))
}

/// `true` when both texts are JSON numbers of the same value.
fn same_number(a: &str, b: &str) -> bool {
    decimal(a).is_some_and(|x| decimal(b) == Some(x))
}

fn script_error(r: &Resp, what: &str) -> Result<(), String> {
    vnd_problem(r, 422, "script-error").map_err(|e| format!("{what}: {e}"))
}

/// `invalid-input` under any status the code has, with `names` somewhere in the answer.
fn rewritten(r: &Resp, names: &str, what: &str) -> Result<(), String> {
    if !matches!(r.status, 400 | 415 | 422) || problem_code(r) != "invalid-input" {
        return Err(format!("{what}: wanted restact_code 'invalid-input', got {} {}", r.status, truncate(&r.body)));
    }
    contains(&r.body, names).map_err(|e| format!("{what}: {e}"))
}

/// The verb's own code, under whatever status the server gives it, with the message kept.
fn own_code(r: &Resp, code: &str, msg: &str) -> Result<(), String> {
    if r.status < 400 || problem_code(r) != code {
        return Err(format!("wanted restact_code '{code}', got {} {}", r.status, truncate(&r.body)));
    }
    contains(&r.body, msg).map_err(|e| format!("code {code}: {e}"))
}

/// Codes only the server attests, each of which a script's tag gets answered as `invalid-input`, with the feature
/// token, if any, that makes the code one a server knows. `verb-not-deployed` is `OPT/VND-08`'s.
const SERVER_CODES: &[(&str, Option<&str>)] = &[
    ("quota", None),
    ("cpu-budget", None),
    ("trap", None),
    ("request-in-flight", None),
    ("invalid-verb-response", Some(HTTP_TOKEN)),
    ("call-limit", Some("composition-limits")),
];

/// The `SERVER_CODES` that apply to a server with these features.
fn server_codes_for(features: &std::collections::HashSet<String>) -> Vec<&'static str> {
    SERVER_CODES.iter().filter(|(_, tok)| tok.is_none_or(|t| features.contains(t))).map(|(code, _)| *code).collect()
}

fn server_codes(c: &Client, route: &str, codes: &[&str]) -> Result<(), String> {
    // Every code is tried, so one that passes through does not hide the next.
    let mut bad = Vec::new();
    for &code in codes {
        let r = invoke(c, route, code)?;
        if let Err(e) = rewritten(&r, code, code) {
            bad.push(e);
        } else if !r.header_values("retry-after").is_empty() {
            bad.push(format!("{code}: the rewritten answer carries Retry-After"));
        }
    }
    if bad.is_empty() {
        Ok(())
    } else {
        Err(bad.join("; "))
    }
}

/// A message with no U+0001 after the code is no tag, so it is an uncaught throw; the same text with one is.
fn unclosed_tag(c: &Client, route: &str) -> Result<(), String> {
    script_error(&invoke(c, route, "conflict")?, "a tag with no U+0001 after the code")?;
    vnd_problem(&invoke(c, route, "conflict\u{1}")?, 409, "conflict")
        .map_err(|e| format!("a tag with an empty message: {e}"))
}

/// Codes that are not a lower-kebab-case token of at most 64 bytes, and the longest one that is.
fn malformed_codes(c: &Client, route: &str) -> Result<(), String> {
    let long = "a".repeat(65);
    for code in ["Not_Kebab", "has space", long.as_str()] {
        let r = invoke(c, route, code)?;
        rewritten(&r, "KEPT-MESSAGE", code)?;
    }
    let longest = "a".repeat(64);
    own_code(&invoke(c, route, &longest)?, &longest, "KEPT-MESSAGE")
}

/// An `http=true` deploy whose `handle` may set `text/csv` besides `text/plain`.
fn deploy_http(c: &Client, lang: &str, route: &str, src: &str) -> Result<(), String> {
    deploy(c, lang, route, src, "&http=true&produces=text/plain&http_produces=text/csv")
}

/// Status, `Content-Language`, content type (unchecked when empty) and content of a `handle` answer.
fn handled(c: &Client, route: &str, case: &str, st: u16, lang: &str, ctype: &str, body: &[u8]) -> Result<(), String> {
    let r = invoke(c, route, case)?;
    status(&r, st).map_err(|e| format!("{case}: {e}"))?;
    let got_lang = r.header_values("content-language").join(",");
    if got_lang != lang {
        return Err(format!("{case}: Content-Language is {got_lang:?}, wanted {lang:?}"));
    }
    if !ctype.is_empty() {
        let got = r.ctype.clone().unwrap_or_default().to_ascii_lowercase();
        if !got.starts_with(ctype) {
            return Err(format!("{case}: the content type is {got:?}, wanted {ctype}"));
        }
    }
    if r.body_bytes != body {
        return Err(format!("{case}: the content is {:?}", truncate(&r.body)));
    }
    Ok(())
}

fn refused_returns(c: &Client, route: &str, cases: &[&str]) -> Result<(), String> {
    for case in cases {
        httpv_refused(&invoke(c, route, case)?, case)?;
    }
    Ok(())
}

/// `true` when `id` can run: its language is accepted, and `token`, when given, is advertised.
fn ready(r: &mut Runner, id: &'static str, lang: bool, token: Option<&'static str>) -> bool {
    if !lang {
        r.skip(id, "the language is not in acceptedSourceLanguages");
        return false;
    }
    token.is_none_or(|t| gate(r, id, t))
}

pub fn checks(r: &mut Runner, disc: &Resp) {
    let accepted: Vec<String> = serde_json::from_str::<Value>(&disc.body)
        .ok()
        .and_then(|v| serde_json::from_value(v["service"]["acceptedSourceLanguages"].clone()).ok())
        .unwrap_or_default();
    let has = |lang: &str| accepted.iter().any(|a| a == lang);
    javascript(r, has(JS));
    python(r, has(PY));
    // Literal ids at the `r.run` sites: the check table test finds them there.
    if abort_ready(r, "OPT/DATAPROP-ABORT-JS", has(JS)) {
        r.run("OPT/DATAPROP-ABORT-JS", Level::Optional("data-properties"), |c| {
            final_caught(c, JS, "gcjs-abort", JS_ABORT)
        });
    }
    if abort_ready(r, "OPT/DATAPROP-ABORT-PY", has(PY)) {
        r.run("OPT/DATAPROP-ABORT-PY", Level::Optional("data-properties"), |c| {
            final_caught(c, PY, "gcpy-abort", PY_ABORT)
        });
    }
}

fn abort_ready(r: &mut Runner, id: &'static str, has_lang: bool) -> bool {
    ready(r, id, has_lang, Some("data-properties")) && gate(r, id, "object-data-access")
}

const JS_ABORT: &str = r#"function invoke(i){
  if (i === "read") return obj.get("other") === "x" ? "stored" : "absent";
  if (i === "seed") { if (obj.get("once") !== "v") obj.set("once", "v"); return "seeded"; }
  obj.set("other", "x");
  try { obj.set("once", "w"); } catch (e) {}
  return "caught";
}"#;

const PY_ABORT: &str = r#"def invoke(i):
    if i == "read":
        return "stored" if obj.get("other") == "x" else "absent"
    if i == "seed":
        if obj.get("once") != "v":
            obj.set("once", "v")
        return "seeded"
    obj.set("other", "x")
    try:
        obj.set("once", "w")
    except Exception:
        pass
    return "caught"
"#;

/// A refused `final` write aborts the invocation even when the script catches it (the objects draft,
/// "Declared Data Properties").
fn final_caught(c: &Client, lang: &str, name: &str, src: &str) -> Result<(), String> {
    let decl = format!("{name}/%7Bid%7D:go");
    let route = format!("{name}/1:go");
    deploy(c, lang, &decl, src, "")?;
    props_exposed(c, &decl, &["PUT"])?;
    dp_props(c, &decl, r#"[{"name":"once","final":true}]"#)?;
    answers(&invoke(c, &route, "seed")?, b"seeded", "seeding the final property")?;
    vnd_problem(&invoke(c, &route, "catch")?, 409, "property-final")
        .map_err(|e| format!("a caught refusal of a final write: {e}"))?;
    answers(&invoke(c, &route, "read")?, b"absent", "the refused invocation's other write")
}

// ---- JavaScript -------------------------------------------------------------------------------------------

/// The call ends with the `conflict` tag whose message is `msg`, so the answer says which error ended it.
fn fails_with(c: &Client, route: &str, case: &str, msg: &str) -> Result<(), String> {
    let r = invoke(c, route, case)?;
    vnd_problem(&r, 409, "conflict").and_then(|()| contains(&r.body, msg)).map_err(|e| format!("{case}: {e}"))
}

/// Throws the tag a refusal carries, with the input as its code.
fn js_tagged() -> String {
    format!(r#"function invoke(i){{ throw new Error("{TAG}" + i + "\u0001KEPT-MESSAGE"); }}"#)
}

const JS_HANDLE: &str = r#"
var cases = {
  all: function(){ return {status: 201, headers: {"Content-Language": "fr"}, body: "made"}; },
  json: function(){ return {body: {a: [1, null]}}; },
  bytes: function(){ return {body: new Uint8Array([0, 255, 1])}; },
  nobody: function(){ return {status: 202, body: null}; },
  after: function(){ response.setStatus(202); response.setHeader("Content-Language", "en"); response.setContentType("text/plain");
    return {status: 201, headers: {"Content-Language": "fr", "cONTENT-tYPE": "text/csv"}, body: "a,b"}; },
  lower: function(){ return {headers: {"content-type": "text/csv"}, body: "a,b"}; },
  absent: function(){ response.setStatus(202); response.setHeader("Content-Language", "en"); return {body: "x"}; },
  undef: function(){ response.setStatus(202); response.setHeader("Content-Language", "en");
    return {status: undefined, headers: undefined, body: "x"}; },
  nothing: function(){ response.setStatus(202); },
  inherited: function(){ return Object.create({status: 201, extra: 1, body: "from the prototype"}); },
  string: function(){ return "x"; },
  number: function(){ return 1; },
  boolean: function(){ return true; },
  "null": function(){ return null; },
  array: function(){ return [200]; },
  extra: function(){ return {status: 200, extra: 1}; },
  hidden: function(){ return Object.defineProperty({status: 200}, "extra", {value: 1}); },
  "status-string": function(){ return {status: "201"}; },
  "status-fraction": function(){ return {status: 200.5}; },
  "status-null": function(){ return {status: null}; },
  "headers-null": function(){ return {headers: null}; },
  "header-number": function(){ return {headers: {"Content-Language": 1}}; },
  symbol: function(){ var o = {status: 200}; o[Symbol("extra")] = 1; return o; }
};
function handle(i){ return cases[i](); }
"#;

/// A refusal from `compose` of an undeclared target, left uncaught, or caught and then handled as the input says.
const JS_REFUSAL: &str = r#"function invoke(i){
  if (i === "uncaught") return compose("gcjs-undeclared:go", "");
  try { compose("gcjs-undeclared:go", ""); }
  catch (e) {
    if (i === "rethrow") throw e;
    if (i === "describe") return [e instanceof Error, e.code === undefined, e.message.split("\u0001").slice(0, 3)];
    if (i === "replace") throw new Error("replaced");
    return "caught";
  }
  return "not refused";
}"#;

fn javascript(r: &mut Runner, has_js: bool) {
    use Level::Optional;
    let opt = Optional("source-languages");

    if ready(r, "OPT/JSG-INVOKE", has_js, None) {
        r.run("OPT/JSG-INVOKE", opt, |c| {
            // A property of the global object, however it was made; one argument, a string.
            let src = r#"Function("return this")().invoke = function(){ return arguments.length + " " + typeof arguments[0] + " " + arguments[0]; };"#;
            deploy(c, JS, "gcjs-invoke:go", src, "")?;
            answers(&invoke(c, "gcjs-invoke:go", "{\"a\":1}")?, b"1 string {\"a\":1}", "a JSON input")
        });
    }
    if ready(r, "OPT/JSG-INPUT-EMPTY", has_js, None) {
        r.run("OPT/JSG-INPUT-EMPTY", opt, |c| {
            deploy(c, JS, "gcjs-empty:go", r#"function invoke(i){ return typeof i + ":" + i.length; }"#, "")?;
            answers(&send(c, "gcjs-empty:go", None)?, b"string:0", "no input")
        });
    }
    if ready(r, "OPT/JSG-INPUT-UTF8", has_js, None) {
        r.run("OPT/JSG-INPUT-UTF8", opt, |c| {
            deploy(c, JS, "gcjs-utf8:go", r#"function invoke(i){ return i; }"#, "")?;
            answers(&send_bytes(c, "gcjs-utf8:go", b"a\xffb")?, "a\u{fffd}b".as_bytes(), "an ill-formed byte")
        });
    }
    if ready(r, "OPT/JSG-HTTP-HANDLE", has_js, Some(HTTP_TOKEN)) {
        r.run("OPT/JSG-HTTP-HANDLE", opt, |c| {
            let src = r#"function invoke(i){ return "invoke"; } function handle(i){ return {body: "handle " + typeof i + " " + i}; }"#;
            deploy_http(c, JS, "gcjs-handle:go", src)?;
            answers(&invoke(c, "gcjs-handle:go", "in")?, b"handle string in", "an HTTP verb with handle")
        });
    }
    if ready(r, "OPT/JSG-HTTP-INVOKE", has_js, Some(HTTP_TOKEN)) {
        r.run("OPT/JSG-HTTP-INVOKE", opt, |c| {
            deploy_http(c, JS, "gcjs-nohandle:go", r#"function invoke(i){ return "invoke " + i; }"#)?;
            answers(&invoke(c, "gcjs-nohandle:go", "in")?, b"invoke in", "an HTTP verb without handle")
        });
    }
    // The contract calls `handle` when the script "defines a function" as that property, else `invoke`.
    if ready(r, "OPT/JSG-HANDLE-NOT-FUNCTION", has_js, Some(HTTP_TOKEN)) {
        r.run("OPT/JSG-HANDLE-NOT-FUNCTION", opt, |c| {
            for (route, value) in
                [("gcjs-handlenum:go", "5"), ("gcjs-handlenull:go", "null"), ("gcjs-handleobj:go", "{status: 201}")]
            {
                let src = format!(r#"var handle = {value}; function invoke(i){{ return "invoke " + i; }}"#);
                deploy_http(c, JS, route, &src)?;
                answers(&invoke(c, route, "in")?, b"invoke in", &format!("handle is {value}"))?;
            }
            Ok(())
        });
    }
    if ready(r, "OPT/JSG-PLAIN-HANDLE", has_js, Some(HTTP_TOKEN)) {
        r.run("OPT/JSG-PLAIN-HANDLE", opt, |c| {
            // `handle` here is the script's own helper.
            let src =
                r#"function handle(i){ return "own " + i; } function invoke(i){ return "invoke, " + handle(i); }"#;
            deploy(c, JS, "gcjs-plain:go", src, "")?;
            answers(&invoke(c, "gcjs-plain:go", "in")?, b"invoke, own in", "a verb that is not an HTTP verb")
        });
    }

    if ready(r, "OPT/JSG-RETURN-STRING", has_js, None) {
        r.run("OPT/JSG-RETURN-STRING", opt, |c| {
            deploy(c, JS, "gcjs-string:go", r#"function invoke(i){ return "h\u00e9 \"q\""; }"#, "")?;
            answers(&invoke(c, "gcjs-string:go", "x")?, "h\u{e9} \"q\"".as_bytes(), "a string")
        });
    }
    if ready(r, "OPT/JSG-RETURN-NONE", has_js, None) {
        r.run("OPT/JSG-RETURN-NONE", opt, |c| {
            let src = r#"var v = {"null": null, "undefined": undefined, "function": function(){}, "symbol": Symbol("s"), "found": "found"};
function invoke(i){ return v[i]; }"#;
            deploy(c, JS, "gcjs-none:go", src, "")?;
            table(c, "gcjs-none:go", &[("found", b"found"), ("null", b""), ("undefined", b""), ("function", b""), ("symbol", b"")])
        });
    }
    if ready(r, "OPT/JSG-RETURN-BYTES", has_js, None) {
        r.run("OPT/JSG-RETURN-BYTES", opt, |c| {
            let src = r#"var v = {
  array: function(){ return new Uint8Array([0, 255, 1, 128]); },
  view: function(){ return new Uint8Array([9, 0, 255, 9]).subarray(1, 3); },
  buffer: function(){ return new Uint8Array([128, 0, 254]).buffer; }
};
function invoke(i){ return v[i](); }"#;
            deploy(c, JS, "gcjs-bytes:go", src, "")?;
            table(c, "gcjs-bytes:go", &[("array", &[0, 255, 1, 128]), ("view", &[0, 255]), ("buffer", &[128, 0, 254])])
        });
    }
    if ready(r, "OPT/JSG-RETURN-JSON", has_js, None) {
        r.run("OPT/JSG-RETURN-JSON", opt, |c| {
            let src = r#"var v = {
  number: 1.5, boolean: false, array: [1, "a", null, undefined], object: {b: 2, a: {c: [true]}, u: undefined},
  nan: NaN, tojson: {toJSON: function(){ return "from toJSON"; }}
};
function invoke(i){ return v[i]; }"#;
            deploy(c, JS, "gcjs-json:go", src, "")?;
            table(
                c,
                "gcjs-json:go",
                &[
                    ("number", b"1.5"),
                    ("boolean", b"false"),
                    ("array", br#"[1,"a",null,null]"#),
                    ("object", br#"{"b":2,"a":{"c":[true]}}"#),
                    ("nan", b"null"),
                    ("tojson", br#""from toJSON""#),
                ],
            )
        });
    }
    if ready(r, "OPT/JSG-RETURN-UNSERIALIZABLE", has_js, None) {
        r.run("OPT/JSG-RETURN-UNSERIALIZABLE", opt, |c| {
            let src = r#"function invoke(i){
  if (i === "found") return "found";
  if (i === "tojson") return {toJSON: function(){ throw new Error("refused"); }};
  var o = {}; o.o = o; return o;
}"#;
            deploy(c, JS, "gcjs-noser:go", src, "")?;
            answers(&invoke(c, "gcjs-noser:go", "found")?, b"found", "found")?;
            for case in ["tojson", "cycle"] {
                script_error(&invoke(c, "gcjs-noser:go", case)?, case)?;
            }
            Ok(())
        });
    }

    if ready(r, "OPT/JSG-HANDLE-APPLY", has_js, Some(HTTP_TOKEN)) {
        r.run("OPT/JSG-HANDLE-APPLY", opt, |c| {
            let route = "gcjs-apply:go";
            deploy_http(c, JS, route, JS_HANDLE)?;
            handled(c, route, "all", 201, "fr", "text/plain", b"made")?;
            handled(c, route, "json", 200, "", "", br#"{"a":[1,null]}"#)?;
            handled(c, route, "bytes", 200, "", "", &[0, 255, 1])?;
            handled(c, route, "nobody", 202, "", "", b"")?;
            handled(c, route, "after", 201, "fr", "text/csv", b"a,b")?;
            handled(c, route, "lower", 200, "", "text/csv", b"a,b")
        });
    }
    if ready(r, "OPT/JSG-HANDLE-ABSENT", has_js, Some(HTTP_TOKEN)) {
        r.run("OPT/JSG-HANDLE-ABSENT", opt, |c| {
            let route = "gcjs-absent:go";
            deploy_http(c, JS, route, JS_HANDLE)?;
            handled(c, route, "absent", 202, "en", "", b"x")?;
            handled(c, route, "undef", 202, "en", "", b"x")?;
            handled(c, route, "nothing", 202, "", "", b"")?;
            handled(c, route, "inherited", 200, "", "", b"")
        });
    }
    if ready(r, "OPT/JSG-HANDLE-REFUSED", has_js, Some(HTTP_TOKEN)) {
        r.run("OPT/JSG-HANDLE-REFUSED", opt, |c| {
            deploy_http(c, JS, "gcjs-refused:go", JS_HANDLE)?;
            let cases = [
                "string",
                "number",
                "boolean",
                "null",
                "array",
                "extra",
                "hidden",
                "status-string",
                "status-fraction",
                "status-null",
                "headers-null",
                "header-number",
            ];
            refused_returns(c, "gcjs-refused:go", &cases)
        });
    }
    // Apart from the rest: a symbol is a property key too.
    if ready(r, "OPT/JSG-HANDLE-SYMBOL-KEY", has_js, Some(HTTP_TOKEN)) {
        r.run("OPT/JSG-HANDLE-SYMBOL-KEY", opt, |c| {
            deploy_http(c, JS, "gcjs-symbol:go", JS_HANDLE)?;
            refused_returns(c, "gcjs-symbol:go", &["symbol"])
        });
    }

    if ready(r, "OPT/JSG-ASYNC-VALUE", has_js, None) {
        r.run("OPT/JSG-ASYNC-VALUE", opt, |c| {
            let src = r#"async function step(x){ await null; return x + 1; }
var v = {
  awaited: async function(){ var n = await step(0); n = await step(n); return "n=" + n; },
  object: async function(){ return {n: await step(1)}; },
  plain: function(){ return Promise.resolve(1).then(function(n){ return new Uint8Array([n, 255]); }); },
  nothing: async function(){ await null; }
};
function invoke(i){ return v[i](); }"#;
            deploy(c, JS, "gcjs-async:go", src, "")?;
            table(
                c,
                "gcjs-async:go",
                &[("awaited", b"n=2"), ("object", br#"{"n":2}"#), ("plain", &[1, 255]), ("nothing", b"")],
            )
        });
    }
    if ready(r, "OPT/JSG-ASYNC-REJECT", has_js, None) {
        r.run("OPT/JSG-ASYNC-REJECT", opt, |c| {
            let src = format!(
                r#"var v = {{
  thrown: async function(){{ await null; throw new Error("boom"); }},
  rejected: function(){{ return Promise.reject("boom"); }},
  tagged: async function(){{ await null; throw new Error("{TAG}conflict\u0001ASYNC-TAGGED"); }}
}};
function invoke(i){{ return v[i](); }}"#
            );
            deploy(c, JS, "gcjs-reject:go", &src, "")?;
            for case in ["thrown", "rejected"] {
                script_error(&invoke(c, "gcjs-reject:go", case)?, case)?;
            }
            let r = invoke(c, "gcjs-reject:go", "tagged")?;
            vnd_problem(&r, 409, "conflict")?;
            contains(&r.body, "ASYNC-TAGGED")
        });
    }
    if ready(r, "OPT/JSG-ASYNC-PENDING", has_js, None) {
        r.run("OPT/JSG-ASYNC-PENDING", opt, |c| {
            let src = r#"var v = {
  settles: async function(){ await null; return "settled"; },
  bare: function(){ return new Promise(function(){}); },
  awaited: async function(){ await null; await new Promise(function(){}); return "settled"; }
};
function invoke(i){ return v[i](); }"#;
            deploy(c, JS, "gcjs-pending:go", src, "")?;
            answers(&invoke(c, "gcjs-pending:go", "settles")?, b"settled", "settles")?;
            for case in ["bare", "awaited"] {
                script_error(&invoke(c, "gcjs-pending:go", case)?, case)?;
            }
            Ok(())
        });
    }
    if ready(r, "OPT/JSG-ASYNC-HANDLE", has_js, Some(HTTP_TOKEN)) {
        r.run("OPT/JSG-ASYNC-HANDLE", opt, |c| {
            let src = r#"async function handle(i){ await null; return {status: 201, body: "late " + i}; }"#;
            deploy_http(c, JS, "gcjs-ahandle:go", src)?;
            handled(c, "gcjs-ahandle:go", "in", 201, "", "", b"late in")
        });
    }

    // "Queued jobs" of the contract. Its rules hold whether or not the entry point returns a promise.
    if ready(r, "OPT/JSG-JOBS-RUN", has_js, None) {
        r.run("OPT/JSG-JOBS-RUN", opt, |c| {
            // The return value is read once the queue is empty, so the content shows what the jobs did.
            let src = r#"function invoke(i){
  var o = {jobs: 0}, one = function(){ o.jobs++; };
  Promise.resolve().then(one).then(one).then(one);
  return o;
}"#;
            deploy(c, JS, "gcjs-jobs:go", src, "")?;
            json_answers(&invoke(c, "gcjs-jobs:go", "x")?, &json!({"jobs": 3}), "jobs queued by jobs")
        });
    }
    if ready(r, "OPT/JSG-JOBS-TOP-LEVEL", has_js, None) {
        r.run("OPT/JSG-JOBS-TOP-LEVEL", opt, |c| {
            let src = r#"var ran = "not run"; Promise.resolve().then(function(){ ran = "run"; });
var handled = Promise.reject(new Error("handled")); Promise.resolve().then(function(){ handled.catch(function(){}); });
function invoke(i){ return ran; }"#;
            deploy(c, JS, "gcjs-topjob:go", src, "")?;
            answers(&invoke(c, "gcjs-topjob:go", "x")?, b"run", "a job queued at the top level")?;
            // The entry point would handle this one, which is too late.
            let src = format!(
                r#"var late = Promise.reject(new Error("{TAG}conflict\u0001TOP-LEVEL"));
function invoke(i){{ late.catch(function(){{}}); return "called"; }}"#
            );
            deploy(c, JS, "gcjs-toplate:go", &src, "")?;
            fails_with(c, "gcjs-toplate:go", "x", "TOP-LEVEL")
        });
    }
    if ready(r, "OPT/JSG-JOBS-UNHANDLED", has_js, None) {
        r.run("OPT/JSG-JOBS-UNHANDLED", opt, |c| {
            let src = format!(
                r#"function tagged(){{ return new Error("{TAG}conflict\u0001UNHANDLED"); }}
var v = {{
  none: function(){{ return "returned"; }},
  error: function(){{ Promise.reject(new Error("boom")); return "returned"; }},
  "async-error": async function(){{ Promise.reject(new Error("boom")); await null; return "returned"; }},
  tag: function(){{ Promise.reject(tagged()); return "returned"; }},
  "async-tag": async function(){{ Promise.reject(tagged()); await null; return "returned"; }},
  callback: function(){{ Promise.resolve().then(function(){{ throw tagged(); }}); return "returned"; }}
}};
function invoke(i){{ return v[i](); }}"#
            );
            deploy(c, JS, "gcjs-unhandled:go", &src, "")?;
            answers(&invoke(c, "gcjs-unhandled:go", "none")?, b"returned", "no rejection")?;
            for case in ["error", "async-error"] {
                script_error(&invoke(c, "gcjs-unhandled:go", case)?, case)?;
            }
            for case in ["tag", "async-tag", "callback"] {
                fails_with(c, "gcjs-unhandled:go", case, "UNHANDLED")?;
            }
            Ok(())
        });
    }
    if ready(r, "OPT/JSG-JOBS-HANDLED", has_js, None) {
        r.run("OPT/JSG-JOBS-HANDLED", opt, |c| {
            let src = r#"function handleLater(p){ Promise.resolve().then(function(){}).then(function(){ p.catch(function(){}); }); }
var v = {
  rejected: function(){ handleLater(Promise.reject(new Error("boom"))); return "returned"; },
  async: async function(){ handleLater(Promise.reject(new Error("boom"))); return "returned"; },
  callback: function(){ handleLater(Promise.resolve().then(function(){ throw new Error("boom"); })); return "returned"; }
};
function invoke(i){ return v[i](); }"#;
            deploy(c, JS, "gcjs-handled:go", src, "")?;
            table(
                c,
                "gcjs-handled:go",
                &[("rejected", b"returned"), ("async", b"returned"), ("callback", b"returned")],
            )
        });
    }
    if ready(r, "OPT/JSG-JOBS-AFTER-READ", has_js, None) {
        r.run("OPT/JSG-JOBS-AFTER-READ", opt, |c| {
            let src = format!(
                r#"function late(){{ Promise.resolve().then(function(){{ throw new Error("{TAG}conflict\u0001AFTER-READ"); }}); return 1; }}
var v = {{
  json: function(){{ return {{toJSON: late}}; }},
  getter: function(){{ return {{get n(){{ return late(); }}}}; }},
  "read-throws": function(){{ return {{toJSON: function(){{ late(); throw new Error("boom"); }}}}; }}
}};
function invoke(i){{ return v[i](); }}"#
            );
            deploy(c, JS, "gcjs-afterread:go", &src, "")?;
            for case in ["json", "getter"] {
                fails_with(c, "gcjs-afterread:go", case, "AFTER-READ")?;
            }
            // A read that throws ends the call with its own error, before any job it queued.
            script_error(&invoke(c, "gcjs-afterread:go", "read-throws")?, "read-throws")
        });
    }
    if ready(r, "OPT/JSG-JOBS-ENTRY-THROWS", has_js, None) {
        r.run("OPT/JSG-JOBS-ENTRY-THROWS", opt, |c| {
            // The job that must not run would never end, so a server that runs it answers for a limit instead.
            let src = format!(
                r#"var v = {{
  tag: function(){{ Promise.reject(new Error("other")); throw new Error("{TAG}conflict\u0001ENTRY"); }},
  plain: function(){{ Promise.reject(new Error("{TAG}conflict\u0001OTHER")); throw new Error("boom"); }},
  job: function(){{ Promise.resolve().then(function(){{ for (;;) {{}} }}); throw new Error("{TAG}conflict\u0001ENTRY"); }}
}};
function invoke(i){{ return v[i](); }}"#
            );
            deploy(c, JS, "gcjs-entrythrow:go", &src, "")?;
            for case in ["tag", "job"] {
                fails_with(c, "gcjs-entrythrow:go", case, "ENTRY")?;
            }
            script_error(&invoke(c, "gcjs-entrythrow:go", "plain")?, "plain")
        });
    }
    if ready(r, "OPT/JSG-JOBS-ORDER", has_js, None) {
        r.run("OPT/JSG-JOBS-ORDER", opt, |c| {
            let src = format!(
                r#"function reject(m){{ return Promise.reject(new Error("{TAG}conflict\u0001" + m)); }}
var v = {{
  entry: function(){{ reject("OTHER"); return reject("ENTRY"); }},
  "async-entry": async function(){{ reject("OTHER"); await null; throw new Error("{TAG}conflict\u0001ENTRY"); }},
  earliest: function(){{ reject("FIRST"); reject("SECOND"); return "returned"; }},
  pending: function(){{ reject("OTHER"); return new Promise(function(){{}}); }}
}};
function invoke(i){{ return v[i](); }}"#
            );
            deploy(c, JS, "gcjs-order:go", &src, "")?;
            for (case, first) in
                [("entry", "ENTRY"), ("async-entry", "ENTRY"), ("earliest", "FIRST"), ("pending", "OTHER")]
            {
                fails_with(c, "gcjs-order:go", case, first)?;
            }
            Ok(())
        });
    }
    if ready(r, "OPT/JSG-JOBS-HANDLE", has_js, Some(HTTP_TOKEN)) {
        r.run("OPT/JSG-JOBS-HANDLE", opt, |c| {
            let src = format!(
                r#"function tagged(m){{ return new Error("{TAG}conflict\u0001" + m); }}
var v = {{
  run: function(){{ var o = {{body: "not run"}}; Promise.resolve().then(function(){{ o.body = "run"; }}); return o; }},
  unhandled: function(){{ Promise.reject(tagged("UNHANDLED")); return {{body: "returned"}}; }},
  "after-read": function(){{ return {{get body(){{ Promise.resolve().then(function(){{ throw tagged("AFTER-READ"); }}); return "returned"; }}}}; }}
}};
function handle(i){{ return v[i](); }}"#
            );
            deploy_http(c, JS, "gcjs-jobhandle:go", &src)?;
            answers(&invoke(c, "gcjs-jobhandle:go", "run")?, b"run", "a job handle queued")?;
            fails_with(c, "gcjs-jobhandle:go", "unhandled", "UNHANDLED")?;
            fails_with(c, "gcjs-jobhandle:go", "after-read", "AFTER-READ")
        });
    }
    if ready(r, "OPT/JSG-JOBS-JOB-THROWS", has_js, None) {
        r.run("OPT/JSG-JOBS-JOB-THROWS", opt, |c| {
            // A callback that throws only rejects a promise. What throws here is the job: it settles the promise of a
            // species constructor whose own resolve and reject functions both throw.
            let src = format!(
                r#"function boom(){{ throw new Error("{TAG}conflict\u0001JOB"); }}
function throwingJob(){{ var p = Promise.resolve(); p.constructor = {{[Symbol.species]: function(run){{ run(boom, boom); }}}}; p.then(); }}
var v = {{
  returned: function(){{ throwingJob(); return "returned"; }},
  rejected: async function(){{ throwingJob(); throw new Error("{TAG}conflict\u0001ENTRY"); }},
  later: function(){{ throwingJob(); Promise.resolve().then(function(){{ for (;;) {{}} }}); return "returned"; }}
}};
function invoke(i){{ return v[i](); }}"#
            );
            deploy(c, JS, "gcjs-jobthrow:go", &src, "")?;
            for case in ["returned", "rejected", "later"] {
                fails_with(c, "gcjs-jobthrow:go", case, "JOB")?;
            }
            Ok(())
        });
    }

    if ready(r, "OPT/JSG-ERR-THROW", has_js, None) {
        r.run("OPT/JSG-ERR-THROW", opt, |c| {
            // Only an Error whose message begins with the tag is the verb's error return.
            let src = format!(
                r#"var v = {{
  found: function(){{ return "found"; }},
  error: function(){{ throw new Error("boom"); }},
  value: function(){{ throw 7; }},
  builtin: function(){{ return null.x; }},
  later: function(){{ throw new Error("x{TAG}conflict\u0001not at the start"); }}
}};
function invoke(i){{ return v[i](); }}"#
            );
            deploy(c, JS, "gcjs-throw:go", &src, "")?;
            answers(&invoke(c, "gcjs-throw:go", "found")?, b"found", "found")?;
            for case in ["error", "value", "builtin", "later"] {
                script_error(&invoke(c, "gcjs-throw:go", case)?, case)?;
            }
            Ok(())
        });
    }
    if ready(r, "OPT/JSG-ERR-CAUGHT", has_js, Some("composition")) {
        r.run("OPT/JSG-ERR-CAUGHT", opt, |c| {
            deploy(c, JS, "gcjs-caught:go", JS_REFUSAL, "")?;
            answers(&invoke(c, "gcjs-caught:go", "swallow")?, b"caught", "a caught refusal")?;
            json_answers(
                &invoke(c, "gcjs-caught:go", "describe")?,
                &json!([true, true, ["", "restact-host-error", "not-declared"]]),
                "the thrown Error",
            )?;
            script_error(&invoke(c, "gcjs-caught:go", "replace")?, "another error after a caught refusal")
        });
    }
    if ready(r, "OPT/JSG-ERR-RETHROW", has_js, Some("composition")) {
        r.run("OPT/JSG-ERR-RETHROW", opt, |c| {
            deploy(c, JS, "gcjs-rethrow:go", JS_REFUSAL, "")?;
            for case in ["rethrow", "uncaught"] {
                vnd_problem(&invoke(c, "gcjs-rethrow:go", case)?, 403, "not-declared")
                    .map_err(|e| format!("{case}: {e}"))?;
            }
            Ok(())
        });
    }
    // The contract: a script "returns an error with a code of its own
    // by throwing an `Error` whose `message` is a tag it wrote".
    if ready(r, "OPT/JSG-ERR-OWN-CODE", has_js, None) {
        r.run("OPT/JSG-ERR-OWN-CODE", opt, |c| {
            deploy(c, JS, "gcjs-own:go", &js_tagged(), "")?;
            own_code(&invoke(c, "gcjs-own:go", "gc-own-code")?, "gc-own-code", "KEPT-MESSAGE")?;
            vnd_problem(&invoke(c, "gcjs-own:go", "conflict")?, 409, "conflict")
        });
    }
    if ready(r, "OPT/JSG-ERR-MALFORMED-CODE", has_js, None) {
        r.run("OPT/JSG-ERR-MALFORMED-CODE", opt, |c| {
            deploy(c, JS, "gcjs-malformed:go", &js_tagged(), "")?;
            malformed_codes(c, "gcjs-malformed:go")
        });
    }
    if ready(r, "OPT/JSG-ERR-UNCLOSED-TAG", has_js, None) {
        r.run("OPT/JSG-ERR-UNCLOSED-TAG", opt, |c| {
            let src = format!(r#"function invoke(i){{ throw new Error("{TAG}" + i); }}"#);
            deploy(c, JS, "gcjs-unclosed:go", &src, "")?;
            unclosed_tag(c, "gcjs-unclosed:go")
        });
    }
    if ready(r, "OPT/JSG-ERR-SCRIPT-ERROR-CODE", has_js, None) {
        r.run("OPT/JSG-ERR-SCRIPT-ERROR-CODE", opt, |c| {
            deploy(c, JS, "gcjs-forged:go", &js_tagged(), "")?;
            server_codes(c, "gcjs-forged:go", &["script-error"])
        });
    }
    if ready(r, "OPT/JSG-ERR-SERVER-CODE", has_js, None) {
        let codes = server_codes_for(&r.features);
        r.run("OPT/JSG-ERR-SERVER-CODE", opt, |c| {
            deploy(c, JS, "gcjs-server:go", &js_tagged(), "")?;
            server_codes(c, "gcjs-server:go", &codes)
        });
    }
}

// ---- Python -----------------------------------------------------------------------------------------------

/// Raises the tag a refusal carries, with the input as its code.
fn py_tagged() -> String {
    format!("def invoke(i):\n    raise RuntimeError(\"{TAG}\" + i + \"\\u0001KEPT-MESSAGE\")\n")
}

const PY_HANDLE: &str = r#"
def handle(i):
    if i == "all":
        return {"status": 201, "headers": {"Content-Language": "fr"}, "body": "made"}
    if i == "bytes":
        return {"body": b"\x00\xff\x01"}
    if i == "json":
        return {"body": {"a": [1, None]}}
    if i == "nobody":
        return {"status": 202, "body": None}
    if i == "after":
        response.set_status(202)
        response.set_header("Content-Language", "en")
        response.set_content_type("text/plain")
        return {"status": 201, "headers": {"Content-Language": "fr", "cONTENT-tYPE": "text/csv"}, "body": "a,b"}
    if i == "lower":
        return {"headers": {"content-type": "text/csv"}, "body": "a,b"}
    if i == "absent":
        response.set_status(202)
        response.set_header("Content-Language", "en")
        return {"body": "x"}
    if i == "none-values":
        response.set_status(202)
        response.set_header("Content-Language", "en")
        return {"status": None, "headers": None, "body": "x"}
    if i == "nothing":
        response.set_status(202)
        return None
    if i == "str":
        return "x"
    if i == "int":
        return 1
    if i == "bool":
        return True
    if i == "list":
        return [200]
    if i == "extra":
        return {"status": 200, "extra": 1}
    if i == "int-key":
        return {1: "x"}
"#;

const PY_REFUSAL: &str = r#"def invoke(i):
    if i == "uncaught":
        return compose("gcpy-undeclared:go", "")
    try:
        compose("gcpy-undeclared:go", "")
    except RuntimeError as e:
        if i == "rethrow":
            raise
        if i == "describe":
            return str(e).split("\u0001")[:3]
        if i == "replace":
            raise ValueError("replaced")
        return "caught"
    return "not refused"
"#;

fn python(r: &mut Runner, has_py: bool) {
    use Level::Optional;
    let opt = Optional("source-languages");

    if ready(r, "OPT/PYG-INVOKE", has_py, None) {
        r.run("OPT/PYG-INVOKE", opt, |c| {
            // A top-level name bound to a function, however it was bound; one argument, a str.
            let src = "def entry(*args):\n    return str(len(args)) + \" \" + str(isinstance(args[0], str)) + \" \" + args[0]\n\ninvoke = entry\n";
            deploy(c, PY, "gcpy-invoke:go", src, "")?;
            answers(&invoke(c, "gcpy-invoke:go", "{\"a\":1}")?, b"1 True {\"a\":1}", "a JSON input")
        });
    }
    if ready(r, "OPT/PYG-INPUT-EMPTY", has_py, None) {
        r.run("OPT/PYG-INPUT-EMPTY", opt, |c| {
            let src = "def invoke(i):\n    return str(isinstance(i, str)) + \":\" + str(len(i))\n";
            deploy(c, PY, "gcpy-empty:go", src, "")?;
            answers(&send(c, "gcpy-empty:go", None)?, b"True:0", "no input")
        });
    }
    if ready(r, "OPT/PYG-INPUT-UTF8", has_py, None) {
        r.run("OPT/PYG-INPUT-UTF8", opt, |c| {
            deploy_required(c, PY, "gcpy-utf8:go", "def invoke(input):\n    return input\n")?;
            answers(&send_bytes(c, "gcpy-utf8:go", b"a\xffb")?, "a\u{fffd}b".as_bytes(), "an ill-formed byte")
        });
    }
    if ready(r, "OPT/PYG-HTTP-HANDLE", has_py, Some(HTTP_TOKEN)) {
        r.run("OPT/PYG-HTTP-HANDLE", opt, |c| {
            let src =
                "def invoke(i):\n    return \"invoke\"\n\ndef handle(i):\n    return {\"body\": \"handle \" + i}\n";
            deploy_http(c, PY, "gcpy-handle:go", src)?;
            answers(&invoke(c, "gcpy-handle:go", "in")?, b"handle in", "an HTTP verb with handle")
        });
    }
    if ready(r, "OPT/PYG-HTTP-INVOKE", has_py, Some(HTTP_TOKEN)) {
        r.run("OPT/PYG-HTTP-INVOKE", opt, |c| {
            deploy_http(c, PY, "gcpy-nohandle:go", "def invoke(i):\n    return \"invoke \" + i\n")?;
            answers(&invoke(c, "gcpy-nohandle:go", "in")?, b"invoke in", "an HTTP verb without handle")
        });
    }
    if ready(r, "OPT/PYG-PLAIN-HANDLE", has_py, Some(HTTP_TOKEN)) {
        r.run("OPT/PYG-PLAIN-HANDLE", opt, |c| {
            let src =
                "def handle(i):\n    return \"own \" + i\n\ndef invoke(i):\n    return \"invoke, \" + handle(i)\n";
            deploy(c, PY, "gcpy-plain:go", src, "")?;
            answers(&invoke(c, "gcpy-plain:go", "in")?, b"invoke, own in", "a verb that is not an HTTP verb")
        });
    }

    if ready(r, "OPT/PYG-RETURN-STRING", has_py, None) {
        r.run("OPT/PYG-RETURN-STRING", opt, |c| {
            let src = "def invoke(i):\n    return \"h\\u00e9 \\\"q\\\"\"\n";
            deploy(c, PY, "gcpy-string:go", src, "")?;
            answers(&invoke(c, "gcpy-string:go", "x")?, "h\u{e9} \"q\"".as_bytes(), "a str")
        });
    }
    if ready(r, "OPT/PYG-RETURN-NONE", has_py, None) {
        r.run("OPT/PYG-RETURN-NONE", opt, |c| {
            deploy_required(c, PY, "gcpy-none:go", "def invoke(i):\n    return None\n")?;
            empty(&invoke(c, "gcpy-none:go", "x")?, "None")
        });
    }
    if ready(r, "OPT/PYG-RETURN-BYTES", has_py, None) {
        r.run("OPT/PYG-RETURN-BYTES", opt, |c| {
            deploy_required(c, PY, "gcpy-bytes:go", "def invoke(i):\n    return b\"\\x00\\xff\\x01\\x80\"\n")?;
            answers(&invoke(c, "gcpy-bytes:go", "x")?, &[0, 255, 1, 128], "bytes")
        });
    }
    if ready(r, "OPT/PYG-RETURN-JSON", has_py, None) {
        r.run("OPT/PYG-RETURN-JSON", opt, |c| {
            let src = r#"def invoke(i):
    v = {"true": True, "false": False, "int": -7, "float": 1.5, "list": [1, "a", None],
         "dict": {"b": 2, "a": {"c": [True]}, "n": None}}
    return v[i]
"#;
            deploy(c, PY, "gcpy-json:go", src, "")?;
            let rows = [
                ("true", json!(true)),
                ("false", json!(false)),
                ("int", json!(-7)),
                ("float", json!(1.5)),
                ("list", json!([1, "a", null])),
                ("dict", json!({"b": 2, "a": {"c": [true]}, "n": null})),
            ];
            for (case, want) in rows {
                json_answers(&invoke(c, "gcpy-json:go", case)?, &want, case)?;
            }
            Ok(())
        });
    }
    // Apart from the other values: a subset may have no int this wide.
    if ready(r, "OPT/PYG-RETURN-BIG-INT", has_py, None) {
        r.run("OPT/PYG-RETURN-BIG-INT", opt, |c| {
            let src = "def invoke(i):\n    return 1180591620717411303424\n";
            deploy(c, PY, "gcpy-big:go", src, "")?;
            let r = invoke(c, "gcpy-big:go", "x")?;
            status(&r, 200)?;
            if same_number(&r.body, "1180591620717411303424") {
                Ok(())
            } else {
                Err(format!("wanted the number 1180591620717411303424, got {}", truncate(&r.body)))
            }
        });
    }

    if ready(r, "OPT/PYG-HANDLE-APPLY", has_py, Some(HTTP_TOKEN)) {
        r.run("OPT/PYG-HANDLE-APPLY", opt, |c| {
            let route = "gcpy-apply:go";
            deploy_http(c, PY, route, PY_HANDLE)?;
            handled(c, route, "all", 201, "fr", "text/plain", b"made")?;
            handled(c, route, "bytes", 200, "", "", &[0, 255, 1])?;
            handled(c, route, "nobody", 202, "", "", b"")?;
            handled(c, route, "after", 201, "fr", "text/csv", b"a,b")?;
            handled(c, route, "lower", 200, "", "text/csv", b"a,b")?;
            json_answers(&invoke(c, route, "json")?, &json!({"a": [1, null]}), "a dict body")
        });
    }
    if ready(r, "OPT/PYG-HANDLE-ABSENT", has_py, Some(HTTP_TOKEN)) {
        r.run("OPT/PYG-HANDLE-ABSENT", opt, |c| {
            let route = "gcpy-absent:go";
            deploy_http(c, PY, route, PY_HANDLE)?;
            handled(c, route, "absent", 202, "en", "", b"x")?;
            handled(c, route, "none-values", 202, "en", "", b"x")?;
            handled(c, route, "nothing", 202, "", "", b"")
        });
    }
    if ready(r, "OPT/PYG-HANDLE-REFUSED", has_py, Some(HTTP_TOKEN)) {
        r.run("OPT/PYG-HANDLE-REFUSED", opt, |c| {
            deploy_http(c, PY, "gcpy-refused:go", PY_HANDLE)?;
            refused_returns(c, "gcpy-refused:go", &["str", "int", "bool", "list", "extra", "int-key"])
        });
    }

    // Relies on a top-level `async def` being plainly detectable: it is outside the subset, and the source-languages
    // registry's subset rule refuses at upload what a server can detect.
    if ready(r, "OPT/PYG-ASYNC-DEF", has_py, None) {
        r.run("OPT/PYG-ASYNC-DEF", opt, |c| {
            let r = upload(c, PY, "gcpy-async:go", "async def invoke(i):\n    return \"x\"\n", "")?;
            vnd_problem(&r, 422, "invalid-source").map_err(|e| format!("uploading an async def invoke: {e}"))
        });
    }

    if ready(r, "OPT/PYG-ERR-THROW", has_py, None) {
        r.run("OPT/PYG-ERR-THROW", opt, |c| {
            let src = format!(
                "def invoke(i):\n    if i == \"found\":\n        return i\n    if i == \"builtin\":\n        return [][0]\n    if i == \"later\":\n        raise RuntimeError(\"x{TAG}conflict\\u0001not at the start\")\n    raise ValueError(\"boom\")\n"
            );
            deploy(c, PY, "gcpy-throw:go", &src, "")?;
            answers(&invoke(c, "gcpy-throw:go", "found")?, b"found", "found")?;
            for case in ["raise", "builtin", "later"] {
                script_error(&invoke(c, "gcpy-throw:go", case)?, case)?;
            }
            Ok(())
        });
    }
    if ready(r, "OPT/PYG-ERR-CAUGHT", has_py, Some("composition")) {
        r.run("OPT/PYG-ERR-CAUGHT", opt, |c| {
            deploy(c, PY, "gcpy-caught:go", PY_REFUSAL, "")?;
            answers(&invoke(c, "gcpy-caught:go", "swallow")?, b"caught", "a caught refusal")?;
            json_answers(
                &invoke(c, "gcpy-caught:go", "describe")?,
                &json!(["", "restact-host-error", "not-declared"]),
                "the message",
            )?;
            script_error(&invoke(c, "gcpy-caught:go", "replace")?, "another exception after a caught refusal")
        });
    }
    if ready(r, "OPT/PYG-ERR-RETHROW", has_py, Some("composition")) {
        r.run("OPT/PYG-ERR-RETHROW", opt, |c| {
            deploy(c, PY, "gcpy-rethrow:go", PY_REFUSAL, "")?;
            for case in ["rethrow", "uncaught"] {
                vnd_problem(&invoke(c, "gcpy-rethrow:go", case)?, 403, "not-declared")
                    .map_err(|e| format!("{case}: {e}"))?;
            }
            Ok(())
        });
    }
    // The contract: a script "returns an error with a code of its own
    // by raising an exception whose message is a tag it wrote".
    if ready(r, "OPT/PYG-ERR-OWN-CODE", has_py, None) {
        r.run("OPT/PYG-ERR-OWN-CODE", opt, |c| {
            deploy(c, PY, "gcpy-own:go", &py_tagged(), "")?;
            own_code(&invoke(c, "gcpy-own:go", "gc-own-code")?, "gc-own-code", "KEPT-MESSAGE")?;
            vnd_problem(&invoke(c, "gcpy-own:go", "conflict")?, 409, "conflict")
        });
    }
    if ready(r, "OPT/PYG-ERR-MALFORMED-CODE", has_py, None) {
        r.run("OPT/PYG-ERR-MALFORMED-CODE", opt, |c| {
            deploy(c, PY, "gcpy-malformed:go", &py_tagged(), "")?;
            malformed_codes(c, "gcpy-malformed:go")
        });
    }
    if ready(r, "OPT/PYG-ERR-UNCLOSED-TAG", has_py, None) {
        r.run("OPT/PYG-ERR-UNCLOSED-TAG", opt, |c| {
            let src = format!("def invoke(i):\n    raise RuntimeError(\"{TAG}\" + i)\n");
            deploy(c, PY, "gcpy-unclosed:go", &src, "")?;
            unclosed_tag(c, "gcpy-unclosed:go")
        });
    }
    if ready(r, "OPT/PYG-ERR-SCRIPT-ERROR-CODE", has_py, None) {
        r.run("OPT/PYG-ERR-SCRIPT-ERROR-CODE", opt, |c| {
            deploy(c, PY, "gcpy-forged:go", &py_tagged(), "")?;
            server_codes(c, "gcpy-forged:go", &["script-error"])
        });
    }
    if ready(r, "OPT/PYG-ERR-SERVER-CODE", has_py, None) {
        let codes = server_codes_for(&r.features);
        r.run("OPT/PYG-ERR-SERVER-CODE", opt, |c| {
            deploy(c, PY, "gcpy-server:go", &py_tagged(), "")?;
            server_codes(c, "gcpy-server:go", &codes)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::same_number;

    #[test]
    fn a_wide_int_is_compared_without_rounding() {
        let want = "1180591620717411303424";
        for same in [want, "1180591620717411303424.0", "1.180591620717411303424e21", " 1180591620717411303424\n"] {
            assert!(same_number(same, want), "{same}");
        }
        for other in ["1180591620717411303423", "1.1805916207174113e21", "-1180591620717411303424", "\"x\""] {
            assert!(!same_number(other, want), "{other}");
        }
    }
}
