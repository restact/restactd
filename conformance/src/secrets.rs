//! Secrets at `/secrets` (connectors "Managing secrets", feature `secrets-management`): what one is made of, who may do what with it,
//! and that no code, listing or answer reaches its value.
//!
//! Each check makes its names under a prefix of its own and deletes them. Every request goes through [`Vault::send`], which
//! fails the check when a planted value, or an end of one, is in any header field or body. The checks need `RESTACT_TOKEN_ALICE` and
//! `RESTACT_TOKEN_BOB`, for the subjects `alice` and `bob`; `OPT/SECRETS-ABSENT` needs neither. Not driven here, since the suite cannot
//! set it up over HTTP: a backend that fails, and what an operator's reset or reown does.

use super::*;
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

const TOKEN: &str = "secrets-management";
const OPT: Level = Level::Optional(TOKEN);
const JSON: (&str, &str) = ("content-type", "application/json");
const OWNER_ONLY: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
const SECRET_METHODS: &str = "GET, HEAD, PUT, DELETE, OPTIONS";
const LIST_METHODS: &str = "GET, HEAD, OPTIONS";

const IDS: &[&str] = &[
    "OPT/SECRETS-CRUD",
    "OPT/SECRETS-MERGE",
    "OPT/SECRETS-REFUSED-BODY",
    "OPT/SECRETS-NAMES",
    "OPT/SECRETS-METHODS",
    "OPT/SECRETS-QUERY",
    "OPT/SECRETS-WSCOPE",
    "OPT/SECRETS-SYNC",
    "OPT/SECRETS-BIRTH-POLICY",
    "OPT/SECRETS-POLICY-FORMS",
    "OPT/SECRETS-CREATE-AUTHORITY",
    "OPT/SECRETS-LATER-ANCHOR",
    "OPT/SECRETS-OBJECT-APART",
    "OPT/SECRETS-PRECONDITION",
    "OPT/SECRETS-PRECONDITION-NONREADER",
    "OPT/SECRETS-HIDDEN",
    "OPT/SECRETS-CREDENTIALS",
    "OPT/SECRETS-SUBTOKEN",
    "OPT/SECRETS-LIST",
    "OPT/SECRETS-UNLISTED",
    "OPT/SECRETS-FACET",
    "OPT/SECRETS-CODE",
    "OPT/SECRETS-NO-HOOK",
    "OPT/SECRETS-LISTS-CONNECTORS",
    "OPT/SECRETS-LISTS-VERIFIERS",
    "OPT/SECRETS-BIND-WEBHOOK",
    "OPT/SECRETS-BIND-CONNECTOR",
    "OPT/SECRETS-INHERITED-USE",
    "OPT/SECRETS-VALUE-HIDDEN",
    "AUTHZ/DELEG-SECRET-VALUE",
];

// ---- helpers ----------------------------------------------------------------------------------------------

/// One check's names and credentials. It holds what the check made, so [`in_vault`] can remove it.
struct Vault<'a> {
    c: Client,
    /// The prefix of every name and object path of this check.
    base: String,
    ah: &'a str,
    bh: &'a str,
    secrets: RefCell<BTreeSet<String>>,
    objects: RefCell<Vec<(String, String)>>,
    verbs: RefCell<Vec<(String, String)>>,
    count: Cell<u32>,
}

/// Runs `check` under a fresh prefix, then deletes the verbs, secrets and objects it made, whatever the verdict.
fn in_vault<T>(c: &Client, ah: &str, bh: &str, check: impl FnOnce(&Vault) -> Result<T, String>) -> Result<T, String> {
    let v = Vault {
        c: c.anonymous(),
        base: format!("confsec{}", run_uid()),
        ah,
        bh,
        secrets: RefCell::default(),
        objects: RefCell::default(),
        verbs: RefCell::default(),
        count: Cell::new(0),
    };
    let res = check(&v);
    for (auth, route) in v.verbs.borrow().iter().rev() {
        let _ = v.c.send("DELETE", &format!("/act/{route}/code"), &[("authorization", auth)], None);
    }
    for name in v.secrets.borrow().iter() {
        for auth in [ah, bh] {
            let _ = v.c.send("DELETE", &format!("/secrets/{name}"), &[("authorization", auth)], None);
        }
    }
    for (auth, path) in v.objects.borrow().iter().rev() {
        let _ = v.c.send("DELETE", &format!("/act/{path}"), &[("authorization", auth)], None);
    }
    res
}

impl Vault<'_> {
    fn name(&self, tag: &str) -> String {
        format!("{}/{tag}", self.base)
    }

    /// A value no answer may hold from now on.
    fn value(&self) -> String {
        self.count.set(self.count.get() + 1);
        format!("sk-planted-{}-{:04}-{}", self.base, self.count.get(), "z9".repeat(8))
    }

    /// `path` is sent as written. No `auth` is the anonymous caller.
    fn send(
        &self,
        auth: Option<&str>,
        method: &str,
        path: &str,
        extra: &[(&str, &str)],
        body: Option<&str>,
    ) -> Result<Resp, String> {
        if method == "PUT" {
            if let Some(name) = path.strip_prefix("/secrets/") {
                self.secrets.borrow_mut().insert(name.split('?').next().unwrap_or(name).to_string());
            }
        }
        let mut h: Vec<(&str, &str)> = auth.map(|a| ("authorization", a)).into_iter().collect();
        h.extend_from_slice(extra);
        let r = self.c.send(method, path, &h, body.map(str::as_bytes))?;
        holds_no_value(&r).map_err(|e| format!("{method} {}: {e}", path.split('?').next().unwrap_or(path)))?;
        Ok(r)
    }

    fn at(
        &self,
        auth: &str,
        method: &str,
        name: &str,
        extra: &[(&str, &str)],
        body: Option<&str>,
    ) -> Result<Resp, String> {
        let mut h = extra.to_vec();
        if body.is_some() && !extra.iter().any(|(k, _)| *k == JSON.0) {
            h.push(JSON);
        }
        self.send(Some(auth), method, &format!("/secrets/{name}"), &h, body)
    }

    fn put(&self, auth: &str, name: &str, body: &Value) -> Result<Resp, String> {
        self.at(auth, "PUT", name, &[], Some(&body.to_string()))
    }

    fn get(&self, auth: &str, name: &str) -> Result<Resp, String> {
        self.at(auth, "GET", name, &[], None)
    }

    /// A secret alice creates, with its first representation.
    fn made(&self, name: &str, body: &Value) -> Result<Shown, String> {
        let r = self.put(self.ah, name, body)?;
        status(&r, 201).map_err(|e| format!("control: creating a secret: {e}"))?;
        shown(&r).map_err(|e| format!("the answer to the creating write: {e}"))
    }

    fn read(&self, name: &str) -> Result<Shown, String> {
        let r = self.get(self.ah, name)?;
        status(&r, 200).map_err(|e| format!("the owner's GET: {e}"))?;
        shown(&r).map_err(|e| format!("the owner's GET: {e}"))
    }

    fn unchanged(&self, name: &str, before: &Shown, what: &str) -> Result<(), String> {
        let now = self.read(name).map_err(|e| format!("after {what}: {e}"))?;
        if now != *before {
            return Err(format!("{what} changed the secret: {:?}, before it {:?}", now, before));
        }
        Ok(())
    }

    fn missing(&self, name: &str, what: &str) -> Result<(), String> {
        vnd_problem(&self.get(self.ah, name)?, 404, "not-found")
            .map_err(|e| format!("{what} left something at the name: {e}"))
    }

    fn object(&self, auth: &str, method: &str, path: &str, body: Option<&str>) -> Result<Resp, String> {
        if method == "PUT" {
            self.objects.borrow_mut().push((auth.to_string(), path.to_string()));
        }
        let h: &[(&str, &str)] = if body.is_some() { &[JSON] } else { &[] };
        self.send(Some(auth), method, &format!("/act/{path}"), h, body)
    }

    fn put_object(&self, auth: &str, path: &str, body: &str) -> Result<(), String> {
        stored(&self.object(auth, "PUT", path, Some(body))?).map_err(|e| format!("control: storing an object: {e}"))
    }

    /// Deploys a JavaScript verb as `auth`, to be removed with the rest.
    fn deploy(&self, auth: &str, route: &str, params: &str, src: &str) -> Result<Resp, String> {
        self.verbs.borrow_mut().push((auth.to_string(), route.to_string()));
        let r = deploy_kind(&self.c, auth, route, "action", params, src.as_bytes())?;
        holds_no_value(&r).map_err(|e| format!("a deployment: {e}"))?;
        Ok(r)
    }

    /// Asks the same of two names that hold a secret and of two that hold none; nothing in the answers may tell which is which.
    fn alike(
        &self,
        what: &str,
        held: &[String; 2],
        free: &[String; 2],
        ask: impl Fn(&str) -> Result<Resp, String>,
    ) -> Result<(), String> {
        let (mut at_held, mut at_free) = (Vec::new(), Vec::new());
        // Each round turns the order, so a value that moves with time or with the replica sits on both sides.
        for round in 0..4 {
            for existing in [round % 2 == 0, round % 2 != 0] {
                let (name, side) =
                    if existing { (&held[round / 2], &mut at_held) } else { (&free[round / 2], &mut at_free) };
                let got = ask(name)
                    .map_err(|e| format!("{what}, {} name: {e}", if existing { "a held" } else { "a free" }))?;
                side.push(answer_parts(&got, name));
            }
        }
        match telling_part(&at_held, &at_free) {
            Some(part) => Err(format!("{what}: the answer tells whether the secret exists: {part}")),
            None => Ok(()),
        }
    }
}

/// `r` holds no value of [`Vault::value`]. A parser's message quotes some ten characters of what it was given, so either end of
/// a value counts as the value.
fn holds_no_value(r: &Resp) -> Result<(), String> {
    let quotes = |text: &str| text.contains("sk-planted") || text.contains("z9z9z9");
    if quotes(&r.body) {
        return Err(format!("the body of the {} holds the secret value, or a part of it", r.status));
    }
    match r.headers.iter().find(|(_, v)| quotes(v)) {
        Some((name, _)) => Err(format!("the {name} field of the {} holds the secret value, or a part of it", r.status)),
        None => Ok(()),
    }
}

/// A secret's representation and its entity tag.
#[derive(PartialEq, Clone, Debug)]
struct Shown {
    body: Value,
    tag: String,
}

impl Shown {
    fn version(&self) -> Option<&str> {
        self.body["version"].as_str()
    }
}

/// The representation in `r`: `connectors`, `verifiers`, `version` once a value was set, nothing else, and a strong tag.
fn shown(r: &Resp) -> Result<Shown, String> {
    let body = json_of(r);
    members(&body)?;
    let tag = r.etag.clone().ok_or("no ETag")?;
    if !tag.starts_with('"') {
        return Err(format!("the ETag is not strong: {tag}"));
    }
    Ok(Shown { body, tag })
}

fn members(body: &Value) -> Result<(), String> {
    let map = body.as_object().ok_or_else(|| format!("not a JSON object: {}", truncate(&body.to_string())))?;
    if let Some(other) = map.keys().find(|k| !["connectors", "verifiers", "version"].contains(&k.as_str())) {
        return Err(format!("shows a member that is not one of a secret: `{other}`"));
    }
    for list in ["connectors", "verifiers"] {
        if !body[list].is_array() {
            return Err(format!("`{list}` is not an array: {}", truncate(&body.to_string())));
        }
    }
    match map.get("version") {
        None => Ok(()),
        Some(Value::String(v)) if !v.is_empty() => Ok(()),
        Some(other) => Err(format!("`version` is not a non-empty string: {other}")),
    }
}

fn methods(allow: Option<&str>) -> BTreeSet<String> {
    allow.unwrap_or_default().split(',').map(|m| m.trim().to_string()).filter(|m| !m.is_empty()).collect()
}

fn bad(r: &Resp, what: &str) -> Result<(), String> {
    vnd_problem(r, 400, "invalid-input").map_err(|e| format!("{what}: {e}"))
}

/// A policy whose `list` also admits bob.
fn shared(lists: &[&str]) -> Value {
    let of = |l: &str| if lists.contains(&l) { json!(["owner", "sub:bob"]) } else { json!(["owner"]) };
    json!({"$policy": {"read": of("read"), "write": of("write"), "delete": of("delete")}})
}

// ---- checks -----------------------------------------------------------------------------------------------

/// A server without the token answers `404` at the root and below it, so a value sent there by mistake is stored nowhere.
pub(crate) fn absent_check(r: &mut Runner) {
    let has = r.features.contains(TOKEN);
    let anonymous = r.anonymous;
    let asked = Cell::new(false);
    r.run_cond("OPT/SECRETS-ABSENT", |c| {
        if has {
            return Ok(Some("secrets-management is advertised".into()));
        }
        let name = format!("confsec{}/absent", run_uid());
        let value = format!("sk-planted-{name}");
        let body = json!({"value": value}).to_string();
        for path in [format!("/secrets/{name}"), "/secrets".to_string()] {
            for method in ["PUT", "GET", "HEAD", "POST", "PATCH", "DELETE", "OPTIONS"] {
                let sends = ["PUT", "POST", "PATCH"].contains(&method);
                let h: &[(&str, &str)] = if sends { &[JSON] } else { &[] };
                let got = c.send(method, &path, h, sends.then_some(body.as_bytes()))?;
                let what = format!("{method} {}", if path == "/secrets" { "/secrets" } else { "/secrets/<name>" });
                holds_no_value(&got).map_err(|e| format!("{what}: {e}"))?;
                // A server may ask for a credential before it looks at the path, as it does for a write anywhere.
                if anonymous && (sends || method == "DELETE") && got.status == 401 {
                    asked.set(true);
                    continue;
                }
                status(&got, 404).map_err(|e| format!("{what}: {e}"))?;
                if method != "HEAD" && problem_code(&got) != "not-found" {
                    return Err(format!("{what}: wanted restact_code 'not-found', got '{}'", truncate(&got.body)));
                }
            }
        }
        for path in [format!("/act/{name}"), format!("/act/secrets/{name}")] {
            status(&c.send("GET", &path, &[], None)?, 404)
                .map_err(|e| format!("the refused PUT stored something under /act: {e}"))?;
        }
        Ok(None)
    });
    if asked.get() {
        r.note_pass(
            "OPT/SECRETS-ABSENT",
            "a write with no credential is 401; set RESTACT_CONFORMANCE_TOKEN to see its 404",
        );
    }
}

/// Records every check of this module that needs tokens as skipped.
pub(crate) fn without_tokens(r: &mut Runner) {
    for id in IDS {
        r.skip(id, "no auth tokens (set RESTACT_TOKEN_ALICE/BOB)");
    }
}

pub(crate) fn checks(r: &mut Runner, ah: &str, bh: &str, has_js: bool) {
    request_checks(r, ah, bh);
    access_checks(r, ah, bh);
    listing_checks(r, ah, bh);
    code_checks(r, ah, bh, has_js);
    webhook_checks(r, ah, bh, has_js);
    connector_check(r, ah, bh, has_js);
    value_hidden_check(r, ah, bh);
    delegated_check(r, ah, bh);
}

fn request_checks(r: &mut Runner, ah: &str, bh: &str) {
    r.run("OPT/SECRETS-CRUD", OPT, |c| in_vault(c, ah, bh, crud));
    r.run("OPT/SECRETS-MERGE", OPT, |c| in_vault(c, ah, bh, merge));
    r.run("OPT/SECRETS-REFUSED-BODY", OPT, |c| in_vault(c, ah, bh, refused_bodies));
    r.run("OPT/SECRETS-NAMES", OPT, |c| in_vault(c, ah, bh, names));
    r.run("OPT/SECRETS-METHODS", OPT, |c| in_vault(c, ah, bh, other_methods_refused));
    r.run("OPT/SECRETS-QUERY", OPT, |c| in_vault(c, ah, bh, unknown_parameters));
    if gate(r, "OPT/SECRETS-WSCOPE", "invocation-write-scope") {
        r.run("OPT/SECRETS-WSCOPE", OPT, |c| in_vault(c, ah, bh, write_scope_refused));
    }
    r.run("OPT/SECRETS-SYNC", OPT, |c| in_vault(c, ah, bh, always_synchronous));
    r.run("OPT/SECRETS-PRECONDITION", OPT, |c| in_vault(c, ah, bh, preconditions));
    r.run("OPT/SECRETS-PRECONDITION-NONREADER", OPT, |c| in_vault(c, ah, bh, nonreader_preconditions));
}

fn crud(v: &Vault) -> Result<(), String> {
    let p = v.name("crud");
    let first = v.made(&p, &json!({"value": v.value()}))?;
    let one = first.version().ok_or("the creating write set a value and shows no version")?;
    if first.body["connectors"] != json!([]) || first.body["verifiers"] != json!([]) {
        return Err(format!("a list never set is not []: {}", first.body));
    }
    let got = v.get(v.ah, &p)?;
    status(&got, 200)?;
    if shown(&got)? != first {
        return Err(format!("GET does not show what the creating write answered: {} and {}", got.body, first.body));
    }
    if !got.cache_control.as_deref().unwrap_or_default().contains("no-store") {
        return Err(format!("GET carries no Cache-Control: no-store: {:?}", got.cache_control));
    }
    let head = v.at(v.ah, "HEAD", &p, &[], None)?;
    status(&head, 200).map_err(|e| format!("HEAD: {e}"))?;
    if head.etag.as_deref() != Some(first.tag.as_str()) || !head.body.is_empty() {
        return Err(format!("HEAD is not GET without a body: ETag {:?}", head.etag));
    }
    let same = [("if-none-match", first.tag.as_str())];
    status(&v.at(v.ah, "GET", &p, &same, None)?, 304).map_err(|e| format!("GET with the current tag: {e}"))?;

    let rotated = v.put(v.ah, &p, &json!({"value": v.value()}))?;
    status(&rotated, 200).map_err(|e| format!("a rotation: {e}"))?;
    let second = shown(&rotated).map_err(|e| format!("the answer to a rotation: {e}"))?;
    if second.version() == Some(one) || second.version().is_none() {
        return Err(format!("a rotation shows no new version: {}", second.body));
    }
    if second.tag == first.tag {
        return Err("a rotation left the ETag as it was".into());
    }
    v.unchanged(&p, &second, "nothing, yet GET differs from the rotation's answer: a read")?;
    status(&v.at(v.ah, "GET", &p, &same, None)?, 200).map_err(|e| format!("GET with the old tag: {e}"))?;

    status(&v.at(v.ah, "DELETE", &p, &[], None)?, 204).map_err(|e| format!("DELETE: {e}"))?;
    v.missing(&p, "the DELETE")?;
    status(&v.at(v.ah, "DELETE", &p, &[], None)?, 404).map_err(|e| format!("a second DELETE: {e}"))?;
    if v.made(&p, &json!({}))?.version().is_some() {
        return Err("a name used again, with no value set, shows a version".into());
    }
    // What names a secret by its name and version must never find a later one, so a version is not used twice.
    // The value is one and the same: a version that follows from it would let a reader or a writer test a guess at it.
    let mut seen = BTreeSet::from([first.version().map(String::from), second.version().map(String::from)]);
    let value = json!({"value": v.value()});
    for _ in 0..3 {
        let now = shown(&v.put(v.ah, &p, &value)?)?;
        if !seen.insert(now.version().map(String::from)) {
            return Err(format!("a version of a deleted secret came back under its name: {}", now.body));
        }
        let again = v.put(v.ah, &p, &value)?;
        status(&again, 200).map_err(|e| format!("the same value again: {e}"))?;
        let again = shown(&again)?;
        if !seen.insert(again.version().map(String::from)) || again.tag == now.tag {
            return Err(format!("the same value set again shows no new version and tag: {again:?}, before it {now:?}"));
        }
        status(&v.at(v.ah, "DELETE", &p, &[], None)?, 204).map_err(|e| format!("DELETE: {e}"))?;
    }
    Ok(())
}

fn merge(v: &Vault) -> Result<(), String> {
    let p = v.name("merge");
    let connectors = json!([v.name("conn/pay")]);
    let verifiers = json!([{"route": format!("{}:recv", v.name("hook")), "owner": "alice"}]);
    let slashed = json!([{"route": format!("/{}:recv", v.name("hook")), "owner": "alice"}]);
    let slashed_paths = json!([format!("/{}", v.name("conn/pay"))]);
    let first = v.made(&p, &json!({"value": v.value(), "connectors": slashed_paths, "verifiers": slashed}))?;
    let want = |what: &str, got: &Shown, conns: &Value, vers: &Value, version: Option<&str>| -> Result<(), String> {
        for (list, wanted) in [("connectors", conns), ("verifiers", vers)] {
            if got.body[list] != *wanted {
                return Err(format!("{what}: `{list}` is {}, wanted {wanted}", got.body[list]));
            }
        }
        if got.version() != version {
            return Err(format!("{what}: the version is {:?}, wanted {version:?}", got.version()));
        }
        Ok(())
    };
    let version = first.version();
    want("one leading / is removed from a path and a route", &first, &connectors, &verifiers, version)?;
    let write = |body: Value, what: &str| -> Result<Shown, String> {
        let r = v.put(v.ah, &p, &body)?;
        status(&r, 200).map_err(|e| format!("{what}: {e}"))?;
        shown(&r).map_err(|e| format!("{what}: {e}"))
    };
    let other = json!([v.name("conn/other")]);
    want(
        "a write of connectors alone",
        &write(json!({"connectors": other}), "connectors alone")?,
        &other,
        &verifiers,
        version,
    )?;
    let rotated = write(json!({"value": v.value()}), "a rotation")?;
    want("a rotation", &rotated, &other, &verifiers, rotated.version())?;
    if rotated.version() == version {
        return Err("a rotation shows no new version".into());
    }
    let version = rotated.version();
    want("an empty list", &write(json!({"verifiers": []}), "an empty list")?, &other, &json!([]), version)?;
    want("a write that names nothing", &write(json!({}), "a write that names nothing")?, &other, &json!([]), version)?;

    let empty = v.name("empty");
    let made = v.made(&empty, &json!({"connectors": connectors}))?;
    want("a create without a value", &made, &connectors, &json!([]), None)?;
    let r = v.put(v.ah, &empty, &json!({"value": v.value()}))?;
    status(&r, 200).map_err(|e| format!("the first value of an empty secret: {e}"))?;
    let filled = shown(&r)?;
    if filled.version().is_none() {
        return Err("the first value of an empty secret set no version".into());
    }
    want("the first value of an empty secret", &filled, &connectors, &json!([]), filled.version())
}

fn refused_bodies(v: &Vault) -> Result<(), String> {
    let (held, free) = (v.name("held"), v.name("free"));
    let before = v.made(&held, &json!({"value": v.value(), "connectors": [v.name("conn")]}))?;
    let s = v.value();
    let cases: Vec<(&str, String)> = vec![
        ("a null value", r#"{"value":null}"#.into()),
        ("null connectors", format!(r#"{{"value":"{s}","connectors":null}}"#)),
        ("null verifiers", format!(r#"{{"value":"{s}","verifiers":null}}"#)),
        ("a null $policy", format!(r#"{{"value":"{s}","$policy":null}}"#)),
        ("a version", format!(r#"{{"value":"{s}","version":"9"}}"#)),
        ("a null version", format!(r#"{{"value":"{s}","version":null}}"#)),
        ("an unknown member", format!(r#"{{"value":"{s}","label":"x"}}"#)),
        ("ifVersion", format!(r#"{{"value":"{s}","ifVersion":"0"}}"#)),
        ("an unknown $ member", format!(r#"{{"value":"{s}","$other":"x"}}"#)),
        ("a number as value", r#"{"value":7}"#.into()),
        ("an array as value", format!(r#"{{"value":["{s}"]}}"#)),
        ("an object as value", format!(r#"{{"value":{{"v":"{s}"}}}}"#)),
        ("connectors as JSON text", format!(r#"{{"value":"{s}","connectors":"[\"a/b\"]"}}"#)),
        ("a number in connectors", format!(r#"{{"value":"{s}","connectors":[7]}}"#)),
        ("a connector that is a verb", format!(r#"{{"value":"{s}","connectors":["a/b:c"]}}"#)),
        ("a connector with an empty segment", format!(r#"{{"value":"{s}","connectors":["a//b"]}}"#)),
        ("a connector with a reserved segment", format!(r#"{{"value":"{s}","connectors":["@a/b"]}}"#)),
        ("an empty connector", format!(r#"{{"value":"{s}","connectors":[""]}}"#)),
        ("connectors as an object", format!(r#"{{"value":"{s}","connectors":{{}}}}"#)),
        ("verifiers as JSON text", format!(r#"{{"value":"{s}","verifiers":"[]"}}"#)),
        ("a string in verifiers", format!(r#"{{"value":"{s}","verifiers":["a:b"]}}"#)),
        ("a verifier without an owner", format!(r#"{{"value":"{s}","verifiers":[{{"route":"a:b"}}]}}"#)),
        (
            "a verifier with a third member",
            format!(r#"{{"value":"{s}","verifiers":[{{"route":"a:b","owner":"alice","note":"x"}}]}}"#),
        ),
        ("a repeated member", format!(r#"{{"value":"{s}","value":"{s}"}}"#)),
        ("an array", format!(r#"["{s}"]"#)),
        ("a string", format!(r#""{s}""#)),
        ("null", "null".into()),
        ("cut off JSON", format!(r#"{{"value":"{s}""#)),
        ("text that is not JSON", s.clone()),
    ];
    for name in [&held, &free] {
        for (what, body) in &cases {
            bad(&v.at(v.ah, "PUT", name, &[], Some(body))?, &format!("a PUT with {what}"))?;
        }
        let good = json!({"value": s}).to_string();
        vnd_problem(&v.at(v.ah, "PUT", name, &[("content-type", "text/plain")], Some(&good))?, 415, "invalid-input")
            .map_err(|e| format!("a PUT of text/plain: {e}"))?;
    }
    v.missing(&free, "a refused PUT")?;
    v.unchanged(&held, &before, "a refused PUT")?;
    let r = v.put(v.ah, &held, &json!({"value": s, "$owner": "bob"}))?;
    vnd_problem(&r, 403, "forbidden").map_err(|e| format!("a PUT that names another $owner: {e}"))?;
    v.unchanged(&held, &before, "a refused $owner")?;
    status(&v.put(v.ah, &held, &json!({"$owner": "alice"}))?, 200)
        .map_err(|e| format!("the owner restating $owner: {e}"))
}

fn names(v: &Vault) -> Result<(), String> {
    let good = v.name("A-z_0.9~x");
    v.made(&good, &json!({})).map_err(|e| format!("a name in the grammar: {e}"))?;
    let normalized = std::env::var("RESTACT_CONFORMANCE_NORMALIZED_PATHS").is_ok_and(|x| x == "1" || x == "true");
    let mut tails = vec![
        "a:b",
        "a%3Ab",
        "a%20b",
        "a%3Fb",
        "a%23b",
        "a%25b",
        "a%5Cb",
        "%7Bid%7D",
        "a%7B",
        "a%7D",
        "caf%C3%A9",
        "a%01b",
        "a%7F",
        "@x",
        "@x/b",
        "%40x",
        "a//b",
        "a/",
    ];
    // A platform that rewrites the path first never shows the server these.
    if !normalized {
        tails.extend(["./b", "../b", "%2E/b", "%2E%2E/b"]);
    }
    for tail in tails {
        let name = v.name(tail);
        for method in ["GET", "HEAD", "PUT", "DELETE", "POST", "PATCH"] {
            let sends = ["PUT", "POST", "PATCH"].contains(&method);
            let body = sends.then(|| json!({"value": v.value()}).to_string());
            let r = v.at(v.ah, method, &name, &[], body.as_deref())?;
            let what = format!("{method} of the name …/{tail}");
            if method == "HEAD" {
                status(&r, 400).map_err(|e| format!("{what}: {e}"))?;
            } else {
                bad(&r, &what)?;
            }
        }
    }
    // A preflight carries no credential and asks only what a script may send, so the name does not matter.
    let asks = [("origin", "https://conformance.example"), ("access-control-request-method", "PUT")];
    let preflight = |path: &str| v.send(None, "OPTIONS", path, &asks, None);
    if (200..300).contains(&preflight(&format!("/act/{good}"))?.status) {
        for tail in ["a%3Ab", "%40x", "a//b"] {
            let got = preflight(&format!("/secrets/{}", v.name(tail)))?;
            if !(200..300).contains(&got.status) {
                return Err(format!("a preflight for the malformed name …/{tail} is {}, wanted 2xx", got.status));
            }
        }
    }
    Ok(())
}

fn other_methods_refused(v: &Vault) -> Result<(), String> {
    let (held, free) = (v.name("held"), v.name("free"));
    let before = v.made(&held, &json!({"value": v.value()}))?;
    let refused = |method: &str, path: &str, allow: &str| -> Result<(), String> {
        let r = v.send(Some(v.ah), method, path, &[JSON], Some(&json!({"value": v.value()}).to_string()))?;
        let what = format!("{method} {path}");
        vnd_problem(&r, 405, "method-not-allowed").map_err(|e| format!("{what}: {e}"))?;
        if methods(r.allow.as_deref()) != methods(Some(allow)) {
            return Err(format!("{what}: Allow is {:?}, wanted {allow}", r.allow));
        }
        Ok(())
    };
    for name in [&held, &free] {
        for method in ["POST", "PATCH"] {
            refused(method, &format!("/secrets/{name}"), SECRET_METHODS)?;
        }
    }
    for method in ["PUT", "POST", "PATCH", "DELETE"] {
        refused(method, "/secrets", LIST_METHODS)?;
    }
    v.missing(&free, "a refused method")?;
    v.unchanged(&held, &before, "a refused method")?;
    // OPTIONS is answered as the server answers it for an object.
    let like = v.send(Some(v.ah), "OPTIONS", &format!("/act/{free}"), &[], None)?;
    for (path, allow) in [(format!("/secrets/{free}"), SECRET_METHODS), ("/secrets".to_string(), LIST_METHODS)] {
        let r = v.send(Some(v.ah), "OPTIONS", &path, &[], None)?;
        if (200..300).contains(&like.status) && !(200..300).contains(&r.status) {
            return Err(format!("OPTIONS {path} is {}, and {} on an object path", r.status, like.status));
        }
        if like.allow.is_some() && methods(r.allow.as_deref()) != methods(Some(allow)) {
            return Err(format!("OPTIONS {path}: Allow is {:?}, wanted {allow}", r.allow));
        }
    }
    Ok(())
}

/// `r` is the `400` for the query parameter `name`, named in `errors[].source.parameter`.
fn parameter_refused(r: &Resp, name: &str, what: &str) -> Result<(), String> {
    bad(r, what)?;
    if json_of(r)["errors"].as_array().is_some_and(|a| a.iter().any(|e| e["source"]["parameter"] == name)) {
        Ok(())
    } else {
        Err(format!("{what}: no `errors` entry whose source.parameter is '{name}': {}", truncate(&r.body)))
    }
}

fn unknown_parameters(v: &Vault) -> Result<(), String> {
    let held = [v.name("h1"), v.name("h2")];
    let free = [v.name("f1"), v.name("f2")];
    let before = v.made(&held[0], &json!({"value": v.value()}))?;
    v.made(&held[1], &json!({"value": v.value()}))?;
    let ask = |auth: &str, method: &str, name: &str, query: &str| -> Result<Resp, String> {
        let body = (method == "PUT").then(|| json!({"value": v.value()}).to_string());
        v.at(auth, method, &format!("{name}?{query}"), &[], body.as_deref())
    };
    for method in ["GET", "HEAD", "PUT", "DELETE"] {
        for (sent, name) in [("conformance", "conformance"), ("_cascade", "_cascade"), ("%5Fcascade", "_cascade")] {
            let query = format!("{sent}={}", v.value());
            for at in [&held[0], &free[0]] {
                let what = format!("{method} with ?{sent}=");
                let r = ask(v.ah, method, at, &query)?;
                if method == "HEAD" {
                    status(&r, 400).map_err(|e| format!("{what}: {e}"))?;
                } else {
                    parameter_refused(&r, name, &what)?;
                }
            }
            v.alike(&format!("{method} with ?{sent}= from a caller who may not read"), &held, &free, |name| {
                let r = ask(v.bh, method, name, &query)?;
                status(&r, 400)?;
                Ok(r)
            })?;
        }
    }
    // A parameter this resource has is refused where it has no meaning.
    for (method, query) in [("PUT", "meta=policy"), ("DELETE", "meta=policy")] {
        parameter_refused(&ask(v.ah, method, &held[0], query)?, "meta", &format!("{method} with ?{query}"))?;
    }
    bad(&ask(v.ah, "GET", &held[0], "meta=conformance")?, "GET with an unknown ?meta=")?;
    for name in ["filter", "readMask", "conformance"] {
        let r = v.send(Some(v.ah), "GET", &format!("/secrets?{name}={}", v.value()), &[], None)?;
        parameter_refused(&r, name, &format!("GET /secrets with ?{name}="))?;
    }
    v.missing(&free[0], "a refused PUT")?;
    v.unchanged(&held[0], &before, "a refused request")
}

fn write_scope_refused(v: &Vault) -> Result<(), String> {
    let (held, free) = (v.name("held"), v.name("free"));
    let before = v.made(&held, &json!({"value": v.value()}))?;
    for scope in ["none".to_string(), format!("\"{}\"", v.base)] {
        let field = [("restact-write-scope", scope.as_str())];
        for name in [&held, &free] {
            for method in ["GET", "PUT", "DELETE"] {
                let body = (method == "PUT").then(|| json!({"value": v.value()}).to_string());
                let r = v.at(v.ah, method, name, &field, body.as_deref())?;
                bad(&r, &format!("{method} with Restact-Write-Scope"))?;
            }
        }
        bad(&v.send(Some(v.ah), "GET", "/secrets", &field, None)?, "GET /secrets with Restact-Write-Scope")?;
    }
    v.missing(&free, "a refused PUT")?;
    v.unchanged(&held, &before, "a refused request")
}

fn always_synchronous(v: &Vault) -> Result<(), String> {
    let p = v.name("sync");
    let key = format!("\"{}\"", v.base);
    let both = [("idempotency-key", key.as_str()), ("prefer", "respond-async")];
    let write = |want: u16, what: &str| -> Result<Shown, String> {
        let r = v.at(v.ah, "PUT", &p, &both, Some(&json!({"value": v.value()}).to_string()))?;
        status(&r, want).map_err(|e| format!("{what}: {e}"))?;
        shown(&r).map_err(|e| format!("{what}: {e}"))
    };
    let first = write(201, "a create with Idempotency-Key and Prefer: respond-async")?;
    let second = write(200, "another value under the same Idempotency-Key")?;
    if first.version() == second.version() {
        return Err("a write under a used Idempotency-Key did not run again".into());
    }
    v.unchanged(&p, &second, "a read")?;
    status(&v.at(v.ah, "DELETE", &p, &both, None)?, 204).map_err(|e| format!("DELETE with both fields: {e}"))?;
    status(&v.at(v.ah, "DELETE", &p, &both, None)?, 404)
        .map_err(|e| format!("a second DELETE under the same Idempotency-Key was replayed: {e}"))
}

/// The refusal of a precondition: `412`, and no tag.
fn failed_precondition(r: &Resp, what: &str) -> Result<(), String> {
    vnd_problem(r, 412, "precondition-failed").map_err(|e| format!("{what}: {e}"))
}

fn preconditions(v: &Vault) -> Result<(), String> {
    let p = v.name("cond");
    let write = |field: (&str, &str), body: Value| v.at(v.ah, "PUT", &p, &[field], Some(&body.to_string()));
    failed_precondition(&write(("if-match", "\"x\""), json!({"value": v.value()}))?, "If-Match where no secret is")?;
    v.missing(&p, "a refused If-Match")?;
    let made = write(("if-none-match", "*"), json!({"value": v.value()}))?;
    status(&made, 201).map_err(|e| format!("If-None-Match: * at a free name: {e}"))?;
    let first = shown(&made)?;
    failed_precondition(&write(("if-none-match", "*"), json!({"value": v.value()}))?, "If-None-Match: * on a secret")?;
    let current = ("if-none-match", first.tag.as_str());
    failed_precondition(&write(current, json!({"value": v.value()}))?, "If-None-Match with the current tag")?;
    failed_precondition(&write(("if-match", "\"x\""), json!({"value": v.value()}))?, "If-Match with another tag")?;
    v.unchanged(&p, &first, "a failed precondition")?;

    let r = write(("if-match", &first.tag), json!({"value": v.value()}))?;
    status(&r, 200).map_err(|e| format!("If-Match with the current tag: {e}"))?;
    let second = shown(&r)?;
    failed_precondition(&write(("if-match", &first.tag), json!({"value": v.value()}))?, "If-Match with the old tag")?;
    v.unchanged(&p, &second, "a failed precondition")?;
    status(&write(("if-match", "*"), json!({}))?, 200).map_err(|e| format!("If-Match: * on a secret: {e}"))?;

    // The tag covers the policy, so a rotation that raced a policy change fails.
    let r = v.put(v.ah, &p, &shared(&["read"]))?;
    status(&r, 200).map_err(|e| format!("a policy write: {e}"))?;
    let third = shown(&r)?;
    if third.tag == second.tag {
        return Err("a policy write left the ETag as it was".into());
    }
    failed_precondition(
        &write(("if-match", &second.tag), json!({"value": v.value()}))?,
        "If-Match with the tag from before a policy write",
    )?;
    let delete = |tag: &str| v.at(v.ah, "DELETE", &p, &[("if-match", tag)], None);
    failed_precondition(&delete(&second.tag)?, "DELETE with an old If-Match")?;
    v.unchanged(&p, &third, "a failed precondition")?;
    status(&delete(&third.tag)?, 204).map_err(|e| format!("DELETE with the current tag: {e}"))?;
    v.missing(&p, "the DELETE")
}

/// Bob may write and delete the secret and may not read it, so he has no tag of it.
fn nonreader_preconditions(v: &Vault) -> Result<(), String> {
    let p = v.name("blind");
    v.made(&p, &json!({"value": v.value()}))?;
    status(&v.put(v.ah, &p, &shared(&["write", "delete"]))?, 200)
        .map_err(|e| format!("control: sharing the write: {e}"))?;
    status(&v.get(v.bh, &p)?, 404).map_err(|e| format!("control: the writer must not read it: {e}"))?;
    let write =
        |field: Option<(&str, &str)>, body: Value| v.at(v.bh, "PUT", &p, field.as_slice(), Some(&body.to_string()));
    let untagged = |r: &Resp, what: &str| match &r.etag {
        Some(tag) => Err(format!("{what}: a caller who may not read is sent an ETag: {tag}")),
        None => Ok(()),
    };
    let r = write(None, json!({"value": v.value()}))?;
    status(&r, 200).map_err(|e| format!("a write by a caller who may not read: {e}"))?;
    untagged(&r, "a rotation")?;
    let now = v.read(&p)?;
    if json_of(&r) != json!({"version": now.version()}) {
        return Err(format!("a rotation answers a caller who may not read more or less than its version: {}", r.body));
    }
    let r = write(None, json!({"connectors": [v.name("conn")]}))?;
    status(&r, 200)?;
    untagged(&r, "a write of connectors")?;
    if json_of(&r) != json!({}) {
        return Err(format!("a write that set no value answers a caller who may not read more than {{}}: {}", r.body));
    }
    let now = v.read(&p)?;
    for tag in [now.tag.as_str(), "\"x\"", "*"] {
        let field = ("if-match", tag);
        for r in [write(Some(field), json!({"value": v.value()}))?, v.at(v.bh, "DELETE", &p, &[field], None)?] {
            let what = format!(
                "If-Match: {} from a caller who may not read",
                if tag == now.tag { "the real tag" } else { tag }
            );
            failed_precondition(&r, &what)?;
            untagged(&r, &what)?;
        }
    }
    failed_precondition(
        &write(Some(("if-none-match", "*")), json!({"value": v.value()}))?,
        "If-None-Match: * on a secret",
    )?;
    v.unchanged(&p, &now, "a failed precondition")?;
    let real = ("if-none-match", now.tag.as_str());
    let r = write(Some(real), json!({"value": v.value()}))?;
    status(&r, 200).map_err(|e| format!("a listed If-None-Match tag must not stop a write: {e}"))?;
    untagged(&r, "a write with If-None-Match")?;
    let tag = v.read(&p)?.tag;
    status(&v.at(v.bh, "DELETE", &p, &[("if-none-match", &tag)], None)?, 204)
        .map_err(|e| format!("a listed If-None-Match tag must not stop a DELETE: {e}"))
}

fn access_checks(r: &mut Runner, ah: &str, bh: &str) {
    let (reads_policy, reads_access) =
        (r.features.contains("object-policy-read"), r.features.contains("object-access-read"));
    let (anchors, claims) =
        (r.features.contains("object-policy-inheritance"), r.features.contains("ancestor-creation-guard"));
    r.run("OPT/SECRETS-BIRTH-POLICY", OPT, |c| in_vault(c, ah, bh, |v| birth_policy(v, reads_policy, reads_access)));
    r.run("OPT/SECRETS-POLICY-FORMS", OPT, |c| in_vault(c, ah, bh, policy_forms));
    if gate(r, "OPT/SECRETS-CREATE-AUTHORITY", "data-plane") {
        r.run("OPT/SECRETS-CREATE-AUTHORITY", OPT, |c| in_vault(c, ah, bh, |v| create_authority(v, anchors, claims)));
    }
    if gate(r, "OPT/SECRETS-LATER-ANCHOR", "data-plane")
        && gate(r, "OPT/SECRETS-LATER-ANCHOR", "object-policy-inheritance")
    {
        r.run("OPT/SECRETS-LATER-ANCHOR", OPT, |c| {
            in_vault(c, ah, bh, |v| later_anchor(v, reads_policy, reads_access))
        });
    }
    if gate(r, "OPT/SECRETS-OBJECT-APART", "data-plane") {
        r.run("OPT/SECRETS-OBJECT-APART", OPT, |c| in_vault(c, ah, bh, object_apart));
    }
    r.run("OPT/SECRETS-HIDDEN", OPT, |c| in_vault(c, ah, bh, |v| hidden(v, reads_policy, reads_access)));
    r.run("OPT/SECRETS-CREDENTIALS", OPT, |c| in_vault(c, ah, bh, credentials));
    if gate(r, "OPT/SECRETS-SUBTOKEN", "path-scoped-tokens") {
        r.run("OPT/SECRETS-SUBTOKEN", OPT, |c| in_vault(c, ah, bh, sub_token));
    }
}

fn birth_policy(v: &Vault, reads_policy: bool, reads_access: bool) -> Result<(), String> {
    for (i, (what, policy)) in [
        ("a public read", r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#),
        ("another reader", r#"{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}"#),
        ("another writer", r#"{"read":["owner"],"write":["owner","sub:bob"],"delete":["owner"]}"#),
        ("another deleter", r#"{"read":["owner"],"write":["owner"],"delete":["owner","sub:bob"]}"#),
        ("the inherited matcher", r#"{"read":["owner","inherited"],"write":["owner"],"delete":["owner"]}"#),
    ]
    .iter()
    .enumerate()
    {
        let p = v.name(&format!("broad{i}"));
        let body = format!(r#"{{"value":"{}","$policy":{policy}}}"#, v.value());
        bad(&v.at(v.ah, "PUT", &p, &[], Some(&body))?, &format!("a creating write whose $policy has {what}"))?;
        v.missing(&p, "the refused creating write")?;
    }
    let (born, stated) = (v.name("born"), v.name("stated"));
    v.made(&born, &json!({"value": v.value()}))?;
    let owner_only: Value = serde_json::from_str(OWNER_ONLY).map_err(|e| e.to_string())?;
    v.made(&stated, &json!({"value": v.value(), "$policy": owner_only}))
        .map_err(|e| format!("an owner-only creating write: {e}"))?;
    for p in [&born, &stated] {
        status(&v.get(v.bh, p)?, 404)
            .map_err(|e| format!("a new secret is not owner-only, another caller finds it: {e}"))?;
        if reads_policy {
            let r = v.at(v.ah, "GET", &format!("{p}?meta=policy&raw=1"), &[], None)?;
            status(&r, 200).map_err(|e| format!("GET ?meta=policy&raw=1: {e}"))?;
            if json_of(&r) != owner_only {
                return Err(format!("the stored policy of a new secret is not owner-only: {}", truncate(&r.body)));
            }
            for method in ["GET", "HEAD"] {
                status(&v.at(v.ah, method, &format!("{p}?meta=policy"), &[], None)?, 200)
                    .map_err(|e| format!("{method} ?meta=policy: {e}"))?;
            }
        }
        if reads_access {
            status(&v.at(v.ah, "GET", &format!("{p}?meta=access"), &[], None)?, 200)
                .map_err(|e| format!("GET ?meta=access: {e}"))?;
        }
    }
    let r = v.put(v.ah, &born, &shared(&["read"]))?;
    status(&r, 200).map_err(|e| format!("the owner sharing it with a later write: {e}"))?;
    shown(&r).map_err(|e| format!("the answer to a policy write: {e}"))?;
    let seen = v.get(v.bh, &born)?;
    status(&seen, 200).map_err(|e| format!("a reader the policy names: {e}"))?;
    shown(&seen).map(|_| ()).map_err(|e| format!("what a reader sees: {e}"))
}

fn policy_forms(v: &Vault) -> Result<(), String> {
    let held = v.name("held");
    let before = v.made(&held, &json!({"value": v.value()}))?;
    let rest = r#""write":["owner"],"delete":["owner"]"#;
    let forms = [
        ("a `list` list", format!(r#"{{"read":["owner"],{rest},"list":["owner"]}}"#)),
        ("a `publish` list", format!(r#"{{"read":["owner"],{rest},"publish":["owner"]}}"#)),
        ("inherit: true", format!(r#"{{"read":["owner"],{rest},"inherit":true}}"#)),
        ("inherit: [read]", format!(r#"{{"read":["owner"],{rest},"inherit":["read"]}}"#)),
        ("a prop: matcher in read", format!(r#"{{"read":["owner","prop:who"],{rest}}}"#)),
        (
            "a prop: matcher in write",
            r#"{"read":["owner"],"write":["owner","prop:who"],"delete":["owner"]}"#.to_string(),
        ),
    ];
    for (i, (what, policy)) in forms.iter().enumerate() {
        let body = format!(r#"{{"$policy":{policy}}}"#);
        bad(&v.at(v.ah, "PUT", &held, &[], Some(&body))?, &format!("a $policy with {what}"))?;
        let fresh = v.name(&format!("new{i}"));
        bad(&v.at(v.ah, "PUT", &fresh, &[], Some(&body))?, &format!("a creating $policy with {what}"))?;
        v.missing(&fresh, "the refused $policy")?;
    }
    v.unchanged(&held, &before, "a refused $policy")?;
    let body = format!(r#"{{"$policy":{{"read":["owner","sub:bob"],{rest},"inherit":false}}}}"#);
    status(&v.at(v.ah, "PUT", &held, &[], Some(&body))?, 200)
        .map_err(|e| format!("a $policy with inherit: false: {e}"))?;
    status(&v.get(v.bh, &held)?, 200).map_err(|e| format!("the policy with inherit: false is in force: {e}"))
}

/// `auth` may create a secret in `folder` exactly when it may create an object there with a `$policy`. Answers whether it may.
fn created_alike(v: &Vault, auth: &str, folder: &str, what: &str) -> Result<bool, String> {
    // Each caller has paths of their own, so nobody meets what the other created.
    let who = if auth == v.ah { "a" } else { "b" };
    let object = v.object(
        auth,
        "PUT",
        &format!("{folder}/{who}-object"),
        Some(&format!(r#"{{"k":"v","$policy":{OWNER_ONLY}}}"#)),
    )?;
    let secret = v.put(auth, &format!("{folder}/{who}-secret"), &json!({"value": v.value()}))?;
    same_admission(&object, &secret, what)
}

fn same_admission(object: &Resp, secret: &Resp, what: &str) -> Result<bool, String> {
    let admitted = (200..300).contains(&object.status);
    let same = if admitted {
        secret.status == 201
    } else {
        (secret.status, problem_code(secret)) == (object.status, problem_code(object))
    };
    if !same {
        return Err(format!(
            "{what}: creating the secret answers {} '{}', and an object with a $policy there {} '{}'",
            secret.status,
            problem_code(secret),
            object.status,
            problem_code(object)
        ));
    }
    Ok(admitted)
}

fn create_authority(v: &Vault, anchors: bool, claims: bool) -> Result<Option<Note>, String> {
    if !created_alike(v, v.bh, &v.name("free"), "where nothing is stored")? {
        return Err(format!("{UNAVAILABLE}the server does not let this caller create an object at a fresh path"));
    }
    let private = v.name("private");
    v.put_object(v.ah, &private, &format!(r#"{{"k":"v","$policy":{OWNER_ONLY}}}"#))?;
    created_alike(v, v.bh, &private, "below another principal's object")?;
    created_alike(v, v.ah, &private, "below the caller's own object")?;
    let mut left_out = Vec::new();
    if anchors {
        let anchor = v.name("anchor");
        let open = r#"{"$policy":{"inherit":true,"read":["public"],"write":["public"],"delete":["owner"]}}"#;
        v.put_object(v.ah, &anchor, open)?;
        v.put_object(v.bh, &format!("{anchor}/plain"), r#"{"k":"v"}"#)
            .map_err(|e| format!("a writer of the anchor creates an object with no $policy: {e}"))?;
        // A secret is born with a policy, so its creation is the act of whoever may set one there.
        if created_alike(v, v.bh, &anchor, "below another principal's governing anchor")? {
            return Err(
                "a caller who is not the anchor's owner created an object with a $policy, and a secret, below it"
                    .into(),
            );
        }
        if !created_alike(v, v.ah, &anchor, "below the caller's own governing anchor")? {
            return Err("the anchor's owner may not create a secret below it".into());
        }
        let under = |tag: &str| format!("{anchor}/{tag}");
        let (held, free) = ([under("h1"), under("h2")], [under("f1"), under("f2")]);
        for name in &held {
            v.made(name, &json!({"value": v.value()}))?;
        }
        for (what, field) in [("a PUT", &[][..]), ("a PUT with If-Match", &[("if-match", "\"x\"")][..])] {
            v.alike(&format!("{what} where the caller may not create"), &held, &free, |name| {
                let r = v.at(v.bh, "PUT", name, field, Some(&json!({"value": v.value()}).to_string()))?;
                client_error(&r, what)?;
                Ok(r)
            })?;
        }
    } else {
        left_out.push("object-policy-inheritance");
    }
    if claims {
        for (tag, what) in [("claim-o", "an object"), ("claim-s", "a secret")] {
            v.put_object(v.ah, &format!("{}/inner", v.name(tag)), r#"{"k":"v"}"#)
                .map_err(|e| format!("{what} above it: {e}"))?;
        }
        let object =
            v.object(v.bh, "PUT", &v.name("claim-o"), Some(&format!(r#"{{"k":"v","$policy":{OWNER_ONLY}}}"#)))?;
        let secret = v.put(v.bh, &v.name("claim-s"), &json!({"value": v.value()}))?;
        if same_admission(&object, &secret, "above another principal's object")? {
            return Err("a caller created a secret above another principal's object".into());
        }
        if (secret.status, problem_code(&secret).as_str()) == (409, "ancestor-claim") {
            // The rule is the last refusal: a broad policy and a failed precondition come before it.
            let write = |field: &[(&str, &str)], body: Value| {
                v.at(v.bh, "PUT", &v.name("claim-s"), field, Some(&body.to_string()))
            };
            bad(&write(&[], shared(&["read"]))?, "a broad creating $policy above another principal's object")?;
            let r = write(&[("if-match", "\"x\"")], json!({"value": v.value()}))?;
            failed_precondition(&r, "If-Match above another principal's object")?;
        }
    } else {
        left_out.push("ancestor-creation-guard");
    }
    Ok((!left_out.is_empty()).then(|| Note(format!("not checked, not advertised: {}", left_out.join(", ")))))
}

/// Bob makes a governing anchor above a secret alice already has. It gives him no part of her credential: only a secret's own
/// owner may change its `$policy`, whatever governs the path.
fn later_anchor(v: &Vault, reads_policy: bool, reads_access: bool) -> Result<(), String> {
    let folder = v.name("later");
    let p = format!("{folder}/key");
    let before = v.made(&p, &json!({"value": v.value()}))?;
    let anchor = r#"{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}"#;
    v.put_object(v.bh, &folder, anchor)?;
    if created_alike(v, v.ah, &folder, "below another principal's later anchor")? {
        return Err(format!("{UNAVAILABLE}the anchor does not govern what is created below it"));
    }
    let own: Value = serde_json::from_str(OWNER_ONLY).map_err(|e| e.to_string())?;
    let gone = |r: &Resp, what: &str| {
        vnd_problem(r, 404, "not-found").map_err(|e| format!("{what} the owner of a later anchor: {e}"))
    };
    gone(&v.put(v.bh, &p, &json!({"$policy": own}))?, "a $policy from")?;
    gone(&v.put(v.bh, &p, &json!({"value": v.value()}))?, "a value from")?;
    for method in ["GET", "DELETE"] {
        gone(&v.at(v.bh, method, &p, &[], None)?, &format!("{method} by"))?;
    }
    v.unchanged(&p, &before, "a request by the owner of a later anchor")?;

    // The secret's owner keeps the sole right to its policy, and here admits the anchor's owner to all the rest.
    status(&v.put(v.ah, &p, &shared(&["read", "write", "delete"]))?, 200)
        .map_err(|e| format!("a $policy from the secret's owner, below a later anchor: {e}"))?;
    status(&v.put(v.bh, &p, &json!({"value": v.value()}))?, 200)
        .map_err(|e| format!("control: the policy admits the anchor's owner: {e}"))?;
    let r = v.put(v.bh, &p, &json!({"$policy": own}))?;
    vnd_problem(&r, 403, "forbidden")
        .map_err(|e| format!("a $policy from the owner of a later anchor, who may read the secret: {e}"))?;
    let meta = |auth: &str, facet: &str| v.at(auth, "GET", &format!("{p}?meta={facet}"), &[], None);
    if reads_policy {
        gone(&meta(v.bh, "policy")?, "?meta=policy for")?;
        status(&meta(v.ah, "policy")?, 200).map_err(|e| format!("?meta=policy for the secret's owner: {e}"))?;
    }
    if reads_access {
        want_access(&meta(v.bh, "access")?, [true, true, true, false], "?meta=access for the owner of a later anchor")?;
        want_access(&meta(v.ah, "access")?, [true; 4], "?meta=access for the secret's owner")?;
    }
    Ok(())
}

fn object_apart(v: &Vault) -> Result<(), String> {
    let p = v.name("both");
    let before = v.made(&p, &json!({"value": v.value()}))?;
    status(&v.object(v.ah, "GET", &p, None)?, 404).map_err(|e| format!("the secret shows as an object: {e}"))?;
    let made = v.object(v.ah, "PUT", &p, Some(r#"{"note":"plain"}"#))?;
    status(&made, 201).map_err(|e| format!("creating an object where a secret is: {e}"))?;
    let object = v.object(v.ah, "GET", &p, None)?;
    status(&object, 200).and_then(|()| contains(&object.body, "plain"))?;
    v.unchanged(&p, &before, "an object at the same path")?;
    if let Some(tag) = &object.etag {
        let r = v.at(v.ah, "PUT", &p, &[("if-match", tag)], Some(&json!({"value": v.value()}).to_string()))?;
        failed_precondition(&r, "If-Match with the tag of the object at the same path")?;
    }
    status(&v.object(v.ah, "DELETE", &p, None)?, 204).map_err(|e| format!("deleting the object: {e}"))?;
    v.unchanged(&p, &before, "deleting the object at the same path")?;
    v.put_object(v.ah, &p, r#"{"note":"plain"}"#)?;
    status(&v.at(v.ah, "DELETE", &p, &[], None)?, 204).map_err(|e| format!("deleting the secret: {e}"))?;
    status(&v.object(v.ah, "GET", &p, None)?, 200)
        .map_err(|e| format!("deleting the secret removed the object: {e}"))?;

    // Nothing in the object tree, and no other secret, sees the secret below it.
    let top = v.name("top");
    let inner = format!("{top}/inner");
    let before = v.made(&inner, &json!({"value": v.value()}))?;
    status(&v.put(v.bh, &top, &json!({"value": v.value()}))?, 201)
        .map_err(|e| format!("another principal's secret above it: {e}"))?;
    status(&v.object(v.bh, "PUT", &top, Some(r#"{"k":"v"}"#))?, 201)
        .map_err(|e| format!("another principal's object above it: {e}"))?;
    status(&v.object(v.bh, "DELETE", &top, None)?, 204).map_err(|e| format!("deleting the object above it: {e}"))?;
    v.unchanged(&inner, &before, "an object above it")
}

fn hidden(v: &Vault, reads_policy: bool, reads_access: bool) -> Result<(), String> {
    let held = [v.name("h1"), v.name("h2")];
    let free = [v.name("f1"), v.name("f2")];
    let before = v.made(&held[0], &json!({"value": v.value()}))?;
    v.made(&held[1], &json!({"value": v.value()}))?;
    let mut asks = vec![("GET", ""), ("HEAD", ""), ("DELETE", "")];
    asks.extend(reads_policy.then_some([("GET", "?meta=policy"), ("GET", "?meta=policy&raw=1")]).into_iter().flatten());
    asks.extend(reads_access.then_some(("GET", "?meta=access")));
    for (method, query) in asks {
        v.alike(&format!("{method} {query} from a caller who may not read"), &held, &free, |name| {
            let r = v.at(v.bh, method, &format!("{name}{query}"), &[], None)?;
            status(&r, 404)?;
            if method != "HEAD" && problem_code(&r) != "not-found" {
                return Err(format!("wanted restact_code 'not-found', got '{}'", truncate(&r.body)));
            }
            Ok(r)
        })?;
    }
    // The create would succeed at a free name, so the refusal is the not-found answer.
    status(&v.put(v.bh, &v.name("mine"), &json!({"value": v.value()}))?, 201)
        .map_err(|e| format!("control: the caller creates a secret of their own: {e}"))?;
    let r = v.put(v.bh, &held[0], &json!({"value": v.value()}))?;
    vnd_problem(&r, 404, "not-found")
        .map_err(|e| format!("a PUT from a caller who may neither read nor write: {e}"))?;
    // Refused at a free name, so refused alike where a secret is.
    for (what, field, body, want) in [
        ("a PUT with If-Match", &[("if-match", "\"x\"")][..], json!({"connectors": []}), 412),
        ("a PUT with a broad creating $policy", &[][..], shared(&["read"]), 400),
    ] {
        v.alike(&format!("{what} from a caller who may not read"), &held, &free, |name| {
            let r = v.at(v.bh, "PUT", name, field, Some(&body.to_string()))?;
            status(&r, want)?;
            Ok(r)
        })?;
    }
    v.unchanged(&held[0], &before, "a refused request")?;

    status(&v.put(v.ah, &held[0], &shared(&["read"]))?, 200)?;
    let before = v.read(&held[0])?;
    status(&v.get(v.bh, &held[0])?, 200).map_err(|e| format!("control: a reader: {e}"))?;
    for (what, r) in [
        ("a value from a reader", v.put(v.bh, &held[0], &json!({"value": v.value()}))?),
        (
            "a failed If-Match from a reader, after the authority",
            v.at(v.bh, "PUT", &held[0], &[("if-match", "\"x\"")], Some(&json!({"value": v.value()}).to_string()))?,
        ),
        ("a $policy from a reader", v.put(v.bh, &held[0], &shared(&["read", "write"]))?),
        ("a DELETE from a reader", v.at(v.bh, "DELETE", &held[0], &[], None)?),
    ] {
        vnd_problem(&r, 403, "forbidden").map_err(|e| format!("{what}: {e}"))?;
    }
    v.unchanged(&held[0], &before, "a refused request")?;
    status(&v.put(v.ah, &held[0], &shared(&["read", "write"]))?, 200)?;
    status(&v.put(v.bh, &held[0], &json!({"value": v.value()}))?, 200)
        .map_err(|e| format!("a writer sets a value: {e}"))?;
    let r = v.put(v.bh, &held[0], &shared(&["read", "write", "delete"]))?;
    vnd_problem(&r, 403, "forbidden").map_err(|e| format!("a $policy from a writer who does not own the secret: {e}"))
}

fn credentials(v: &Vault) -> Result<(), String> {
    let held = [v.name("h1"), v.name("h2")];
    let free = [v.name("f1"), v.name("f2")];
    let before = v.made(&held[0], &json!({"value": v.value()}))?;
    v.made(&held[1], &json!({"value": v.value()}))?;
    let body = json!({"value": v.value()}).to_string();
    let ask = |auth: Option<&str>, method: &str, name: &str, want: u16| -> Result<Resp, String> {
        let put = method == "PUT";
        let h: &[(&str, &str)] = if put { &[JSON] } else { &[] };
        let r = v.send(auth, method, &format!("/secrets/{name}"), h, put.then_some(body.as_str()))?;
        status(&r, want)?;
        Ok(r)
    };
    let invalid = Some("Bearer not-a-token");
    for (who, auth, method, want) in [
        ("an invalid credential", invalid, "GET", 401),
        ("an invalid credential", invalid, "PUT", 401),
        ("an invalid credential", invalid, "DELETE", 401),
        ("no credential", None, "PUT", 401),
        ("no credential", None, "DELETE", 401),
        ("no credential", None, "GET", 404),
    ] {
        v.alike(&format!("{method} with {who}"), &held, &free, |name| ask(auth, method, name, want))?;
    }
    status(&v.send(invalid, "GET", "/secrets", &[], None)?, 401)
        .map_err(|e| format!("GET /secrets with an invalid credential: {e}"))?;
    let listed = v.send(None, "GET", &format!("/secrets?prefix={}", form_enc(&format!("{}/", v.base))), &[], None)?;
    status(&listed, 200).map_err(|e| format!("GET /secrets with no credential: {e}"))?;
    if json_of(&listed)["secrets"] != json!([]) {
        return Err(format!("the anonymous caller is shown secrets: {}", truncate(&listed.body)));
    }
    v.missing(&free[0], "a refused PUT")?;
    v.unchanged(&held[0], &before, "a refused request")?;
    let open = json!({"$policy": {"read": ["public"], "write": ["owner"], "delete": ["owner"]}});
    status(&v.put(v.ah, &held[0], &open)?, 200).map_err(|e| format!("sharing a secret with public: {e}"))?;
    let r = v.send(None, "GET", &format!("/secrets/{}", held[0]), &[], None)?;
    status(&r, 200).and_then(|()| shown(&r)).map_err(|e| format!("GET of a public secret with no credential: {e}"))?;
    Ok(())
}

fn sub_token(v: &Vault) -> Result<(), String> {
    let (held, free) = ([v.name("o"), v.name("o/h2")], [v.name("o/f1"), v.name("o/f2")]);
    v.put_object(v.ah, &held[0], r#"{"k":"v"}"#)?;
    let before = v.made(&held[0], &json!({"value": v.value()}))?;
    v.made(&held[1], &json!({"value": v.value()}))?;
    let mint = json!({"prefix": held[0]}).to_string();
    let r = v.send(Some(v.ah), "POST", "/act/tokens/sub", &[JSON], Some(&mint))?;
    status(&r, 200).map_err(|e| format!("minting a sub-token: {e}"))?;
    let sub = format!("Bearer {}", json_of(&r)["token"].as_str().ok_or("the sub-token response has no token")?);
    status(&v.object(&sub, "GET", &held[0], None)?, 200)
        .map_err(|e| format!("control: the sub-token reads the object: {e}"))?;
    for method in ["GET", "HEAD", "PUT", "DELETE"] {
        v.alike(&format!("{method} with a path-scoped sub-token"), &held, &free, |name| {
            let body = (method == "PUT").then(|| json!({"value": v.value()}).to_string());
            let r = v.at(&sub, method, name, &[], body.as_deref())?;
            if method == "HEAD" {
                status(&r, 403)?;
            } else {
                vnd_problem(&r, 403, "forbidden")?;
            }
            Ok(r)
        })?;
    }
    let r = v.send(Some(&sub), "GET", "/secrets", &[], None)?;
    vnd_problem(&r, 403, "forbidden").map_err(|e| format!("GET /secrets with a path-scoped sub-token: {e}"))?;
    if v.at(&sub, "OPTIONS", &held[0], &[], None)?.status == 403 {
        return Err("OPTIONS is refused to a path-scoped sub-token".into());
    }
    v.missing(&free[0], "a refused PUT")?;
    v.unchanged(&held[0], &before, "a refused request")
}

// ---- listing ----------------------------------------------------------------------------------------------

/// The entries of `GET /secrets?prefix=<prefix>` for `auth`, following its page tokens, and the first of those tokens.
fn listing(v: &Vault, auth: &str, prefix: &str, size: Option<usize>) -> Result<(Vec<Value>, Option<String>), String> {
    let (mut rows, mut first, mut token) = (Vec::new(), None, None::<String>);
    for _ in 0..200 {
        let mut uri = format!("/secrets?prefix={}", form_enc(prefix));
        uri.extend(size.map(|n| format!("&pageSize={n}")));
        uri.extend(token.as_ref().map(|t| format!("&pageToken={}", form_enc(t))));
        let r = v.send(Some(auth), "GET", &uri, &[], None)?;
        status(&r, 200).map_err(|e| format!("GET /secrets: {e}"))?;
        if !r.cache_control.as_deref().unwrap_or_default().contains("no-store") {
            return Err(format!("GET /secrets carries no Cache-Control: no-store: {:?}", r.cache_control));
        }
        let page = json_of(&r);
        if let Some(other) =
            page.as_object().and_then(|o| o.keys().find(|k| !["secrets", "nextPageToken"].contains(&k.as_str())))
        {
            return Err(format!("a page of the listing has a member `{other}`"));
        }
        let entries = page["secrets"].as_array().ok_or("`secrets` is not an array")?;
        if size.is_some_and(|n| entries.len() > n) {
            return Err(format!("a page holds {} entries, more than its pageSize", entries.len()));
        }
        rows.extend(entries.iter().cloned());
        token = match &page["nextPageToken"] {
            Value::Null => None,
            Value::String(t) => Some(t.clone()).filter(|t| !t.is_empty()),
            other => return Err(format!("`nextPageToken` is not a string: {other}")),
        };
        first = first.or_else(|| token.clone());
        if token.is_none() {
            return Ok((rows, first));
        }
    }
    Err("the listing did not end within 200 pages".into())
}

fn listing_checks(r: &mut Runner, ah: &str, bh: &str) {
    r.run("OPT/SECRETS-LIST", OPT, |c| in_vault(c, ah, bh, list_rules));
    let (lists, folders) = (r.features.contains("object-listing"), r.features.contains("object-listing-prefix"));
    if gate(r, "OPT/SECRETS-UNLISTED", "data-plane") {
        r.run("OPT/SECRETS-UNLISTED", OPT, |c| in_vault(c, ah, bh, |v| unlisted(c, v, lists, folders)));
    }
    if gate(r, "OPT/SECRETS-FACET", "mcp-facet") {
        r.run("OPT/SECRETS-FACET", OPT, |c| in_vault(c, ah, bh, |v| facet(v, lists)));
    }
}

fn list_rules(v: &Vault) -> Result<(), String> {
    let folder = format!("{}/", v.name("l"));
    // Code point order, which neither a case-insensitive nor a segment-wise order gives.
    let ordered = ["B", "a", "a-b", "a/b", "b"].map(|t| format!("{folder}{t}"));
    let mut want = Vec::new();
    for i in [3, 0, 4, 1, 2] {
        let body = match i {
            0 => json!({}),
            1 => {
                json!({"value": v.value(), "connectors": [v.name("conn")], "verifiers": [{"route": "a:b", "owner": "alice"}]})
            }
            _ => json!({"value": v.value()}),
        };
        let mut entry = v.made(&ordered[i], &body)?.body;
        entry["name"] = json!(ordered[i]);
        want.push((i, entry));
    }
    want.sort_by_key(|(i, _)| *i);
    let want: Vec<Value> = want.into_iter().map(|(_, e)| e).collect();
    let outside = v.name("m/x");
    v.made(&outside, &json!({"value": v.value()}))?;
    let same = |what: &str, got: &[Value]| {
        if got == want {
            Ok(())
        } else {
            Err(format!("{what} is not the secrets under the prefix, by name: {}", truncate(&json!(got).to_string())))
        }
    };
    same("the listing", &listing(v, v.ah, &folder, None)?.0)?;
    same("the listing of a prefix with a leading /", &listing(v, v.ah, &format!("/{folder}"), None)?.0)?;
    let (paged, token) = listing(v, v.ah, &folder, Some(2))?;
    same("the listing in pages of 2", &paged)?;
    let token = token.ok_or("pages of 2 over 5 secrets came with no nextPageToken")?;

    let other = format!("{}/", v.name("m"));
    let of = |query: String| v.send(Some(v.ah), "GET", &format!("/secrets?{query}"), &[], None);
    let bound = of(format!("prefix={}&pageSize=2&pageToken={}", form_enc(&other), form_enc(&token)))?;
    bad(&bound, "a pageToken sent with another prefix")?;
    bad(&of(format!("prefix={}", form_enc(folder.trim_end_matches('/'))))?, "a prefix that does not end in /")?;
    for size in ["0", "-1", "abc"] {
        bad(&of(format!("pageSize={size}"))?, &format!("pageSize={size}"))?;
    }
    // Clients may not build a token, and no rule says how a server answers one, so it may refuse this or list.
    let built = of("pageToken=conformance".into())?;
    if built.status >= 400 {
        bad(&built, "a pageToken that the server did not give")?;
    }
    let head = v.send(Some(v.ah), "HEAD", &format!("/secrets?prefix={}", form_enc(&folder)), &[], None)?;
    status(&head, 200).map_err(|e| format!("HEAD /secrets: {e}"))?;
    if !head.body.is_empty() {
        return Err("HEAD /secrets is answered with a body".into());
    }
    same("the listing with a pageSize over any maximum", &listing(v, v.ah, &folder, Some(1_000_000_000))?.0)?;

    // Another caller sees what they may read, and no sign that there is more.
    for size in [None, Some(1)] {
        let (hidden, more) = listing(v, v.bh, &folder, size)?;
        if !hidden.is_empty() || more.is_some() {
            return Err(format!(
                "a caller who may read none is shown {} entries and, with pageSize {size:?}, the nextPageToken {more:?}",
                hidden.len()
            ));
        }
    }
    let nothing = v.name("nothing");
    let page = |prefix: &str| -> Result<AnswerParts, String> {
        let r = v.send(Some(v.bh), "GET", &format!("/secrets?prefix={}", form_enc(prefix)), &[], None)?;
        Ok(answer_parts(&r, prefix))
    };
    let (held, free) =
        ([page(&folder)?, page(&other)?], [page(&format!("{nothing}/"))?, page(&format!("{nothing}2/"))?]);
    if let Some(part) = telling_part(&held, &free) {
        return Err(format!("the listing tells a caller that it leaves secrets out: {part}"));
    }
    let shares = v.put(v.ah, &ordered[1], &shared(&["read"]))?;
    status(&shares, 200)?;
    let (seen, _) = listing(v, v.bh, &folder, None)?;
    if seen != want[1..2] {
        return Err(format!("a reader of one secret is listed {}", truncate(&json!(seen).to_string())));
    }
    // A server may give a token with every full page, so a folder that holds one secret and no other says what is usual.
    let alone = v.name("alone/a");
    status(&v.put(v.bh, &alone, &json!({}))?, 201).map_err(|e| format!("control: another caller's own secret: {e}"))?;
    let (_, usual) = listing(v, v.bh, &format!("{}/", v.name("alone")), Some(1))?;
    let (seen, more) = listing(v, v.bh, &folder, Some(1))?;
    if seen != want[1..2] || more.is_some() != usual.is_some() {
        return Err(format!(
            "pages of 1 tell a reader of one secret that there are more: {}, nextPageToken {more:?}, and {usual:?} where it is alone",
            truncate(&json!(seen).to_string())
        ));
    }
    Ok(())
}

/// `text` names neither the secret nor the key a server keeps it under.
fn names_no_secret(text: &str, name: &str, what: &str) -> Result<(), String> {
    if text.contains(name) || text.contains("@secrets") {
        return Err(format!("{what} names a secret"));
    }
    Ok(())
}

fn unlisted(c: &Client, v: &Vault, lists: bool, folders: bool) -> Result<Option<Note>, String> {
    let (secret, object) = (v.name("l/secret"), v.name("l/object"));
    v.made(&secret, &json!({"value": v.value()}))?;
    v.put_object(v.ah, &object, r#"{"k":"v"}"#)?;
    let auth = [("authorization", v.ah)];
    if lists {
        let uri =
            if folders { format!("/act?prefix={}", form_enc(&format!("{}/", v.name("l")))) } else { "/act".into() };
        listed_object(c, &uri, &auth, &object)?.ok_or("control: the object listing does not show the object")?;
        let mut rows = String::new();
        read_listing(c, &uri, &auth, |page, _| {
            rows.push_str(&json!(page).to_string());
            Ok(false)
        })?;
        names_no_secret(&rows, &secret, "the object listing")?;
    }
    let disc = v.send(Some(v.ah), "GET", "/.well-known/restact", &[], None)?;
    status(&disc, 200)?;
    names_no_secret(&disc.body, &secret, "discovery")?;
    let spec = v.send(Some(v.ah), "GET", "/openapi.json", &[], None)?;
    if spec.status == 200 {
        names_no_secret(&spec.body, &secret, "the OpenAPI document")?;
    }
    for path in [format!("@secrets/{secret}"), format!("secrets/{secret}")] {
        client_error(&v.object(v.ah, "GET", &path, None)?, &format!("GET /act/{path}"))?;
    }
    Ok((!lists).then(|| Note("object-listing is not advertised, so no listing was read".into())))
}

fn facet(v: &Vault, lists: bool) -> Result<Option<Note>, String> {
    let (secret, object) = (v.name("f/secret"), v.name("f/object"));
    v.put_object(v.ah, &object, r#"{"k":"v"}"#)?;
    let version = v.made(&secret, &json!({"value": v.value()}))?.version().unwrap_or_default().to_string();
    let tools = mcp_request(&v.c, Some(v.ah), "tools/list", json!({}))?;
    let list = tools["tools"].as_array().ok_or_else(|| format!("no tools: {}", truncate(&tools.to_string())))?;
    if let Some(t) = list.iter().find(|t| t["name"].as_str().is_none_or(|n| n.to_ascii_lowercase().contains("secret")))
    {
        return Err(format!("tools/list has a tool for secrets: {}", t["name"]));
    }
    let call = |tool: &str, args: Value| -> Result<Value, String> {
        let r = mcp_tool_call(&v.c, v.ah, tool, args)?;
        holds_no_value(&r).map_err(|e| format!("{tool}: {e}"))?;
        mcp_tool_result(&r)
    };
    names_no_secret(&call("list_verbs", json!({}))?.to_string(), &secret, "list_verbs")?;
    if lists {
        let mut rows = String::new();
        let page = |token: Option<&str>| -> Result<Value, String> {
            let mut args = json!({"prefix": format!("{}/", v.name("f"))});
            if let Some(token) = token {
                args["pageToken"] = token.into();
            }
            let got = call("list_objects", args)?;
            names_no_secret(&got.to_string(), &secret, "list_objects")?;
            if mcp_is_error(&got) {
                return Err(format!("control: list_objects is refused: {}", truncate(&got.to_string())));
            }
            Ok(got["structuredContent"].clone())
        };
        read_pages("list_objects", None, page, |page, _| {
            rows.push_str(&json!(page).to_string());
            Ok(false)
        })?;
        contains(&rows, &object).map_err(|e| format!("control: list_objects does not list the object: {e}"))?;
    }
    let got = call("get_object", json!({"path": object}))?;
    if mcp_is_error(&got) {
        return Err(format!("control: get_object does not read an ordinary object: {}", truncate(&got.to_string())));
    }
    for path in [secret.clone(), format!("secrets/{secret}"), format!("@secrets/{secret}")] {
        let got = call("get_object", json!({"path": path}))?;
        if !mcp_is_error(&got) {
            return Err(format!("get_object of {path} is not refused (the secret's version is {version}): {got}"));
        }
    }
    Ok((!lists).then(|| Note("object-listing is not advertised, so no object was listed".into())))
}

// ---- code -------------------------------------------------------------------------------------------------

fn code_checks(r: &mut Runner, ah: &str, bh: &str, has_js: bool) {
    if js_gate(r, has_js, "OPT/SECRETS-CODE", "object-data-access") {
        let more: Vec<_> = [("query", "verb-object-query"), ("remove", "object-remove"), ("delete", "object-delete")]
            .into_iter()
            .filter(|(_, token)| r.features.contains(*token))
            .map(|(op, _)| op)
            .collect();
        r.run("OPT/SECRETS-CODE", OPT, |c| in_vault(c, ah, bh, |v| code_reaches_none(v, &more)));
    }
    if js_gate(r, has_js, "OPT/SECRETS-NO-HOOK", "lifecycle-hooks")
        && gate(r, "OPT/SECRETS-NO-HOOK", "object-data-access")
    {
        r.run("OPT/SECRETS-NO-HOOK", OPT, |c| in_vault(c, ah, bh, no_hook));
    }
    if gate(r, "OPT/SECRETS-LISTS-CONNECTORS", "property-inheritance")
        && js_gate(r, has_js, "OPT/SECRETS-LISTS-CONNECTORS", "data-properties")
    {
        r.run("OPT/SECRETS-LISTS-CONNECTORS", OPT, |c| in_vault(c, ah, bh, |v| only_as_stored(v, "connectors")));
    }
    if gate(r, "OPT/SECRETS-LISTS-VERIFIERS", "property-inheritance")
        && js_gate(r, has_js, "OPT/SECRETS-LISTS-VERIFIERS", "data-properties")
    {
        r.run("OPT/SECRETS-LISTS-VERIFIERS", OPT, |c| in_vault(c, ah, bh, |v| only_as_stored(v, "verifiers")));
    }
}

/// One use of the object interface per call: a server may end a call whose access it refuses.
const REACH_SRC: &str = r#"function invoke(i){
  var q = JSON.parse(i), r;
  try {
    if (q.op === "get") r = obj.getAt(q.path, q.prop);
    if (q.op === "set") { obj.setAt(q.path, q.prop, "changed"); r = "stored"; }
    if (q.op === "shape") r = obj.shapeAt(q.path);
    if (q.op === "remove") { obj.removeAt(q.path, q.prop); r = "removed"; }
    if (q.op === "delete") { obj.deleteAt(q.path); r = "deleted"; }
    if (q.op === "query") r = obj.query({prefix: q.path + "/", limit: 50}).objects;
  } catch (e) { return "refused: " + e + " " + JSON.stringify(e); }
  if (r === undefined || r === null || r.length === 0) return "none";
  if (q.op === "shape" && !r.properties.length && !r.children.length && !r.verbs.length) return "none";
  return "got:" + JSON.stringify(r);
}"#;

/// `answer` whole, and each word of it by its place. A request id in an error's text then hides nothing but itself, wherever
/// the server puts the error's code.
fn words(answer: String) -> AnswerParts {
    let split = answer.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_')).filter(|w| !w.is_empty());
    let mut parts: AnswerParts = split.enumerate().map(|(i, w)| (format!("word {i}"), w.to_string())).collect();
    parts.insert("answer".into(), answer);
    parts
}

/// `more` names the operations of [`REACH_SRC`] that need a feature of their own and may be asked for.
fn code_reaches_none(v: &Vault, more: &[&str]) -> Result<Option<Note>, String> {
    let (secret, folder) = (v.name("s/one"), v.name("s"));
    let before = v.made(&secret, &json!({"value": v.value(), "connectors": [v.name("conn")]}))?;
    let object = v.name("s/object");
    v.put_object(v.ah, &folder, r#"{"k":"v"}"#)?;
    v.put_object(v.ah, &object, r#"{"version":"plain"}"#)?;
    let route = format!("{}:reach", v.name("code"));
    status(&v.deploy(v.ah, &route, "", REACH_SRC)?, 201).map_err(|e| format!("deploying the probe verb: {e}"))?;
    // What the verb learns, a refusal with its words, and the path masked.
    let reach = |op: &str, path: &str, prop: &str| -> Result<String, String> {
        let input = json!({"op": op, "path": path, "prop": prop}).to_string();
        let r =
            v.send(Some(v.ah), "POST", &format!("/act/{route}"), &[("content-type", "text/plain")], Some(&input))?;
        let said = if r.status == 200 {
            r.body
        } else {
            format!("refused: {} {} {}", r.status, problem_code(&r), json_of(&r)["detail"])
        };
        Ok(said.replace(path, "<path>").replace(path.trim_start_matches("@secrets/"), "<name>"))
    };
    for op in ["get", "set", "shape"] {
        let got = reach(op, &object, "version")?;
        if !got.starts_with("got:") {
            return Err(format!("control: `{op}` of an ordinary object: {}", truncate(&got)));
        }
    }
    contains(&v.object(v.ah, "GET", &object, None)?.body, "changed")
        .map_err(|e| format!("control: the verb's write is not stored: {e}"))?;
    let shape = reach("shape", &folder, "")?;
    let children = shape.strip_prefix("got:").and_then(|s| serde_json::from_str::<Value>(s).ok()).unwrap_or_default();
    let lists = |tail: &str| {
        children["children"].as_array().is_some_and(|c| c.iter().any(|p| p.as_str().is_some_and(|p| p.ends_with(tail))))
    };
    if !lists("object") {
        return Err(format!("control: `shape` does not list the object: {}", truncate(&shape)));
    }
    if lists("one") || shape.contains("@secrets") {
        return Err(format!("a `shape` names a secret: {}", truncate(&shape)));
    }

    // A read has no error to give, so it may find nothing. The others must be refused.
    let mut asks = vec![
        ("get", "s/one", "version", false),
        ("get", "s/one", "value", false),
        ("get", "s/one", "connectors", false),
        ("shape", "s/one", "", false),
        ("shape", "s", "", false),
        ("set", "s/one", "connectors", true),
    ];
    for (op, tag, prop) in [("query", "s", ""), ("remove", "s/one", "connectors"), ("delete", "s/one", "")] {
        if more.contains(&op) {
            asks.push((op, tag, prop, true));
        }
    }
    let kind = |answer: &str| answer.split(':').next().unwrap_or_default().to_string();
    for (op, tag, prop, refused) in asks {
        let name = v.name(tag);
        let at = format!("@secrets/{name}");
        let (mut held, mut free) = (Vec::new(), Vec::new());
        for _ in 0..2 {
            for (side, path) in [(&mut held, &at), (&mut free, &format!("@secrets/{}", v.name("f/ree")))] {
                side.push(words(reach(op, path, prop)?));
            }
        }
        let got = &held[0]["answer"];
        if kind(got) != "refused" && (refused || got != "none") {
            return Err(format!("`{op}` of {at} is not refused: {}", truncate(got)));
        }
        if let Some(part) = telling_part(&held, &free) {
            return Err(format!("`{op}` of {at} tells a verb whether the secret exists: {part}"));
        }
        let like = reach(op, &format!("@conformance/{name}"), prop)?;
        if kind(&like) != kind(got) {
            return Err(format!("`{op}` of {at} is answered '{got}', and of @conformance/{name} '{like}'"));
        }
        // The plain path is an ordinary object path, where nothing is stored.
        if ["get", "remove", "delete"].contains(&op) {
            let got = reach(op, &name, prop)?;
            if op == "get" && got.starts_with("got:") {
                return Err(format!("`get` at the secret's name reads it: {}", truncate(&got)));
            }
        }
    }
    if more.contains(&"query") {
        let rows = reach("query", &folder, "")?;
        if !rows.contains("/object") {
            return Err(format!("control: `query` does not list the object: {}", truncate(&rows)));
        }
        if rows.contains("/one") || rows.contains("@secrets") {
            return Err("a `query` names a secret".into());
        }
    }
    v.unchanged(&secret, &before, "a verb")?;
    let not_asked: Vec<_> = ["query", "remove", "delete"].into_iter().filter(|op| !more.contains(op)).collect();
    Ok((!not_asked.is_empty()).then(|| Note(format!("not advertised, so not asked: {}", not_asked.join(", ")))))
}

fn no_hook(v: &Vault) -> Result<(), String> {
    let (folder, mark) = (v.name("h"), v.name("mark"));
    v.put_object(v.ah, &mark, r#"{"k":"v"}"#)?;
    let src = format!(
        r#"function invoke(i){{ obj.setAt("{mark}", i.indexOf("{folder}/secret") >= 0 ? "forsecret" : "hookran", "yes"); return "ok"; }}"#
    );
    for hook in ["onCreate", "onChange", "onDelete"] {
        status(&v.deploy(v.ah, &format!("{folder}/%7Bid%7D:{hook}"), "", &src)?, 201)
            .map_err(|e| format!("deploying {hook}: {e}"))?;
    }
    let marked = |by: &[&str]| -> Result<(), String> {
        let r = v.object(v.ah, "GET", &mark, None)?;
        status(&r, 200)?;
        if by.iter().any(|m| r.body.contains(m)) {
            return Err("a lifecycle hook ran for a secret".into());
        }
        Ok(())
    };
    let secret = format!("{folder}/secret");
    v.made(&secret, &json!({"value": v.value()}))?;
    status(&v.put(v.ah, &secret, &json!({"value": v.value()}))?, 200)?;
    status(&v.at(v.ah, "DELETE", &secret, &[], None)?, 204)?;
    // A hook runs after the write it follows, so one for the secret may still be on its way. Its input need not name the
    // path, so until an object is stored here any run at all is one for the secret.
    std::thread::sleep(Duration::from_secs(1));
    marked(&["forsecret", "hookran"])?;
    v.put_object(v.ah, &format!("{folder}/object"), r#"{"k":"v"}"#)?;
    if !poll_body(&v.c, v.ah, &mark, "hookran", 15)? {
        return Err("control: no hook ran for an ordinary object".into());
    }
    marked(&["forsecret"])
}

/// `member` is declared, with a default, over a folder that also stores it. An ordinary object there shows what a read does
/// with both, so their absence from the secret means something.
fn only_as_stored(v: &Vault, member: &str) -> Result<(), String> {
    let folder = v.name("p");
    let (secret, object) = (format!("{folder}/secret"), format!("{folder}/object"));
    let carrier = format!("{folder}/%7Bid%7D:lists");
    status(&v.deploy(v.ah, &carrier, "", r#"function invoke(i){ return "{}"; }"#)?, 201)
        .map_err(|e| format!("deploying the verb that declares `{member}`: {e}"))?;
    props_exposed_as(&v.c, v.ah, &carrier, &["PUT"])?;
    let list = |tag: &str| {
        if member == "verifiers" {
            json!([{"route": format!("{}:hook", v.name(tag)), "owner": "alice"}])
        } else {
            json!([v.name(tag)])
        }
    };
    let decls = json!({"dataProperties": [{
        "name": member, "inherit": true, "default": list("from-default").to_string(),
        "acl": {"read": ["public"], "write": ["owner"]},
    }]});
    let r = v.send(Some(v.ah), "PUT", &format!("/act/{carrier}/props"), &[JSON], Some(&decls.to_string()))?;
    status(&r, 204).map_err(|e| format!("declaring `{member}`: {e}"))?;
    v.put_object(v.ah, &object, r#"{"k":"v"}"#)?;
    v.made(&secret, &json!({"value": v.value()}))?;
    let shows = |what: &str, tag: &str| -> Result<(), String> {
        let r = v.object(v.ah, "GET", &object, None)?;
        contains(&r.body, tag).map_err(|e| format!("control: {what} on an ordinary object: {e}"))?;
        if v.read(&secret)?.body[member] != json!([]) {
            return Err(format!("the secret shows {what} as `{member}`"));
        }
        Ok(())
    };
    shows("a declared default", "from-default")?;
    v.put_object(v.ah, &folder, &json!({member: list("from-ancestor").to_string()}).to_string())?;
    shows("an inherited value", "from-ancestor")?;
    let own = list("own");
    status(&v.put(v.ah, &secret, &json!({member: own}))?, 200)?;
    let now = v.read(&secret)?;
    if now.body[member] != own {
        return Err(format!("the secret does not show the `{member}` it stores: {}", now.body));
    }
    Ok(())
}

// ---- webhooks, the planted value, delegation --------------------------------------------------------------

fn webhook_checks(r: &mut Runner, ah: &str, bh: &str, has_js: bool) {
    let mut ready = |id| gate(r, id, "verb-http-handler") && js_gate(r, has_js, id, WEBHOOK_TOKEN);
    let binds = ready("OPT/SECRETS-BIND-WEBHOOK");
    let inherits = ready("OPT/SECRETS-INHERITED-USE");
    if binds {
        r.run("OPT/SECRETS-BIND-WEBHOOK", OPT, |c| in_vault(c, ah, bh, bound_webhook));
    }
    if inherits
        && gate(r, "OPT/SECRETS-INHERITED-USE", "inherited-matcher")
        && gate(r, "OPT/SECRETS-INHERITED-USE", "object-policy-inheritance")
    {
        r.run("OPT/SECRETS-INHERITED-USE", OPT, |c| in_vault(c, ah, bh, inherited_use));
    }
}

/// Deploys a webhook that names `secret` as its key.
fn deploy_webhook(v: &Vault, auth: &str, route: &str, secret: &str) -> Result<Resp, String> {
    let params = format!("&exec=public&http=true&object=deny&compose=deny&verify=github&verify_secret={secret}");
    v.deploy(auth, route, &params, r#"function invoke(i){ return "ok"; }"#)
}

fn needs_github(v: &Vault) -> Result<(), String> {
    let disc = v.send(Some(v.ah), "GET", "/.well-known/restact", &[], None)?;
    if webhook_schemes(&disc.body).is_some_and(|l| !l.iter().any(|s| s == "github")) {
        return Err(format!("{UNAVAILABLE}webhookSchemes does not list 'github'"));
    }
    Ok(())
}

fn use_refused(r: &Resp, code: &str, what: &str) -> Result<(), String> {
    vnd_problem(r, 403, code).map_err(|e| format!("{what}: {e}"))
}

/// A deployment may name a key its deployer may read and whose `verifiers` name the route and its owner.
fn bound_webhook(v: &Vault) -> Result<(), String> {
    needs_github(v)?;
    let (key, space) = (v.name("key"), v.name("hook"));
    let (mine, theirs) = (format!("{space}/a:recv"), format!("{space}-b/b:recv"));
    // Bound for bob's route too, so his refusal is about who may use the key.
    let theirs_too = json!({"value": v.value(), "verifiers": [{"route": theirs, "owner": "bob"}]});
    let (held, free) = ([key.clone(), v.name("key2")], [v.name("nokey"), v.name("nokey2")]);
    for name in &held {
        v.made(name, &theirs_too)?;
    }
    v.alike("a deployer who may not read the key", &held, &free, |name| {
        let r = deploy_webhook(v, v.bh, &theirs, name)?;
        use_refused(&r, "secret-denied", "a deployment")?;
        Ok(r)
    })?;
    let not_bound = |auth: &str, route: &str, what: &str| {
        use_refused(&deploy_webhook(v, auth, route, &key)?, "secret-not-bound", what)
    };
    not_bound(v.ah, &mine, "a key whose verifiers name another route")?;
    let bind = |verifiers: Value| -> Result<(), String> {
        status(&v.put(v.ah, &key, &json!({"verifiers": verifiers}))?, 200)
            .map_err(|e| format!("writing verifiers: {e}"))
    };
    bind(json!([{"route": mine, "owner": "bob"}]))?;
    not_bound(v.ah, &mine, "a key whose verifiers name the route with another owner")?;
    bind(json!([{"route": mine, "owner": "alice"}]))?;
    status(&deploy_webhook(v, v.ah, &mine, &key)?, 201)
        .map_err(|e| format!("a key bound to the route and its owner: {e}"))?;
    status(&v.put(v.ah, &key, &shared(&["read"]))?, 200)?;
    not_bound(v.bh, &theirs, "a deployer who may read a key not bound to the route")
}

/// Whoever reads a secret through `inherited` alone sees its metadata and may not use it.
fn inherited_use(v: &Vault) -> Result<(), String> {
    needs_github(v)?;
    let (team, route) = (v.name("team"), format!("{}:recv", v.name("hook")));
    let key = format!("{team}/key");
    let anchor =
        json!({"$policy": {"inherit": true, "read": ["owner", "sub:bob"], "write": ["owner"], "delete": ["owner"]}});
    v.put_object(v.ah, &team, &anchor.to_string())?;
    v.made(&key, &json!({"value": v.value(), "verifiers": [{"route": route, "owner": "bob"}]}))?;
    let read_by = |who: &str| -> Result<(), String> {
        let policy = json!({"$policy": {"read": ["owner", who], "write": ["owner"], "delete": ["owner"]}});
        status(&v.put(v.ah, &key, &policy)?, 200).map_err(|e| format!("a $policy whose read holds {who}: {e}"))
    };
    read_by("inherited")?;
    status(&v.get(v.bh, &key)?, 200).map_err(|e| format!("GET by a reader through inherited: {e}"))?;
    use_refused(&deploy_webhook(v, v.bh, &route, &key)?, "secret-denied", "a use by a reader through inherited alone")?;
    read_by("sub:bob")?;
    status(&deploy_webhook(v, v.bh, &route, &key)?, 201)
        .map_err(|e| format!("control: a use by a reader the secret names: {e}"))
}

// ---- connectors -------------------------------------------------------------------------------------------

const LLM_PORT: &str = "RESTACT_CONFORMANCE_LLM_PORT";
const LLM_ROUTE_SRC: &str = r#"function invoke(i){
  var q = JSON.parse(i);
  try {
    return "text: " + llm.complete({connector: q.connector, messages: [{role: "user", content: "hi"}]}).text;
  } catch (e) { return "refused: " + e + " " + JSON.stringify(e); }
}"#;

/// A model provider on loopback that keeps what it is sent and answers each request with [`Provider::REPLY`].
struct Provider {
    port: u16,
    seen: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
}

impl Provider {
    const REPLY: &'static str = "a reply of the stub provider";

    fn start(port: u16) -> std::io::Result<Self> {
        // Binds the family `localhost` resolves to first, which is the one a server dials.
        let listener = TcpListener::bind(("localhost", port))?;
        listener.set_nonblocking(true)?;
        let p = Provider { port: listener.local_addr()?.port(), seen: Arc::default(), stop: Arc::default() };
        let (seen, stop) = (p.seen.clone(), p.stop.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((conn, _)) => Self::answer(conn, &seen),
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        });
        Ok(p)
    }

    /// Reads one request, whose end is its `Content-Length` or its last chunk. A connection that carries nothing is not kept.
    fn answer(mut conn: TcpStream, seen: &Mutex<Vec<String>>) {
        let _ = conn.set_nonblocking(false);
        let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
        let (mut got, mut buf) = (Vec::new(), [0u8; 4096]);
        while let Ok(n @ 1..) = conn.read(&mut buf) {
            got.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&got);
            let Some((head, body)) = text.split_once("\r\n\r\n") else { continue };
            let whole = match field(head, "content-length").and_then(|v| v.parse::<usize>().ok()) {
                Some(len) => body.len() >= len,
                None => field(head, "transfer-encoding").is_none() || body.ends_with("0\r\n\r\n"),
            };
            if whole {
                break;
            }
        }
        if got.is_empty() {
            return;
        }
        seen.lock().unwrap_or_else(PoisonError::into_inner).push(String::from_utf8_lossy(&got).into_owned());
        let body = json!({
            "id": "msg_1", "type": "message", "role": "assistant", "model": "stub-model", "stop_reason": "end_turn",
            "content": [{"type": "text", "text": Self::REPLY}], "usage": {"input_tokens": 1, "output_tokens": 1},
        })
        .to_string();
        let _ = write!(
            conn,
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
    }

    /// What has arrived, after a wait in which a request already on its way does.
    fn received(&self) -> Vec<String> {
        std::thread::sleep(Duration::from_millis(250));
        self.seen.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The value of a field in the head of an HTTP/1.1 request.
fn field<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().filter_map(|l| l.split_once(':')).find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim())
}

fn connector_check(r: &mut Runner, ah: &str, bh: &str, has_js: bool) {
    if !gate(r, "OPT/SECRETS-BIND-CONNECTOR", "data-plane")
        || !js_gate(r, has_js, "OPT/SECRETS-BIND-CONNECTOR", "llm-connector")
    {
        return;
    }
    let Some(port) = std::env::var(LLM_PORT).ok().filter(|p| !p.is_empty()) else {
        r.skip(
            "OPT/SECRETS-BIND-CONNECTOR",
            "needs a port on localhost that the server may reach (set RESTACT_CONFORMANCE_LLM_PORT)",
        );
        return;
    };
    r.run("OPT/SECRETS-BIND-CONNECTOR", OPT, |c| in_vault(c, ah, bh, |v| bound_connector(v, &port)));
}

/// A verb's completion is sent, with the value, only while the `connectors` of the connector's secret name the connector.
fn bound_connector(v: &Vault, port: &str) -> Result<(), String> {
    let port = port.parse().map_err(|_| format!("{LLM_PORT} is not a port number"))?;
    let provider =
        Provider::start(port).map_err(|e| format!("{UNAVAILABLE}cannot listen on port {port} of localhost: {e}"))?;
    let (conn, budget, key) = (v.name("conn/llm"), v.name("budget"), v.name("key"));
    let route = format!("{}:ask", v.name("probe"));
    let owned = json!({"read": ["owner"], "write": ["owner"], "delete": ["owner"]});
    // The server may write a ledger row for each of the four calls, a refused one included; the rows go with the rest.
    let rows: Vec<String> = (1..=4).map(|n| format!("{budget}/ledger/{n}")).collect();
    v.objects.borrow_mut().extend(rows.iter().map(|row| (v.ah.to_string(), row.clone())));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let state = json!({
        "$policy": owned, "periodSeconds": "86400", "ceilingCalls": "10",
        "totals": json!({"periodStart": now.to_string(), "nextLedgerSeq": "1"}).to_string(),
    });
    v.put_object(v.ah, &format!("{budget}/state"), &state.to_string())?;
    let connector = json!({
        "$policy": owned, "kind": "llm", "provider": "anthropic-messages/v1", "budget": budget,
        "destination": json!({"host": "localhost", "port": provider.port.to_string(), "tls": "required"}).to_string(),
        "secretRefs": json!([key]).to_string(),
        "models": json!({"default": "stub-model", "allowed": ["stub-model"]}).to_string(),
    });
    v.put_object(v.ah, &conn, &connector.to_string())?;
    let value = v.value();
    v.made(&key, &json!({"value": value, "connectors": [v.name("conn/other")]}))?;
    status(&v.deploy(v.ah, &route, "&llm=allow&object=deny&compose=deny", LLM_ROUTE_SRC)?, 201)
        .map_err(|e| format!("control: deploying a verb with llm=allow: {e}"))?;

    let ask = || -> Result<String, String> {
        let input = json!({"connector": conn}).to_string();
        let r = v.send(Some(v.ah), "POST", &format!("/act/{route}"), &[], Some(&input))?;
        status(&r, 200).map_err(|e| format!("the verb that asks for a completion: {e}"))?;
        Ok(r.body)
    };
    let refused = |what: &str, answer: String, sent: usize| -> Result<(), String> {
        if !answer.contains("secret-not-bound") {
            return Err(format!("{what}: wanted the refusal secret-not-bound, the verb got {answer:?}"));
        }
        match provider.received().len() {
            n if n == sent => Ok(()),
            _ => Err(format!("{what}: refused, but a request was sent to the provider")),
        }
    };
    let bind = |connectors: Value| -> Result<(), String> {
        status(&v.put(v.ah, &key, &json!({"connectors": connectors}))?, 200)
            .map_err(|e| format!("writing connectors: {e}"))
    };
    let first = ask()?;
    // A server that gives this refusal gives it to every completion, so only the first call may answer it.
    if first.contains("typed-call-unavailable-under-isolation") {
        return Err(format!(
            "{UNAVAILABLE}the server refuses every completion (typed-call-unavailable-under-isolation)"
        ));
    }
    refused("a secret whose connectors name another connector", first, 0)?;
    bind(json!([]))?;
    refused("a secret whose connectors are empty", ask()?, 0)?;
    bind(json!([conn]))?;
    let answer = ask()?;
    if !answer.contains(Provider::REPLY) {
        return Err(format!("a secret whose connectors name the connector: no completion, the verb got {answer:?}"));
    }
    let sent = provider.received();
    let [request] = sent.as_slice() else {
        return Err(format!("one completion sent {} requests to the provider", sent.len()));
    };
    if field(request, "x-api-key") != Some(value.as_str()) {
        return Err("the request reached the provider without the secret's value in x-api-key".into());
    }
    bind(json!([v.name("conn/other")]))?;
    refused("a secret whose connectors no longer name the connector", ask()?, 1)?;
    // [`Vault::send`] judges what the calls left behind.
    for path in [conn.clone(), format!("{budget}/state")] {
        status(&v.object(v.ah, "GET", &path, None)?, 200)?;
    }
    let mut counted = 0;
    for row in &rows {
        let r = v.object(v.ah, "GET", row, None)?;
        let body: Value = serde_json::from_str(&r.body).unwrap_or_default();
        counted += usize::from(r.status == 200 && (body["calls"] == "1" || body["calls"] == 1));
    }
    if counted == 0 {
        return Err("no ledger row counts the call that was sent".into());
    }
    match provider.received().len() {
        1 => Ok(()),
        _ => Err("a request was sent to the provider after the last refusal".into()),
    }
}

/// Sends values in requests that succeed and in requests that are refused, then reads everything a caller can.
fn value_hidden_check(r: &mut Runner, ah: &str, bh: &str) {
    let (facet, lists) = (r.features.contains("mcp-facet"), r.features.contains("object-listing"));
    r.run("OPT/SECRETS-VALUE-HIDDEN", OPT, |c| {
        in_vault(c, ah, bh, |v| {
            let p = v.name("planted");
            let made = v.made(&p, &json!({"value": v.value(), "connectors": [v.name("conn")]}))?;
            v.put(v.ah, &p, &json!({"value": v.value()}))?;
            // [`Vault::send`] judges each of these answers; which refusal each one is belongs to other checks.
            for body in [
                format!(r#"{{"value":"{}""#, v.value()),
                format!(r#"{{"value":"{}","value":"{}"}}"#, v.value(), v.value()),
                format!(r#"{{"{}":"x"}}"#, v.value()),
                format!(r#"{{"value":"{}","connectors":"{}"}}"#, v.value(), v.value()),
                format!(r#"{{"$policy":{{"read":"{}"}}}}"#, v.value()),
                v.value(),
            ] {
                client_error(&v.at(v.ah, "PUT", &p, &[], Some(&body))?, "a malformed PUT")?;
                v.at(v.bh, "PUT", &p, &[], Some(&body))?;
            }
            let good = json!({"value": v.value()}).to_string();
            for field in [("if-match", made.tag.as_str()), ("content-type", "text/plain"), ("expect-conformance", "x")]
            {
                v.at(v.ah, "PUT", &p, &[field], Some(&good))?;
                v.at(v.bh, "PUT", &p, &[field], Some(&good))?;
            }
            v.send(None, "PUT", &format!("/secrets/{p}"), &[JSON], Some(&good))?;
            v.send(Some(v.ah), "PUT", &format!("/act/{p}:seal"), &[JSON], Some(&good))?;
            for auth in [Some(v.ah), Some(v.bh), None] {
                for path in [
                    format!("/secrets/{p}"),
                    format!("/secrets/{p}?meta=policy"),
                    format!("/secrets/{p}?meta=policy&raw=1"),
                    format!("/secrets/{p}?meta=access"),
                    format!("/secrets?prefix={}", form_enc(&format!("{}/", v.base))),
                    format!("/act/{p}"),
                    format!("/act/@secrets/{p}"),
                    "/.well-known/restact".to_string(),
                    "/openapi.json".to_string(),
                ] {
                    v.send(auth, "GET", &path, &[], None)?;
                    v.send(auth, "GET", &path, &[("accept", "text/html")], None)?;
                }
            }
            if lists {
                v.send(Some(v.ah), "GET", "/act", &[], None)?;
            }
            if facet {
                for (tool, args) in [
                    ("list_verbs", json!({})),
                    ("list_objects", json!({})),
                    ("get_object", json!({"path": p})),
                    ("get_object", json!({"path": format!("@secrets/{p}")})),
                ] {
                    let r = mcp_tool_call(&v.c, v.ah, tool, args)?;
                    holds_no_value(&r).map_err(|e| format!("{tool}: {e}"))?;
                }
            }
            status(&v.at(v.ah, "DELETE", &p, &[], None)?, 204)
        })
    });
}

fn delegated_check(r: &mut Runner, ah: &str, bh: &str) {
    if !gate(r, "AUTHZ/DELEG-SECRET-VALUE", "delegated-tokens") {
        return;
    }
    r.run("AUTHZ/DELEG-SECRET-VALUE", OPT, |c| {
        reaped(c, |reap| {
            in_vault(c, ah, bh, |v| {
                let held = [v.name("h1"), v.name("h2")];
                let free = [v.name("f1"), v.name("f2")];
                let before = v.made(&held[0], &json!({"value": v.value()}))?;
                v.made(&held[1], &json!({"value": v.value()}))?;
                let (_, writes, _) = grant_and_exchange(&v.c, reap, ah, "bob", bh, r#","read_only":false"#)?;
                v.alike("a value under a write grant", &held, &free, |name| {
                    let r = v.put(&writes, name, &json!({"value": v.value()}))?;
                    is_delegation_bound(&r)?;
                    Ok(r)
                })?;
                v.unchanged(&held[0], &before, "a refused PUT")?;
                v.missing(&free[0], "a refused PUT")?;
                status(&v.get(&writes, &held[0])?, 200).map_err(|e| format!("a read under a write grant: {e}"))?;
                status(&v.put(&writes, &free[0], &json!({"connectors": []}))?, 201)
                    .map_err(|e| format!("a create without a value under a write grant: {e}"))?;
                // The bounds of the grant are those it has for an object.
                let (_, reads, _) = grant_and_exchange(&v.c, reap, ah, "bob", bh, "")?;
                status(&v.get(&reads, &held[0])?, 200).map_err(|e| format!("a read under a read-only grant: {e}"))?;
                let r = v.put(&reads, &held[0], &json!({"connectors": []}))?;
                is_delegation_bound(&r).map_err(|e| format!("a write under a read-only grant: {e}"))
            })
        })
    });
}
