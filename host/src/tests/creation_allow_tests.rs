//! `RESTACT_CREATION_ALLOW` (ADR-0085 D8): who may create an object where no governing anchor reaches the path.
//!
//! Every gate case runs on [`backends`] (Mem, Fs and, under `--features postgres` with
//! `RESTACT_DATABASE_URL`, PostgreSQL). The `set-bytes` cells need the obj-probe artifact and skip without it.
//!
//! Run with `cargo test -p restactd --lib creation_allow`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};

use crate::store::Attrs;
use crate::tests::anchor_create_race_tests::Seals;
use crate::tests::anchored_definitions_tests::{raw, raw_send, R};
use crate::tests::grants_tests::{backends, token, token_with, Backend};
use crate::tests::hidden_size_cap_tests::{answer, differ, leaves, untouched};
use crate::tests::path_depth_tests::{have_probe, name, report, rig_with, scratch, spec, Rig, Verb, JSON};
use crate::wasm_exec::{NativeCtx, NativeHandler, WasmtimeExecutor};

const HIDING: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
const TEXT: &str = "text/plain";

/// Gives the executor the creation list read from `value`, as a server or worker holding that value would.
/// Every case sets the list here.
fn allow(exec: &mut WasmtimeExecutor, value: &str) {
    exec.set_creation_allow(crate::policy::allow_list_or_nobody("RESTACT_CREATION_ALLOW", Some(value.as_ref())));
}

fn listed(b: &Backend, value: &str, atomic: bool) -> Rig {
    rig_with(b.store.clone(), atomic, None, None, |e| allow(e, value))
}

fn refusal_text(path: &str) -> String {
    format!("creating '{path}' is limited to the accounts the operator allows (RESTACT_CREATION_ALLOW)")
}

/// The list's refusal of `path`: the data plane's `403`, or a verb's object error in its answer.
fn refused(r: &R, path: &str) -> bool {
    let text = refusal_text(path);
    let problem =
        r.status == StatusCode::FORBIDDEN && r.json["restact_code"] == "forbidden" && r.json["detail"] == text.as_str();
    problem || r.text.lines().any(|l| l == format!("ERR:forbidden:{text}"))
}

fn brief(r: &R) -> String {
    format!("{} {}", r.status, r.text.chars().take(240).collect::<String>())
}

/// A verb answered, and no line of it is an error.
fn clean(r: &R) -> bool {
    r.status.is_success() && !r.text.contains("ERR:")
}

async fn put(rig: &Rig, who: Option<&str>, path: &str) -> R {
    raw(&rig.st, "PUT", &format!("/act/{path}"), who, Some(JSON), r#"{"k":"v"}"#).await
}

async fn run(rig: &Rig, who: Option<&str>, route: &str, ops: &str) -> R {
    raw(&rig.st, "POST", &format!("/act/{route}"), who, Some(TEXT), &format!("multi\n{ops}")).await
}

fn row(owner: Option<&str>, policy: Option<&str>) -> Attrs {
    let mut a = Attrs::from([("h".to_string(), Value::from("v"))]);
    if let Some(o) = owner {
        a.insert("$owner".into(), Value::from(o));
    }
    if let Some(p) = policy {
        a.insert("$policy".into(), Value::from(p));
    }
    a
}

fn seed(rig: &Rig, path: &str, attrs: &Attrs) {
    rig.st.store.put_attrs(path, attrs).expect("seed");
}

// ---- every write that creates ------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Channel {
    PutJson,
    PutBinary,
    Set,
    SetAt,
    SetBytes,
    SetBytesAt,
    Seal,
    CreateAccessor,
    Mcp,
}

const CHANNELS: [Channel; 9] = [
    Channel::PutJson,
    Channel::PutBinary,
    Channel::Set,
    Channel::SetAt,
    Channel::SetBytes,
    Channel::SetBytesAt,
    Channel::Seal,
    Channel::CreateAccessor,
    Channel::Mcp,
];

impl Channel {
    fn needs_guest(self) -> bool {
        matches!(self, Channel::SetBytes | Channel::SetBytesAt)
    }

    /// A verb call an anonymous caller may make.
    fn anonymous_verb(self) -> bool {
        !matches!(self, Channel::PutJson | Channel::PutBinary | Channel::Seal | Channel::CreateAccessor)
    }

    async fn send(self, rig: &Rig, who: Option<&str>, root: &str, home: &str, path: &str) -> R {
        match self {
            Channel::PutJson => put(rig, who, path).await,
            Channel::PutBinary => raw(&rig.st, "PUT", &format!("/act/{path}"), who, Some(TEXT), "bytes").await,
            Channel::Set => run(rig, who, &format!("{path}:run"), "set k v").await,
            Channel::SetAt => run(rig, who, &format!("{home}/x:run"), &format!("setat {path} k v")).await,
            Channel::SetBytes => run(rig, who, &format!("{path}:bytes"), "setbytes text/plain x").await,
            Channel::SetBytesAt => {
                run(rig, who, &format!("{home}/x:bytes"), &format!("setbytesat {path} text/plain x")).await
            }
            Channel::Seal => {
                raw(&rig.st, "POST", &format!("/act/{path}:seal"), who, Some(JSON), r#"{"value":"v"}"#).await
            }
            Channel::CreateAccessor => {
                let body = format!("multi\nsetat {path} k v");
                raw(&rig.st, "POST", &format!("/act/{root}"), who, Some(TEXT), &body).await
            }
            Channel::Mcp => mcp_set_at(rig, who, home, path).await,
        }
    }
}

/// `call_action` on `/mcp`; the text of the tool result is returned with the verb's lines unescaped.
async fn mcp_set_at(rig: &Rig, who: Option<&str>, home: &str, path: &str) -> R {
    let args = json!({ "route": format!("{home}/x:run"), "input": format!("multi\nsetat {path} k v") });
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "call_action", "arguments": args}});
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, JSON)
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25");
    if let Some(t) = who {
        req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let req = req.body(Body::from(body.to_string())).expect("request");
    let resp = tower::ServiceExt::oneshot(crate::build_router(rig.st.clone(), Vec::new()), req).await.expect("mcp");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let text = v["result"]["content"][0]["text"].as_str().map_or_else(|| v.to_string(), str::to_string);
    R { status, text, json: v }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_creating_write_asks_the_list() {
    let wasm = have_probe();
    let mut failures = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let (root, home) = (name("cl"), name("hm"));
            let _scratch = (scratch(&b, &root), scratch(&b, &home));
            let ok_name = name("yes");
            let (ok, no) = (token(&ok_name), token(&name("no")));
            let mount = format!("{root}/secrets/{{name}}");
            let mut rig = rig_with(b.store.clone(), atomic, Some(&mount), None, |e| {
                allow(e, &format!("sub:{ok_name}"));
                e.pin_secret_seal(&mount);
            });
            let st = Arc::get_mut(&mut rig.st).expect("state not shared yet");
            st.mcp_enabled = true;
            st.secrets_backend = Some(Arc::new(Seals::default()));
            for pattern in [format!("{root}/{{id}}"), format!("{home}/{{id}}")] {
                Verb::Native.deploy_as(&rig, &pattern, "run", spec(&rig.owner)).await;
                if let Some(w) = wasm.as_deref() {
                    Verb::Guest(w).deploy_as(&rig, &pattern, "bytes", spec(&rig.owner)).await;
                }
            }
            Verb::Native.deploy_as(&rig, &root, "create", spec(&rig.owner)).await;

            for (i, channel) in CHANNELS.into_iter().enumerate() {
                if channel.needs_guest() && wasm.is_none() {
                    continue;
                }
                let cell = format!("[{} atomic={atomic}] {channel:?}", b.name);
                let dir = if channel == Channel::Seal { format!("{root}/secrets") } else { root.clone() };

                let mut callers = vec![("unlisted", Some(no.as_str()))];
                if channel.anonymous_verb() {
                    callers.push(("anonymous", None));
                }
                for (who, tok) in callers {
                    let path = format!("{dir}/c{i}{who}");
                    let backend_writes = rig.seals.puts.load(Ordering::SeqCst);
                    let got = channel.send(&rig, tok, &root, &home, &path).await;
                    if !refused(&got, &path) {
                        failures.push(format!("{cell}, {who}: wanted the list's refusal, got {}", brief(&got)));
                    }
                    if !rig.stored(&path).is_empty() {
                        failures.push(format!("{cell}, {who}: the object was created"));
                    }
                    if rig.seals.puts.load(Ordering::SeqCst) != backend_writes {
                        failures.push(format!("{cell}, {who}: the secrets backend was written"));
                    }
                }

                let path = format!("{dir}/c{i}listed");
                let got = channel.send(&rig, Some(&ok), &root, &home, &path).await;
                if !clean(&got) || rig.stored(&path).is_empty() {
                    failures.push(format!("{cell}, listed: wanted the object created, got {}", brief(&got)));
                }
            }
        }
    }
    report(failures);
}

#[tokio::test(flavor = "multi_thread")]
async fn each_kind_of_matcher_admits() {
    let mut failures = Vec::new();
    for b in backends() {
        let root = name("km");
        let _scratch = scratch(&b, &root);
        let sub = name("named");
        let value = format!("sub:{sub}, role:editor,group:eng,scope:make,claim:dept=eng");
        let rig = listed(&b, &value, false);
        let other = name("other");
        let admitted = [
            ("sub", token(&sub)),
            ("role", token_with(&other, json!({"roles": ["editor"]}))),
            ("group", token_with(&other, json!({"groups": ["eng"]}))),
            ("scope", token_with(&other, json!({"scope": "make"}))),
            ("claim", token_with(&other, json!({"dept": "eng"}))),
        ];
        for (kind, tok) in &admitted {
            let path = format!("{root}/yes-{kind}");
            let got = put(&rig, Some(tok), &path).await;
            if got.status != StatusCode::CREATED {
                failures.push(format!("[{}] {kind}: {}", b.name, brief(&got)));
            }
        }
        let near = token_with(
            &other,
            json!({"roles": ["eng"], "groups": ["editor"], "scope": "makes", "dept": "ops", "sub2": sub}),
        );
        let path = format!("{root}/near");
        let got = put(&rig, Some(&near), &path).await;
        if !refused(&got, &path) || !rig.stored(&path).is_empty() {
            failures.push(format!("[{}] near misses: {}", b.name, brief(&got)));
        }

        // `public` admits every caller; an anonymous data-plane write keeps its 401.
        let rig = listed(&b, "public", false);
        let got = put(&rig, Some(&token(&other)), &format!("{root}/pub")).await;
        if got.status != StatusCode::CREATED {
            failures.push(format!("[{}] public: {}", b.name, brief(&got)));
        }
        let got = put(&rig, None, &format!("{root}/anon")).await;
        if got.status != StatusCode::UNAUTHORIZED {
            failures.push(format!("[{}] anonymous PUT: {}", b.name, brief(&got)));
        }
    }
    report(failures);
}

/// The operator's ancestor-claim signal exempts from the ancestor guard only.
#[tokio::test(flavor = "multi_thread")]
async fn the_operator_signal_does_not_pass_the_list() {
    let mut failures = Vec::new();
    for b in backends() {
        let root = name("op");
        let _scratch = scratch(&b, &root);
        let op = name("operator");
        let mut rig = listed(&b, "sub:somebody", false);
        Arc::get_mut(&mut rig.st).expect("state not shared yet").reown_policy =
            Some(vec![crate::policy::Subject::Sub(op.clone())]);
        let path = format!("{root}/x");
        let req = Request::builder()
            .method("PUT")
            .uri(format!("/act/{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {}", token(&op)))
            .header(header::CONTENT_TYPE, JSON)
            .header(crate::ancestry_guard::SIGNAL_HEADER, crate::ancestry_guard::SIGNAL_VALUE)
            .body(Body::from(r#"{"k":"v"}"#))
            .expect("request");
        let got = raw_send(&rig.st, req).await;
        if !refused(&got, &path) || !rig.stored(&path).is_empty() {
            failures.push(format!("[{}] {}", b.name, brief(&got)));
        }
    }
    report(failures);
}

// ---- where the list is not asked ---------------------------------------------------------------------

/// Below a governing anchor its `write` policy decides alone; a stored parent that governs nothing does not.
#[tokio::test(flavor = "multi_thread")]
async fn below_an_anchor_the_list_changes_nothing() {
    let mut failures = Vec::new();
    for b in backends() {
        let (root, plain) = (name("an"), name("pl"));
        let _scratch = (scratch(&b, &root), scratch(&b, &plain));
        let (inside, outside) = (name("inside"), name("onlist"));
        let rig = listed(&b, &format!("sub:{outside}"), false);
        let anchor = format!(r#"{{"inherit":true,"read":["public"],"write":["sub:{inside}"],"delete":["owner"]}}"#);
        seed(&rig, &root, &row(Some("someone"), Some(&anchor)));
        let open = r#"{"read":["public"],"write":["public"],"delete":["owner"]}"#;
        seed(&rig, &plain, &row(Some("someone"), Some(open)));

        let path = format!("{root}/by-anchor");
        let got = put(&rig, Some(&token(&inside)), &path).await;
        if got.status != StatusCode::CREATED {
            failures.push(format!("[{}] unlisted, admitted by the anchor: {}", b.name, brief(&got)));
        }
        let path = format!("{root}/by-list");
        let got = put(&rig, Some(&token(&outside)), &path).await;
        let detail = got.json["detail"].as_str().unwrap_or_default();
        if got.status != StatusCode::FORBIDDEN || !detail.contains("governed prefix") || !rig.stored(&path).is_empty() {
            failures.push(format!("[{}] listed, refused by the anchor: {}", b.name, brief(&got)));
        }
        let path = format!("{plain}/child");
        let got = put(&rig, Some(&token(&inside)), &path).await;
        if !refused(&got, &path) || !rig.stored(&path).is_empty() {
            failures.push(format!("[{}] unlisted, below a parent that is no anchor: {}", b.name, brief(&got)));
        }
    }
    report(failures);
}

#[tokio::test(flavor = "multi_thread")]
async fn with_inheritance_off_the_list_decides_below_a_stored_parent_too() {
    let mut failures = Vec::new();
    for b in backends() {
        let root = name("ih");
        let _scratch = scratch(&b, &root);
        let (inside, outside) = (name("inside"), name("onlist"));
        let value = format!("sub:{outside}");
        let mut rig = rig_with(b.store.clone(), false, None, None, |e| {
            e.set_policy_inheritance(false);
            allow(e, &value);
        });
        Arc::get_mut(&mut rig.st).expect("state not shared yet").policy_inheritance = false;
        let anchor = format!(r#"{{"inherit":true,"read":["public"],"write":["sub:{inside}"],"delete":["owner"]}}"#);
        seed(&rig, &root, &row(Some("someone"), Some(&anchor)));

        let path = format!("{root}/a");
        let got = put(&rig, Some(&token(&inside)), &path).await;
        if !refused(&got, &path) || !rig.stored(&path).is_empty() {
            failures.push(format!("[{}] unlisted: {}", b.name, brief(&got)));
        }
        let got = put(&rig, Some(&token(&outside)), &format!("{root}/b")).await;
        if got.status != StatusCode::CREATED {
            failures.push(format!("[{}] listed: {}", b.name, brief(&got)));
        }
    }
    report(failures);
}

/// `{home}/{id}:both`: one child deletes the path and a second one then sets it, in one call. The body is
/// `bound <path>` (both children bound to the path) or `at <path>`.
fn register_delete_then_set(rig: &Rig, home: &str) {
    let other = format!("{home}/x:run");
    let both: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        let input = String::from_utf8_lossy(ctx.input()).into_owned();
        let (how, path) = input.split_once(' ').expect("two words");
        let (route, delete, set) = if how == "bound" {
            (format!("{path}:run"), "delete".to_string(), "set k v".to_string())
        } else {
            (other.clone(), format!("deleteat {path}"), format!("setat {path} k v"))
        };
        let mut out = ctx.compose(&route, format!("multi\n{delete}").into_bytes())?;
        out.push(b'\n');
        out.extend(ctx.compose(&route, format!("multi\n{set}").into_bytes())?);
        Ok(out)
    });
    let mut s = spec(&rig.owner);
    s.granted_compose = true;
    s.allowed_calls = std::collections::HashSet::from(["*:run".to_string()]);
    rig.exec.register_native_verb(&format!("{home}/{{id}}:both"), s, both);
}

/// A stored object, owned or not, takes its writes; a creation after a delete is a creation.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_birth_of_an_object_is_asked_about() {
    let mut failures = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let (root, home) = (name("sto"), name("hm"));
            let _scratch = (scratch(&b, &root), scratch(&b, &home));
            let (bob_name, ok_name) = (name("bob"), name("onlist"));
            let (bob, ok) = (token(&bob_name), token(&ok_name));
            let rig = listed(&b, &format!("sub:{ok_name}"), atomic);
            for pattern in [format!("{root}/{{id}}"), format!("{home}/{{id}}")] {
                Verb::Native.deploy_as(&rig, &pattern, "run", spec(&rig.owner)).await;
            }
            register_delete_then_set(&rig, &home);
            let cell = format!("[{} atomic={atomic}]", b.name);

            for (what, owner) in [("owned", Some(bob_name.as_str())), ("ownerless", None)] {
                let path = format!("{root}/{what}-put");
                seed(&rig, &path, &row(owner, None));
                let got = put(&rig, Some(&bob), &path).await;
                if !got.status.is_success() {
                    failures.push(format!("{cell} PUT of a stored {what} object: {}", brief(&got)));
                }
                let path = format!("{root}/{what}-set");
                seed(&rig, &path, &row(owner, None));
                let got = run(&rig, Some(&bob), &format!("{path}:run"), "set k v").await;
                if !clean(&got) {
                    failures.push(format!("{cell} bound set on a stored {what} object: {}", brief(&got)));
                }
            }

            let path = format!("{root}/gone");
            seed(&rig, &path, &row(Some(&bob_name), None));
            let got = raw(&rig.st, "DELETE", &format!("/act/{path}"), Some(&bob), None, "").await;
            assert!(got.status.is_success(), "{cell} control: the delete: {}", brief(&got));
            let got = put(&rig, Some(&bob), &path).await;
            if !refused(&got, &path) {
                failures.push(format!("{cell} PUT after a delete: {}", brief(&got)));
            }

            for (who, tok, owner, admitted) in [("unlisted", &bob, &bob_name, false), ("listed", &ok, &ok_name, true)] {
                for bound in [false, true] {
                    let path = format!("{root}/again-{who}-{bound}");
                    seed(&rig, &path, &row(Some(owner), None));
                    let body = format!("{} {path}", if bound { "bound" } else { "at" });
                    let got = raw(&rig.st, "POST", &format!("/act/{home}/x:both"), Some(tok), Some(TEXT), &body).await;
                    let right = if admitted { clean(&got) } else { refused(&got, &path) };
                    if !right {
                        failures.push(format!("{cell} delete then set, bound={bound}, {who}: {}", brief(&got)));
                    }
                }
            }
        }
    }
    report(failures);
}

/// A free path and an object the caller may neither read nor write get one answer from an unlisted caller; so do
/// paths below them.
#[tokio::test(flavor = "multi_thread")]
async fn a_free_path_and_an_unreadable_object_are_answered_alike() {
    let wasm = have_probe();
    let mut failures = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let (root, home) = (name("al"), name("hm"));
            let _scratch = (scratch(&b, &root), scratch(&b, &home));
            let bob = token(&name("bob"));
            let mount = format!("{root}/secrets/{{name}}");
            let mut rig = rig_with(b.store.clone(), atomic, Some(&mount), None, |e| {
                allow(e, &format!("sub:{}", name("somebody")));
                e.pin_secret_seal(&mount);
            });
            Arc::get_mut(&mut rig.st).expect("state not shared yet").secrets_backend = Some(Arc::new(Seals::default()));
            let patterns = [format!("{root}/{{id}}"), format!("{root}/{{id}}/c"), format!("{home}/{{id}}")];
            for pattern in &patterns {
                Verb::Native.deploy_as(&rig, pattern, "run", spec(&rig.owner)).await;
            }
            // A guest's deployment makes its own object, so only the two patterns with an id are used.
            for pattern in [&patterns[0], &patterns[2]] {
                if let Some(w) = wasm.as_deref() {
                    Verb::Guest(w).deploy_as(&rig, pattern, "bytes", spec(&rig.owner)).await;
                }
            }
            for (channel, below) in [
                (Channel::PutJson, false),
                (Channel::PutBinary, false),
                (Channel::Set, false),
                (Channel::SetAt, false),
                (Channel::SetBytes, false),
                (Channel::SetBytesAt, false),
                (Channel::Seal, false),
                (Channel::PutJson, true),
                (Channel::PutBinary, true),
                (Channel::Set, true),
                (Channel::SetAt, true),
            ] {
                if channel.needs_guest() && wasm.is_none() {
                    continue;
                }
                let cell = format!("[{} atomic={atomic}] {channel:?} below={below}", b.name);
                let dir = if channel == Channel::Seal { format!("{root}/secrets") } else { root.clone() };
                let [absent, hidden, _] = leaves(&dir);
                let stored = row(Some("someone"), Some(HIDING));
                seed(&rig, &hidden, &stored);
                let mut answers = Vec::new();
                for object in [&absent, &hidden] {
                    let path = &if below { format!("{object}/c") } else { object.clone() };
                    let (method, uri, ctype, body) = match channel {
                        Channel::PutJson => ("PUT", format!("/act/{path}"), JSON, r#"{"k":"v"}"#.to_string()),
                        Channel::PutBinary => ("PUT", format!("/act/{path}"), TEXT, "bytes".to_string()),
                        Channel::Set => ("POST", format!("/act/{path}:run"), TEXT, "multi\nset k v".to_string()),
                        Channel::SetBytes => {
                            ("POST", format!("/act/{path}:bytes"), TEXT, "multi\nsetbytes text/plain x".to_string())
                        }
                        Channel::SetBytesAt => (
                            "POST",
                            format!("/act/{home}/x:bytes"),
                            TEXT,
                            format!("multi\nsetbytesat {path} text/plain x"),
                        ),
                        Channel::Seal => ("POST", format!("/act/{path}:seal"), JSON, r#"{"value":"v"}"#.to_string()),
                        _ => ("POST", format!("/act/{home}/x:run"), TEXT, format!("multi\nsetat {path} k v")),
                    };
                    answers.push(answer(&rig, &bob, path, (method, &uri, ctype, body), false).await);
                    if below && !rig.stored(path).is_empty() {
                        failures.push(format!("{cell}: stored below {object}"));
                    }
                }
                let said = refusal_text("{p}");
                if !answers[0].body.contains(&said) {
                    failures.push(format!("{cell}, free path: {}", answers[0].brief()));
                }
                differ(&cell, "unreadable object", &answers[0], &answers[1], &mut failures);
                if !rig.stored(&absent).is_empty() {
                    failures.push(format!("{cell}: stored at the free path"));
                }
                untouched(&rig, &cell, &hidden, &stored, &mut failures);
            }
        }
    }
    report(failures);
}

// ---- who is judged -----------------------------------------------------------------------------------

/// A `runs_as=owner` verb writes with the owner's subject alone, so only `sub:` (or `public`) admits it.
#[tokio::test(flavor = "multi_thread")]
async fn a_runs_as_owner_verb_is_judged_by_the_owners_subject() {
    let mut failures = Vec::new();
    for b in backends() {
        for by_role in [false, true] {
            let (root, home) = (name("ra"), name("hm"));
            let _scratch = (scratch(&b, &root), scratch(&b, &home));
            let owner = name("owner");
            let value = if by_role { "role:editor".to_string() } else { format!("sub:{owner}") };
            let rig = listed(&b, &value, false);
            let mut s = spec(&owner);
            s.runs_as_owner = true;
            Verb::Native.deploy_as(&rig, &format!("{home}/{{id}}"), "mine", s).await;
            let editor = json!({"roles": ["editor"]});
            let callers = [("caller", token_with(&name("bob"), editor.clone())), ("owner", token_with(&owner, editor))];
            for (who, tok) in &callers {
                let cell = format!("[{} list by role={by_role}] called by the {who}", b.name);
                let path = format!("{root}/{who}");
                let got = run(&rig, Some(tok), &format!("{home}/x:mine"), &format!("setat {path} k v")).await;
                let right = if by_role {
                    // The same person is admitted writing in person.
                    let own = put(&rig, Some(tok), &format!("{root}/{who}-direct")).await;
                    refused(&got, &path) && rig.stored(&path).is_empty() && own.status == StatusCode::CREATED
                } else {
                    clean(&got) && rig.stored(&path).get("$owner").and_then(Value::as_str) == Some(owner.as_str())
                };
                if !right {
                    failures.push(format!("{cell}: {}", brief(&got)));
                }
            }
        }
    }
    report(failures);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hook_is_judged_by_the_registrants_subject() {
    let mut failures = Vec::new();
    for b in backends() {
        for by_role in [false, true] {
            let (root, home) = (name("hk"), name("hm"));
            let _scratch = (scratch(&b, &root), scratch(&b, &home));
            let owner = name("owner");
            let value = if by_role { "role:editor".to_string() } else { format!("sub:{owner}") };
            let rig = listed(&b, &value, false);
            let made = format!("{home}/made");
            let said: Arc<Mutex<Option<Result<(), String>>>> = Arc::default();
            let (target, record) = (made.clone(), said.clone());
            let hook: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
                let wrote = ctx.set_at(&target, "k", "v").map_err(|e| format!("{}:{}", e.code, e.message));
                *record.lock().unwrap() = Some(wrote);
                Ok(Vec::new())
            });
            rig.exec.register_native_verb(&format!("{root}/{{id}}:onCreate"), spec(&owner), hook);

            let tok = token_with(&owner, json!({"roles": ["editor"]}));
            let got = put(&rig, Some(&tok), &format!("{root}/h")).await;
            let cell = format!("[{} list by role={by_role}]", b.name);
            assert_eq!(got.status, StatusCode::CREATED, "{cell} control: the triggering write: {}", brief(&got));
            let wrote = said.lock().unwrap().clone().unwrap_or_else(|| panic!("{cell}: the hook did not run"));
            let right = if by_role {
                wrote == Err(format!("forbidden:{}", refusal_text(&made))) && rig.stored(&made).is_empty()
            } else {
                wrote == Ok(()) && !rig.stored(&made).is_empty()
            };
            if !right {
                failures.push(format!("{cell}: the hook's write: {wrote:?}"));
            }
        }
    }
    report(failures);
}

/// A value no server starts with: a worker that reads one admits nobody, whoever the good entries name.
#[tokio::test(flavor = "multi_thread")]
async fn a_value_that_cannot_be_parsed_admits_nobody() {
    let who = name("named");
    let tok = token_with(&who, json!({"roles": ["editor"]}));
    let good = format!("sub:{who}");
    let mut values: Vec<String> =
        ["", " ", ",", "owner", "prop:x", "readers:a", "sub:", "sub:anonymous", "sub: anonymous", "claim:x", "x"]
            .map(str::to_string)
            .to_vec();
    values.extend(
        ["bogus", "owner", "sub:", "sub:anonymous", "role: editor", "claim:dept= eng"]
            .map(|bad| format!("{good},role:editor,{bad}")),
    );
    let mut failures = Vec::new();
    for b in backends() {
        let root = name("bad");
        let _scratch = scratch(&b, &root);
        for (i, value) in values.iter().enumerate() {
            let rig = listed(&b, value, false);
            let path = format!("{root}/v{i}");
            let got = put(&rig, Some(&tok), &path).await;
            if !refused(&got, &path) || !rig.stored(&path).is_empty() {
                failures.push(format!("[{}] value #{i}: {}", b.name, brief(&got)));
            }
        }
    }
    report(failures);
}
