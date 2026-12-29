//! Limited calls (core §Composition): a verb limits the compute or the time of one composed call.
//!
//! Every check is gated on the discovery token `composition-limits` and needs the JavaScript tier, whose
//! `composeLimited` makes the call. Each probe answers what the limited call gave it and what a second, plain call gave
//! it afterwards, so one request shows both the answer and that the calling verb could go on.

use super::*;

const TOKEN: &str = "composition-limits";

/// More than a small call needs, and a quarter of what the probe gets.
const FUEL: u64 = 5_000_000_000;

const ECHO: &str = "function invoke(i){ return i; }";
const SPIN: &str = "function invoke(i){ for(;;){} }";
/// Makes the runaway call one level below the limited one.
const RELAY: &str = r#"function invoke(i){ return compose("conflimit:spin", ""); }"#;
/// Shows that it ran.
const MARK: &str = r#"function invoke(i){ obj.setAt("conflimitmark", "ran", i); return i; }"#;
/// Makes one limited call after another, and ends with the first error.
const TWICE: &str = r#"function invoke(i){
  var first = null;
  JSON.parse(i).forEach(function(limits){
    try { composeLimited("conflimit:spin", "", limits); } catch (e) { first = first || e; }
  });
  throw first;
}"#;
/// Passes on whatever ends its limited call.
const PASS: &str = r#"function invoke(i){ var q = JSON.parse(i); return composeLimited(q.verb, "", q.limits); }"#;
const PROBE: &str = r#"function code(e){
  var m = String((e && e.message) || "");
  return m.indexOf("\x01restact-host-error\x01") === 0 ? m.split("\x01")[2] : "untagged: " + m;
}
function invoke(i){
  var q = JSON.parse(i), first;
  for (var n = 0; n < q.times && !(first && first.code); n++) {
    try { first = {ok: q.limits ? composeLimited(q.verb, q.input, q.limits) : compose(q.verb, q.input)}; }
    catch (e) { first = {code: code(e)}; }
  }
  return JSON.stringify({first: first, after: compose("conflimit:echo", "went on")});
}"#;

/// Deploys an action with room to spare, so only the limit under test can end a call. A server without a compute
/// limit refuses `fuel` with `501`, and the verb then goes up without it.
fn deploy(c: &Client, route: &str, more: &str, wall_ms: u32, src: &str) -> Result<(), String> {
    let send = |fuel: &str| {
        let q = format!("verb={route}&kind=action&exec=public&lang=text/javascript&wall_ms={wall_ms}{more}{fuel}");
        c.send("POST", &format!("/act/modules?{q}"), &[("content-type", "text/javascript")], Some(src.as_bytes()))
    };
    let r = send("&fuel=20000000000")?;
    deploy_replaced(&if r.status == 501 { send("")? } else { r })
}

fn setup(c: &Client) -> Result<(), String> {
    deploy(c, "conflimit:echo", "", 30_000, ECHO)?;
    deploy(c, "conflimit:spin", "", 30_000, SPIN)?;
    deploy(c, "conflimit:short", "", 200, SPIN)?;
    deploy(c, "conflimit:mark", "", 30_000, MARK)?;
    deploy(c, "conflimit:relay", "&calls=conflimit:spin", 30_000, RELAY)?;
    deploy(c, "conflimit:pass", "&calls=conflimit:spin,conflimit:relay", 30_000, PASS)?;
    deploy(c, "conflimit:twice", "&calls=conflimit:spin", 30_000, TWICE)?;
    let calls = "&calls=conflimit:echo,conflimit:spin,conflimit:short,conflimit:mark,conflimit:relay,conflimit:pass,conflimit:twice";
    deploy(c, "conflimit:probe", calls, 30_000, PROBE)
}

/// What the probe's call of `verb` gave it: the output, or the code. A null `limits` makes a plain call. Fails unless
/// the probe could make another call afterwards.
fn probe(c: &Client, verb: &str, input: &str, limits: serde_json::Value) -> Result<Result<String, String>, String> {
    probe_times(c, 1, verb, input, limits)
}

/// As `probe`, with the same call made up to `times` times, until one fails.
fn probe_times(
    c: &Client,
    times: u32,
    verb: &str,
    input: &str,
    limits: serde_json::Value,
) -> Result<Result<String, String>, String> {
    let q = serde_json::json!({"verb": verb, "input": input, "limits": limits, "times": times}).to_string();
    let r = c.send("POST", "/act/conflimit:probe", &[], Some(q.as_bytes()))?;
    status(&r, 200)?;
    let v: serde_json::Value = serde_json::from_str(&r.body).map_err(|e| format!("{e}: {}", truncate(&r.body)))?;
    if v["after"] != "went on" {
        return Err(format!("the calling verb must go on after the call: {}", truncate(&r.body)));
    }
    match (v["first"]["ok"].as_str(), v["first"]["code"].as_str()) {
        (Some(out), None) => Ok(Ok(out.to_string())),
        (None, Some(code)) => Ok(Err(code.to_string())),
        _ => Err(format!("the probe answered neither an output nor a code: {}", truncate(&r.body))),
    }
}

fn want_code(what: &str, got: Result<String, String>, want: &[&str]) -> Result<(), String> {
    match got {
        Err(code) if want.contains(&code.as_str()) => Ok(()),
        got => Err(format!("{what}: wanted {}, got {got:?}", want.join(" or "))),
    }
}

/// Whether the server takes a compute limit. One that keeps no compute budget for a call tree must refuse it, and
/// one that lists `maxComputeUnits` in discovery keeps one.
fn takes_fuel(c: &Client, listed: bool) -> Result<bool, String> {
    match probe(c, "conflimit:echo", "x", serde_json::json!({"fuel": FUEL}))? {
        Ok(_) => Ok(true),
        Err(code) if code == "unsupported-feature" && !listed => Ok(false),
        got => Err(format!("a compute limit on a small call, with maxComputeUnits listed ({listed}): got {got:?}")),
    }
}

/// A time limit of `ms`, for a call that time will end. A server may keep charging the calling verb for all the compute
/// such a call was granted, so where the server takes a compute limit the call gets one too, far above what it can use.
fn timed(fuel: bool, ms: u32) -> serde_json::Value {
    if fuel {
        serde_json::json!({"fuel": FUEL, "wallMs": ms})
    } else {
        serde_json::json!({"wallMs": ms})
    }
}

/// The core draft: `composition-limits` requires `composition`. Without this, a server that lists the first alone skips
/// every composition check and passes.
pub(crate) fn requires_composition(features: &HashSet<String>) -> Result<(), String> {
    if features.contains(TOKEN) && !features.contains("composition") {
        return Err(format!("{TOKEN} is advertised without composition"));
    }
    Ok(())
}

pub(crate) fn checks(r: &mut Runner, disc: &Resp) {
    if r.features.contains(TOKEN) {
        let features = r.features.clone();
        r.run("CORE/COMPLIMIT-TOKEN", Level::Must, move |_| requires_composition(&features));
    } else {
        r.skip("CORE/COMPLIMIT-TOKEN", "the server does not advertise composition-limits");
    }
    let has_js = disc.body.contains("text/javascript");
    let writes = r.features.contains("object-data-access");
    let listed = serde_json::from_str::<serde_json::Value>(&disc.body)
        .is_ok_and(|v| v["service"]["defaultCapabilities"]["maxComputeUnits"].is_number());
    for id in [
        "OPT/COMPLIMIT-FITS",
        "OPT/COMPLIMIT-FUEL",
        "OPT/COMPLIMIT-TIME",
        "OPT/COMPLIMIT-INVALID",
        "OPT/COMPLIMIT-OWN",
        "OPT/COMPLIMIT-PASSED-ON",
        "OPT/COMPLIMIT-LAST",
    ] {
        if !js_gate(r, has_js, id, TOKEN) {
            continue;
        }
        r.run(id, Level::Optional(TOKEN), |c| {
            setup(c)?;
            let fuel = || takes_fuel(c, listed);
            match id {
                "OPT/COMPLIMIT-FITS" => fits(c, fuel()?),
                "OPT/COMPLIMIT-FUEL" => compute(c, fuel()?, writes),
                "OPT/COMPLIMIT-TIME" => time(c, fuel()?),
                "OPT/COMPLIMIT-INVALID" => invalid(c, fuel()?, writes),
                "OPT/COMPLIMIT-OWN" => own(c, fuel()?),
                "OPT/COMPLIMIT-PASSED-ON" => passed_on(c, fuel()?),
                "OPT/COMPLIMIT-LAST" => last(c, fuel()?),
                other => Err(format!("{other} has no check")),
            }
        });
    }
}

/// A call within its limits answers as a plain call does, and what it does not use stays with the calling verb: the
/// limits of five calls add up to more than the probe has.
fn fits(c: &Client, fuel: bool) -> Result<(), String> {
    let mut limits = vec![serde_json::json!({"wallMs": 20_000})];
    if fuel {
        limits.push(serde_json::json!({"fuel": FUEL}));
        limits.push(serde_json::json!({"fuel": FUEL, "wallMs": 20_000}));
    }
    for l in limits {
        let got = probe_times(c, 5, "conflimit:echo", "within", l.clone())?;
        if got != Ok("within".to_string()) {
            return Err(format!("five calls within {l} must each answer their output: {got:?}"));
        }
    }
    Ok(())
}

/// A compute limit covers the called verb and what that verb calls. A server with no compute budget for the tree
/// refuses it before the called verb runs.
fn compute(c: &Client, fuel: bool, writes: bool) -> Result<(), String> {
    if !fuel {
        return never_ran(c, writes, serde_json::json!({"fuel": FUEL}), "unsupported-feature");
    }
    for verb in ["conflimit:spin", "conflimit:relay"] {
        want_code(verb, probe(c, verb, "", serde_json::json!({"fuel": 100_000_000}))?, &["call-limit"])?;
    }
    Ok(())
}

/// A time limit covers the called verb and what that verb calls. With both limits set, `passed_on` shows which one ended
/// the call.
fn time(c: &Client, fuel: bool) -> Result<(), String> {
    for verb in ["conflimit:spin", "conflimit:relay"] {
        want_code(verb, probe(c, verb, "", timed(fuel, 50))?, &["call-limit"])?;
    }
    Ok(())
}

/// No limit at all, and a limit of zero, are refused before the called verb runs.
fn invalid(c: &Client, fuel: bool, writes: bool) -> Result<(), String> {
    let mut limits = vec![serde_json::json!({}), serde_json::json!({"wallMs": 0})];
    if fuel {
        limits.push(serde_json::json!({"fuel": 0}));
        limits.push(serde_json::json!({"fuel": 0, "wallMs": 20_000}));
    }
    for l in limits {
        never_ran(c, writes, l, "invalid-input")?;
    }
    Ok(())
}

/// The call is refused with `want`, and, where verbs can write, a called verb that writes wrote nothing.
fn never_ran(c: &Client, writes: bool, limits: serde_json::Value, want: &str) -> Result<(), String> {
    if !writes {
        return want_code(&limits.to_string(), probe(c, "conflimit:echo", "x", limits.clone())?, &[want]);
    }
    let json = [("content-type", "application/json")];
    stored(&c.send("PUT", "/act/conflimitmark", &json, Some(b"{}"))?)?;
    let (plain, limited) = (run_uid(), run_uid());
    let ran = |uid: &str| c.send("GET", "/act/conflimitmark", &[], None).map(|r| r.body.contains(uid));
    let got = probe(c, "conflimit:mark", &plain, serde_json::Value::Null)?;
    if got != Ok(plain.clone()) || !ran(&plain)? {
        return Err(format!("a plain call of the marking verb must write its mark: {got:?}"));
    }
    want_code(&limits.to_string(), probe(c, "conflimit:mark", &limited, limits.clone())?, &[want])?;
    if ran(&limited)? {
        return Err(format!("{limits}: the called verb ran before the refusal"));
    }
    Ok(())
}

/// A limit never extends the called verb's own, and meeting its own is not `call-limit`.
fn own(c: &Client, fuel: bool) -> Result<(), String> {
    let got = probe(c, "conflimit:short", "", timed(fuel, 20_000))?;
    want_code("a verb that met its own limit", got, &["timeout", "cpu-budget"])
}

/// `call-limit` describes only the call that was limited: one frame up, and in the response, the limit's own code
/// answers.
fn passed_on(c: &Client, fuel: bool) -> Result<(), String> {
    for verb in ["conflimit:spin", "conflimit:relay"] {
        let q = |limits: serde_json::Value| serde_json::json!({"verb": verb, "limits": limits});
        ends_with(c, "conflimit:pass", &q(timed(fuel, 50)), "timeout", 504)?;
        if fuel {
            ends_with(c, "conflimit:pass", &q(serde_json::json!({"fuel": 100_000_000})), "cpu-budget", 429)?;
        }
    }
    Ok(())
}

/// Of two limits met, the last one names the code, whichever error the verb ends with.
fn last(c: &Client, fuel: bool) -> Result<(), String> {
    let time = timed(fuel, 50);
    if !fuel {
        return ends_with(c, "conflimit:twice", &serde_json::json!([time, time]), "timeout", 504);
    }
    let compute = serde_json::json!({"fuel": 100_000_000});
    ends_with(c, "conflimit:twice", &serde_json::json!([time, compute]), "cpu-budget", 429)?;
    ends_with(c, "conflimit:twice", &serde_json::json!([compute, time]), "timeout", 504)
}

/// `verb` ends with `want`, both for a verb that calls it and for a client.
fn ends_with(c: &Client, verb: &str, input: &serde_json::Value, want: &str, code: u16) -> Result<(), String> {
    let input = &input.to_string();
    want_code(input, probe(c, verb, input, serde_json::Value::Null)?, &[want])?;
    let r = c.send("POST", &format!("/act/{verb}"), &[], Some(input.as_bytes()))?;
    status(&r, code)?;
    match problem_code(&r) {
        got if got == want => Ok(()),
        got => Err(format!("{verb} {input}: wanted restact_code {want}, got {got}")),
    }
}
