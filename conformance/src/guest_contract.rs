//! The guest contracts of the script languages (registries "REST:ACT guest contract for text/javascript" and
//! "... text/x-python"): entry points, input, return mapping, coroutines and errors.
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

/// Deploys `src` as a public action on `route`; a rerun against the same host replaces it.
fn deploy(c: &Client, lang: &str, route: &str, src: &str, extra: &str) -> Result<(), String> {
    let r = upload(c, lang, route, src, extra)?;
    deploy_replaced(&r).map_err(|e| format!("deploying {route}: {e}"))
}

fn upload(c: &Client, lang: &str, route: &str, src: &str, extra: &str) -> Result<Resp, String> {
    let q = format!("/act/modules?verb={route}&kind=action&exec=public&lang={lang}&wall_ms=30000{extra}");
    c.send("POST", &q, &[("content-type", lang)], Some(src.as_bytes()))
}

fn invoke(c: &Client, route: &str, input: &str) -> Result<Resp, String> {
    send(c, route, Some(input.as_bytes()))
}

/// The input's media type says nothing about its bytes, so a server has no ground to refuse ill-formed UTF-8.
fn send(c: &Client, route: &str, input: Option<&[u8]>) -> Result<Resp, String> {
    let h: &[(&str, &str)] = if input.is_some() { &[("content-type", "application/octet-stream")] } else { &[] };
    c.send("POST", &format!("/act/{route}"), h, input)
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

/// Codes only the server attests, each of which a script's tag gets answered as `invalid-input`.
/// `script-error` has a cell of its own, being the one a language's runtime also answers with, and
/// `verb-not-deployed` is `OPT/VND-08`'s.
const SERVER_CODES: [&str; 4] = ["quota", "cpu-budget", "request-in-flight", "invalid-verb-response"];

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
}

// ---- JavaScript -------------------------------------------------------------------------------------------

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
            let src = r#"globalThis.invoke = function(){ return arguments.length + " " + typeof arguments[0] + " " + arguments[0]; };"#;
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
            answers(&send(c, "gcjs-utf8:go", Some(b"a\xffb"))?, "a\u{fffd}b".as_bytes(), "an ill-formed byte")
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
            let src = r#"var v = {"null": null, "undefined": undefined, "function": function(){}, "symbol": Symbol("s")};
function invoke(i){ return v[i]; }"#;
            deploy(c, JS, "gcjs-none:go", src, "")?;
            table(c, "gcjs-none:go", &[("null", b""), ("undefined", b""), ("function", b""), ("symbol", b"")])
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
            let src = r#"function invoke(i){ if (i === "bigint") return 1n; var o = {}; o.o = o; return o; }"#;
            deploy(c, JS, "gcjs-noser:go", src, "")?;
            for case in ["bigint", "cycle"] {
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
  bare: function(){ return new Promise(function(){}); },
  awaited: async function(){ await null; await new Promise(function(){}); return "settled"; }
};
function invoke(i){ return v[i](); }"#;
            deploy(c, JS, "gcjs-pending:go", src, "")?;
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

    if ready(r, "OPT/JSG-ERR-THROW", has_js, None) {
        r.run("OPT/JSG-ERR-THROW", opt, |c| {
            // Only an Error whose message begins with the tag is the verb's error return.
            let src = format!(
                r#"var v = {{
  error: function(){{ throw new Error("boom"); }},
  value: function(){{ throw 7; }},
  builtin: function(){{ return null.x; }},
  later: function(){{ throw new Error("x{TAG}conflict\u0001not at the start"); }}
}};
function invoke(i){{ return v[i](); }}"#
            );
            deploy(c, JS, "gcjs-throw:go", &src, "")?;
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
    if ready(r, "OPT/JSG-ERR-SCRIPT-ERROR-CODE", has_js, None) {
        r.run("OPT/JSG-ERR-SCRIPT-ERROR-CODE", opt, |c| {
            deploy(c, JS, "gcjs-forged:go", &js_tagged(), "")?;
            server_codes(c, "gcjs-forged:go", &["script-error"])
        });
    }
    if ready(r, "OPT/JSG-ERR-SERVER-CODE", has_js, None) {
        r.run("OPT/JSG-ERR-SERVER-CODE", opt, |c| {
            deploy(c, JS, "gcjs-server:go", &js_tagged(), "")?;
            server_codes(c, "gcjs-server:go", &SERVER_CODES)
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
            deploy(c, PY, "gcpy-utf8:go", "def invoke(i):\n    return i\n", "")?;
            answers(&send(c, "gcpy-utf8:go", Some(b"a\xffb"))?, "a\u{fffd}b".as_bytes(), "an ill-formed byte")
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
            deploy(c, PY, "gcpy-none:go", "def invoke(i):\n    return None\n", "")?;
            empty(&invoke(c, "gcpy-none:go", "x")?, "None")
        });
    }
    if ready(r, "OPT/PYG-RETURN-BYTES", has_py, None) {
        r.run("OPT/PYG-RETURN-BYTES", opt, |c| {
            deploy(c, PY, "gcpy-bytes:go", "def invoke(i):\n    return b\"\\x00\\xff\\x01\\x80\"\n", "")?;
            answers(&invoke(c, "gcpy-bytes:go", "x")?, &[0, 255, 1, 128], "bytes")
        });
    }
    if ready(r, "OPT/PYG-RETURN-JSON", has_py, None) {
        r.run("OPT/PYG-RETURN-JSON", opt, |c| {
            let src = r#"def invoke(i):
    v = {"true": True, "false": False, "int": -7, "float": 1.5, "list": [1, "a", None],
         "dict": {"b": 2, "a": {"c": [True]}, "n": None}, "big": 1180591620717411303424}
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
            // An int past 64 bits is still that number.
            answers(&invoke(c, "gcpy-json:go", "big")?, b"1180591620717411303424", "a large int")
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

    // Outside the subset and plain to see, so the source-languages registry's subset rule refuses it at upload.
    if ready(r, "OPT/PYG-ASYNC-DEF", has_py, None) {
        r.run("OPT/PYG-ASYNC-DEF", opt, |c| {
            let r = upload(c, PY, "gcpy-async:go", "async def invoke(i):\n    return \"x\"\n", "")?;
            vnd_problem(&r, 422, "invalid-source").map_err(|e| format!("uploading an async def invoke: {e}"))
        });
    }

    if ready(r, "OPT/PYG-ERR-THROW", has_py, None) {
        r.run("OPT/PYG-ERR-THROW", opt, |c| {
            let src = format!(
                "def invoke(i):\n    if i == \"builtin\":\n        return [][0]\n    if i == \"later\":\n        raise RuntimeError(\"x{TAG}conflict\\u0001not at the start\")\n    raise ValueError(\"boom\")\n"
            );
            deploy(c, PY, "gcpy-throw:go", &src, "")?;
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
    if ready(r, "OPT/PYG-ERR-SCRIPT-ERROR-CODE", has_py, None) {
        r.run("OPT/PYG-ERR-SCRIPT-ERROR-CODE", opt, |c| {
            deploy(c, PY, "gcpy-forged:go", &py_tagged(), "")?;
            server_codes(c, "gcpy-forged:go", &["script-error"])
        });
    }
    if ready(r, "OPT/PYG-ERR-SERVER-CODE", has_py, None) {
        r.run("OPT/PYG-ERR-SERVER-CODE", opt, |c| {
            deploy(c, PY, "gcpy-server:go", &py_tagged(), "")?;
            server_codes(c, "gcpy-server:go", &SERVER_CODES)
        });
    }
}
