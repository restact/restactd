//! Shared fixtures for the grant tests: a temp config directory and a mock host that speaks the
//! grants API (create, redeem, revoke, patch, list), the exchange with real secret rotation, and
//! an ordinary data route that records the bearer it was called with.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{drop_reply, json_reply, mock_router, CapturedRequest, MockHost, Reply};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

pub const USER_TOKEN: &str = "user-token-do-not-leak-0001";
pub const GRANT_ID: &str = "g-test-1";
pub const SUBJECT: &str = "alice";
pub const ACTOR: &str = "client:abc123";
pub const SECRET0: &str = "grant-secret-0-do-not-leak";

const DISCOVERY: &str = include_str!("../fixtures/discovery-real.json");

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// A private config directory, removed on drop.
pub struct Dir(pub PathBuf);

impl Dir {
    pub fn new(tag: &str) -> Dir {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let d = std::env::temp_dir().join(format!("restact-grant-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
    pub fn config(&self) -> PathBuf {
        self.0.join("config.toml")
    }
    pub fn grants(&self) -> PathBuf {
        self.0.join("grants")
    }
    pub fn grant_file(&self, ctx: &str) -> PathBuf {
        self.grants().join(format!("{ctx}.toml"))
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

/// What the next exchange does instead of the normal rotation.
pub enum Script {
    Drop,
    Reply(u16, Value),
}

pub struct St {
    pub secret: String,
    pub superseded: Vec<String>,
    pub expires_in: u64,
    pub reply_subject: String,
    pub seq: u32,
    pub script: VecDeque<Script>,
    pub revoked: bool,
    pub features: Vec<String>,
    pub challenge: Option<String>,
    /// Statuses the ordinary data route answers with, front first; then 200.
    pub data_script: VecDeque<u16>,
    pub redeem_status: u16,
    pub delete_status: u16,
    pub protocol_errors: Vec<String>,
    pub exchanges: u32,
    /// A field the create reply leaves out.
    pub create_omit: Option<String>,
    /// Runs when a redeem arrives, the way another process's write would.
    pub redeem_hook: Option<Box<dyn Fn() + Send>>,
    /// Runs before an exchange is answered; the reply waits for it.
    pub exchange_hook: Option<Box<dyn Fn() + Send>>,
    /// Runs when a revoke arrives, before it is answered.
    pub delete_hook: Option<Box<dyn Fn() + Send>>,
    /// The label a grant change set, kept as the host keeps it.
    pub set_label: Option<String>,
    /// Runs when a grant change arrives, before it is answered.
    pub patch_hook: Option<Box<dyn Fn() + Send>>,
    /// The id the host hands out, [`GRANT_ID`] to start with.
    pub grant_id: String,
    /// A different `grant_id` for the redeem reply only.
    pub redeem_grant_id: Option<String>,
    /// The host's own OpenAPI document; served at /openapi.json to a caller with a bearer, and advertised in discovery.
    pub openapi: Option<Value>,
}

pub struct GrantHost {
    pub host: MockHost,
    pub st: Arc<Mutex<St>>,
}

impl GrantHost {
    pub fn url(&self) -> String {
        self.host.url.clone()
    }
    pub fn id(&self) -> String {
        self.with(|s| s.grant_id.clone())
    }
    pub fn requests(&self) -> Vec<CapturedRequest> {
        self.host.requests()
    }
    pub fn to(&self, method: &str, path: &str) -> Vec<CapturedRequest> {
        self.requests().into_iter().filter(|r| r.method == method && r.path == path).collect()
    }
    pub fn exchange_requests(&self) -> Vec<CapturedRequest> {
        self.to("POST", "/act/tokens/exchange")
    }
    pub fn with<R>(&self, f: impl FnOnce(&mut St) -> R) -> R {
        f(&mut self.st.lock().unwrap())
    }
    pub fn errors(&self) -> Vec<String> {
        self.with(|s| s.protocol_errors.clone())
    }
}

pub fn form(body: &[u8]) -> Vec<(String, String)> {
    let url = reqwest::Url::parse(&format!("http://x/?{}", String::from_utf8_lossy(body))).unwrap();
    url.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect()
}

fn b64url(data: &[u8]) -> String {
    restact::cmdargs::base64_encode(data).replace('+', "-").replace('/', "_").replace('=', "")
}

pub fn challenge_of(verifier: &str) -> String {
    let d = ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes());
    b64url(d.as_ref())
}

/// A client grant as the host sends it: the client's label is in `actor`; the top-level one is there only once set.
fn grant_json(id: &str, read_only: bool, label: &str, expires_at: u64) -> Value {
    json!({
        "id": id, "subject": SUBJECT,
        "actor": {"kind": "client", "id": ACTOR, "label": label},
        "read_only": read_only, "created_at": now(), "expires_at": expires_at
    })
}

pub fn discovery(features: &[String]) -> Value {
    let mut d: Value = serde_json::from_str(DISCOVERY).unwrap();
    d["service"]["features"] = json!(features);
    d
}

/// A host with delegation on. `expires_in` is what each exchange reports.
pub async fn grant_host(expires_in: u64) -> GrantHost {
    let st = Arc::new(Mutex::new(St {
        secret: SECRET0.to_string(),
        superseded: Vec::new(),
        expires_in,
        reply_subject: SUBJECT.to_string(),
        seq: 0,
        script: VecDeque::new(),
        revoked: false,
        features: vec!["delegated-tokens".into(), "delegated-client-actors".into()],
        challenge: None,
        data_script: VecDeque::new(),
        redeem_status: 200,
        delete_status: 204,
        protocol_errors: Vec::new(),
        exchanges: 0,
        create_omit: None,
        redeem_hook: None,
        delete_hook: None,
        set_label: None,
        patch_hook: None,
        exchange_hook: None,
        grant_id: GRANT_ID.to_string(),
        redeem_grant_id: None,
        openapi: None,
    }));
    let s = st.clone();
    let host = mock_router(move |req| handle(&s, req)).await;
    GrantHost { host, st }
}

fn invalid_grant() -> Reply {
    json_reply(401, &json!({"error": "invalid_grant", "status": 401}))
}

fn handle(st: &Arc<Mutex<St>>, req: &CapturedRequest) -> Reply {
    let mut s = st.lock().unwrap();
    let auth = req.header("authorization").map(str::to_string);
    let path = req.path.split('?').next().unwrap_or("").to_string();
    let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
    match (req.method.as_str(), path.as_str()) {
        ("GET", "/.well-known/restact") => {
            let mut d = discovery(&s.features.clone());
            if s.openapi.is_some() {
                d["service"]["openapi"] = json!("/openapi.json");
            }
            json_reply(200, &d)
        }
        ("GET", "/openapi.json") if s.openapi.is_some() => match auth {
            Some(_) => json_reply(200, s.openapi.as_ref().unwrap()),
            None => json_reply(401, &json!({"status": 401})),
        },
        ("POST", "/act/tokens/grants") => {
            if auth.as_deref() != Some(&format!("Bearer {USER_TOKEN}")) {
                return json_reply(401, &json!({"status": 401, "detail": "unauthorized"}));
            }
            let c = &body["client"];
            if c["code_challenge_method"] != "S256" || c["code_challenge"].as_str().is_none() {
                s.protocol_errors.push(format!("create without a PKCE client: {body}"));
                return json_reply(400, &json!({"status": 400, "detail": "bad client"}));
            }
            s.challenge = c["code_challenge"].as_str().map(str::to_string);
            let read_only = body["read_only"].as_bool().unwrap_or(true);
            let ttl = body["ttl_seconds"].as_u64().unwrap_or(3600);
            let label = c["label"].as_str().unwrap_or("").to_string();
            let mut g = grant_json(&s.grant_id, read_only, &label, now() + ttl);
            g["code"] = json!("code-1");
            if let (Some(k), Some(o)) = (s.create_omit.clone(), g.as_object_mut()) {
                o.remove(&k);
            }
            json_reply(201, &g)
        }
        ("POST", "/act/tokens/grants/redeem") => {
            if auth.is_some() {
                s.protocol_errors.push("redeem carried an Authorization header".into());
            }
            if let Some(hook) = &s.redeem_hook {
                hook();
            }
            let ok = body["code"] == "code-1"
                && body["code_verifier"].as_str().is_some_and(|v| Some(challenge_of(v)) == s.challenge);
            if s.redeem_status != 200 || !ok {
                let st = if s.redeem_status != 200 { s.redeem_status } else { 401 };
                return json_reply(st, &json!({"error": "invalid_grant", "status": st}));
            }
            json_reply(
                200,
                &json!({"grant_id": s.redeem_grant_id.clone().unwrap_or_else(|| s.grant_id.clone()), "grant_secret": s.secret,
                        "actor": {"kind": "client", "id": ACTOR, "label": "x"}}),
            )
        }
        ("DELETE", p) if p == format!("/act/tokens/grants/{}", s.grant_id) => {
            if auth.as_deref() != Some(&format!("Bearer {USER_TOKEN}")) {
                s.protocol_errors.push("revoke without the user's bearer".into());
            }
            if let Some(hook) = &s.delete_hook {
                hook();
            }
            if s.delete_status == 204 {
                s.revoked = true;
            }
            (s.delete_status, String::new(), Vec::new())
        }
        ("PATCH", p) if p == format!("/act/tokens/grants/{}", s.grant_id) => {
            let ro = body["read_only"].as_bool().unwrap_or(true);
            let ttl = body["ttl_seconds"].as_u64().unwrap_or(3600);
            if let Some(hook) = &s.patch_hook {
                hook();
            }
            if let Some(l) = body["label"].as_str() {
                s.set_label = Some(l.to_string());
            }
            let mut g = grant_json(&s.grant_id, ro, "x", now() + ttl);
            if let Some(l) = &s.set_label {
                g["label"] = json!(l);
            }
            json_reply(200, &g)
        }
        ("GET", "/act/tokens/grants") => {
            json_reply(200, &json!({"grants": [grant_json(&s.grant_id, true, "listed-label", now() + 3600)]}))
        }
        ("POST", "/act/tokens/exchange") => {
            if let Some(hook) = &s.exchange_hook {
                hook();
            }
            exchange(&mut s, req, auth.is_some())
        }
        ("GET", p) if p == "/act" || p.starts_with("/act/") => match s.data_script.pop_front() {
            Some(code) if code != 200 => json_reply(code, &json!({"status": code, "detail": "scripted"})),
            _ => json_reply(200, &json!({"ok": true})),
        },
        _ => json_reply(404, &json!({"status": 404})),
    }
}

fn exchange(s: &mut St, req: &CapturedRequest, has_auth: bool) -> Reply {
    s.exchanges += 1;
    if has_auth {
        s.protocol_errors.push("exchange carried an Authorization header".into());
    }
    if !req.header("content-type").is_some_and(|c| c.starts_with("application/x-www-form-urlencoded")) {
        s.protocol_errors.push("exchange is not form encoded".into());
    }
    let gid = s.grant_id.clone();
    let f = form(&req.body);
    let get = |k: &str| f.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    for (k, want) in [
        ("grant_type", "urn:ietf:params:oauth:grant-type:token-exchange"),
        ("subject_token", gid.as_str()),
        ("subject_token_type", "urn:restact:params:oauth:token-type:grant"),
        ("actor_token_type", "urn:restact:params:oauth:token-type:grant-secret"),
    ] {
        if get(k).as_deref() != Some(want) {
            s.protocol_errors.push(format!("exchange {k} was {:?}", get(k)));
        }
    }
    match s.script.pop_front() {
        Some(Script::Drop) => return drop_reply(),
        Some(Script::Reply(code, v)) => return json_reply(code, &v),
        None => {}
    }
    let presented = get("actor_token").unwrap_or_default();
    if s.revoked {
        return invalid_grant();
    }
    if presented != s.secret {
        if s.superseded.contains(&presented) {
            s.revoked = true;
        }
        return invalid_grant();
    }
    s.seq += 1;
    let new_secret = format!("grant-secret-{}-do-not-leak", s.seq);
    let old = std::mem::replace(&mut s.secret, new_secret.clone());
    s.superseded.push(old);
    json_reply(
        200,
        &json!({
            "access_token": format!("access-token-{}-do-not-leak", s.seq),
            "issued_token_type": "urn:ietf:params:oauth:token-type:access_token",
            "token_type": "Bearer",
            "expires_in": s.expires_in,
            "subject": s.reply_subject,
            "grant_secret": new_secret
        }),
    )
}

/// A stored grant record, written the way the implementation must read it.
pub fn record_toml(url: &str, secret: &str) -> String {
    record_toml_for(url, secret, GRANT_ID)
}

pub fn record_toml_for(url: &str, secret: &str, grant_id: &str) -> String {
    format!(
        "format = 1\nurl = \"{url}\"\ngrant_id = \"{grant_id}\"\nactor = \"{ACTOR}\"\nsubject = \"{SUBJECT}\"\nread_only = true\nexpires_at = {}\nstore = \"file\"\nsecret = \"{secret}\"\n",
        now() + 3600
    )
}

/// A config directory holding context `name` (a grant context) and its grant file.
pub fn write_grant_context(dir: &Dir, name: &str, url: &str, secret: &str) {
    std::fs::write(dir.config(), format!("[contexts.{name}]\nurl = \"{url}\"\n")).unwrap();
    write_grant_file(dir, name, &record_toml(url, secret));
}

pub fn write_grant_file(dir: &Dir, name: &str, text: &str) {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir.grants()).unwrap();
    let p = dir.grant_file(name);
    std::fs::write(&p, text).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
}

pub fn path_str(p: &Path) -> String {
    p.display().to_string()
}
