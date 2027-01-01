//! Per-call compute disclosure. An unauthorized request still gets the ordinary verb answer.

use super::*;

const ASK: (&str, &str) = ("restact-want-compute", "?1");
const USED: &str = "restact-compute-used";

fn report(r: &Resp, code: u16, expected: bool) -> Result<(), String> {
    status(r, code)?;
    let values = r.header_values(USED);
    if !expected {
        return if values.is_empty() { Ok(()) } else { Err(format!("unexpected {USED}")) };
    }
    if !matches!(&values[..], [n] if n.bytes().all(|b| b.is_ascii_digit()) && n.parse::<u64>().is_ok_and(|v| v > 0)) {
        return Err(format!("wanted one positive {USED}, got {values:?}"));
    }
    if !r
        .header_values("cache-control")
        .iter()
        .flat_map(|h| h.split(','))
        .any(|v| v.trim().eq_ignore_ascii_case("no-store"))
    {
        return Err(format!("{USED} without no-store"));
    }
    Ok(())
}

pub fn checks(r: &mut Runner, alice: Option<&str>, bob: Option<&str>) {
    let (Some(a), Some(b)) = (alice, bob) else {
        r.skip("OPT/COMPUTE", "needs Alice and Bob");
        r.skip("OPT/COMPUTE-TREE", "needs Alice and Bob");
        return;
    };
    let (a, b) = (format!("Bearer {a}"), format!("Bearer {b}"));
    let owner = ("authorization", a.as_str());
    let other = ("authorization", b.as_str());
    let wasm = ("content-type", "application/wasm");
    let opt = Level::Optional("compute-used");
    r.run("OPT/COMPUTE", opt, |c| {
        let wc = fixture("RESTACT_FIX_WC")?;
        let route = format!("meter{}:count", run_uid());
        let url = format!("/act/modules?verb={route}&kind=function&exec=public");
        deployed(&route, &c.send("POST", &url, &[owner, wasm], Some(&wc))?)?;
        let path = format!("/act/{route}?input=one%20two");
        let plain = c.send("GET", &path, &[owner], None)?;
        report(&plain, 200, false)?;
        let tag = plain.etag.ok_or("missing function validator")?;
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
            let demo = fixture("RESTACT_FIX_DEMO")?;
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
                deployed(route, &c.send("POST", &url, &[who, wasm], Some(&demo))?)?;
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
