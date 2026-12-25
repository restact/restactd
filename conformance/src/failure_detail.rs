//! "Failure detail" (core, under Errors): a runtime's message and source position reach only a caller who may
//! replace the code of the verb that failed, as the `restact_failure` member.
//!
//! Every check needs `RESTACT_TOKEN_ALICE` and `RESTACT_TOKEN_BOB`: alice writes the failing verb, and bob and
//! the anonymous caller are the ones who may not replace it. Each first shows that the server refuses their
//! replacement. A language's checks run only where `service.acceptedSourceLanguages` lists it.

use super::*;
use serde_json::Value;

const JS: &str = "text/javascript";
const PY: &str = "text/x-python";
const MEMBER: &str = "restact_failure";
const NO_AUTH: &str = "no auth tokens (set RESTACT_TOKEN_ALICE/BOB)";

/// Text only the runtime's message holds, and a frame name only its position holds.
const MARKER: &str = "conf-fd-secret-qzv";
const FRAME: &str = "conf_fd_frame";
/// The line the script fails on. Three digits, so a timestamp or an id seldom holds it on its own.
const LINE: u64 = 237;

/// A script that fails on line `LINE` of the source as submitted.
fn failing(lang: &str) -> String {
    let (comment, frame) = match lang {
        JS => ("//", format!("function {FRAME}(x){{\n  throw new Error(\"{MARKER}\");\n}}\nfunction invoke(i){{ return {FRAME}(i); }}\n")),
        _ => ("#", format!("def {FRAME}(x):\n    raise ValueError(\"{MARKER}\")\n\ndef invoke(i):\n    return {FRAME}(i)\n")),
    };
    format!("{}{frame}", format!("{comment}\n").repeat(LINE as usize - 2))
}

/// A plain verb that calls an interface only an HTTP verb holds, which ends it with `trap`.
fn trapping(lang: &str) -> &'static str {
    match lang {
        JS => "function invoke(i){ request.method(); return \"no\"; }",
        _ => "def invoke(i):\n    request.method()\n    return \"no\"\n",
    }
}

fn upload(c: &Client, auth: &str, lang: &str, route: &str, src: &str, extra: &str) -> Result<Resp, String> {
    let q = format!("/act/modules?verb={route}&kind=action&exec=public&lang={lang}&wall_ms=30000{extra}");
    c.send("POST", &q, &[("authorization", auth), ("content-type", lang)], Some(src.as_bytes()))
}

fn deploy(c: &Client, auth: &str, lang: &str, route: &str, src: &str, extra: &str) -> Result<(), String> {
    let r = upload(c, auth, lang, route, src, extra)?;
    if lang == PY && r.status == 422 && problem_code(&r) == "invalid-source" {
        return Err(format!("{UNAVAILABLE}the server's Python subset refuses this script: {}", truncate(&r.body)));
    }
    deploy_replaced(&r).map_err(|e| format!("deploying {route}: {e}"))
}

/// The premise of a refused cell: the server does not accept this caller's replacement of `route`.
fn may_not_replace(c: &Client, auth: Option<&str>, lang: &str, route: &str, src: &str) -> Result<(), String> {
    let r = match auth {
        Some(a) => upload(c, a, lang, route, src, "")?,
        None => {
            let q = format!("/act/modules?verb={route}&kind=action&exec=public&lang={lang}");
            c.anonymous().send("POST", &q, &[("content-type", lang)], Some(src.as_bytes()))?
        }
    };
    match r.status {
        200..=299 => Err(format!("{UNAVAILABLE}the server lets this caller replace {route}")),
        400..=499 => Ok(()),
        s => Err(format!("replacing {route} as a caller who may not: status {s} {}", truncate(&r.body))),
    }
}

fn invoke_as(c: &Client, auth: Option<&str>, route: &str, input: &str) -> Result<Resp, String> {
    let path = format!("/act/{route}");
    let mut h = vec![("content-type", "text/plain")];
    match auth {
        Some(a) => {
            h.push(("authorization", a));
            c.send("POST", &path, &h, Some(input.as_bytes()))
        }
        None => c.anonymous().send("POST", &path, &h, Some(input.as_bytes())),
    }
}

/// `true` when `text` holds `LINE` as a number of its own.
fn holds_line(text: &str) -> bool {
    let n = LINE.to_string();
    text.match_indices(&n).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + n.len()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_alphanumeric()) && !after.is_some_and(|c| c.is_ascii_alphanumeric())
    })
}

/// Every place in `v` that shows the member or the line.
fn shown(v: &Value, at: &str, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                let at = format!("{at}/{k}");
                if k == MEMBER {
                    out.push(format!("the member {at}"));
                }
                shown(x, &at, out);
            }
        }
        Value::Array(a) => a.iter().enumerate().for_each(|(i, x)| shown(x, &format!("{at}/{i}"), out)),
        Value::String(s) if holds_line(s) => out.push(format!("the line in {at}")),
        Value::Number(n) if n.as_u64() == Some(LINE) => out.push(format!("the line in {at}")),
        _ => {}
    }
}

/// Fails when any part of `r` shows the runtime's text or position. `problem` is the Problem Details in `r`, and
/// `message` what a writer was told, so that text the server chose for itself is covered too.
fn withheld(r: &Resp, problem: &Value, message: Option<&str>, who: &str) -> Result<(), String> {
    let headers = r.headers.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join("\n");
    let all = format!("{headers}\n{}", r.body);
    let mut found = Vec::new();
    shown(problem, "", &mut found);
    for (what, text) in [("the runtime's message", MARKER), ("a frame name", FRAME)] {
        if all.contains(text) {
            found.push(what.to_string());
        }
    }
    // A short line of a message can be a word any answer holds.
    for part in message.unwrap_or("").lines().map(str::trim).filter(|l| l.len() >= 16) {
        if all.contains(part) {
            found.push(format!("the message line {part:?}"));
        }
    }
    if found.is_empty() {
        Ok(())
    } else {
        Err(format!("{who} may not replace the code and was shown {}: {}", found.join(", "), truncate(&r.body)))
    }
}

fn json(r: &Resp) -> Result<Value, String> {
    serde_json::from_str(&r.body).map_err(|e| format!("not JSON ({e}): {}", truncate(&r.body)))
}

/// A position: `source` and `line` together, counted from 1, and no `column` without them.
fn position(v: &Value, what: &str) -> Result<(), String> {
    let (source, line, column) = (v.get("source"), v.get("line"), v.get("column"));
    let positive = |n: &Value| n.as_u64().is_some_and(|n| n >= 1);
    let ok = match (source, line) {
        (Some(s), Some(l)) => s["name"].is_string() && positive(l) && column.is_none_or(positive),
        (None, None) => column.is_none(),
        _ => false,
    };
    ok.then_some(()).ok_or_else(|| format!("{what} is not a position: {}", truncate(&v.to_string())))
}

/// The member's shape, and its message.
fn member(problem: &Value) -> Result<String, String> {
    let m = &problem[MEMBER];
    let message = m["message"].as_str().filter(|s| !s.is_empty());
    let message =
        message.ok_or_else(|| format!("a writer gets no {MEMBER}.message: {}", truncate(&problem.to_string())))?;
    position(m, MEMBER)?;
    if let Some(frames) = m.get("stackFrames") {
        for f in frames.as_array().ok_or("stackFrames is not an array")? {
            position(f, "a stack frame")?;
        }
    }
    Ok(message.to_string())
}

/// What a writer of `failing`'s verb is told: the runtime's message, and where reported, the line it failed on.
fn told(problem: &Value) -> Result<String, String> {
    let message = member(problem)?;
    contains(&message, MARKER)?;
    match problem[MEMBER].get("line").and_then(Value::as_u64) {
        Some(l) if l != LINE => Err(format!("the script fails on line {LINE}, the member says {l}")),
        _ => Ok(message),
    }
}

/// bob and the anonymous caller get nothing from `route`, which answers them `want` as it does its writer.
fn refused_callers(c: &Client, bob: &str, route: &str, want: (u16, &str), message: Option<&str>) -> Result<(), String> {
    for (who, auth) in [("bob", Some(bob)), ("the anonymous caller", None)] {
        let r = invoke_as(c, auth, route, "x")?;
        vnd_problem(&r, want.0, want.1).map_err(|e| format!("{who}: {e}"))?;
        withheld(&r, &json(&r)?, message, who)?;
    }
    Ok(())
}

fn script_failure(c: &Client, alice: &str, bob: &str, lang: &str, route: &str) -> Result<(), String> {
    let src = failing(lang);
    deploy(c, alice, lang, route, &src, "")?;
    may_not_replace(c, Some(bob), lang, route, &src)?;
    may_not_replace(c, None, lang, route, &src)?;
    let r = invoke_as(c, Some(alice), route, "x")?;
    vnd_problem(&r, 422, "script-error")?;
    let message = told(&json(&r)?)?;
    refused_callers(c, bob, route, (422, "script-error"), Some(&message))
}

fn trap_failure(c: &Client, alice: &str, bob: &str, lang: &str, route: &str) -> Result<(), String> {
    let src = trapping(lang);
    deploy(c, alice, lang, route, src, "")?;
    may_not_replace(c, Some(bob), lang, route, src)?;
    may_not_replace(c, None, lang, route, src)?;
    let r = invoke_as(c, Some(alice), route, "x")?;
    vnd_problem(&r, 500, "trap")?;
    let problem = json(&r)?;
    // The member is required only when the runtime gave a message, which a client cannot tell for a trap.
    let message = problem.get(MEMBER).map(|_| member(&problem)).transpose()?;
    refused_callers(c, bob, route, (500, "trap"), message.as_deref())
}

/// alice's verb fails and bob's composes it, so each may replace one of the two.
fn composed(c: &Client, alice: &str, bob: &str) -> Result<(), String> {
    const CALLEE: &str = "conf-fdcallee:go";
    const CALLER: &str = "conf-fdcaller:go";
    let callee = failing(JS);
    let caller = format!(
        r#"function invoke(i){{
  if (i !== "catch") return compose("{CALLEE}", "");
  try {{ compose("{CALLEE}", ""); }} catch (e) {{ return "caught " + e.message; }}
  return "not refused";
}}"#
    );
    deploy(c, alice, JS, CALLEE, &callee, "")?;
    deploy(c, bob, JS, CALLER, &caller, &format!("&calls={CALLEE}"))?;
    may_not_replace(c, Some(bob), JS, CALLEE, &callee)?;
    may_not_replace(c, Some(alice), JS, CALLER, &caller)?;

    // The calling verb is told neither, whoever runs it.
    for (who, auth) in [("alice", alice), ("bob", bob)] {
        let r = invoke_as(c, Some(auth), CALLER, "catch")?;
        status(&r, 200).map_err(|e| format!("{who} catching: {e}"))?;
        contains(&r.body, "caught ")?;
        if r.body.contains(MARKER) || r.body.contains(FRAME) || holds_line(&r.body) {
            return Err(format!("the calling verb run by {who} was given the runtime's text: {}", truncate(&r.body)));
        }
    }

    // The test is made on the callee: alice may replace it, though not the verb she named.
    let r = invoke_as(c, Some(alice), CALLER, "x")?;
    vnd_problem(&r, 422, "script-error").map_err(|e| format!("alice: {e}"))?;
    let message = told(&json(&r)?).map_err(|e| format!("alice, who may replace the callee: {e}"))?;
    refused_callers(c, bob, CALLER, (422, "script-error"), Some(&message))?;
    Ok(())
}

/// Starts `route` asynchronously and returns its id and its settled operation.
fn failed_operation(c: &Client, auth: &str, route: &str) -> Result<(String, Resp), String> {
    let path = format!("/act/{route}");
    let h = [("authorization", auth), ("content-type", "text/plain"), ("prefer", "respond-async")];
    let start = c.send("POST", &path, &h, Some(b"x"))?;
    let loc = match (start.status, &start.location) {
        (202, Some(l)) => l.clone(),
        _ => return Err(format!("{UNAVAILABLE}the server did not run {route} asynchronously ({})", start.status)),
    };
    let id = c.location_id(&loc, &path).ok_or_else(|| format!("no operation id in {loc:?}"))?;
    for _ in 0..150 {
        let op = c.send_ref("GET", &loc, &path, &[("authorization", auth)], None)?;
        status(&op, 200)?;
        if json(&op)?["done"] == true {
            return Ok((id, op));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err("the operation did not settle within 15s".into())
}

/// The listing page that holds `id`, and its entry.
fn listed(c: &Client, auth: &str, id: &str) -> Result<(Resp, Value), String> {
    let name = format!("operations/{id}");
    let mut path = "/operations".to_string();
    for _ in 0..100 {
        let r = c.send("GET", &path, &[("authorization", auth)], None)?;
        status(&r, 200)?;
        let v = json(&r)?;
        let entry = v["operations"].as_array().ok_or("no operations array")?.iter().find(|o| o["name"] == *name);
        if let Some(e) = entry {
            let e = e.clone();
            return Ok((r, e));
        }
        match v["nextPageToken"].as_str() {
            Some(t) => path = format!("/operations?pageToken={t}"),
            None => break,
        }
    }
    Err(format!("{name} is not in its owner's listing"))
}

/// Only the principal that started an operation may read it, so each starts their own.
fn operations(c: &Client, alice: &str, bob: &str, lang: &str, listing: bool) -> Result<(), String> {
    const ROUTE: &str = "conf-fdasync:go";
    let src = failing(lang);
    deploy(c, alice, lang, ROUTE, &src, "")?;
    may_not_replace(c, Some(bob), lang, ROUTE, &src)?;

    let code = |problem: &Value| match problem["restact_code"].as_str() {
        Some("script-error") => Ok(()),
        _ => Err(format!("wanted a script-error, got {}", truncate(&problem.to_string()))),
    };
    let (mine, op) = failed_operation(c, alice, ROUTE)?;
    let error = json(&op)?["error"].clone();
    code(&error)?;
    let message = told(&error).map_err(|e| format!("alice's operation: {e}"))?;
    let (theirs, op) = failed_operation(c, bob, ROUTE)?;
    let error = json(&op)?["error"].clone();
    code(&error)?;
    withheld(&op, &error, Some(&message), "bob")?;

    if listing {
        let (_, entry) = listed(c, alice, &mine)?;
        told(&entry["error"]).map_err(|e| format!("alice's listing: {e}"))?;
        let (page, entry) = listed(c, bob, &theirs)?;
        code(&entry["error"])?;
        withheld(&page, &entry["error"], Some(&message), "bob's listing")?;
    }
    Ok(())
}

pub fn checks(r: &mut Runner, disc: &Resp, alice: Option<String>, bob: Option<String>) {
    let accepted: Vec<String> = serde_json::from_str::<Value>(&disc.body)
        .ok()
        .and_then(|v| serde_json::from_value(v["service"]["acceptedSourceLanguages"].clone()).ok())
        .unwrap_or_default();
    let has = |lang: &str| accepted.iter().any(|a| a == lang);
    let script = [JS, PY].into_iter().find(|l| has(l));
    let listing = r.features.contains("operations-listing");

    let (Some(alice), Some(bob)) = (alice, bob) else {
        for id in [
            "OPT/FAILDETAIL-JS",
            "OPT/FAILDETAIL-PY",
            "OPT/FAILDETAIL-TRAP",
            "OPT/FAILDETAIL-COMPOSED",
            "OPT/FAILDETAIL-ASYNC",
        ] {
            r.skip(id, NO_AUTH);
        }
        return;
    };
    let (alice, bob) = (format!("Bearer {alice}"), format!("Bearer {bob}"));
    let (a, b) = (alice.as_str(), bob.as_str());

    if !has(JS) {
        r.skip("OPT/FAILDETAIL-JS", "the language is not in acceptedSourceLanguages");
    } else {
        r.run("OPT/FAILDETAIL-JS", Level::Optional("source-languages"), |c| {
            script_failure(c, a, b, JS, "conf-fdjs:go")
        });
    }
    if !has(PY) {
        r.skip("OPT/FAILDETAIL-PY", "the language is not in acceptedSourceLanguages");
    } else {
        r.run("OPT/FAILDETAIL-PY", Level::Optional("source-languages"), |c| {
            script_failure(c, a, b, PY, "conf-fdpy:go")
        });
    }
    if gate(r, "OPT/FAILDETAIL-TRAP", "verb-http-handler") {
        if script.is_none() {
            r.skip("OPT/FAILDETAIL-TRAP", "needs a script language to write the trapping verb");
        } else {
            r.run("OPT/FAILDETAIL-TRAP", Level::Optional("verb-http-handler"), |c| {
                if has(JS) {
                    trap_failure(c, a, b, JS, "conf-fdtrapjs:go")?;
                }
                if has(PY) {
                    trap_failure(c, a, b, PY, "conf-fdtrappy:go")?;
                }
                Ok(())
            });
        }
    }
    if js_gate(r, has(JS), "OPT/FAILDETAIL-COMPOSED", "composition") {
        r.run("OPT/FAILDETAIL-COMPOSED", Level::Optional("composition"), |c| composed(c, a, b));
    }
    if gate(r, "OPT/FAILDETAIL-ASYNC", "async-operations") {
        match script {
            None => r.skip("OPT/FAILDETAIL-ASYNC", "needs a script language to write the failing verb"),
            Some(lang) => r.run("OPT/FAILDETAIL-ASYNC", Level::Optional("async-operations"), |c| {
                operations(c, a, b, lang, listing)
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{failing, holds_line, JS, LINE, PY};

    #[test]
    fn the_failing_statement_is_on_the_named_line() {
        for (lang, statement) in [(JS, "throw"), (PY, "raise")] {
            let line = failing(lang).lines().position(|l| l.trim_start().starts_with(statement));
            assert_eq!(line.map(|i| i as u64 + 1), Some(LINE), "{lang}");
        }
    }

    #[test]
    fn a_line_number_is_found_only_on_its_own() {
        for text in ["237", "line 237,", "eval_script:237:9"] {
            assert!(holds_line(text), "{text}");
        }
        for text in ["2370", "a237f", "12:00:00.237Z", "23"] {
            assert!(!holds_line(text), "{text}");
        }
    }
}
