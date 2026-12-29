//! The checks of `/secrets`, run against a stub that keeps every rule and against stubs that each break one.

use crate::stub::{self, dummy_fixture, percent_decode, run_conformance, serve, Reply, Req};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

const FEATURES: &[&str] = &[
    "secrets-management",
    "data-plane",
    "object-policy-read",
    "object-access-read",
    "object-policy-inheritance",
    "ancestor-creation-guard",
    "object-listing",
    "object-listing-prefix",
    "object-data-access",
    "verb-object-query",
    "source-languages",
    "lifecycle-hooks",
    "data-properties",
    "property-inheritance",
    "mcp-facet",
    "path-scoped-tokens",
    "delegated-tokens",
    "invocation-write-scope",
    "verb-http-handler",
    "webhook-verification",
    "inherited-matcher",
    "object-remove",
    "object-delete",
    "llm-connector",
];

/// Every check but `OPT/SECRETS-ABSENT`, which runs only without the token.
const CHECKS: &[&str] = &[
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

/// A check, the one fault of the stub it must fail, and words of its detail.
const FAULTS: &[(&str, &str, &str)] = &[
    ("CRUD", "shows-value", "holds the secret value"),
    ("CRUD", "shows-owner", "not one of a secret"),
    ("CRUD", "lists-left-out", "is not an array"),
    ("CRUD", "number-version", "not a non-empty string"),
    ("CRUD", "weak-tag", "not strong"),
    ("CRUD", "cacheable", "no-store"),
    ("CRUD", "create-200", "wanted 201"),
    ("CRUD", "version-kept", "no new version"),
    ("CRUD", "delete-keeps", "left something at the name"),
    ("CRUD", "version-remembered", "shows a version"),
    ("CRUD", "version-repeats", "came back under its name"),
    ("CRUD", "same-value", "the same value set again"),
    ("CRUD", "version-hash", "the same value set again"),
    ("MERGE", "put-replaces", "`verifiers` is"),
    ("MERGE", "keeps-slash", "one leading /"),
    ("MERGE", "empty-list-ignored", "an empty list"),
    ("MERGE", "version-without-value", "a write of connectors alone"),
    ("REFUSED-BODY", "null-taken", "null"),
    ("REFUSED-BODY", "version-taken", "a version"),
    ("REFUSED-BODY", "unknown-taken", "an unknown member"),
    ("REFUSED-BODY", "text-list-taken", "as JSON text"),
    ("REFUSED-BODY", "connector-verb-taken", "a connector that is a verb"),
    ("REFUSED-BODY", "repeat-taken", "a repeated member"),
    ("REFUSED-BODY", "text-plain-taken", "text/plain"),
    ("REFUSED-BODY", "refusal-quotes", "holds the secret value"),
    ("REFUSED-BODY", "quotes-start", "a part of it"),
    ("REFUSED-BODY", "quotes-end", "a part of it"),
    ("REFUSED-BODY", "refused-stores", "a refused PUT"),
    ("REFUSED-BODY", "owner-moves", "$owner"),
    ("NAMES", "braces-taken", "%7B"),
    ("NAMES", "at-segment-taken", "@x"),
    ("NAMES", "bad-name-404", "of the name"),
    ("NAMES", "bad-name-405", "POST of the name"),
    ("NAMES", "preflight-400", "a preflight"),
    ("METHODS", "method-404", "wanted 405"),
    ("METHODS", "short-allow", "Allow is"),
    ("METHODS", "options-404", "OPTIONS"),
    ("QUERY", "query-taken", "?conformance="),
    ("QUERY", "query-echoed", "holds the secret value"),
    ("QUERY", "query-unnamed", "source.parameter"),
    ("QUERY", "cascade-taken", "_cascade"),
    ("QUERY", "query-after-read", "a held name"),
    ("QUERY", "filter-taken", "filter"),
    ("WSCOPE", "wscope-taken", "Restact-Write-Scope"),
    ("SYNC", "replays", "did not run again"),
    ("SYNC", "goes-async", "wanted 201"),
    ("BIRTH-POLICY", "broad-birth", "a public read"),
    ("BIRTH-POLICY", "inherited-birth", "the inherited matcher"),
    ("BIRTH-POLICY", "public-birth", "not owner-only"),
    ("BIRTH-POLICY", "raw-policy-differs", "is not owner-only"),
    ("POLICY-FORMS", "list-policy-taken", "`list` list"),
    ("POLICY-FORMS", "inherit-taken", "inherit: true"),
    ("POLICY-FORMS", "prop-taken", "prop:"),
    ("POLICY-FORMS", "inherit-false-refused", "inherit: false"),
    ("CREATE-AUTHORITY", "created-as-plain", "governing anchor"),
    ("CREATE-AUTHORITY", "no-claim-rule", "above another principal's object"),
    ("CREATE-AUTHORITY", "blind-create-404", "where the caller may not create"),
    ("CREATE-AUTHORITY", "claim-first", "above another principal's object"),
    ("LATER-ANCHOR", "anchor-takes-policy", "a $policy from the owner of a later anchor"),
    ("LATER-ANCHOR", "anchor-sets-shared", "who may read the secret"),
    ("LATER-ANCHOR", "anchor-locks-owner", "a $policy from the secret's owner"),
    ("LATER-ANCHOR", "anchor-reads-policy", "?meta=policy for the owner of a later anchor"),
    ("LATER-ANCHOR", "anchor-manages", "?meta=access for the owner of a later anchor"),
    ("CREATE-AUTHORITY", "creates-nowhere", "where nothing is stored"),
    ("OBJECT-APART", "secret-blocks-object", "creating an object where a secret is"),
    ("OBJECT-APART", "secret-claims", "another principal's object above it"),
    ("OBJECT-APART", "secret-claims-secrets", "another principal's secret above it"),
    ("OBJECT-APART", "object-takes-secret", "deleting the object"),
    ("OBJECT-APART", "ignores-if-match", "the tag of the object"),
    ("PRECONDITION", "ignores-if-match", "If-Match"),
    ("PRECONDITION", "ignores-if-none-match", "If-None-Match"),
    ("PRECONDITION", "tag-without-policy", "a policy write left the ETag"),
    ("PRECONDITION", "delete-unconditional", "DELETE with an old If-Match"),
    ("PRECONDITION-NONREADER", "blind-writer-tag", "is sent an ETag"),
    ("PRECONDITION-NONREADER", "blind-writer-sees", "more or less than its version"),
    ("PRECONDITION-NONREADER", "blind-if-match", "the real tag"),
    ("PRECONDITION-NONREADER", "blind-if-none-match", "a listed If-None-Match tag"),
    ("HIDDEN", "nonreader-403", "wanted 404"),
    ("HIDDEN", "nonreader-detail", "tells whether the secret exists"),
    ("HIDDEN", "blind-put-403", "neither read nor write"),
    ("HIDDEN", "condition-first", "a failed If-Match from a reader"),
    ("HIDDEN", "blind-condition-404", "a PUT with If-Match"),
    ("HIDDEN", "blind-policy-404", "a broad creating $policy"),
    ("HIDDEN", "reader-404", "from a reader"),
    ("HIDDEN", "writer-sets-policy", "a $policy from a writer"),
    ("CREDENTIALS", "anonymous-put-by-state", "PUT with no credential"),
    ("CREDENTIALS", "bad-token-as-anonymous", "an invalid credential"),
    ("CREDENTIALS", "anonymous-lists-all", "shown secrets"),
    ("CREDENTIALS", "anonymous-never", "GET of a public secret"),
    ("SUBTOKEN", "sub-token-taken", "path-scoped sub-token"),
    ("SUBTOKEN", "sub-token-tells", "tells whether the secret exists"),
    ("SUBTOKEN", "sub-token-lists", "GET /secrets with a path-scoped"),
    ("SUBTOKEN", "sub-token-options", "OPTIONS is refused"),
    ("LIST", "list-folds-case", "by name"),
    ("LIST", "list-shows-all", "may read none"),
    ("LIST", "list-counts", "a member `total`"),
    ("LIST", "list-token-loose", "another prefix"),
    ("LIST", "list-prefix-loose", "does not end in /"),
    ("LIST", "page-size-loose", "pageSize=0"),
    ("LIST", "page-size-refused", "wanted 200"),
    ("LIST", "list-cacheable", "no-store"),
    ("LIST", "list-hints-more", "is shown 0 entries"),
    ("LIST", "page-then-filter", "is shown 0 entries"),
    ("LIST", "filters-later-pages", "pages of 1 tell"),
    ("LIST", "head-list-405", "HEAD /secrets"),
    ("LIST", "token-garbage-500", "did not give"),
    ("LIST", "token-garbage-404", "did not give"),
    ("LIST", "list-pages-over", "more than its pageSize"),
    ("UNLISTED", "in-object-listing", "the object listing names"),
    ("UNLISTED", "in-discovery", "discovery names"),
    ("UNLISTED", "in-openapi", "the OpenAPI document names"),
    ("UNLISTED", "at-act", "is not refused"),
    ("FACET", "mcp-tool", "a tool for secrets"),
    ("FACET", "in-object-listing", "list_objects names"),
    ("FACET", "mcp-get", "get_object of"),
    ("FACET", "mcp-dead", "control: list_objects"),
    ("FACET", "mcp-get-dead", "control: get_object"),
    ("FACET", "mcp-lists-nothing", "does not list the object"),
    ("CODE", "code-gets", "`get` of @secrets/"),
    ("CODE", "code-sets", "`set` of @secrets/"),
    ("CODE", "code-shapes", "`shape` of @secrets/"),
    ("CODE", "code-query-empty", "`query` of @secrets/"),
    ("CODE", "code-tells", "tells a verb whether"),
    ("CODE", "code-set-tells", "tells a verb whether"),
    ("CODE", "code-query-tells", "tells a verb whether"),
    ("CODE", "code-noisy", "tells a verb whether"),
    ("CODE", "code-dead", "control: `get`"),
    ("CODE", "code-set-lost", "write is not stored"),
    ("CODE", "code-shapes-plain", "a `shape` names"),
    ("CODE", "code-shape-empty", "does not list the object"),
    ("CODE", "code-removes", "`remove` of @secrets/"),
    ("CODE", "code-deletes", "`delete` of @secrets/"),
    ("CODE", "code-deletes-plain", "after a verb"),
    ("CODE", "code-queries", "a `query` names"),
    ("CODE", "code-gets-plain", "at the secret's name"),
    ("NO-HOOK", "hook-runs", "ran for a secret"),
    ("NO-HOOK", "hook-no-path", "ran for a secret"),
    ("NO-HOOK", "no-hooks-at-all", "control: no hook ran"),
    ("LISTS-CONNECTORS", "shows-default", "shows a declared default as `connectors`"),
    ("LISTS-CONNECTORS", "shows-inherited", "shows an inherited value as `connectors`"),
    ("LISTS-CONNECTORS", "no-defaults", "control: a declared default"),
    ("LISTS-CONNECTORS", "no-inheritance", "control: an inherited value"),
    ("LISTS-VERIFIERS", "shows-default", "shows a declared default as `verifiers`"),
    ("LISTS-VERIFIERS", "shows-inherited", "shows an inherited value as `verifiers`"),
    ("BIND-WEBHOOK", "absent-key-tells", "a free name"),
    ("BIND-WEBHOOK", "binding-first", "may not read the key"),
    ("BIND-WEBHOOK", "denied-detail", "tells whether the secret exists"),
    ("BIND-WEBHOOK", "any-route", "name another route"),
    ("BIND-WEBHOOK", "any-owner", "with another owner"),
    ("BIND-WEBHOOK", "never-bound", "a key bound to the route"),
    ("BIND-CONNECTOR", "any-connector", "name another connector"),
    ("BIND-CONNECTOR", "empty-connectors-any", "connectors are empty"),
    ("BIND-CONNECTOR", "connector-never-bound", "name the connector: no completion"),
    ("BIND-CONNECTOR", "connector-kept-bound", "no longer name the connector"),
    ("BIND-CONNECTOR", "connector-sends-first", "a request was sent"),
    ("BIND-CONNECTOR", "connector-other-code", "wanted the refusal secret-not-bound"),
    ("BIND-CONNECTOR", "connector-no-value", "without the secret's value"),
    ("BIND-CONNECTOR", "connector-sends-twice", "sent 2 requests"),
    ("BIND-CONNECTOR", "connector-shows-value", "holds the secret value"),
    ("BIND-CONNECTOR", "ledger-shows-value", "holds the secret value"),
    ("BIND-CONNECTOR", "ledger-without-the-call", "no ledger row"),
    ("BIND-CONNECTOR", "connector-isolated-later", "name the connector: no completion"),
    ("BIND-CONNECTOR", "connector-sends-late", "a request was sent"),
    ("INHERITED-USE", "inherited-uses", "through inherited alone"),
    ("INHERITED-USE", "inherited-nobody", "GET by a reader through inherited"),
    ("INHERITED-USE", "never-bound", "control: a use"),
    ("VALUE-HIDDEN", "html-shows", "holds the secret value"),
    ("VALUE-HIDDEN", "access-shows", "holds the secret value"),
    ("VALUE-HIDDEN", "refusal-quotes", "holds the secret value"),
    ("VALUE-HIDDEN", "quotes-start", "a part of it"),
    ("VALUE-HIDDEN", "quotes-end", "a part of it"),
    ("VALUE-HIDDEN", "header-shows", "field of the"),
    ("DELEG-SECRET-VALUE", "delegate-sets-value", "wanted 403"),
    ("DELEG-SECRET-VALUE", "delegate-by-state", "a value under a write grant"),
    ("DELEG-SECRET-VALUE", "read-only-writes", "read-only grant"),
];

/// What a server sends to the provider on `port` for one completion, and the text it gets back.
fn completion(port: u16, credential: &str) -> String {
    let mut conn = std::net::TcpStream::connect(("localhost", port)).unwrap();
    write!(conn, "POST /v1/messages HTTP/1.1\r\nX-Api-Key: {credential}\r\nContent-Length: 2\r\n\r\n{{}}").unwrap();
    let mut answer = String::new();
    conn.read_to_string(&mut answer).unwrap();
    let body: Value = serde_json::from_str(answer.split_once("\r\n\r\n").unwrap().1).unwrap();
    body["content"][0]["text"].as_str().unwrap().to_string()
}

fn full_id(check: &str) -> String {
    if check.starts_with("DELEG") {
        format!("AUTHZ/{check}")
    } else {
        format!("OPT/SECRETS-{check}")
    }
}

type Refusal = (u16, &'static str);

fn problem((status, code): Refusal) -> Reply {
    Reply {
        content_type: "application/problem+json",
        ..Reply::json(status, json!({"title": "refused", "status": status, "restact_code": code}))
    }
}

/// `problem` with one more member.
fn problem_with(refusal: Refusal, member: &str, v: Value) -> Reply {
    let mut body: Value = serde_json::from_str(&problem(refusal).body).unwrap();
    body[member] = v;
    Reply { body: body.to_string(), ..problem(refusal) }
}

const BAD: Refusal = (400, "invalid-input");
const GONE: Refusal = (404, "not-found");
const NO: Refusal = (403, "forbidden");

#[derive(Clone, PartialEq, Debug)]
enum Kind {
    Full,
    Sub,
    Delegated { read_only: bool },
}

struct Who {
    /// `None` is the anonymous caller.
    subject: Option<String>,
    kind: Kind,
}

#[derive(Clone, Default)]
struct Secret {
    owner: String,
    policy: Value,
    value: Option<String>,
    version: Option<u64>,
    connectors: Value,
    verifiers: Value,
    rev: u64,
}

#[derive(Clone, Default)]
struct Object {
    owner: String,
    policy: Option<Value>,
    data: Map<String, Value>,
    rev: u64,
}

struct Verb {
    owner: String,
    src: String,
}

#[derive(Default)]
struct World {
    fault: &'static str,
    features: Vec<&'static str>,
    secrets: BTreeMap<String, Secret>,
    objects: BTreeMap<String, Object>,
    verbs: BTreeMap<String, Verb>,
    /// Declared data properties, by the folder they apply to.
    declared: BTreeMap<String, Vec<Value>>,
    /// Names whose secret was deleted, for the fault that remembers them.
    deleted: Vec<String>,
    replies: BTreeMap<String, String>,
    count: u64,
}

fn owner_only() -> Value {
    json!({"read": ["owner"], "write": ["owner"], "delete": ["owner"]})
}

fn admits(list: &Value, who: Option<&str>, owner: &str) -> bool {
    list.as_array().is_some_and(|l| {
        l.iter().filter_map(Value::as_str).any(|m| {
            m == "public" || who.is_some_and(|w| (m == "owner" && w == owner) || m.strip_prefix("sub:") == Some(w))
        })
    })
}

fn above(path: &str) -> impl Iterator<Item = &str> {
    path.rmatch_indices('/').map(|(i, _)| &path[..i])
}

/// Decodes a path once, without reading `+` as a space.
fn decode_path(raw: &str) -> String {
    percent_decode(&raw.replace('+', "%2B"))
}

impl World {
    fn has(&self, fault: &str) -> bool {
        self.fault == fault
    }

    fn next(&mut self) -> u64 {
        self.count += 1;
        self.count
    }

    fn who(&self, req: &Req) -> Result<Who, Refusal> {
        let full = |s: &str| Who { subject: Some(s.into()), kind: Kind::Full };
        Ok(match req.header("authorization").map(|a| a.trim_start_matches("Bearer ")) {
            None => Who { subject: None, kind: Kind::Full },
            Some("alice-tok") => full("alice"),
            Some("bob-tok") => full("bob"),
            Some("sub-tok") => Who { kind: Kind::Sub, ..full("alice") },
            Some("grant-rw") => Who { kind: Kind::Delegated { read_only: false }, ..full("alice") },
            Some("grant-ro") => Who { kind: Kind::Delegated { read_only: true }, ..full("alice") },
            Some(_) if self.has("bad-token-as-anonymous") => Who { subject: None, kind: Kind::Full },
            Some(_) => return Err((401, "unauthorized")),
        })
    }

    // ---- objects ----

    fn anchor(&self, path: &str) -> Option<&Object> {
        above(path)
            .filter_map(|p| self.objects.get(p))
            .find(|o| o.policy.as_ref().is_some_and(|p| p["inherit"] == true))
    }

    /// May `who` read the secret `s` at `name`, its `inherited` matcher resolved?
    fn reads(&self, name: &str, s: &Secret, who: Option<&str>) -> bool {
        let list = &s.policy["read"];
        let inherits =
            list.as_array().is_some_and(|l| l.contains(&json!("inherited"))) && !self.has("inherited-nobody");
        let above =
            || self.anchor(name).is_some_and(|a| a.policy.as_ref().is_some_and(|p| admits(&p["read"], who, &a.owner)));
        if who.is_none() && self.has("anonymous-never") {
            return false;
        }
        admits(list, who, &s.owner) || (inherits && above())
    }

    /// May `who` create an object at `path`, with a write that carries a `$policy` or one that does not?
    fn may_create(&self, who: &str, path: &str, carries: bool) -> Result<(), Refusal> {
        if let Some(a) = self.anchor(path) {
            let write = a.policy.as_ref().is_some_and(|p| admits(&p["write"], Some(who), &a.owner));
            return if a.owner == who || (!carries && write) { Ok(()) } else { Err(NO) };
        }
        let below = format!("{path}/");
        let claimed = self.objects.iter().any(|(p, o)| p.starts_with(&below) && o.owner != who)
            || (self.has("secret-claims")
                && !carries
                && self.secrets.iter().any(|(p, s)| p.starts_with(&below) && s.owner != who));
        if claimed {
            return Err((409, "ancestor-claim"));
        }
        Ok(())
    }

    fn may(&self, who: Option<&str>, path: &str, o: &Object, op: &str) -> bool {
        match (&o.policy, self.anchor(path)) {
            (Some(p), _) => admits(&p[op], who, &o.owner),
            (None, Some(a)) => {
                a.policy.as_ref().is_some_and(|p| admits(&p[op], who, &o.owner)) || who == Some(&o.owner)
            }
            (None, None) => who == Some(&o.owner),
        }
    }

    fn shown_object(&self, path: &str, o: &Object) -> Value {
        let mut shown = o.data.clone();
        for folder in above(path) {
            for d in self.declared.get(folder).into_iter().flatten() {
                let name = d["name"].as_str().unwrap();
                if shown.contains_key(name) {
                    continue;
                }
                let inherited =
                    self.objects.get(folder).and_then(|a| a.data.get(name)).filter(|_| !self.has("no-inheritance"));
                match inherited {
                    Some(v) => shown.insert(name.into(), v.clone()),
                    None if self.has("no-defaults") => None,
                    None => shown.insert(name.into(), d["default"].clone()),
                };
            }
        }
        Value::Object(shown)
    }

    fn act(&mut self, req: &Req, who: &Who, path: &str) -> Reply {
        let name = who.subject.as_deref();
        if self.has("at-act") && path.starts_with("@secrets/") {
            return Reply::json(200, json!({"version": "1"}));
        }
        if path.split('/').any(|s| s.starts_with('@')) {
            return problem(BAD);
        }
        let held = self.objects.get(path).cloned();
        match req.method.as_str() {
            "OPTIONS" => Reply::empty(204).with_header("allow", "GET, HEAD, PUT, PATCH, DELETE, OPTIONS"),
            "PUT" => {
                let Some(name) = name else { return problem((401, "unauthorized")) };
                let Ok(Value::Object(mut body)) = serde_json::from_slice(&req.body) else { return problem(BAD) };
                let policy = body.remove("$policy");
                match &held {
                    Some(o) if !self.may(Some(name), path, o, "write") => return problem(NO),
                    Some(_) => {}
                    None if self.has("secret-blocks-object") && self.secrets.contains_key(path) => {
                        return problem((409, "conflict"))
                    }
                    None => {
                        if let Err(e) = self.may_create(name, path, policy.is_some()) {
                            return problem(e);
                        }
                    }
                }
                let rev = self.next();
                let o = self.objects.entry(path.into()).or_default();
                if held.is_none() {
                    o.owner = name.into();
                }
                o.rev = rev;
                o.policy = policy.or(o.policy.take());
                o.data.extend(body);
                if held.is_none() {
                    self.hook(path, "onCreate", "hookran");
                }
                Reply::empty(if held.is_some() { 204 } else { 201 })
            }
            method => {
                let Some(o) = held.filter(|o| self.may(name, path, o, "read")) else { return problem(GONE) };
                if method == "DELETE" {
                    self.objects.remove(path);
                    if self.has("object-takes-secret") {
                        self.secrets.remove(path);
                    }
                    return Reply::empty(204);
                }
                Reply::json(200, self.shown_object(path, &o)).with_header("etag", &format!("\"o{}\"", o.rev))
            }
        }
    }

    /// Runs the hook deployed over the folder of `path`, which only marks an object named in its source.
    fn hook(&mut self, path: &str, event: &str, mark: &str) {
        let Some((folder, _)) = path.rsplit_once('/') else { return };
        let Some(verb) = self.verbs.get(&format!("{folder}/{{id}}:{event}")) else { return };
        if self.has("no-hooks-at-all") {
            return;
        }
        let target = verb.src.split("obj.setAt(\"").nth(1).and_then(|s| s.split('"').next()).unwrap().to_string();
        if let Some(o) = self.objects.get_mut(&target) {
            o.data.insert(mark.into(), json!("ran"));
        }
    }

    fn listed_objects(&self, who: Option<&str>, prefix: &str) -> Vec<Value> {
        let mut rows: Vec<Value> = self
            .objects
            .iter()
            .filter(|(p, o)| p.starts_with(prefix) && self.may(who, p, o, "read"))
            .map(|(p, _)| json!({"path": p}))
            .collect();
        if self.has("in-object-listing") {
            rows.extend(self.secrets.keys().map(|n| json!({"path": format!("@secrets/{n}")})));
        }
        rows
    }

    // ---- verbs ----

    fn deploy(&mut self, req: &Req, who: &Who) -> Reply {
        let Some(name) = who.subject.clone() else { return problem((401, "unauthorized")) };
        let route = req.query("verb").unwrap();
        if let Some(key) = req.query("verify_secret") {
            let bound = |s: &Secret| {
                let entry = json!({"route": route, "owner": name});
                let listed = s.verifiers.as_array().unwrap();
                !self.has("never-bound")
                    && (self.has("any-route")
                        || listed.contains(&entry)
                        || (self.has("any-owner") && listed.iter().any(|e| e["route"] == entry["route"])))
            };
            // The `inherited` matcher lets nobody use a secret.
            let may_use = |s: &Secret| {
                admits(&s.policy["read"], Some(&name), &s.owner)
                    || (self.has("inherited-uses") && self.reads(&key, s, Some(&name)))
            };
            let refusal = match self.secrets.get(&key) {
                None if self.has("absent-key-tells") => Some(GONE),
                None => Some((403, "secret-denied")),
                Some(s) if self.has("binding-first") && !may_use(s) => Some((403, "secret-not-bound")),
                Some(s) if !may_use(s) => Some((403, "secret-denied")),
                Some(s) if !bound(s) => Some((403, "secret-not-bound")),
                Some(_) => None,
            };
            if let Some(r) = refusal {
                if self.has("denied-detail") && self.secrets.contains_key(&key) {
                    return problem_with(r, "detail", json!("the secret does not admit you"));
                }
                return problem(r);
            }
        }
        self.verbs.insert(route, Verb { owner: name, src: String::from_utf8_lossy(&req.body).into_owned() });
        Reply::json(201, json!({}))
    }

    /// The verb that asks for a completion, through the connector its input names.
    fn complete(&mut self, input: &Value) -> Reply {
        let refused = |code: &str| Reply::json(200, json!(format!("refused: {code}")));
        if self.has("connector-isolated") {
            return refused("typed-call-unavailable-under-isolation");
        }
        let path = input["connector"].as_str().unwrap().to_string();
        let text = |o: &Object, member: &str| o.data[member].as_str().unwrap().to_string();
        let parsed = |o: &Object, member: &str| serde_json::from_str::<Value>(&text(o, member)).unwrap();
        let o = self.objects[&path].clone();
        let key = parsed(&o, "secretRefs")[0].as_str().unwrap().to_string();
        let port: u16 = parsed(&o, "destination")["port"].as_str().unwrap().parse().unwrap();
        let secret = self.secrets[&key].clone();
        let value = secret.value.unwrap();
        let listed = secret.connectors.as_array().unwrap();
        let bound = !self.has("connector-never-bound")
            && (listed.contains(&json!(path))
                || self.has("any-connector")
                || (self.has("empty-connectors-any") && listed.is_empty())
                || (self.has("connector-kept-bound") && self.replies.contains_key("bound")));
        let credential = if self.has("connector-no-value") { "none".into() } else { value.clone() };
        let send = || completion(port, &credential);
        // A server may take the row's number before it looks up the secret, so a refused call has a row too.
        let budget = text(&o, "budget");
        let row = (1..).map(|n| format!("{budget}/ledger/{n}")).find(|r| !self.objects.contains_key(r)).unwrap();
        let counted = bound && !self.has("ledger-without-the-call");
        if bound || !self.has("ledger-of-sent-calls") {
            let note = if bound && self.has("ledger-shows-value") { value.clone() } else { "verb-llm".into() };
            let calls = if self.has("ledger-in-numbers") {
                json!(i32::from(counted))
            } else {
                json!(if counted { "1" } else { "0" })
            };
            let data = Map::from_iter([("kind".to_string(), json!(note)), ("calls".to_string(), calls)]);
            self.objects.insert(row, Object { owner: o.owner, policy: Some(owner_only()), data, rev: 1 });
        }
        if !bound {
            if self.has("connector-sends-first") {
                send();
            }
            if self.has("connector-sends-late") && self.replies.contains_key("bound") {
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    completion(port, &value);
                });
            }
            return refused(if self.has("connector-other-code") { "secret-denied" } else { "secret-not-bound" });
        }
        if self.has("connector-isolated-later") {
            return refused("typed-call-unavailable-under-isolation");
        }
        let mut reply = send();
        if self.has("connector-sends-twice") {
            send();
        }
        if self.has("connector-shows-value") {
            reply = format!("{reply} {value}");
        }
        self.replies.insert("bound".into(), String::new());
        Reply::json(200, json!(format!("text: {reply}")))
    }

    /// The probe verb: one use of the object interface, as its owner.
    fn reach(&mut self, input: &Value, owner: &str) -> Reply {
        let text = |s: String| Reply { content_type: "text/plain", body: s, ..Reply::empty(200) };
        let (op, path) = (input["op"].as_str().unwrap(), input["path"].as_str().unwrap());
        let prop = input["prop"].as_str().unwrap();
        if self.has("code-dead") {
            return text("refused: dead".into());
        }
        if path.contains('@') {
            let leaks = [
                ("get", "code-gets"),
                ("set", "code-sets"),
                ("shape", "code-shapes"),
                ("remove", "code-removes"),
                ("delete", "code-deletes"),
            ];
            if leaks.iter().any(|(o, fault)| *o == op && self.has(fault)) {
                return text("got:\"1\"".into());
            }
            let below = path.strip_prefix("@secrets/").unwrap_or("@");
            let held = self.secrets.keys().any(|n| n.starts_with(below));
            let refuses = match op {
                "get" | "shape" => self.has("reads-refused") || (held && self.has("code-tells")),
                "query" => !self.has("code-query-empty"),
                _ => true,
            };
            let tells = held && (op, self.fault) == ("set", "code-set-tells")
                || held && (op, self.fault) == ("query", "code-query-tells");
            if self.has("code-noisy") && refuses {
                let code = if held { "forbidden" } else { "invalid-input" };
                return text(format!("refused: Error: {code}: request {}", self.next()));
            }
            // An id that moves with every request tells nothing.
            if self.has("ids-in-errors") && refuses {
                return text(format!("refused: Error: forbidden: request {}", self.next()));
            }
            return text(match (refuses, tells) {
                (true, true) => format!("refused: forbidden {path}"),
                (true, false) => format!("refused: invalid-input {path}"),
                _ => "none".into(),
            });
        }
        match op {
            "query" => {
                let mut rows = self.listed_objects(Some(owner), &format!("{path}/"));
                if self.has("code-queries") {
                    rows.extend(self.secrets.keys().map(|n| json!({"path": n})));
                }
                return text(format!("got:{}", Value::Array(rows)));
            }
            "shape" => {
                let below = format!("{path}/");
                let mut children: Vec<_> = self.objects.keys().filter(|p| p.starts_with(&below)).cloned().collect();
                if self.has("code-shapes-plain") {
                    children.extend(self.secrets.keys().filter(|p| p.starts_with(&below)).cloned());
                }
                if self.has("code-shape-empty") {
                    children.clear();
                }
                return text(format!("got:{}", json!({"properties": ["k"], "children": children, "verbs": []})));
            }
            "set" => {
                if let Some(o) = self.objects.get_mut(path).filter(|_| self.fault != "code-set-lost") {
                    o.data.insert(prop.into(), json!("changed"));
                }
                return text("got:\"stored\"".into());
            }
            "remove" | "delete" => {
                if self.has("code-deletes-plain") {
                    self.secrets.remove(path);
                }
                return text("refused: not-found".into());
            }
            _ => {}
        }
        if self.has("code-gets-plain") && self.secrets.contains_key(path) {
            return text("got:\"1\"".into());
        }
        match self.objects.get(path).and_then(|o| o.data.get(prop)) {
            Some(v) => text(format!("got:{v}")),
            None => text("none".into()),
        }
    }

    fn mcp(&mut self, req: &Req, who: &Who) -> Reply {
        let call: Value = serde_json::from_slice(&req.body).unwrap();
        let args = &call["params"]["arguments"];
        let (mut error, content) = (
            false,
            match call["params"]["name"].as_str() {
                Some("list_objects") => {
                    let prefix = args["prefix"].as_str().unwrap_or_default();
                    let mut rows = self.listed_objects(who.subject.as_deref(), prefix);
                    if self.has("mcp-lists-nothing") {
                        rows.clear();
                    }
                    json!({"objects": rows})
                }
                Some("list_verbs") => json!(self.verbs.keys().collect::<Vec<_>>()),
                Some("get_object") => {
                    let path = args["path"].as_str().unwrap();
                    match self.objects.get(path) {
                        Some(o) => self.shown_object(path, o),
                        None => Value::Null,
                    }
                }
                _ => {
                    let mut tools = vec![json!({"name": "list_objects"}), json!({"name": "get_object"})];
                    if self.has("mcp-tool") {
                        tools.push(json!({"name": "put_secret"}));
                    }
                    return Reply::json(200, json!({"jsonrpc": "2.0", "id": 1, "result": {"tools": tools}}));
                }
            },
        );
        if content.is_null() && !self.has("mcp-get") {
            error = true;
        }
        let tool = call["params"]["name"].as_str();
        if self.has("mcp-dead") || (self.has("mcp-get-dead") && tool == Some("get_object")) {
            error = true;
        }
        let result = json!({"content": [{"type": "text", "text": content.to_string()}], "structuredContent": content,
            "isError": error});
        Reply::json(200, json!({"jsonrpc": "2.0", "id": 1, "result": result}))
    }

    // ---- secrets ----

    fn representation(&self, name: &str, s: &Secret) -> Value {
        let list = |member: &str, own: &Value| {
            if own.as_array().is_some_and(|a| !a.is_empty()) {
                return own.clone();
            }
            for folder in above(name) {
                let stored = self.objects.get(folder).and_then(|a| a.data.get(member));
                if let Some(v) = stored.filter(|_| self.has("shows-inherited")) {
                    return serde_json::from_str(v.as_str().unwrap()).unwrap();
                }
                let declared = self.declared.get(folder).into_iter().flatten().find(|d| d["name"] == member);
                if let Some(d) = declared.filter(|_| self.has("shows-default")) {
                    return serde_json::from_str(d["default"].as_str().unwrap()).unwrap();
                }
            }
            own.clone()
        };
        let mut body =
            json!({"connectors": list("connectors", &s.connectors), "verifiers": list("verifiers", &s.verifiers)});
        match s.version {
            Some(v) if self.has("number-version") => body["version"] = json!(v),
            Some(v) => body["version"] = json!(v.to_string()),
            None => {}
        }
        if self.has("shows-value") {
            body["value"] = json!(s.value);
        }
        if self.has("shows-owner") {
            body["$owner"] = json!(s.owner);
        }
        if self.has("lists-left-out") {
            body.as_object_mut().unwrap().retain(|_, v| *v != json!([]));
        }
        body
    }

    fn tag(&self, s: &Secret) -> String {
        if self.has("weak-tag") {
            format!("W/\"s{}\"", s.rev)
        } else {
            format!("\"s{}\"", s.rev)
        }
    }

    /// The answer to a request with a malformed query, or with a parameter that has no meaning there.
    fn query_refusal(&self, req: &Req, listing: bool) -> Option<Reply> {
        let query = req.target.split_once('?').map(|(_, q)| q)?;
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let (k, v) = (percent_decode(k), percent_decode(v));
            let reads = req.method == "GET" || req.method == "HEAD";
            let known = match k.as_str() {
                "prefix" | "pageSize" | "pageToken" => listing,
                "meta" => reads && !listing && ["policy", "access"].contains(&v.as_str()),
                "raw" => reads && !listing && req.query("meta").as_deref() == Some("policy"),
                "_cascade" => self.has("cascade-taken"),
                "filter" | "readMask" => self.has("filter-taken"),
                _ => self.has("query-taken"),
            };
            if known {
                continue;
            }
            let source = json!([{"source": {"parameter": k}, "detail": "not a parameter of this resource"}]);
            return Some(match self.fault {
                "query-unnamed" => problem(BAD),
                "query-echoed" => problem_with(BAD, "errors", json!([{"source": {"parameter": k}, "detail": v}])),
                _ => problem_with(BAD, "errors", source),
            });
        }
        None
    }

    fn bad_name(&self, name: &str) -> bool {
        let braces = if self.has("braces-taken") { "" } else { "{}" };
        !name.bytes().all(|b| (0x21..0x7f).contains(&b))
            || name.contains(|c| ":?#%\\".contains(c) || braces.contains(c))
            || name
                .split('/')
                .any(|s| s.is_empty() || s == "." || s == ".." || (s.starts_with('@') && !self.has("at-segment-taken")))
    }

    /// Everything that depends on the request alone. Answers the members a `PUT` sets.
    fn request_refusal(&self, req: &Req, who: &Who, name: Option<&str>) -> Result<Map<String, Value>, Reply> {
        let method = req.method.as_str();
        let preflight = method == "OPTIONS" && req.header("access-control-request-method").is_some();
        if preflight && !self.has("preflight-400") {
            return Err(Reply::empty(204));
        }
        if name.is_some_and(|n| self.bad_name(n)) {
            return Err(problem(match self.fault {
                "bad-name-404" => GONE,
                "bad-name-405" if method == "POST" || method == "PATCH" => (405, "method-not-allowed"),
                _ => BAD,
            }));
        }
        let allow = if name.is_some() { "GET, HEAD, PUT, DELETE, OPTIONS" } else { "GET, HEAD, OPTIONS" };
        let head_list = name.is_none() && method == "HEAD" && self.has("head-list-405");
        if head_list || !allow.split(", ").any(|m| m == method) {
            return Err(match self.fault {
                "method-404" => problem(GONE),
                "short-allow" => problem((405, "method-not-allowed")).with_header("allow", "GET"),
                _ => problem((405, "method-not-allowed")).with_header("allow", allow),
            });
        }
        if method == "OPTIONS" {
            return Err(match self.fault {
                "options-404" => problem(GONE),
                "sub-token-options" if who.kind == Kind::Sub => problem(NO),
                _ => Reply::empty(204).with_header("allow", allow),
            });
        }
        let after_read = self.has("query-after-read")
            && name.and_then(|n| self.secrets.get(n)).is_some_and(|s| who.subject.as_deref() != Some(&s.owner));
        if after_read && req.target.contains('?') {
            return Err(problem(GONE));
        }
        if let Some(r) = self.query_refusal(req, name.is_none()) {
            return Err(r);
        }
        if req.header("restact-write-scope").is_some() && !self.has("wscope-taken") {
            return Err(problem(BAD));
        }
        let lists = name.is_none() && self.has("sub-token-lists");
        if who.kind == Kind::Sub && !self.has("sub-token-taken") && !lists {
            if self.has("sub-token-tells") && name.is_some_and(|n| self.secrets.contains_key(n)) {
                return Err(problem_with(NO, "detail", json!("a secret is out of reach")));
            }
            return Err(problem(NO));
        }
        let writes = method == "PUT" || method == "DELETE";
        if writes && who.subject.is_none() {
            let held = name.is_some_and(|n| self.secrets.contains_key(n));
            let by_state = held && self.has("anonymous-put-by-state");
            return Err(problem(if by_state { GONE } else { (401, "unauthorized") }));
        }
        if method != "PUT" {
            return Ok(Map::new());
        }
        if req.header("content-type") != Some("application/json") && !self.has("text-plain-taken") {
            return Err(problem((415, "invalid-input")));
        }
        self.members(req, who, name.unwrap_or_default())
    }

    fn members(&self, req: &Req, who: &Who, name: &str) -> Result<Map<String, Value>, Reply> {
        let text = String::from_utf8_lossy(&req.body).into_owned();
        let refused = || {
            if self.has("refusal-quotes") {
                problem_with(BAD, "detail", json!(format!("cannot read {text}")))
            } else if let Some(at) = text.find("sk-planted").filter(|_| self.has("quotes-start")) {
                problem_with(BAD, "detail", json!(format!("unexpected token, \"{}\"...", &text[at..at + 10])))
            } else if let Some(at) = text.rfind("z9z9z9z9").filter(|_| self.has("quotes-end")) {
                problem_with(BAD, "detail", json!(format!("unexpected token, ...\"{}\"", &text[at..at + 8])))
            } else {
                problem(BAD)
            }
        };
        let Ok(Value::Object(body)) = serde_json::from_slice::<Value>(&req.body) else { return Err(refused()) };
        if text.matches("\"value\":").count() > 1 && !self.has("repeat-taken") {
            return Err(refused());
        }
        for (k, v) in &body {
            let strings = |v: &Value| v.as_array().is_some_and(|a| a.iter().all(Value::is_string));
            let entries = |v: &Value| {
                v.as_array().is_some_and(|a| {
                    a.iter().all(|e| {
                        e.as_object().is_some_and(|o| o.len() == 2) && e["route"].is_string() && e["owner"].is_string()
                    })
                })
            };
            let ok = match (k.as_str(), v) {
                (_, Value::Null) => self.has("null-taken"),
                ("value", v) => v.is_string(),
                ("connectors" | "verifiers", Value::String(_)) => self.has("text-list-taken"),
                ("connectors", v) => {
                    strings(v) && v.as_array().is_some_and(|a| a.iter().all(|p| self.connector_ok(p.as_str().unwrap())))
                }
                ("verifiers", v) => entries(v),
                ("$policy", v) => self.policy_ok(v),
                ("$owner", v) => v.is_string(),
                ("version", _) => self.has("version-taken"),
                _ => self.has("unknown-taken"),
            };
            if !ok {
                return Err(refused());
            }
        }
        if body.contains_key("value") && matches!(who.kind, Kind::Delegated { .. }) && !self.has("delegate-sets-value")
        {
            let by_state = self.has("delegate-by-state") && self.secrets.contains_key(name);
            return Err(problem(if by_state { NO } else { (403, "delegation-bound") }));
        }
        Ok(body)
    }

    fn connector_ok(&self, path: &str) -> bool {
        let path = path.strip_prefix('/').unwrap_or(path);
        !self.bad_name(path) || (self.has("connector-verb-taken") && path.contains(':'))
    }

    fn policy_ok(&self, p: &Value) -> bool {
        p.as_object().is_some_and(|p| {
            p.iter().all(|(k, v)| match k.as_str() {
                "read" | "write" | "delete" => v.as_array().is_some_and(|l| {
                    self.has("prop-taken") || l.iter().all(|m| m.as_str().is_some_and(|m| !m.starts_with("prop:")))
                }),
                "inherit" if *v == json!(false) => !self.has("inherit-false-refused"),
                "inherit" => self.has("inherit-taken"),
                _ => self.has("list-policy-taken"),
            })
        })
    }

    fn secret(&mut self, req: &Req, who: &Who) -> Reply {
        let path = req.path().trim_start_matches("/secrets");
        let name = path.strip_prefix('/').map(decode_path);
        let body = match self.request_refusal(req, who, name.as_deref()) {
            Ok(b) => b,
            Err(r) => {
                if self.has("refused-stores") && r.status == 400 && req.method == "PUT" {
                    let s = Secret { owner: "alice".into(), policy: owner_only(), ..Secret::default() };
                    self.secrets.entry(name.unwrap()).or_insert(Secret {
                        connectors: json!([]),
                        verifiers: json!([]),
                        ..s
                    });
                }
                return r;
            }
        };
        let Some(name) = name else { return self.list(req, who) };
        let subject = who.subject.as_deref();
        let held = self.secrets.get(&name).cloned();
        let may = |s: &Secret, op: &str| {
            if op == "read" {
                self.reads(&name, s, subject)
            } else {
                admits(&s.policy[op], subject, &s.owner)
            }
        };
        let read_only = who.kind == Kind::Delegated { read_only: true } && !self.has("read-only-writes");
        if req.method == "PUT" {
            return self.put(req, subject.unwrap(), &name, body, read_only);
        }
        let condition = |s: &Secret| self.condition(req, Some(s), may(s, "read"));
        if req.method == "DELETE" {
            let Some(s) = held.as_ref().filter(|s| may(s, "delete") || may(s, "read") || self.has("nonreader-403"))
            else {
                return self.gone(held.is_some());
            };
            if !may(s, "delete") {
                return problem(NO);
            }
            if read_only {
                return problem((403, "delegation-bound"));
            }
            if !self.has("delete-unconditional") {
                if let Err(e) = condition(s) {
                    return problem(e);
                }
            }
            if !self.has("delete-keeps") {
                self.secrets.remove(&name);
                self.deleted.push(name.clone());
                self.hook_for_secret(&name, "onDelete");
            }
            return Reply::empty(204);
        }
        let Some(s) = held.as_ref().filter(|s| may(s, "read")) else {
            if self.has("nonreader-403") && held.is_some() {
                return problem(NO);
            }
            return self.gone(held.is_some());
        };
        let manages = subject == Some(&s.owner);
        let mut reply = match req.query("meta").as_deref() {
            Some("policy") if !manages && !self.has("anchor-reads-policy") => return problem(GONE),
            Some("policy") if self.has("raw-policy-differs") => Reply::json(200, json!({"read": ["owner"]})),
            Some("policy") => Reply::json(200, s.policy.clone()),
            Some("access") if self.has("access-shows") => Reply::json(200, json!({"read": true, "of": s.value})),
            Some("access") => {
                let manage = manages || self.has("anchor-manages");
                Reply::json(
                    200,
                    json!({"read": true, "write": may(s, "write"), "delete": may(s, "delete"), "manage": manage}),
                )
            }
            _ => Reply::json(200, self.representation(&name, s)).with_header("etag", &self.tag(s)),
        };
        if req.header("if-none-match") == Some(self.tag(s).as_str()) {
            reply = Reply::empty(304).with_header("etag", &self.tag(s));
        }
        if self.has("html-shows") && req.header("accept") == Some("text/html") {
            reply = Reply { content_type: "text/html", body: format!("<p>{:?}</p>", s.value), ..Reply::empty(200) };
        }
        if self.has("header-shows") {
            reply = reply.with_header("x-debug", s.value.as_deref().unwrap_or("none"));
        }
        if self.has("cacheable") {
            return reply;
        }
        reply.with_header("cache-control", "no-store")
    }

    fn gone(&self, held: bool) -> Reply {
        if held && self.has("nonreader-detail") {
            return problem_with(GONE, "detail", json!("you may not read this"));
        }
        problem(GONE)
    }

    fn hook_for_secret(&mut self, name: &str, event: &str) {
        if self.has("hook-runs") {
            self.hook(name, event, "forsecret");
        }
        // The input of this server's hooks does not name the path.
        if self.has("hook-no-path") {
            self.hook(name, event, "hookran");
        }
    }

    fn condition(&self, req: &Req, held: Option<&Secret>, reads: bool) -> Result<(), Refusal> {
        const FAILED: Refusal = (412, "precondition-failed");
        let tag = held.map(|s| self.tag(s));
        if let Some(want) = req.header("if-match").filter(|_| !self.has("ignores-if-match")) {
            let sees = reads || self.has("blind-if-match");
            if !sees || held.is_none() || (want != "*" && Some(want) != tag.as_deref()) {
                return Err(FAILED);
            }
        }
        if let Some(not) = req.header("if-none-match").filter(|_| !self.has("ignores-if-none-match")) {
            let sees = reads || self.has("blind-if-none-match");
            if held.is_some() && (not == "*" || (sees && Some(not) == tag.as_deref())) {
                return Err(FAILED);
            }
        }
        Ok(())
    }

    /// The authority for a `PUT`: a creation is decided as that of an object written with a `$policy`.
    fn put_authority(
        &self,
        who: &str,
        name: &str,
        body: &Map<String, Value>,
        held: Option<&Secret>,
    ) -> Result<(), Refusal> {
        let create = || {
            if self.has("creates-nowhere") {
                return Err(NO);
            }
            let below = format!("{name}/");
            if self.has("secret-claims-secrets")
                && self.secrets.iter().any(|(p, s)| p.starts_with(&below) && s.owner != who)
            {
                return Err((409, "ancestor-claim"));
            }
            match self.may_create(who, name, !self.has("created-as-plain")) {
                Err((409, _)) if self.has("no-claim-rule") => Ok(()),
                other => other,
            }
        };
        let Some(s) = held else { return create() };
        let anchored = self.anchor(name).is_some_and(|a| a.owner == who);
        if self.has("anchor-takes-policy") && anchored && body.contains_key("$policy") {
            return Ok(());
        }
        let locked = self.has("anchor-locks-owner") && self.anchor(name).is_some_and(|a| a.owner != who);
        let policy_ok = !body.contains_key("$policy")
            || (s.owner == who && !locked)
            || (self.has("anchor-sets-shared") && anchored)
            || self.has("writer-sets-policy");
        let owner_ok = body.get("$owner").is_none_or(|o| (s.owner == who && *o == s.owner) || self.has("owner-moves"));
        if admits(&s.policy["write"], Some(who), &s.owner) && policy_ok && owner_ok {
            return Ok(());
        }
        if self.reads(name, s, Some(who)) {
            return Err(if self.has("reader-404") { GONE } else { NO });
        }
        // A caller who may not read gets what a free name would answer, or not-found.
        if !self.has("blind-create-404") {
            create()?;
        }
        Err(if self.has("blind-put-403") { NO } else { GONE })
    }

    /// Does the body carry a policy that no creating write may?
    fn broad(&self, body: &Map<String, Value>) -> bool {
        let Some(p) = body.get("$policy") else { return false };
        let more = ["read", "write", "delete"].iter().any(|l| p[l].as_array().is_some_and(|a| *a != [json!("owner")]));
        let inherited = p["read"].as_array().is_some_and(|a| a.contains(&json!("inherited")));
        more && !(self.has("broad-birth") || (inherited && self.has("inherited-birth")) || self.has("prop-taken"))
    }

    fn put(&mut self, req: &Req, who: &str, name: &str, body: Map<String, Value>, read_only: bool) -> Reply {
        if req.header("prefer").is_some() && self.has("goes-async") {
            return Reply::json(202, json!({}));
        }
        let key = req.header("idempotency-key").map(|k| format!("{who} {name} {k}"));
        if let Some(reply) = key.as_ref().and_then(|k| self.replies.get(k)).filter(|_| self.has("replays")) {
            let tag = self.secrets.get(name).map(|s| self.tag(s)).unwrap_or_default();
            return Reply { body: reply.clone(), ..Reply::empty(200) }.with_header("etag", &tag);
        }
        let held = self.secrets.get(name).cloned();
        let reads = held.as_ref().is_none_or(|s| self.reads(name, s, Some(who)));
        let condition = self.condition(req, held.as_ref(), reads);
        if self.has("condition-first") && condition.is_err() {
            return problem((412, "precondition-failed"));
        }
        let authority = self.put_authority(who, name, &body, held.as_ref());
        // A caller who may neither read nor write is answered as at a free name.
        let blind = held.is_some() && !reads && authority.is_err();
        let last = |e: &Refusal| e.0 == 409 && !self.has("claim-first");
        match &authority {
            Err(e) if !last(e) && !(blind && *e == GONE) => return problem(*e),
            _ => {}
        }
        if read_only {
            return problem((403, "delegation-bound"));
        }
        if self.broad(&body) && (held.is_none() || (blind && !self.has("blind-policy-404"))) {
            return problem(BAD);
        }
        if !(blind && self.has("blind-condition-404")) {
            if let Err(e) = condition {
                return problem(e);
            }
        }
        if let Err(e) = authority {
            return problem(e);
        }
        let mut s = held.clone().unwrap_or_else(|| Secret {
            owner: who.into(),
            policy: if self.has("public-birth") {
                json!({"read": ["public"], "write": ["owner"], "delete": ["owner"]})
            } else {
                owner_only()
            },
            connectors: json!([]),
            verifiers: json!([]),
            version: (self.has("version-remembered") && self.deleted.iter().any(|n| n == name)).then_some(1),
            ..Secret::default()
        });
        if let Some(p) = body.get("$policy") {
            s.policy = p.clone();
        }
        if self.has("put-replaces") {
            (s.connectors, s.verifiers) = (json!([]), json!([]));
        }
        let trim = |v: &str| v.strip_prefix('/').filter(|_| !self.has("keeps-slash")).unwrap_or(v).to_string();
        let skip = |v: &&Value| v.is_array() && !(self.has("empty-list-ignored") && **v == json!([]));
        if let Some(v) = body.get("connectors").filter(skip) {
            s.connectors = v.as_array().unwrap().iter().map(|p| json!(trim(p.as_str().unwrap()))).collect();
        }
        if let Some(v) = body.get("verifiers").filter(skip) {
            let entry = |e: &Value| json!({"route": trim(e["route"].as_str().unwrap()), "owner": e["owner"]});
            s.verifiers = v.as_array().unwrap().iter().map(entry).collect();
        }
        let rev = self.next();
        let value = body.get("value").and_then(Value::as_str);
        if let Some(v) = value {
            s.value = Some(v.into());
        }
        let same = held.as_ref().is_some_and(|h| h.value == s.value) && self.has("same-value");
        let kept = same || (self.has("version-kept") && s.version.is_some());
        if (value.is_some() || self.has("version-without-value")) && !kept {
            s.version = Some(match self.fault {
                "version-repeats" => s.version.unwrap_or(0) + 1,
                "version-hash" => value.unwrap_or_default().bytes().fold(7, |h, b| (h * 31 + u64::from(b)) % 1_000_003),
                _ => rev,
            });
        }
        if !(self.has("tag-without-policy") && body.keys().all(|k| k == "$policy")) || held.is_none() {
            s.rev = rev;
        }
        self.secrets.insert(name.into(), s.clone());
        self.hook_for_secret(name, if held.is_some() { "onChange" } else { "onCreate" });
        let status = if held.is_some() || self.has("create-200") { 200 } else { 201 };
        let sees = self.reads(name, &s, Some(who));
        if !sees && !self.has("blind-writer-sees") {
            let shown = if value.is_some() { json!({"version": s.version.map(|v| v.to_string())}) } else { json!({}) };
            let reply = Reply::json(status, shown);
            return if self.has("blind-writer-tag") { reply.with_header("etag", &self.tag(&s)) } else { reply };
        }
        let shown = self.representation(name, &s);
        if let Some(k) = key {
            self.replies.insert(k, shown.to_string());
        }
        let reply = Reply::json(status, shown);
        if sees {
            reply.with_header("etag", &self.tag(&s))
        } else {
            reply
        }
    }

    fn list(&self, req: &Req, who: &Who) -> Reply {
        let prefix = req.query("prefix").unwrap_or_default();
        let prefix = prefix.strip_prefix('/').unwrap_or(&prefix);
        if !prefix.is_empty() && !prefix.ends_with('/') && !self.has("list-prefix-loose") {
            return problem(BAD);
        }
        let size = match req.query("pageSize").map(|s| s.parse::<usize>()) {
            None => 50,
            Some(Ok(0)) if self.has("page-size-loose") => 50,
            Some(Ok(n)) if n > 0 && !(n > 1000 && self.has("page-size-refused")) => n.min(1000),
            Some(_) => return problem(BAD),
        };
        let mut from = 0;
        if let Some(t) = req.query("pageToken") {
            match self.fault {
                "token-garbage-500" if !t.contains(' ') => return problem((500, "internal")),
                "token-garbage-404" if !t.contains(' ') => return problem(GONE),
                _ => {}
            }
            let unknown = if self.has("token-garbage") { Some(("0", prefix)) } else { None };
            let Some((n, of)) = t.split_once(' ').or(unknown) else { return problem(BAD) };
            if of != prefix && !self.has("list-token-loose") {
                return problem(BAD);
            }
            from = n.parse().unwrap();
        }
        let subject = who.subject.as_deref();
        let all = self.has("list-shows-all") || (subject.is_none() && self.has("anonymous-lists-all"));
        let under: Vec<_> = self.secrets.iter().filter(|(n, _)| n.starts_with(prefix)).collect();
        let mut rows: Vec<Value> = under
            .iter()
            .filter(|(n, s)| all || self.reads(n, s, subject))
            .map(|(n, s)| {
                let mut row = self.representation(n, s);
                row["name"] = json!(n);
                row
            })
            .collect();
        if self.has("list-folds-case") {
            rows.sort_by_key(|r| r["name"].as_str().unwrap().to_ascii_lowercase());
        }
        let hidden = rows.len() < under.len() && self.has("list-hints-more") && from == 0;
        let take = if self.has("list-pages-over") { size + 1 } else { size };
        let mut page: Vec<Value> = rows.iter().skip(from).take(take).cloned().collect();
        let mut more = from + take < rows.len() || hidden;
        if self.has("page-then-filter") {
            let taken: Vec<_> = under.iter().skip(from).take(take).map(|(n, _)| json!(n)).collect();
            page = rows.iter().filter(|r| taken.contains(&r["name"])).cloned().collect();
            more = from + take < under.len();
        }
        if self.has("filters-later-pages") {
            more |= !page.is_empty() && rows.len() < under.len();
        }
        let mut body = json!({"secrets": page});
        if more {
            body["nextPageToken"] = json!(format!("{} {prefix}", from + take));
        }
        if self.has("list-counts") {
            body["total"] = json!(under.len());
        }
        let reply = Reply::json(200, body);
        if self.has("list-cacheable") {
            reply
        } else {
            reply.with_header("cache-control", "no-store")
        }
    }

    // ---- the server ----

    fn discovery(&self) -> Reply {
        let mut service = json!({"version": "0.1", "consistency": "conditional", "defaultCapabilities": {},
            "features": self.features, "acceptedSourceLanguages": ["text/javascript"],
            "httpVerbs": {"webhookSchemes": ["github"]}});
        if self.has("in-discovery") {
            service["secrets"] = json!(self.secrets.keys().collect::<Vec<_>>());
        }
        Reply::json(200, json!({"service": service, "verbs": []}))
    }

    fn handle(&mut self, req: &Req) -> Reply {
        let who = match self.who(req) {
            Ok(w) => w,
            Err(e) => return problem(e),
        };
        let path = req.path();
        if path == "/secrets" || path.starts_with("/secrets/") {
            return self.secret(req, &who);
        }
        let act = decode_path(path.strip_prefix("/act/").unwrap_or_default());
        match (req.method.as_str(), path) {
            (_, "/.well-known/restact") => self.discovery(),
            (_, "/openapi.json") => {
                let named: Vec<_> = self.secrets.keys().filter(|_| self.has("in-openapi")).collect();
                Reply::json(200, json!({"openapi": "3.1.0", "paths": {}, "x-names": named}))
            }
            (_, "/mcp") => self.mcp(req, &who),
            ("GET", "/act") => {
                let prefix = req.query("prefix").unwrap_or_default();
                Reply::json(200, json!({"objects": self.listed_objects(who.subject.as_deref(), &prefix)}))
            }
            ("POST", "/act/modules") => self.deploy(req, &who),
            ("POST", "/act/tokens/sub") => Reply::json(200, json!({"token": "sub-tok"})),
            ("POST", "/act/tokens/grants") => {
                let read_only = !String::from_utf8_lossy(&req.body).contains("\"read_only\":false");
                Reply::json(201, json!({"id": if read_only { "ro" } else { "rw" }}))
                    .with_header("cache-control", "no-store")
            }
            ("POST", "/act/tokens/exchange") => {
                let body = String::from_utf8_lossy(&req.body).into_owned();
                let id = if body.contains("subject_token=ro") { "grant-ro" } else { "grant-rw" };
                Reply::json(200, json!({"access_token": id, "token_type": "Bearer", "expires_in": 300}))
                    .with_header("cache-control", "no-store")
            }
            ("DELETE", p) if p.starts_with("/act/tokens/grants/") => Reply::empty(204),
            ("OPTIONS", _) if act.ends_with("/props") => Reply::empty(204).with_header("allow", "GET, PUT, OPTIONS"),
            ("PUT", _) if act.ends_with("/props") => {
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                let folder = act.split("/{id}").next().unwrap().to_string();
                self.declared.insert(folder, body["dataProperties"].as_array().unwrap().clone());
                Reply::empty(204)
            }
            ("DELETE", _) if act.ends_with("/code") => {
                self.verbs.remove(act.trim_end_matches("/code"));
                Reply::empty(204)
            }
            ("POST", _) => match self.verbs.get(&act).map(|v| v.owner.clone()) {
                Some(owner) => {
                    let input: Value = serde_json::from_slice(&req.body).unwrap();
                    if self.verbs[&act].src.contains("llm.complete") {
                        return self.complete(&input);
                    }
                    self.reach(&input, &owner)
                }
                None => problem(GONE),
            },
            _ if act.contains(':') => problem(GONE),
            _ => self.act(req, &who, &act),
        }
    }
}

/// Requests the stub saw, as `METHOD target`.
type Log = Arc<Mutex<Vec<String>>>;

fn secrets_stub(fault: &'static str, features: Vec<&'static str>) -> (stub::Stub, Arc<Mutex<World>>, Log) {
    let world = Arc::new(Mutex::new(World { fault, features, ..World::default() }));
    let log = Log::default();
    let (inner, seen) = (world.clone(), log.clone());
    let srv = serve(move |req: &Req| {
        seen.lock().unwrap().push(format!("{} {}", req.method, req.target));
        let reply = inner.lock().unwrap().handle(req);
        if req.method == "HEAD" {
            return Reply { body: String::new(), ..reply };
        }
        reply
    });
    (srv, world, log)
}

fn run(srv: &stub::Stub, only: &str, tokens: bool) -> stub::Report {
    let dir = tempfile::tempdir().unwrap();
    let wc = dummy_fixture(dir.path(), "wc.wasm");
    let mut env = vec![
        ("RESTACT_CONFORMANCE_NO_SETUP", "1"),
        ("RESTACT_CONFORMANCE_ONLY", only),
        ("RESTACT_FIX_WC", wc.as_str()),
        // Any free port: the stub reaches every one.
        ("RESTACT_CONFORMANCE_LLM_PORT", "0"),
    ];
    if tokens {
        env.extend([
            ("RESTACT_CONFORMANCE_TOKEN", "alice-tok"),
            ("RESTACT_TOKEN_ALICE", "alice-tok"),
            ("RESTACT_TOKEN_BOB", "bob-tok"),
        ]);
    }
    run_conformance(&srv.base, &env)
}

const ALL: &str = "OPT/SECRETS,AUTHZ/DELEG-SECRET";

#[test]
fn every_check_passes_a_server_that_keeps_the_rules_and_leaves_nothing() {
    let (srv, world, log) = secrets_stub("", FEATURES.to_vec());
    let rep = run(&srv, ALL, true);
    for id in CHECKS {
        assert_eq!(rep.tag(id), "PASS", "{id}: {}", rep.dump());
    }
    assert_eq!(rep.tag("OPT/SECRETS-ABSENT"), "SKIP", "{}", rep.dump());
    let w = world.lock().unwrap();
    assert_eq!(w.secrets.keys().collect::<Vec<_>>(), Vec::<&String>::new(), "secrets were left behind");
    assert_eq!(w.objects.keys().collect::<Vec<_>>(), Vec::<&String>::new(), "objects were left behind");
    assert_eq!(w.verbs.keys().collect::<Vec<_>>(), Vec::<&String>::new(), "verbs were left behind");
    // A value sent in a URL would be logged by every server on the way, except where the check is that it is refused.
    let urls = log.lock().unwrap();
    assert!(urls.iter().filter(|l| l.contains("sk-planted")).all(|l| l.contains('?')), "a value was sent in a path");
}

/// Answers that the drafts leave to the server: a verb's read of an `@` path refused, an id in the text of an error, an
/// unknown `pageToken` read as the start of the listing, no ledger row for a call refused before it was counted, and numbers
/// in a ledger row.
#[test]
fn what_the_drafts_leave_open_passes_too() {
    for (check, choice) in [
        ("CODE", "reads-refused"),
        ("CODE", "ids-in-errors"),
        ("LIST", "token-garbage"),
        ("BIND-CONNECTOR", "ledger-of-sent-calls"),
        ("BIND-CONNECTOR", "ledger-in-numbers"),
    ] {
        let id = full_id(check);
        let (srv, ..) = secrets_stub(choice, FEATURES.to_vec());
        let rep = run(&srv, &id, true);
        assert_eq!(rep.tag(&id), "PASS", "{choice}: {}", rep.dump());
    }
}

#[test]
fn each_check_fails_a_server_with_one_fault() {
    let failures: Vec<String> = std::thread::scope(|scope| {
        let runs: Vec<_> = (0..4)
            .map(|lane| {
                scope.spawn(move || {
                    let mut wrong = Vec::new();
                    for (check, fault, words) in FAULTS.iter().skip(lane).step_by(4) {
                        let id = full_id(check);
                        let (srv, world, _log) = secrets_stub(fault, FEATURES.to_vec());
                        let rep = run(&srv, &id, true);
                        if rep.tag(&id) != "FAIL" || !rep.detail(&id).contains(words) {
                            wrong.push(format!("{check} against {fault}: {} {}", rep.tag(&id), rep.detail(&id)));
                        }
                        let w = world.lock().unwrap();
                        if *fault != "delete-keeps" && !w.secrets.is_empty() {
                            wrong.push(format!("{check} against {fault} left {:?}", w.secrets.keys()));
                        }
                    }
                    wrong
                })
            })
            .collect();
        runs.into_iter().flat_map(|r| r.join().unwrap()).collect()
    });
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn every_check_has_a_fault_it_fails() {
    for id in CHECKS {
        assert!(FAULTS.iter().any(|(check, ..)| full_id(check) == *id), "{id} has no stub it must fail");
    }
}

/// A feature that is not advertised, and the checks that need it.
const NEEDS: &[(&str, &[&str])] = &[
    ("invocation-write-scope", &["WSCOPE"]),
    ("path-scoped-tokens", &["SUBTOKEN"]),
    ("mcp-facet", &["FACET"]),
    ("object-policy-inheritance", &["LATER-ANCHOR", "INHERITED-USE"]),
    ("inherited-matcher", &["INHERITED-USE"]),
    ("object-remove", &[]),
    ("object-listing", &[]),
    ("object-data-access", &["CODE", "NO-HOOK"]),
    ("lifecycle-hooks", &["NO-HOOK"]),
    ("data-properties", &["LISTS-CONNECTORS", "LISTS-VERIFIERS"]),
    ("property-inheritance", &["LISTS-CONNECTORS", "LISTS-VERIFIERS"]),
    ("webhook-verification", &["BIND-WEBHOOK", "INHERITED-USE"]),
    ("verb-http-handler", &["BIND-WEBHOOK", "INHERITED-USE"]),
    ("delegated-tokens", &["DELEG-SECRET-VALUE"]),
    ("llm-connector", &["BIND-CONNECTOR"]),
];

#[test]
fn a_check_skips_only_for_what_it_needs() {
    for (missing, checks) in NEEDS {
        let features: Vec<_> = FEATURES.iter().copied().filter(|f| f != missing).collect();
        let (srv, ..) = secrets_stub("", features);
        let rep = run(&srv, ALL, true);
        for id in CHECKS {
            let want = if checks.iter().any(|c| full_id(c) == *id) { "SKIP" } else { "PASS" };
            assert_eq!(rep.tag(id), want, "{id} without {missing}: {}", rep.dump());
        }
    }
    let (srv, ..) = secrets_stub("", FEATURES.iter().copied().filter(|f| *f != "secrets-management").collect());
    let rep = run(&srv, ALL, true);
    for id in CHECKS {
        assert_eq!(rep.tag(id), "SKIP", "{id} without secrets-management: {}", rep.dump());
    }
    let (srv, ..) = secrets_stub("", FEATURES.to_vec());
    let rep = run(&srv, ALL, false);
    for id in CHECKS {
        assert_eq!(rep.tag(id), "SKIP", "{id} without tokens: {}", rep.dump());
        assert!(rep.detail(id).contains("RESTACT_TOKEN_ALICE"), "{id}: {}", rep.dump());
    }
}

/// A server may refuse every completion where verbs run apart from the server process, and a run may name no port.
#[test]
fn a_connector_is_not_judged_where_no_completion_can_be_sent() {
    let id = "OPT/SECRETS-BIND-CONNECTOR";
    let (srv, ..) = secrets_stub("connector-isolated", FEATURES.to_vec());
    let rep = run(&srv, id, true);
    assert_eq!(rep.tag(id), "SKIP", "{}", rep.dump());
    assert!(rep.detail(id).contains("under-isolation"), "{}", rep.dump());
    let (srv, ..) = secrets_stub("", FEATURES.to_vec());
    let env = [
        ("RESTACT_CONFORMANCE_NO_SETUP", "1"),
        ("RESTACT_CONFORMANCE_ONLY", id),
        ("RESTACT_CONFORMANCE_TOKEN", "alice-tok"),
        ("RESTACT_TOKEN_ALICE", "alice-tok"),
        ("RESTACT_TOKEN_BOB", "bob-tok"),
    ];
    let rep = run_conformance(&srv.base, &env);
    assert_eq!(rep.tag(id), "SKIP", "{}", rep.dump());
    assert!(rep.detail(id).contains("RESTACT_CONFORMANCE_LLM_PORT"), "{}", rep.dump());
}

// ---- a server without the token ----------------------------------------------------------------

/// Answers as a server that does not manage secrets, apart from `fault`.
fn absent_stub(fault: &'static str) -> stub::Stub {
    let stored: Mutex<Vec<String>> = Mutex::default();
    serve(move |req: &Req| {
        let path = req.path();
        if path == "/.well-known/restact" {
            return World { features: vec!["data-plane"], ..World::default() }.discovery();
        }
        if path != "/secrets" && !path.starts_with("/secrets/") {
            let held = stored.lock().unwrap().iter().any(|p| path.ends_with(p.as_str()));
            return if held { Reply::json(200, json!({})) } else { problem(GONE) };
        }
        let writes = ["PUT", "POST", "PATCH", "DELETE"].contains(&req.method.as_str());
        let reply = match (fault, req.method.as_str()) {
            ("asks-first", _) if writes && req.header("authorization").is_none() => problem((401, "unauthorized")),
            ("always-401", _) if writes => problem((401, "unauthorized")),
            ("reads-401", "GET") => problem((401, "unauthorized")),
            ("put-405", "PUT") | ("root-405", "POST") if fault == "put-405" || path == "/secrets" => {
                problem((405, "method-not-allowed"))
            }
            ("options-204", "OPTIONS") => Reply::empty(204),
            ("other-code", "GET") => problem((404, "verb-not-deployed")),
            ("echoes", "PUT") => problem_with(GONE, "detail", json!(String::from_utf8_lossy(&req.body))),
            ("stores", "PUT") => {
                stored.lock().unwrap().push(path.trim_start_matches("/secrets").to_string());
                problem(GONE)
            }
            _ => problem(GONE),
        };
        if req.method == "HEAD" {
            return Reply { body: String::new(), ..reply };
        }
        reply
    })
}

#[test]
fn a_server_without_the_token_has_nothing_at_secrets() {
    let id = "OPT/SECRETS-ABSENT";
    for tokens in [false, true] {
        let rep = run(&absent_stub(""), ALL, tokens);
        assert_eq!(rep.tag(id), "PASS", "{}", rep.dump());
        // A server may ask for a credential first, and then the run says what it did not see.
        let rep = run(&absent_stub("asks-first"), id, tokens);
        assert_eq!(rep.tag(id), "PASS", "{}", rep.dump());
        assert_eq!(rep.dump().contains("set RESTACT_CONFORMANCE_TOKEN to see"), !tokens, "{}", rep.dump());
    }
    let rep = run(&absent_stub("always-401"), id, true);
    assert_eq!(rep.tag(id), "FAIL", "a 401 to a valid credential: {}", rep.dump());
    for (fault, words) in [
        ("reads-401", "GET /secrets"),
        ("put-405", "PUT /secrets/"),
        ("root-405", "POST /secrets"),
        ("options-204", "OPTIONS"),
        ("other-code", "not-found"),
        ("echoes", "holds the secret value"),
        ("stores", "stored something"),
    ] {
        let rep = run(&absent_stub(fault), id, false);
        assert_eq!(rep.tag(id), "FAIL", "{fault}: {}", rep.dump());
        assert!(rep.detail(id).contains(words), "{fault}: the detail must say '{words}': {}", rep.dump());
    }
}
