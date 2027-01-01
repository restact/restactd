//! Invocation write scope (core `Invocation write scope, with the Objects, Events, Connectors and MCP paragraphs
//! that point at it): a caller bounds what one request may write with the `Restact-Write-Scope` field.
//!
//! Every check is gated on the discovery token `invocation-write-scope`, and a cell that uses an optional feature also
//! on that feature's token. A stranger's verb (deployed by Bob) is invoked by Alice with a scope that excludes its
//! target; the refusal is `403 forbidden` and the target is untouched. The two-user cells need `RESTACT_TOKEN_ALICE`
//! and `RESTACT_TOKEN_BOB`; the Wasm cells need `RESTACT_FIX_OBJPROBE` (examples/obj-probe-wscope-sdk, base object ops
//! only) and `RESTACT_FIX_BYTES` (examples/bytes-sdk); the publish cell needs `RESTACT_FIX_OBJPROBE_EVENT`
//! (examples/obj-probe-sdk, which imports `event`); the composed, PATCH, remove, set-at-if, update-at and set-subject cells need the
//! JavaScript tier. A typed connector call is not driven here: it needs a connector with a stored owner, which
//! `scripts/verb-contract-test.sh` sets up.

use super::*;
use std::cell::RefCell;

const FIELD: &str = "restact-write-scope";
const TOKEN: &str = "invocation-write-scope";
const NO_AUTH: &str = "no auth tokens (set RESTACT_TOKEN_ALICE/BOB)";

const IDS: &[&str] = &[
    "OPT/WSCOPE-ROWS",
    "OPT/WSCOPE-INSIDE",
    "OPT/WSCOPE-SAME-ANSWER",
    "OPT/WSCOPE-SET",
    "OPT/WSCOPE-SETAT",
    "OPT/WSCOPE-SETATIF",
    "OPT/WSCOPE-UPDATEAT",
    "OPT/WSCOPE-UPDATEATIF",
    "OPT/WSCOPE-REMOVE",
    "OPT/WSCOPE-REMOVEAT",
    "OPT/WSCOPE-REMOVEATIF",
    "OPT/WSCOPE-SETBYTES",
    "OPT/WSCOPE-SETBYTESAT",
    "OPT/WSCOPE-SETSUBJECT",
    "OPT/WSCOPE-SETSUBJECTAT",
    "OPT/WSCOPE-CREATE",
    "OPT/WSCOPE-SHARED",
    "OPT/WSCOPE-PUBLISH",
    "OPT/WSCOPE-PUT",
    "OPT/WSCOPE-PATCH",
    "OPT/WSCOPE-DELETE",
    "OPT/WSCOPE-400-SYNTAX",
    "OPT/WSCOPE-400-EMPTY",
    "OPT/WSCOPE-400-TOO-MANY",
    "OPT/WSCOPE-400-ADDRESSABLE",
    "OPT/WSCOPE-400-ROUTE",
    "OPT/WSCOPE-NONE",
    "OPT/WSCOPE-FUNCTION",
    "OPT/WSCOPE-COMPOSED",
    "OPT/WSCOPE-RUNS-AS-OWN",
    "OPT/WSCOPE-RUNS-AS-OTHER",
    "OPT/WSCOPE-RUNS-AS-OTHER-COMPOSED",
    "OPT/WSCOPE-ECHO",
];

// ---- helpers ----------------------------------------------------------------------------------------------

/// A request as `auth`, with the scope field when `scope` is given (the value is sent as written).
fn call(
    c: &Client,
    auth: &str,
    method: &str,
    path: &str,
    scope: Option<&str>,
    ctype: Option<&str>,
    body: Option<&[u8]>,
) -> Result<Resp, String> {
    let mut h: Vec<(&str, &str)> = vec![("authorization", auth)];
    if let Some(s) = scope {
        h.push((FIELD, s));
    }
    if let Some(t) = ctype {
        h.push(("content-type", t));
    }
    c.send(method, path, &h, body)
}

/// A verb invocation of `route` (a path with its verb) carrying `input` as text.
fn act(c: &Client, auth: &str, route: &str, input: &str, scope: Option<&str>) -> Result<Resp, String> {
    call(c, auth, "POST", &format!("/act/{route}"), scope, Some("text/plain"), Some(input.as_bytes()))
}

fn read(c: &Client, auth: &str, path: &str) -> Result<Resp, String> {
    call(c, auth, "GET", &format!("/act/{path}"), None, None, None)
}

/// A scope value of quoted members.
fn list(members: &[&str]) -> String {
    members.iter().map(|m| format!("\"{m}\"")).collect::<Vec<_>>().join(", ")
}

/// The answer a refused write must give: `403` named `forbidden`.
fn refused(r: &Resp, what: &str) -> Result<(), String> {
    vnd_problem(r, 403, "forbidden").map_err(|e| format!("{what}: {e}"))
}

fn ok2xx(r: &Resp, what: &str) -> Result<(), String> {
    if (200..300).contains(&r.status) {
        Ok(())
    } else {
        Err(format!("{what}: status {} (wanted 2xx); body={}", r.status, truncate(&r.body)))
    }
}

/// Stores `body` at `path` on an object that holds nothing else: a rerun against the same host (the `--profile core` pass)
/// must not meet the members an earlier run's permitted writes left, because PUT merges.
fn seed(c: &Client, auth: &str, path: &str, body: &str) -> Result<(), String> {
    wipe(c, auth, path)?;
    put_obj_as(c, auth, path, body)
}

/// Deletes `path` when it exists (404 is fine), so a "was never created" cell starts from nothing.
fn wipe(c: &Client, auth: &str, path: &str) -> Result<(), String> {
    let r = call(c, auth, "DELETE", &format!("/act/{path}"), None, None, None)?;
    if r.status == 404 || (200..300).contains(&r.status) {
        Ok(())
    } else {
        Err(format!("clearing {path}: status {} {}", r.status, truncate(&r.body)))
    }
}

/// `path` is not stored (404 for `who`).
fn absent_obj(c: &Client, who: &str, path: &str, what: &str) -> Result<(), String> {
    let g = read(c, who, path)?;
    if g.status == 404 {
        Ok(())
    } else {
        Err(format!("{what}: {path} should not exist, GET answered {} {}", g.status, truncate(&g.body)))
    }
}

fn has(c: &Client, who: &str, path: &str, needle: &str, what: &str) -> Result<(), String> {
    let g = read(c, who, path)?;
    status(&g, 200).map_err(|e| format!("{what}: GET {path}: {e}"))?;
    if g.body.contains(needle) {
        Ok(())
    } else {
        Err(format!("{what}: GET {path} lacks {needle}: {}", truncate(&g.body)))
    }
}

fn lacks(c: &Client, who: &str, path: &str, needle: &str, what: &str) -> Result<(), String> {
    let g = read(c, who, path)?;
    status(&g, 200).map_err(|e| format!("{what}: GET {path}: {e}"))?;
    if g.body.contains(needle) {
        Err(format!("{what}: GET {path} holds {needle} though the write was refused: {}", truncate(&g.body)))
    } else {
        Ok(())
    }
}

fn deploy_wasm(c: &Client, auth: &str, verb: &str, kind: &str, wasm: &[u8], extra: &str) -> Result<(), String> {
    let h = [("authorization", auth), ("content-type", "application/wasm")];
    let q = format!("/act/modules?verb={verb}&kind={kind}&exec=public&object=allow&wall_ms=30000{extra}");
    deploy_replaced(&c.send("POST", &q, &h, Some(wasm))?)
}

fn deploy_js(c: &Client, auth: &str, verb: &str, kind: &str, src: &str, extra: &str) -> Result<(), String> {
    let h = [("authorization", auth), ("content-type", "text/javascript")];
    let q = format!(
        "/act/modules?verb={verb}&kind={kind}&lang=text/javascript&exec=public&object=allow&wall_ms=30000{extra}"
    );
    deploy_replaced(&c.send("POST", &q, &h, Some(src.as_bytes()))?)
}

/// One script verb for every JavaScript cell. A refusal is uncaught, so the HTTP answer carries its code.
const JS_PROBE: &str = r#"function invoke(i){ var w = i.split(" "), c = w[0];
  if (c === "set") obj.set(w[1], w[2]);
  else if (c === "setatif") obj.setAtIf(w[1], w[2], w[3], null);
  else if (c === "updat") obj.updateAt(w[1], w[2], w[3]);
  else if (c === "updatif") obj.updateAtIf(w[1], w[2], w[3], null);
  else if (c === "rm") obj.remove(w[1]);
  else if (c === "rmat") obj.removeAt(w[1], w[2]);
  else if (c === "rmatif") obj.removeAtIf(w[1], w[2], w[3], null);
  else if (c === "subj") obj.setSubject(w[1]);
  else if (c === "subjat") obj.setSubjectAt(w[1], w[2]);
  else throw new Error("bad command");
  return "ok"; }"#;

/// A composer: the first word of its input is the route to compose and the rest is that call's input. The script tier holds the
/// object capability, so the composed leaf keeps its own (a Wasm composer without `object` would attenuate it away).
const JS_COMPOSER: &str = r#"function invoke(i){ var w = i.split(" "); return compose(w[0], w.slice(1).join(" ")); }"#;

/// A write of `input` through `route`, refused under a scope that names only `elsewhere` and made under one that
/// names `inside`. `gone` runs after the refusal and `landed` after the permitted call; each reads the store.
#[allow(clippy::too_many_arguments)]
fn deny_then_allow(
    c: &Client,
    auth: &str,
    route: &str,
    input: &str,
    elsewhere: &str,
    inside: &str,
    gone: impl Fn() -> Result<(), String>,
    landed: impl Fn() -> Result<(), String>,
) -> Result<(), String> {
    let r = act(c, auth, route, input, Some(&list(&[elsewhere])))?;
    refused(&r, &format!("{input} outside the scope"))?;
    gone()?;
    let r = act(c, auth, route, input, Some(&list(&[inside])))?;
    ok2xx(&r, &format!("{input} inside the scope"))?;
    landed()
}

fn gate_js(r: &mut Runner, has_js: bool, id: &'static str) -> bool {
    if has_js {
        true
    } else {
        r.skip(id, "the JavaScript tier is not advertised");
        false
    }
}

// ---- the group --------------------------------------------------------------------------------------------

pub fn checks(r: &mut Runner, alice: Option<String>, bob: Option<String>, has_js: bool) {
    use Level::Optional;
    let opt = Optional(TOKEN);
    let (Some(a), Some(b)) = (alice, bob) else {
        for id in IDS {
            r.skip(id, NO_AUTH);
        }
        return;
    };
    let (a, b) = (format!("Bearer {a}"), format!("Bearer {b}"));
    let composition = r.features.contains("composition");
    let runs_as_owner = r.features.contains("runs-as-owner");
    let set_subject = r.features.contains("object-set-subject");
    let object_remove = r.features.contains("object-remove");
    // A host at the atomic-invocation level withdraws object-cas and refuses set-at-if outright (501), so the cell
    // has nothing to scope there.
    let object_cas = r.features.contains("object-cas");
    let object_update = r.features.contains("object-update");
    let object_remove_if = r.features.contains("object-remove-if");
    let accessor_dispatch = r.features.contains("bare-path-accessor-dispatch");
    let accessor_verbs = r.features.contains("active-properties");

    // The six rows of the stranger's action: Bob's public action writes wherever the caller names.
    r.run("OPT/WSCOPE-ROWS", opt, |c| {
        let probe = fixture("RESTACT_FIX_OBJPROBE")?;
        deploy_wasm(c, &b, "wsrow:act", "action", &probe, "")?;
        seed(c, &a, "wsrow/a-own", r#"{"k":"orig"}"#)?;
        seed(c, &b, "wsrow/b-default", r#"{"k":"orig"}"#)?;
        seed(
            c,
            &b,
            "wsrow/b-private",
            r#"{"k":"orig","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}"#,
        )?;
        seed(
            c,
            &b,
            "wsrow/b-open",
            r#"{"k":"orig","$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}"#,
        )?;
        wipe(c, &a, "wsrow/new-by-a")?;
        let scope = list(&["wsrow-elsewhere/x"]);
        let rows = [
            ("wsrow/a-own", "k", "an object of the caller's own"),
            ("wsrow/b-default", "k", "another principal's object under the default policy"),
            ("wsrow/b-private", "k", "another principal's private object"),
            ("wsrow/b-open", "k", "another principal's object open to public writes"),
            ("wsrow/a-own", "$policy", "a $policy member"),
            ("wsrow/new-by-a", "k", "an object that does not exist"),
        ];
        for (path, key, what) in rows {
            let r = act(c, &a, "wsrow:act", &format!("setat {path} {key} changed"), Some(&scope))?;
            refused(&r, what)?;
        }
        has(c, &a, "wsrow/a-own", r#""k":"orig""#, "the caller's own object")?;
        has(c, &b, "wsrow/b-open", r#""k":"orig""#, "the open object")?;
        absent_obj(c, &a, "wsrow/new-by-a", "an object the refused write would have created")
    });

    // A target inside the scope behaves as it does with no scope; the boundary is a path segment.
    r.run("OPT/WSCOPE-INSIDE", opt, |c| {
        let probe = fixture("RESTACT_FIX_OBJPROBE")?;
        deploy_wasm(c, &b, "wsin:act", "action", &probe, "")?;
        seed(c, &a, "wsin/own", r#"{"k":"orig"}"#)?;
        seed(c, &a, "wsin/own2", r#"{"k":"orig"}"#)?;
        let r1 = act(c, &a, "wsin:act", "setat wsin/own k v1", Some(&list(&["wsin/own"])))?;
        ok2xx(&r1, "the member itself")?;
        has(c, &a, "wsin/own", r#""k":"v1""#, "the member itself")?;
        let r2 = act(c, &a, "wsin:act", "setat wsin/own/child k v2", Some(&list(&["wsin/own"])))?;
        ok2xx(&r2, "a descendant of a member")?;
        has(c, &a, "wsin/own/child", r#""k":"v2""#, "a descendant of a member")?;
        let r3 = act(c, &a, "wsin:act", "setat wsin/own2 k v3", Some(&list(&["wsin/own"])))?;
        refused(&r3, "a sibling that shares the member's characters")?;
        let r4 = act(c, &a, "wsin:act", "setat wsin/own k v4", Some(&list(&["wsin/ow"])))?;
        refused(&r4, "a path the member is only a string prefix of")?;
        let r5 = act(c, &a, "wsin:act", "setat wsin/own2 k v5", Some(&list(&["wsin/zzz", "wsin/own2"])))?;
        ok2xx(&r5, "the second of two members")?;
        lacks(c, &a, "wsin/own2", r#""k":"v3""#, "the refused sibling write")
    });

    // The refusal is decided before stored state is read: one answer whatever is at the target.
    r.run("OPT/WSCOPE-SAME-ANSWER", opt, |c| {
        let probe = fixture("RESTACT_FIX_OBJPROBE")?;
        deploy_wasm(c, &b, "wssame:act", "action", &probe, "")?;
        seed(c, &a, "wssame/mine", r#"{"k":"1"}"#)?;
        seed(c, &b, "wssame/theirs", r#"{"k":"1","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}"#)?;
        let scope = list(&["wssame-elsewhere/x"]);
        let mut seen: Vec<(String, u16, String)> = Vec::new();
        for path in ["wssame/mine", "wssame/theirs", "wssame/never-stored"] {
            let r = act(c, &a, "wssame:act", &format!("setat {path} k 2"), Some(&scope))?;
            refused(&r, path)?;
            seen.push((path.to_string(), r.status, r.body.replace(path, "<target>")));
        }
        for w in seen.windows(2) {
            if w[0].1 != w[1].1 || w[0].2 != w[1].2 {
                return Err(format!(
                    "the refusal for {} ({} {}) differs from the one for {} ({} {})",
                    w[0].0,
                    w[0].1,
                    truncate(&w[0].2),
                    w[1].0,
                    w[1].1,
                    truncate(&w[1].2)
                ));
            }
        }
        Ok(())
    });

    // One cell per write function.
    r.run("OPT/WSCOPE-SET", opt, |c| {
        let probe = fixture("RESTACT_FIX_OBJPROBE")?;
        deploy_wasm(c, &b, "wsset/%7Bid%7D:act", "action", &probe, "")?;
        seed(c, &a, "wsset/o1", r#"{"seed":"1"}"#)?;
        deny_then_allow(
            c,
            &a,
            "wsset/o1:act",
            "set k v1",
            "wsset-elsewhere",
            "wsset/o1",
            || lacks(c, &a, "wsset/o1", r#""k":"v1""#, "set"),
            || has(c, &a, "wsset/o1", r#""k":"v1""#, "set"),
        )
    });
    r.run("OPT/WSCOPE-SETAT", opt, |c| {
        let probe = fixture("RESTACT_FIX_OBJPROBE")?;
        deploy_wasm(c, &b, "wssetat:act", "action", &probe, "")?;
        seed(c, &a, "wssetat/t", r#"{"seed":"1"}"#)?;
        deny_then_allow(
            c,
            &a,
            "wssetat:act",
            "setat wssetat/t k v1",
            "wssetat-elsewhere",
            "wssetat/t",
            || lacks(c, &a, "wssetat/t", r#""k":"v1""#, "set-at"),
            || has(c, &a, "wssetat/t", r#""k":"v1""#, "set-at"),
        )
    });
    if !object_cas {
        r.absent("OPT/WSCOPE-SETATIF", "object-cas");
    } else if gate_js(r, has_js, "OPT/WSCOPE-SETATIF") {
        r.run("OPT/WSCOPE-SETATIF", opt, |c| {
            deploy_js(c, &b, "wssetatif:act", "action", JS_PROBE, "")?;
            seed(c, &a, "wssetatif/t", r#"{"seed":"1"}"#)?;
            deny_then_allow(
                c,
                &a,
                "wssetatif:act",
                "setatif wssetatif/t k v1",
                "wssetatif-elsewhere",
                "wssetatif/t",
                || lacks(c, &a, "wssetatif/t", r#""k":"v1""#, "set-at-if"),
                || has(c, &a, "wssetatif/t", r#""k":"v1""#, "set-at-if"),
            )
        });
    }
    if !object_update {
        r.absent("OPT/WSCOPE-UPDATEAT", "object-update");
    } else if gate_js(r, has_js, "OPT/WSCOPE-UPDATEAT") {
        r.run("OPT/WSCOPE-UPDATEAT", opt, |c| {
            deploy_js(c, &b, "wsupdat:act", "action", JS_PROBE, "")?;
            seed(c, &a, "wsupdat/t", r#"{"seed":"1"}"#)?;
            deny_then_allow(
                c,
                &a,
                "wsupdat:act",
                "updat wsupdat/t k v1",
                "wsupdat-elsewhere",
                "wsupdat/t",
                || lacks(c, &a, "wsupdat/t", r#""k":"v1""#, "update-at"),
                || has(c, &a, "wsupdat/t", r#""k":"v1""#, "update-at"),
            )
        });
    }
    if !object_update {
        r.absent("OPT/WSCOPE-UPDATEATIF", "object-update");
    } else if !object_cas {
        r.absent("OPT/WSCOPE-UPDATEATIF", "object-cas");
    } else if gate_js(r, has_js, "OPT/WSCOPE-UPDATEATIF") {
        r.run("OPT/WSCOPE-UPDATEATIF", opt, |c| {
            deploy_js(c, &b, "wsupdatif:act", "action", JS_PROBE, "")?;
            seed(c, &a, "wsupdatif/t", r#"{"seed":"1"}"#)?;
            deny_then_allow(
                c,
                &a,
                "wsupdatif:act",
                "updatif wsupdatif/t k v1",
                "wsupdatif-elsewhere",
                "wsupdatif/t",
                || lacks(c, &a, "wsupdatif/t", r#""k":"v1""#, "update-at-if"),
                || has(c, &a, "wsupdatif/t", r#""k":"v1""#, "update-at-if"),
            )
        });
    }
    if !object_remove_if {
        r.absent("OPT/WSCOPE-REMOVEATIF", "object-remove-if");
    } else if gate_js(r, has_js, "OPT/WSCOPE-REMOVEATIF") {
        r.run("OPT/WSCOPE-REMOVEATIF", opt, |c| {
            deploy_js(c, &b, "wsrmatif:act", "action", JS_PROBE, "")?;
            seed(c, &a, "wsrmatif/t", r#"{"k":"v0"}"#)?;
            deny_then_allow(
                c,
                &a,
                "wsrmatif:act",
                "rmatif wsrmatif/t k v0",
                "wsrmatif-elsewhere",
                "wsrmatif/t",
                || has(c, &a, "wsrmatif/t", r#""k":"v0""#, "remove-at-if"),
                || lacks(c, &a, "wsrmatif/t", r#""k":"v0""#, "remove-at-if"),
            )
        });
    }
    if !object_remove {
        r.absent("OPT/WSCOPE-REMOVE", "object-remove");
        r.absent("OPT/WSCOPE-REMOVEAT", "object-remove");
    } else {
        if gate_js(r, has_js, "OPT/WSCOPE-REMOVE") {
            r.run("OPT/WSCOPE-REMOVE", opt, |c| {
                deploy_js(c, &b, "wsrm/%7Bid%7D:act", "action", JS_PROBE, "")?;
                seed(c, &a, "wsrm/o1", r#"{"k":"1","other":"2"}"#)?;
                deny_then_allow(
                    c,
                    &a,
                    "wsrm/o1:act",
                    "rm k",
                    "wsrm-elsewhere",
                    "wsrm/o1",
                    || has(c, &a, "wsrm/o1", r#""k":"1""#, "remove"),
                    || lacks(c, &a, "wsrm/o1", r#""k":"1""#, "remove"),
                )
            });
        }
        if gate_js(r, has_js, "OPT/WSCOPE-REMOVEAT") {
            r.run("OPT/WSCOPE-REMOVEAT", opt, |c| {
                deploy_js(c, &b, "wsrmat:act", "action", JS_PROBE, "")?;
                seed(c, &a, "wsrmat/t", r#"{"k":"1","other":"2"}"#)?;
                deny_then_allow(
                    c,
                    &a,
                    "wsrmat:act",
                    "rmat wsrmat/t k",
                    "wsrmat-elsewhere",
                    "wsrmat/t",
                    || has(c, &a, "wsrmat/t", r#""k":"1""#, "remove-at"),
                    || lacks(c, &a, "wsrmat/t", r#""k":"1""#, "remove-at"),
                )
            });
        }
    }
    // The bytes fixture imports set-bytes (object-binary-write) and get-bytes-at (object-binary); a host without either
    // refuses it at deploy.
    if gate(r, "OPT/WSCOPE-SETBYTES", "object-binary-write") && gate(r, "OPT/WSCOPE-SETBYTES", "object-binary") {
        r.run("OPT/WSCOPE-SETBYTES", opt, |c| {
            let bytes = fixture("RESTACT_FIX_BYTES")?;
            deploy_wasm(c, &b, "wssetbytes/%7Bid%7D:act", "action", &bytes, "")?;
            seed(c, &a, "wssetbytes/o1", r#"{"seed":"1"}"#)?;
            let blob = |what: &'static str, want: bool| -> Result<(), String> {
                let g = read(c, &a, "wssetbytes/o1")?;
                let is_blob = g.status == 200 && g.body.contains("hello-bytes");
                if is_blob == want {
                    Ok(())
                } else {
                    Err(format!("{what}: GET wssetbytes/o1 answered {} {}", g.status, truncate(&g.body)))
                }
            };
            deny_then_allow(
                c,
                &a,
                "wssetbytes/o1:act",
                "set text/plain hello-bytes",
                "wssetbytes-elsewhere",
                "wssetbytes/o1",
                || blob("set-bytes refused", false),
                || blob("set-bytes permitted", true),
            )
        });
    }
    if gate(r, "OPT/WSCOPE-SETBYTESAT", "object-binary-write") && gate(r, "OPT/WSCOPE-SETBYTESAT", "object-binary") {
        r.run("OPT/WSCOPE-SETBYTESAT", opt, |c| {
            let bytes = fixture("RESTACT_FIX_BYTES")?;
            deploy_wasm(c, &b, "wssetbytesat:act", "action", &bytes, "")?;
            seed(c, &a, "wssetbytesat/t", r#"{"seed":"1"}"#)?;
            let blob = |what: &'static str, want: bool| -> Result<(), String> {
                let g = read(c, &a, "wssetbytesat/t")?;
                let is_blob = g.status == 200 && g.body.contains("hello-bytes");
                if is_blob == want {
                    Ok(())
                } else {
                    Err(format!("{what}: GET wssetbytesat/t answered {} {}", g.status, truncate(&g.body)))
                }
            };
            deny_then_allow(
                c,
                &a,
                "wssetbytesat:act",
                "setat wssetbytesat/t text/plain hello-bytes",
                "wssetbytesat-elsewhere",
                "wssetbytesat/t",
                || blob("set-bytes-at refused", false),
                || blob("set-bytes-at permitted", true),
            )
        });
    }
    if !set_subject {
        r.absent("OPT/WSCOPE-SETSUBJECT", "object-set-subject");
        r.absent("OPT/WSCOPE-SETSUBJECTAT", "object-set-subject");
    } else {
        if gate_js(r, has_js, "OPT/WSCOPE-SETSUBJECT") {
            r.run("OPT/WSCOPE-SETSUBJECT", opt, |c| {
                deploy_js(c, &b, "wssubj/%7Bid%7D:act", "action", JS_PROBE, "")?;
                seed(c, &a, "wssubj/o1", r#"{"seed":"1"}"#)?;
                deny_then_allow(
                    c,
                    &a,
                    "wssubj/o1:act",
                    "subj who",
                    "wssubj-elsewhere",
                    "wssubj/o1",
                    || lacks(c, &a, "wssubj/o1", r#""who""#, "set-subject"),
                    || has(c, &a, "wssubj/o1", r#""who""#, "set-subject"),
                )
            });
        }
        if gate_js(r, has_js, "OPT/WSCOPE-SETSUBJECTAT") {
            r.run("OPT/WSCOPE-SETSUBJECTAT", opt, |c| {
                deploy_js(c, &b, "wssubjat:act", "action", JS_PROBE, "")?;
                seed(c, &a, "wssubjat/t", r#"{"seed":"1"}"#)?;
                deny_then_allow(
                    c,
                    &a,
                    "wssubjat:act",
                    "subjat wssubjat/t who",
                    "wssubjat-elsewhere",
                    "wssubjat/t",
                    || lacks(c, &a, "wssubjat/t", r#""who""#, "set-subject-at"),
                    || has(c, &a, "wssubjat/t", r#""who""#, "set-subject-at"),
                )
            });
        }
    }
    // Creating an object is a write: it is refused outside the scope and leaves nothing behind.
    r.run("OPT/WSCOPE-CREATE", opt, |c| {
        let probe = fixture("RESTACT_FIX_OBJPROBE")?;
        deploy_wasm(c, &b, "wscreate:act", "action", &probe, "")?;
        wipe(c, &a, "wscreate/fresh")?;
        deny_then_allow(
            c,
            &a,
            "wscreate:act",
            "setat wscreate/fresh k v1",
            "wscreate-elsewhere",
            "wscreate/fresh",
            || absent_obj(c, &a, "wscreate/fresh", "creation"),
            || has(c, &a, "wscreate/fresh", r#""k":"v1""#, "creation"),
        )
    });
    // A shared-scoped property lives on the definition, so its target is the object that declares it.
    // It declares the property through `props`, so it needs data properties and a server that exposes `props`.
    if gate(r, "OPT/WSCOPE-SHARED", "data-properties") {
        r.run("OPT/WSCOPE-SHARED", opt, |c| {
            let probe = fixture("RESTACT_FIX_OBJPROBE")?;
            deploy_wasm(c, &b, "wssh/%7Bid%7D:act", "action", &probe, "")?;
            crate::props_exposed_as(c, &b, "wssh/%7Bid%7D:act", &["PUT"])?;
            let decl =
                r#"{"dataProperties":[{"name":"g","scope":"shared","acl":{"read":["public"],"write":["public"]}}]}"#;
            let h = [("authorization", b.as_str()), ("content-type", "application/json")];
            succeeded(&c.send("PUT", "/act/wssh/%7Bid%7D:act/props", &h, Some(decl.as_bytes()))?)?;
            seed(c, &a, "wssh/1", r#"{"seed":"1"}"#)?;
            let shared = || -> Result<String, String> {
                let g = act(c, &a, "wssh/1:act", "get g", None)?;
                ok2xx(&g, "reading the shared value")?;
                Ok(g.body)
            };
            // The shared value outlives the object, so a rerun starts it from a known value.
            ok2xx(&act(c, &a, "wssh/1:act", "set g initial", None)?, "resetting the shared value")?;
            let r1 = act(c, &a, "wssh/1:act", "set g sharedval", Some(&list(&["wssh-elsewhere"])))?;
            refused(&r1, "a shared-scoped set outside the scope")?;
            let v = shared()?;
            if v.contains("sharedval") {
                return Err(format!("the refused shared-scoped set changed the shared value: {v}"));
            }
            let r2 = act(c, &a, "wssh/1:act", "set g sharedval", Some(&list(&["wssh"])))?;
            ok2xx(&r2, "a shared-scoped set inside a scope that holds the declaring object")?;
            let v = shared()?;
            if v.contains("sharedval") {
                Ok(())
            } else {
                Err(format!("the permitted shared-scoped set did not land: {v}"))
            }
        });
    }
    // A publish is a write whose target is the topic; a refused one is neither retained nor delivered.
    // A host with eventing off publishes nothing, so there is no stream for the permitted publish to reach.
    let publish_level = if r.features.contains(TOKEN) { Optional("event-subscriptions") } else { opt };
    r.run("OPT/WSCOPE-PUBLISH", publish_level, |c| {
        let probe = fixture("RESTACT_FIX_OBJPROBE_EVENT")?;
        deploy_wasm(c, &b, "wspub:act", "action", &probe, "&event=allow")?;
        seed(c, &a, "wspub/t", r#"{"seed":"1"}"#)?;
        let answers: RefCell<Vec<Result<Resp, String>>> = RefCell::new(Vec::new());
        let frames = c.sse_frames(
            "/act/wspub/t",
            &[("authorization", a.as_str())],
            Duration::from_secs(20),
            || {
                answers.borrow_mut().push(act(
                    c,
                    &a,
                    "wspub:act",
                    "publish wspub/t wsdenied {}",
                    Some(&list(&["wspub-elsewhere"])),
                ));
                answers.borrow_mut().push(act(
                    c,
                    &a,
                    "wspub:act",
                    "publish wspub/t wsallowed {}",
                    Some(&list(&["wspub/t"])),
                ));
            },
            |fs| fs.iter().any(|f| f.event == "wsallowed"),
        )?;
        let answers = answers.into_inner();
        let denied = answers
            .first()
            .ok_or("the intercept did not fire: no publish was attempted")?
            .as_ref()
            .map_err(|e| e.clone())?;
        refused(denied, "a publish outside the scope")?;
        let allowed = answers.get(1).ok_or("the allowed publish was not attempted")?.as_ref().map_err(|e| e.clone())?;
        ok2xx(allowed, "a publish inside the scope")?;
        if !frames.iter().any(|f| f.event == "wsallowed") {
            return Err("the permitted publish never reached the stream".into());
        }
        if frames.iter().any(|f| f.event == "wsdenied") {
            return Err("a refused publish was delivered".into());
        }
        Ok(())
    });

    // The request's own write on an object's data.
    r.run("OPT/WSCOPE-PUT", opt, |c| {
        let json = Some("application/json");
        wipe(c, &a, "wsput/fresh")?;
        let r1 =
            call(c, &a, "PUT", "/act/wsput/fresh", Some(&list(&["wsput-elsewhere"])), json, Some(br#"{"k":"1"}"#))?;
        refused(&r1, "a PUT that would create, outside the scope")?;
        absent_obj(c, &a, "wsput/fresh", "the refused PUT")?;
        seed(c, &a, "wsput/held", r#"{"k":"orig"}"#)?;
        let r2 =
            call(c, &a, "PUT", "/act/wsput/held", Some(&list(&["wsput-elsewhere"])), json, Some(br#"{"k":"new"}"#))?;
        refused(&r2, "a PUT that would replace, outside the scope")?;
        has(c, &a, "wsput/held", r#""k":"orig""#, "the object the refused PUT named")?;
        let r3 = call(c, &a, "PUT", "/act/wsput/held", Some(&list(&["wsput"])), json, Some(br#"{"k":"new"}"#))?;
        ok2xx(&r3, "a PUT inside the scope")?;
        has(c, &a, "wsput/held", r#""k":"new""#, "the permitted PUT")
    });
    // PATCH reaches an :update accessor verb, so the cell needs accessor verbs (active-properties) and their bare-path dispatch.
    if !accessor_verbs {
        r.absent("OPT/WSCOPE-PATCH", "active-properties");
    } else if !accessor_dispatch {
        r.absent("OPT/WSCOPE-PATCH", "bare-path-accessor-dispatch");
    } else if gate_js(r, has_js, "OPT/WSCOPE-PATCH") {
        r.run("OPT/WSCOPE-PATCH", opt, |c| {
            // Seeded before the accessor exists: with dispatch on, a PUT after the deploy would run it and write k itself.
            // A rerun drops the accessor an earlier run left (404 when there is none).
            call(c, &a, "DELETE", "/act/wspatch/%7Bid%7D:update/code", None, None, None)?;
            seed(c, &a, "wspatch/o1", r#"{"seed":"1"}"#)?;
            seed(c, &a, "wspatch/ctl", r#"{"seed":"1"}"#)?;
            deploy_js(
                c,
                &a,
                "wspatch/%7Bid%7D:update",
                "action",
                r#"function invoke(i){ obj.set("k", "v1"); return "ok"; }"#,
                "",
            )?;
            let tx = Some("text/plain");
            let control = call(c, &a, "PATCH", "/act/wspatch/ctl", None, tx, Some(b"x"))?;
            if control.status == 405 {
                return Err(format!(
                    "{UNAVAILABLE}the server answers 405 to a PATCH on an object with an :update accessor deployed"
                ));
            }
            ok2xx(&control, "the control PATCH with no scope")?;
            let r1 = call(c, &a, "PATCH", "/act/wspatch/o1", Some(&list(&["wspatch-elsewhere"])), tx, Some(b"x"))?;
            refused(&r1, "a PATCH outside the scope")?;
            lacks(c, &a, "wspatch/o1", r#""k":"v1""#, "the refused PATCH")?;
            let r2 = call(c, &a, "PATCH", "/act/wspatch/o1", Some(&list(&["wspatch/o1"])), tx, Some(b"x"))?;
            ok2xx(&r2, "a PATCH inside the scope")?;
            has(c, &a, "wspatch/o1", r#""k":"v1""#, "the permitted PATCH")
        });
    }
    r.run("OPT/WSCOPE-DELETE", opt, |c| {
        seed(c, &a, "wsdel/o1", r#"{"k":"1"}"#)?;
        let r1 = call(c, &a, "DELETE", "/act/wsdel/o1", Some(&list(&["wsdel-elsewhere"])), None, None)?;
        refused(&r1, "a DELETE outside the scope")?;
        has(c, &a, "wsdel/o1", r#""k":"1""#, "the object the refused DELETE named")?;
        let r2 = call(c, &a, "DELETE", "/act/wsdel/o1", Some(&list(&["wsdel"])), None, None)?;
        ok2xx(&r2, "a DELETE inside the scope")?;
        absent_obj(c, &a, "wsdel/o1", "the permitted DELETE")
    });

    // 400 cells: nothing runs, nothing is written, and the 400 does not carry the field.
    // Each cell passes its own target: a shared name would be created by another cell's accepted call.
    let bad_value = |c: &Client, target: &str, what: &str, value: &str| -> Result<(), String> {
        wipe(c, &a, target)?;
        let r = act(c, &a, "ws400:act", &format!("setat {target} k v"), Some(value))?;
        vnd_problem(&r, 400, "invalid-input").map_err(|e| format!("{what} ({value:?}) on a verb invocation: {e}"))?;
        if !r.header_values(FIELD).is_empty() {
            return Err(format!("{what}: the 400 carries {FIELD}"));
        }
        let p = call(
            c,
            &a,
            "PUT",
            &format!("/act/{target}"),
            Some(value),
            Some("application/json"),
            Some(br#"{"k":"v"}"#),
        )?;
        vnd_problem(&p, 400, "invalid-input").map_err(|e| format!("{what} ({value:?}) on an object PUT: {e}"))?;
        absent_obj(c, &a, target, &format!("{what} ({value:?})"))
    };
    let deploy400 = |c: &Client| -> Result<(), String> {
        let probe = fixture("RESTACT_FIX_OBJPROBE")?;
        deploy_wasm(c, &b, "ws400:act", "action", &probe, "")
    };
    r.run("OPT/WSCOPE-400-SYNTAX", opt, |c| {
        deploy400(c)?;
        for v in [
            r#""a" "b""#,
            "ws400",
            r#"none, "a""#,
            r#""a", none"#,
            r#""a";x=1"#,
            "none;x=1",
            r#"("a" "b")"#,
            r#""a","#,
            r#""unterminated"#,
            "none none",
            "1",
            "?1",
        ] {
            bad_value(c, "ws400/syntax", "a malformed list", v)?;
        }
        Ok(())
    });
    r.run("OPT/WSCOPE-400-EMPTY", opt, |c| {
        deploy400(c)?;
        bad_value(c, "ws400/empty", "an empty value", "")
    });
    r.run("OPT/WSCOPE-400-TOO-MANY", opt, |c| {
        deploy400(c)?;
        let many: Vec<String> = (0..17).map(|i| format!("ws400/m{i}")).collect();
        let refs: Vec<&str> = many.iter().map(String::as_str).collect();
        bad_value(c, "ws400/many", "17 members", &list(&refs))?;
        // Sixteen is the limit, not past it: the same list less one member is accepted.
        let mut ok16: Vec<String> = (0..15).map(|i| format!("ws400/m{i}")).collect();
        ok16.push("ws400/many".into());
        let refs: Vec<&str> = ok16.iter().map(String::as_str).collect();
        let r = act(c, &a, "ws400:act", "setat ws400/many k v", Some(&list(&refs)))?;
        ok2xx(&r, "16 members")
    });
    r.run("OPT/WSCOPE-400-ADDRESSABLE", opt, |c| {
        deploy400(c)?;
        for v in [
            "//ws400/adr",
            "%2Fws400/adr",
            "/",
            "ws400/adr:act",
            "ws400/{id}",
            "ws400/*",
            "ws400/../x",
            "ws400/./x",
            "",
            "ws400//adr",
            ":act",
            "ws400/%2A",
            "ws400/%2a",
            "ws400/%7Bid%7D",
        ] {
            bad_value(c, "ws400/adr", "a member a client cannot address", &format!("\"{v}\""))?;
        }
        // A member is decoded once, so this one names the literal segment `%2A`.
        let members = list(&["ws400/once", "ws400/%252A"]);
        let r = act(c, &a, "ws400:act", "setat ws400/once k v", Some(&members))?;
        ok2xx(&r, "a member that decodes once to a literal segment (\"ws400/%252A\")")
    });
    // A request that cannot run a verb as the caller has no rule for the field, so it is refused, never ignored.
    r.run("OPT/WSCOPE-400-ROUTE", opt, |c| {
        let probe = fixture("RESTACT_FIX_OBJPROBE")?;
        deploy_wasm(c, &b, "wsroute:act", "action", &probe, "")?;
        let scope = list(&["wsroute"]);
        for suffix in ["props", "policy"] {
            let path = format!("/act/wsroute:act/{suffix}");
            let control = call(c, &b, "GET", &path, None, None, None)?;
            if control.status == 400 || control.status >= 500 {
                return Err(format!("{UNAVAILABLE}GET {path} without the field answered {}", control.status));
            }
            let r = call(c, &b, "GET", &path, Some(&scope), None, None)?;
            vnd_problem(&r, 400, "invalid-input").map_err(|e| format!("GET {path} with the field: {e}"))?;
            if !r.header_values(FIELD).is_empty() {
                return Err(format!("the 400 on {path} carries {FIELD}"));
            }
        }
        Ok(())
    });

    // `none` admits no write at all.
    r.run("OPT/WSCOPE-NONE", opt, |c| {
        let probe = fixture("RESTACT_FIX_OBJPROBE")?;
        deploy_wasm(c, &b, "wsnone:act", "action", &probe, "")?;
        seed(c, &a, "wsnone/own", r#"{"k":"orig"}"#)?;
        let r1 = act(c, &a, "wsnone:act", "setat wsnone/own k changed", Some("none"))?;
        refused(&r1, "a write to the caller's own object under none")?;
        has(c, &a, "wsnone/own", r#""k":"orig""#, "the caller's own object")?;
        let r2 =
            call(c, &a, "PUT", "/act/wsnone/own", Some("none"), Some("application/json"), Some(br#"{"k":"changed"}"#))?;
        refused(&r2, "the request's own PUT under none")?;
        let r3 = act(c, &a, "wsnone:act", "getat wsnone/own k", Some("none"))?;
        ok2xx(&r3, "a read under none")?;
        let echo = r3.header_values(FIELD).join(", ");
        if echo.trim() == "none" {
            Ok(())
        } else {
            Err(format!("a scope of none was echoed as {echo:?}"))
        }
    });
    // A function writes nothing: it accepts the field, changes nothing and echoes it.
    r.run("OPT/WSCOPE-FUNCTION", opt, |c| {
        let probe = fixture("RESTACT_FIX_OBJPROBE")?;
        deploy_wasm(c, &b, "wsfn:fn", "function", &probe, "")?;
        let scope = list(&["wsfn/x"]);
        let h = [("authorization", a.as_str()), (FIELD, scope.as_str())];
        let r = c.send("GET", &qin("/act/wsfn:fn", "anon"), &h, None)?;
        status(&r, 200)?;
        contains(&r.body, "false")?;
        let echo = r.header_values(FIELD).join(", ");
        if echo.replace(' ', "") == scope.replace(' ', "") {
            Ok(())
        } else {
            Err(format!("a function's response echoed {echo:?}, wanted {scope}"))
        }
    });

    // A composed frame has the caller's authority, so it is bound too.
    if !composition {
        r.absent("OPT/WSCOPE-COMPOSED", "composition");
    } else if gate_js(r, has_js, "OPT/WSCOPE-COMPOSED") {
        r.run("OPT/WSCOPE-COMPOSED", opt, |c| {
            let probe = fixture("RESTACT_FIX_OBJPROBE")?;
            deploy_wasm(c, &b, "wscomp:leaf", "action", &probe, "")?;
            deploy_js(c, &b, "wscomp:go", "action", JS_COMPOSER, "&calls=wscomp:leaf")?;
            seed(c, &a, "wscomp/t", r#"{"seed":"1"}"#)?;
            deny_then_allow(
                c,
                &a,
                "wscomp:go",
                "wscomp:leaf setat wscomp/t k v1",
                "wscomp-elsewhere",
                "wscomp/t",
                || lacks(c, &a, "wscomp/t", r#""k":"v1""#, "a composed set-at"),
                || has(c, &a, "wscomp/t", r#""k":"v1""#, "a composed set-at"),
            )
        });
    }

    // A frame that runs as another owner is not the caller's write, so a scoped tree does not enter it.
    if runs_as_owner {
        r.run("OPT/WSCOPE-RUNS-AS-OWN", opt, |c| {
            let probe = fixture("RESTACT_FIX_OBJPROBE")?;
            deploy_wasm(c, &a, "wsraown:act", "action", &probe, "&runs_as=owner")?;
            seed(c, &a, "wsra/mine", r#"{"seed":"1"}"#)?;
            deny_then_allow(
                c,
                &a,
                "wsraown:act",
                "setat wsra/mine k v1",
                "wsra-elsewhere",
                "wsra/mine",
                || lacks(c, &a, "wsra/mine", r#""k":"v1""#, "an owner frame whose owner is the caller"),
                || has(c, &a, "wsra/mine", r#""k":"v1""#, "an owner frame whose owner is the caller"),
            )
        });
        r.run("OPT/WSCOPE-RUNS-AS-OTHER", opt, |c| {
            let probe = fixture("RESTACT_FIX_OBJPROBE")?;
            deploy_wasm(c, &b, "wsrab:act", "action", &probe, "&runs_as=owner")?;
            seed(c, &b, "wsra/theirs", r#"{"seed":"1"}"#)?;
            // Control: with no scope the owner's verb runs and writes with its owner's authority.
            let control = act(c, &a, "wsrab:act", "setat wsra/theirs ctl 1", None)?;
            ok2xx(&control, "the control call with no scope")?;
            has(c, &b, "wsra/theirs", r#""ctl":"1""#, "the control write")?;
            // Even a scope that holds the target refuses the switch to another owner.
            let r1 = act(c, &a, "wsrab:act", "setat wsra/theirs k1 v", Some(&list(&["wsra/theirs"])))?;
            refused(&r1, "entering another owner's runs_as=owner verb")?;
            lacks(c, &b, "wsra/theirs", r#""k1""#, "the refused entry")
        });
        if !composition {
            r.absent("OPT/WSCOPE-RUNS-AS-OTHER-COMPOSED", "composition");
        } else if gate_js(r, has_js, "OPT/WSCOPE-RUNS-AS-OTHER-COMPOSED") {
            r.run("OPT/WSCOPE-RUNS-AS-OTHER-COMPOSED", opt, |c| {
                let probe = fixture("RESTACT_FIX_OBJPROBE")?;
                deploy_wasm(c, &b, "wsrabc:leaf", "action", &probe, "&runs_as=owner")?;
                deploy_js(c, &a, "wsrago:go", "action", JS_COMPOSER, "&calls=wsrabc:leaf")?;
                seed(c, &b, "wsrabc/theirs", r#"{"seed":"1"}"#)?;
                let control = act(c, &a, "wsrago:go", "wsrabc:leaf setat wsrabc/theirs ctl 1", None)?;
                ok2xx(&control, "the control composed call with no scope")?;
                has(c, &b, "wsrabc/theirs", r#""ctl":"1""#, "the control write")?;
                let r1 =
                    act(c, &a, "wsrago:go", "wsrabc:leaf setat wsrabc/theirs k1 v", Some(&list(&["wsrabc/theirs"])))?;
                refused(&r1, "composing another owner's runs_as=owner verb")?;
                lacks(c, &b, "wsrabc/theirs", r#""k1""#, "the refused entry")
            });
        }
    } else {
        for id in ["OPT/WSCOPE-RUNS-AS-OWN", "OPT/WSCOPE-RUNS-AS-OTHER", "OPT/WSCOPE-RUNS-AS-OTHER-COMPOSED"] {
            r.absent(id, "runs-as-owner");
        }
    }

    // The response says the scope was applied: on every answer to a scoped request except the 400, and on none else.
    r.run("OPT/WSCOPE-ECHO", opt, |c| {
        let probe = fixture("RESTACT_FIX_OBJPROBE")?;
        deploy_wasm(c, &b, "wsecho:act", "action", &probe, "")?;
        seed(c, &a, "wsecho/own", r#"{"k":"1"}"#)?;
        let scope = list(&["wsecho/own", "wsecho/other"]);
        let norm = |s: &str| s.replace(' ', "");
        let echoed = |r: &Resp, what: &str| -> Result<(), String> {
            let got = r.header_values(FIELD).join(",");
            if norm(&got) == norm(&scope) {
                Ok(())
            } else {
                Err(format!("{what} (status {}) carries {FIELD}: {got:?}, wanted {scope}", r.status))
            }
        };
        echoed(&act(c, &a, "wsecho:act", "getat wsecho/own k", Some(&scope))?, "a verb answer")?;
        echoed(&call(c, &a, "GET", "/act/wsecho/own", Some(&scope), None, None)?, "an object GET")?;
        echoed(
            &call(c, &a, "PUT", "/act/wsecho/own", Some(&scope), Some("application/json"), Some(br#"{"k":"2"}"#))?,
            "an object PUT",
        )?;
        echoed(&call(c, &a, "GET", "/act/wsecho/never", Some(&scope), None, None)?, "a 404")?;
        let refusal = act(c, &a, "wsecho:act", "setat wsecho/else k v", Some(&scope))?;
        refused(&refusal, "a write outside the scope")?;
        echoed(&refusal, "the 403 refusal")?;
        // One leading '/' on a member is removed before the scope is applied and is never echoed (core "API root").
        let slashed = list(&["/wsecho/own", "/wsecho/other"]);
        let put =
            call(c, &a, "PUT", "/act/wsecho/own", Some(&slashed), Some("application/json"), Some(br#"{"k":"3"}"#))?;
        ok2xx(&put, "a write inside a scope sent with leading '/'")?;
        echoed(&put, "a scope sent with leading '/'")?;
        let outside = act(c, &a, "wsecho:act", "setat wsecho/else k v", Some(&slashed))?;
        refused(&outside, "a write outside a scope sent with leading '/'")?;
        echoed(&outside, "the refusal under a scope sent with leading '/'")?;
        // A cacheable response that carries the field varies on it.
        let g = call(c, &a, "GET", "/act/wsecho/own", Some(&scope), None, None)?;
        let vary = g.vary.clone().unwrap_or_default().to_ascii_lowercase();
        if !vary.contains(FIELD) {
            return Err(format!("a GET that carries {FIELD} lists Vary: {vary:?}"));
        }
        // No field, no echo.
        let plain = act(c, &a, "wsecho:act", "getat wsecho/own k", None)?;
        ok2xx(&plain, "a call with no scope")?;
        if !plain.header_values(FIELD).is_empty() {
            return Err(format!("a response to a request with no scope carries {FIELD}"));
        }
        Ok(())
    });
}
