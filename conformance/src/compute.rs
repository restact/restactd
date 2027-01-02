//! Per-call compute disclosure. An unauthorized request still gets the ordinary verb answer.

use super::*;

const ASK: (&str, &str) = ("prefer", "restact-compute-units");
const USED: &str = "restact-compute-units";

fn report(r: &Resp, code: u16, expected: bool) -> Result<(), String> {
    status(r, code)?;
    let values = r.header_values(USED);
    if !expected {
        return if values.is_empty() { Ok(()) } else { Err(format!("unexpected {USED}")) };
    }
    if !matches!(&values[..], [n] if n.bytes().all(|b| b.is_ascii_digit()) && n.parse::<u64>().is_ok()) {
        return Err(format!("wanted one unsigned decimal {USED}, got {values:?}"));
    }
    if !matches!(&r.header_values("cache-control")[..], [value] if value.trim().eq_ignore_ascii_case("no-store")) {
        return Err(format!("{USED} must replace cache directives with no-store"));
    }
    Ok(())
}

pub fn checks(r: &mut Runner, disc: &Resp, alice: Option<&str>, bob: Option<&str>) {
    let (Some(a), Some(b)) = (alice, bob) else {
        r.skip("OPT/COMPUTE", "needs Alice and Bob");
        r.skip("OPT/COMPUTE-TREE", "needs Alice and Bob");
        return;
    };
    let (a, b) = (format!("Bearer {a}"), format!("Bearer {b}"));
    let owner = ("authorization", a.as_str());
    let other = ("authorization", b.as_str());
    // A server may measure scripts but not Wasm components (restact-js#1148).
    let js = json_of(disc)["service"]["acceptedSourceLanguages"]
        .as_array()
        .is_some_and(|a| a.iter().any(|l| l == "text/javascript"));
    let media = ("content-type", if js { "text/javascript" } else { "application/wasm" });
    let opt = Level::Optional("invocation-compute-units");
    r.run("OPT/COMPUTE", opt, |c| {
        let src = if js { br#"function invoke(i){ return i; }"#.to_vec() } else { fixture("RESTACT_FIX_WC")? };
        let route = format!("meter{}:count", run_uid());
        let url = format!("/act/modules?verb={route}&kind=function&exec=public&wall_ms=30000");
        deployed(&route, &c.send("POST", &url, &[owner, media], Some(&src))?)?;
        let path = format!("/act/{route}?input=one%20two");
        let plain = c.send("GET", &path, &[owner], None)?;
        report(&plain, 200, false)?;
        let tag = plain.etag.ok_or("missing function validator")?;
        for prefer in ["restact-compute-units=1", r#"example="a, restact-compute-units, b""#] {
            report(&c.send("GET", &path, &[owner, ("prefer", prefer)], None)?, 200, false)?;
        }
        report(&c.send("HEAD", &path, &[owner, ("prefer", "wait=1, RESTACT-COMPUTE-UNITS")], None)?, 200, true)?;
        let measured = c.send("GET", &path, &[owner, ASK], None)?;
        report(&measured, 200, true)?;
        if measured.body != plain.body || measured.etag.as_ref() != Some(&tag) {
            return Err("asking changed the body or validator".into());
        }
        for (who, show) in [(owner, true), (other, false)] {
            report(&c.send("GET", &path, &[who, ASK, ("if-none-match", &tag)], None)?, 304, show)?;
        }
        report(&c.send("GET", &path, &[other, ASK], None)?, 200, false)?;
        report(&c.send("GET", &path, &[owner, ASK, ("if-match", "\"miss\"")], None)?, 412, false)
    });
    if gate(r, "OPT/COMPUTE-TREE", "composition") {
        let switch = if r.features.contains("runs-as-owner") { "&runs_as=owner" } else { "" };
        r.run("OPT/COMPUTE-TREE", opt, |c| {
            let src = if js {
                // The same "call <route> <input>" and "echo <text>" commands as the demo component.
                br#"function invoke(i) {
                    const words = i.split(" ");
                    if (words[0] === "call") return compose(words[1], words.slice(2).join(" "));
                    return words.slice(1).join(" ");
                }"#
                .to_vec()
            } else {
                fixture("RESTACT_FIX_DEMO")?
            };
            let id = run_uid();
            let foreign = format!("meterb{id}:other");
            let child = format!("metera{id}:child");
            let root = format!("metera{id}:root");
            for (who, route, extra) in [
                (other, &foreign, switch.to_string()),
                (owner, &child, format!("&calls={foreign}")),
                (owner, &root, format!("&calls={child}")),
            ] {
                let url = format!("/act/modules?verb={route}&kind=action&exec=public&wall_ms=30000{extra}");
                deployed(route, &c.send("POST", &url, &[who, media], Some(&src))?)?;
            }
            let call = |who, input: &str| c.send("POST", &format!("/act/{root}"), &[who, ASK], Some(input.as_bytes()));
            report(&call(owner, &format!("call {child} echo own"))?, 200, true)?;
            let input = format!("call {child} call {foreign} echo other");
            for who in [owner, other] {
                let result = call(who, &input)?;
                report(&result, 200, false)?;
                contains(&result.body, "other")?;
            }
            if let Some(op) = std::env::var("RESTACT_TOKEN_OPERATOR").ok().filter(|s| !s.is_empty()) {
                report(&call(("authorization", &format!("Bearer {op}")), &input)?, 200, true)?;
            }
            Ok(())
        });
    }
}
