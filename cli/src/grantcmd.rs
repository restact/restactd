//! `restact grant create|ls|rm|set`: lets an agent act for you under a grant of its own.
//!
//! Every command here runs with the selected context's own credential, never a grant's: the host
//! refuses a delegated token on the grants API, so a grant context is refused up front.

use crate::client::{CliError, Client, Opts};
use crate::commands::{ask, need_terminal};
use crate::out;
use crate::{Cli, Env};
use clap::{Args, Subcommand};
use restact::config::{
    check_config_file, check_plaintext, credentials_path, load_config, load_config_with_mode, load_credentials,
    load_token, lock_config, origin_of, parse_server_url, resolve_target, save_config, save_credentials, stage_config,
    ConfigFile, ContextEntry, FileMeta, Target,
};
use restact::grant::{
    bound_by_lines, create_and_redeem, platform_store, revoke, revoke_reporting, secret_location_warning,
    valid_grant_id, CreateOpts, FileStore, GrantRecord, GrantStore as _, PlatformStore, Revoked, SecretStore as _,
    LOCK_WAIT_SECS,
};
use restact::output::{json_text, sanitize_line, utc};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The longest grant label the host accepts, in characters.
const LABEL_MAX_CHARS: usize = 200;
/// The most pages `grant ls` follows.
const MAX_PAGES: usize = 100;

#[derive(Subcommand)]
pub enum GrantCmd {
    /// Let an agent act for you: make a grant and store it as a new context
    Create(CreateArgs),
    /// List your live grants and the local contexts that hold them
    Ls,
    /// Revoke a grant, then forget the context that holds it
    Rm(RmArgs),
    /// Change or renew a grant
    Set(SetArgs),
}

#[derive(Args)]
pub struct CreateArgs {
    /// The name of the new context the agent uses
    #[arg(value_name = "AGENT")]
    pub name: String,
    /// Let the agent write (the default is read-only)
    #[arg(long)]
    pub write: bool,
    /// How long the grant lasts: seconds, or a number with s, m, h or d (the server's default applies when absent)
    #[arg(long, value_name = "DURATION", value_parser = parse_ttl)]
    pub ttl: Option<u64>,
    /// A name for the grant, shown by `grant ls` (default: AGENT)
    #[arg(long, value_name = "TEXT")]
    pub label: Option<String>,
    /// Read your own token from one line of stdin
    #[arg(long)]
    pub token_stdin: bool,
    /// Replace an existing context of that name
    #[arg(long)]
    pub force: bool,
}

#[derive(Args)]
pub struct RmArgs {
    /// A grant context name, or a grant id
    #[arg(value_name = "AGENT_OR_ID")]
    pub target: String,
    /// Do not ask
    #[arg(long)]
    pub yes: bool,
}

#[derive(Args)]
pub struct SetArgs {
    /// A grant context name, or a grant id
    #[arg(value_name = "AGENT_OR_ID")]
    pub target: String,
    /// Make the grant read-only
    #[arg(long, conflicts_with = "write")]
    pub read_only: bool,
    /// Let the agent write
    #[arg(long)]
    pub write: bool,
    /// Restart the grant's clock with this length: seconds, or a number with s, m, h or d
    #[arg(long, value_name = "DURATION", value_parser = parse_ttl)]
    pub ttl: Option<u64>,
    /// A new name for the grant
    #[arg(long, value_name = "TEXT")]
    pub label: Option<String>,
}

/// Seconds, or a whole number followed by s, m, h or d.
pub fn parse_ttl(s: &str) -> Result<u64, String> {
    let bad = || "not a duration: use seconds, or a number with s, m, h or d (for example 2h)".to_string();
    let t = s.trim();
    let (num, mult) = match t.chars().last() {
        Some('s') => (&t[..t.len() - 1], 1),
        Some('m') => (&t[..t.len() - 1], 60),
        Some('h') => (&t[..t.len() - 1], 3600),
        Some('d') => (&t[..t.len() - 1], 86_400),
        _ => (t, 1),
    };
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let n: u64 = num.parse().map_err(|_| bad())?;
    let secs = n.checked_mul(mult).ok_or_else(|| "that duration is too long".to_string())?;
    if secs == 0 {
        return Err("a grant must last longer than zero seconds".into());
    }
    Ok(secs)
}

/// Whether `context` holds a grant: a `grants/<context>.toml` exists, whatever it is. A file that
/// cannot be read is still a grant context, so the caller fails closed instead of using a token.
pub fn is_grant_context(store: &FileStore, context: &str) -> Result<bool, CliError> {
    let Ok(path) = store.path(context) else {
        return Ok(false);
    };
    match std::fs::symlink_metadata(&path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(CliError::usage(format!("{}: {e}", path.display()))),
    }
}

/// Refuses a grant context that also has a stored token: the token would let an agent bypass the grant.
pub fn refuse_stored_token(cfg_path: &Path, context: &str) -> Result<(), CliError> {
    if load_credentials(&credentials_path(cfg_path))?.token(context).is_none() {
        return Ok(());
    }
    let name = sanitize_line(context);
    Err(CliError::usage(format!(
        "context {name} has a grant and a stored token, and the token would let an agent bypass the grant; remove the token from the credentials file, or run `restact context rm {name}`"
    )))
}

/// The grant a context holds, or `None` for an ordinary context.
pub fn local_record(cfg_path: &Path, context: &str) -> Result<Option<GrantRecord>, CliError> {
    let store = FileStore::new(cfg_path);
    if !is_grant_context(&store, context)? {
        return Ok(None);
    }
    Ok(store.load(context)?)
}

/// Every readable grant record in the grants directory, by context name.
fn local_grants(store: &FileStore) -> Vec<(String, GrantRecord)> {
    let Ok(dir) = std::fs::read_dir(store.dir()) else {
        return Vec::new();
    };
    let mut found: Vec<(String, GrantRecord)> = dir
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_str()?.strip_suffix(".toml")?.to_string();
            let rec = store.load(&name).ok().flatten()?;
            Some((name, rec))
        })
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

/// A grant as the commands print it.
pub struct GrantView {
    pub id: String,
    pub actor: String,
    pub read_only: bool,
    pub expires_at: u64,
    pub label: Option<String>,
    pub last_used_at: Option<u64>,
    pub context: Option<String>,
}

impl GrantView {
    pub fn from_record(context: &str, r: &GrantRecord) -> GrantView {
        GrantView {
            id: r.grant_id.clone(),
            actor: r.actor.clone(),
            read_only: r.read_only,
            expires_at: r.expires_at,
            label: r.label.clone(),
            last_used_at: None,
            context: Some(context.to_string()),
        }
    }

    /// From the host's grant object. A client grant carries the client's label in `actor`.
    fn from_wire(v: &Value, context: Option<String>) -> Option<GrantView> {
        let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let actor = v.get("actor")?;
        let who = match actor.get("kind").and_then(Value::as_str) {
            Some("client") => actor.get("id").and_then(Value::as_str),
            _ => actor.get("sub").and_then(Value::as_str),
        };
        Some(GrantView {
            id: text("id")?,
            actor: who.unwrap_or("-").to_string(),
            read_only: v.get("read_only").and_then(Value::as_bool).unwrap_or(true),
            expires_at: v.get("expires_at").and_then(Value::as_u64)?,
            label: text("label").or_else(|| actor.get("label").and_then(Value::as_str).map(str::to_string)),
            last_used_at: v.get("last_used_at").and_then(Value::as_u64),
            context,
        })
    }

    fn access(&self) -> &'static str {
        if self.read_only {
            "read-only"
        } else {
            "read and write"
        }
    }

    fn json(&self) -> Value {
        let mut m = Map::new();
        m.insert("id".into(), json!(self.id));
        m.insert("actor".into(), json!(self.actor));
        m.insert("readOnly".into(), json!(self.read_only));
        m.insert("expiresAt".into(), json!(self.expires_at));
        if let Some(l) = &self.label {
            m.insert("label".into(), json!(l));
        }
        if let Some(t) = self.last_used_at {
            m.insert("lastUsedAt".into(), json!(t));
        }
        if let Some(c) = &self.context {
            m.insert("context".into(), json!(c));
        }
        Value::Object(m)
    }

    /// The `context show` lines for a local grant.
    pub fn show_lines(&self, r: &GrantRecord) -> String {
        let mut s = format!(
            "grant: {}\nactor: {}\naccess: {}\nexpires: {}\nstore: {}\n",
            self.id,
            self.actor,
            self.access(),
            utc(self.expires_at),
            match r.store {
                restact::grant::StoreKind::File => "file",
                restact::grant::StoreKind::Keychain => "keychain",
            }
        );
        if r.ended {
            s.push_str("state: ended; run `restact grant create` again\n");
        }
        s
    }

    /// The grant object `context show --json` adds.
    pub fn show_json(&self, r: &GrantRecord) -> Value {
        let mut v = self.json();
        if let Some(m) = v.as_object_mut() {
            m.insert(
                "store".into(),
                json!(match r.store {
                    restact::grant::StoreKind::File => "file",
                    restact::grant::StoreKind::Keychain => "keychain",
                }),
            );
            if r.ended {
                m.insert("ended".into(), json!(true));
            }
        }
        v
    }

    fn lines(&self, head: &str) -> String {
        let mut s = format!(
            "{head}\nactor:   {}\naccess:  {}\nexpires: {}\n",
            sanitize_line(&self.actor),
            self.access(),
            utc(self.expires_at)
        );
        if let Some(l) = &self.label {
            s.push_str(&format!("label:   {}\n", sanitize_line(l)));
        }
        s
    }
}

// ---- the user's own credential ---------------------------------------------------------------------------

struct UserCtx {
    cfg_path: PathBuf,
    cfg: ConfigFile,
    meta: FileMeta,
    target: Target,
    /// The URL a context made from this target stores.
    stored_url: String,
    store: PlatformStore,
}

impl UserCtx {
    /// The selected target. A grant context is refused here, before anything is read or sent.
    fn resolve(env: &Env) -> Result<UserCtx, CliError> {
        let cfg_path = env.config_path().ok_or_else(|| {
            CliError::usage("cannot find a config location: set RESTACT_CONFIG, XDG_CONFIG_HOME or HOME")
        })?;
        let (cfg, meta) = load_config_with_mode(&cfg_path)?;
        let store = platform_store(&cfg_path);
        let target = resolve_target(&env.inputs(), &cfg)?;
        if let Some(c) = &target.context {
            if is_grant_context(store.files(), c)? {
                return Err(CliError::usage(format!(
                    "context {} is a grant context; grant commands run with your own credential, so select your own context with --context",
                    sanitize_line(c)
                )));
            }
        }
        let url = parse_server_url(&target.url)?;
        let stored_url = if target.context.is_some() { target.url.clone() } else { url.to_string() };
        let target = Target { url: url.to_string(), ..target };
        Ok(UserCtx { cfg_path, cfg, meta, target, stored_url, store })
    }

    fn url(&self) -> &str {
        &self.target.url
    }

    /// The user's own token for this server, after the local refusals every token use gets.
    fn bearer(&self, env: &Env, token_stdin: bool) -> Result<String, CliError> {
        let token = if token_stdin {
            if self.target.is_default {
                return Err(CliError::usage(
                    "no server was chosen: name one with --context or --url before sending a token",
                ));
            }
            let t = crate::context::read_token_line()?;
            crate::context::check_token(&t, "the token read from stdin")?;
            t
        } else {
            let env_token = env.token.as_deref().filter(|t| !t.is_empty());
            if let Some(t) = env_token {
                crate::context::check_token(t, "RESTACT_TOKEN")?;
            }
            match load_token(Some(&self.cfg_path), &self.target, env_token)? {
                Some((t, _)) => {
                    crate::context::check_token(&t, "the stored token")?;
                    t
                }
                None => {
                    return Err(CliError::usage(
                        "grant commands run with your own token, and none is available for this server: name a context that has one (--context), set RESTACT_TOKEN, or pass --token-stdin to grant create",
                    ))
                }
            }
        };
        if self.target.context.is_some() {
            check_config_file(&self.cfg_path, self.meta)?;
        }
        check_plaintext(&self.target.url, true, self.target.allow_plaintext, self.target.context.is_some())?;
        Ok(token)
    }

    fn client(&self, cli: &Cli, bearer: String) -> Result<Client, CliError> {
        Client::new(self.url(), Some(bearer), Duration::from_secs(cli.timeout), cli.max_bytes, cli.verbose)
    }

    /// A local grant context for a name or a grant id: (grant id, the context holding it).
    fn find(&self, arg: &str) -> Result<(String, Option<(String, GrantRecord)>), CliError> {
        // Metadata only: finding a grant never reads its secret, so a locked Keychain does not block it.
        let files = self.store.files();
        if files.path(arg).is_ok() {
            if let Some(rec) = files.load(arg)? {
                if origin_of(&rec.url) != origin_of(&self.target.url) {
                    return Err(CliError::usage(format!(
                        "the grant for context {} lives on a different server than the one selected; select a context for that server with --context",
                        sanitize_line(arg)
                    )));
                }
                return Ok((rec.grant_id.clone(), Some((arg.to_string(), rec))));
            }
        }
        if self.cfg.contexts.contains_key(arg) {
            return Err(CliError::usage(format!(
                "context {} is not a grant context; give a grant context's name or a grant id (see `restact grant ls`)",
                sanitize_line(arg)
            )));
        }
        let holder = local_grants(files)
            .into_iter()
            .find(|(_, r)| r.grant_id == arg && origin_of(&r.url) == origin_of(&self.target.url));
        Ok((arg.to_string(), holder))
    }
}

fn check_id(id: &str) -> Result<(), CliError> {
    if valid_grant_id(id) {
        Ok(())
    } else {
        Err(CliError::usage(format!(
            "{}: not a grant context or a grant id; see `restact grant ls`",
            sanitize_line(id)
        )))
    }
}

pub fn run(cli: &Cli, env: &Env, cmd: &GrantCmd) -> Result<(), CliError> {
    match cmd {
        GrantCmd::Create(a) => create(cli, env, a),
        GrantCmd::Ls => ls(cli, env),
        GrantCmd::Rm(a) => rm(cli, env, a),
        GrantCmd::Set(a) => set(cli, env, a),
    }
}

// ---- create -------------------------------------------------------------------------------------------------------

fn create(cli: &Cli, env: &Env, a: &CreateArgs) -> Result<(), CliError> {
    let name = a.name.as_str();
    let cx = UserCtx::resolve(env)?;
    // An invalid name is refused before anything is read or sent.
    let path = cx.store.files().path(name)?;
    let label = a.label.clone().unwrap_or_else(|| name.to_string());
    if label.chars().count() > LABEL_MAX_CHARS {
        return Err(CliError::usage(format!("--label is at most {LABEL_MAX_CHARS} characters")));
    }
    if cx.target.context.as_deref() == Some(name) {
        return Err(CliError::usage(format!(
            "context {} is the one in use; give the agent's context a new name",
            sanitize_line(name)
        )));
    }
    if !a.force && (cx.cfg.contexts.contains_key(name) || is_grant_context(cx.store.files(), name)?) {
        return Err(taken(name));
    }
    let bearer = cx.bearer(env, a.token_stdin)?;
    let own_tokens = !a.token_stdin && load_credentials(&credentials_path(&cx.cfg_path)).is_ok_and(|c| c.has_tokens());

    let opts = CreateOpts { label, write: a.write, ttl_secs: a.ttl };
    let rt = crate::runtime()?;
    let rec = rt.block_on(create_and_redeem(cx.url(), &bearer, &opts, cx.target.allow_plaintext))?;

    // A failure from here on must not leave a grant nobody holds, or a half-written context.
    let old = match save_new_context(&cx, name, &rec, a.force) {
        Ok(old) => old,
        Err(e) => {
            rt.block_on(revoke_reporting(cx.url(), &bearer, &rec.grant_id, cx.target.allow_plaintext));
            return Err(e);
        }
    };
    if let Some(o) = &old {
        // The replaced grant's secret goes with the context; the grant itself stays live until `grant rm <id>`.
        if o.grant_id != rec.grant_id {
            if let Err(e) = cx.store.forget_secret(&o.grant_id) {
                eprintln!("restact: {e}");
            }
        }
        eprintln!(
            "restact: the grant {} that context {} held before stays live until {}; `restact grant rm -- {}` revokes it",
            sanitize_line(&o.grant_id),
            sanitize_line(name),
            utc(o.expires_at),
            sanitize_line(&o.grant_id)
        );
    }
    if let Some(w) = secret_location_warning(cx.store.kind(), &path.display().to_string()) {
        eprintln!("{w}");
    }
    if own_tokens {
        eprintln!(
            "restact: {} holds your own token, which an agent that can read it can use in place of this grant; next time pass --token-stdin and keep the token in a password manager.",
            credentials_path(&cx.cfg_path).display()
        );
    }
    let view = GrantView::from_record(name, &rec);
    if cli.json {
        out(&format!("{}\n", json_text(&json!({ "grant": view.json() }), true)));
    } else {
        let mut s =
            view.lines(&format!("created grant {} for context {}", sanitize_line(&view.id), sanitize_line(name)));
        s.push_str(&format!("renew:   restact grant set {} --ttl 8h\n", sanitize_line(name)));
        out(&s);
    }
    Ok(())
}

fn taken(name: &str) -> CliError {
    CliError::usage(format!(
        "context {} already exists; pass --force to replace it (a grant it holds stays live until it ends or you run `restact grant rm`)",
        sanitize_line(name)
    ))
}

/// The grant file, then the context entry, under the config lock and the grant's lock. The grant it
/// replaces is read under them, so a failure puts back what is there now, not a copy from before the
/// network calls, and that grant is returned.
fn save_new_context(cx: &UserCtx, name: &str, rec: &GrantRecord, force: bool) -> Result<Option<GrantRecord>, CliError> {
    let _config = lock_config(&cx.cfg_path)?;
    // Checked again: the first check was made before the network calls.
    if !force && (load_config(&cx.cfg_path)?.contexts.contains_key(name) || is_grant_context(cx.store.files(), name)?) {
        return Err(taken(name));
    }
    let lock = cx.store.lock(name, Duration::from_secs(LOCK_WAIT_SECS))?;
    let old = cx.store.files().load(name).ok().flatten();
    let mut reached_secret_store = false;
    let written = (|| -> Result<(), CliError> {
        cx.store.save_noting(name, rec, &mut reached_secret_store)?;
        let mut cfg = load_config(&cx.cfg_path)?;
        cfg.contexts.insert(
            name.to_string(),
            ContextEntry { url: cx.stored_url.clone(), allow_plaintext: cx.target.allow_plaintext },
        );
        save_config(&cx.cfg_path, &cfg)?;
        Ok(())
    })();
    if let Err(e) = written {
        let restored = match &old {
            Some(o) => cx.store.save(name, o),
            None => cx.store.delete_locked(name, &lock),
        };
        if let Err(r) = restored {
            eprintln!("restact: could not restore the previous grant record for context {name}: {r}");
        }
        // The caller revokes the new grant, so the secret saved for it is of no use. A save that failed
        // before the vault wrote anything left no item to remove.
        if reached_secret_store {
            if let Err(f) = cx.store.forget_secret(&rec.grant_id) {
                eprintln!("restact: {f}");
            }
        }
        return Err(e);
    }
    drop_stored_token(&cx.cfg_path, name);
    Ok(old)
}

/// A context that is made over holds no token of the old one: a grant context with a stored token is refused at use.
fn drop_stored_token(cfg_path: &Path, name: &str) {
    let path = credentials_path(cfg_path);
    let Ok(mut creds) = load_credentials(&path) else {
        return;
    };
    if creds.token(name).is_none() {
        return;
    }
    creds.remove(name);
    match save_credentials(&path, &creds) {
        Ok(()) => eprintln!(
            "restact: removed the token stored for context {}, which the grant replaces",
            sanitize_line(name)
        ),
        Err(e) => eprintln!(
            "restact: the token stored for context {} could not be removed ({e:#}); remove it, or the context is refused",
            sanitize_line(name)
        ),
    }
}

// ---- ls ----------------------------------------------------------------------------------------------------------------

fn ls(cli: &Cli, env: &Env) -> Result<(), CliError> {
    let cx = UserCtx::resolve(env)?;
    let bearer = cx.bearer(env, false)?;
    let client = cx.client(cli, bearer)?;
    let rt = crate::runtime()?;
    let held = local_grants(cx.store.files());
    let mut views = Vec::new();
    let mut token: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let mut path = "/act/tokens/grants".to_string();
        if let Some(t) = &token {
            path.push_str("?pageToken=");
            path.push_str(t);
        }
        let reply = rt.block_on(client.get(&path))?;
        let v: Value = serde_json::from_slice(&reply.body)
            .map_err(|_| CliError::transport("the grant list was not understood"))?;
        for g in v.get("grants").and_then(Value::as_array).into_iter().flatten() {
            let id = g.get("id").and_then(Value::as_str).unwrap_or("");
            let ctx = held.iter().find(|(_, r)| r.grant_id == id).map(|(n, _)| n.clone());
            if let Some(view) = GrantView::from_wire(g, ctx) {
                views.push(view);
            }
        }
        token = v.get("nextPageToken").and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_string);
        match &token {
            None => break,
            Some(t) if !t.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) => {
                return Err(CliError::transport("the host sent a page token restact cannot send back"))
            }
            Some(_) => {}
        }
    }
    if cli.json {
        let list: Vec<Value> = views.iter().map(GrantView::json).collect();
        out(&format!("{}\n", json_text(&json!({ "grants": list }), true)));
        return Ok(());
    }
    if views.is_empty() {
        return Ok(());
    }
    let mut rows = vec![["ID", "ACTOR", "ACCESS", "EXPIRES", "LAST USED", "CONTEXT", "LABEL"].map(str::to_string)];
    for v in &views {
        rows.push([
            sanitize_line(&v.id),
            sanitize_line(&v.actor),
            v.access().to_string(),
            utc(v.expires_at),
            v.last_used_at.map_or("-".to_string(), utc),
            v.context.as_deref().map_or("-".to_string(), sanitize_line),
            v.label.as_deref().map_or("-".to_string(), sanitize_line),
        ]);
    }
    let widths: Vec<usize> = (0..7).map(|i| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0)).collect();
    let mut s = String::new();
    for r in &rows {
        let line: Vec<String> = r
            .iter()
            .enumerate()
            .map(|(i, c)| if i == 6 { c.clone() } else { format!("{c:w$}", w = widths[i]) })
            .collect();
        s.push_str(&line.join("  "));
        s.push('\n');
    }
    out(&s);
    Ok(())
}

// ---- rm --------------------------------------------------------------------------------------------------------------

fn rm(cli: &Cli, env: &Env, a: &RmArgs) -> Result<(), CliError> {
    let cx = UserCtx::resolve(env)?;
    let (id, holder) = cx.find(&a.target)?;
    check_id(&id)?;
    if !a.yes {
        need_terminal(format!(
            "refusing to revoke grant {} without confirmation: pass --yes when stdin is not a terminal",
            sanitize_line(&id)
        ))?;
        ask(&format!("Revoke grant {}?", sanitize_line(&id)), "not confirmed; nothing was revoked")?;
    }
    let bearer = cx.bearer(env, false)?;
    let rt = crate::runtime()?;
    // The URL and id found before the prompt, never a record loaded again after it.
    let url = holder.as_ref().map_or(cx.url(), |(_, r)| r.url.as_str());
    let revoked = rt.block_on(revoke(url, &bearer, &id, cx.target.allow_plaintext)).map_err(|e| {
        let until = holder.as_ref().map(|(_, r)| format!(" (it expires {})", utc(r.expires_at))).unwrap_or_default();
        let kept = holder
            .as_ref()
            .map(|(c, _)| format!("; the local grant for context {} was kept so you can retry", sanitize_line(c)))
            .unwrap_or_default();
        let mut err = CliError::from(e);
        err.message = format!("could not revoke grant {}{until}: {}{kept}", sanitize_line(&id), err.message);
        err
    })?;
    let mut forgot = None;
    if let Some((ctx, _)) = &holder {
        forgot = forget_revoked(&cx, ctx, &id)?.then(|| ctx.clone());
    }
    let gone = revoked == Revoked::AlreadyGone;
    if cli.json {
        out(&format!("{}\n", json_text(&json!({ "revoked": id, "alreadyGone": gone, "context": forgot }), true)));
    } else {
        let mut s = if gone {
            format!("grant {} was already gone on the host", sanitize_line(&id))
        } else {
            format!("revoked grant {}", sanitize_line(&id))
        };
        if let Some(c) = &forgot {
            s.push_str(&format!("; removed context {}", sanitize_line(c)));
        }
        s.push('\n');
        out(&s);
    }
    Ok(())
}

/// Drops what is stored for the revoked grant `id`: the token, the record and then the context entry.
/// `false`, with nothing changed, when the context no longer holds that grant.
fn forget_revoked(cx: &UserCtx, ctx: &str, id: &str) -> Result<bool, CliError> {
    let (mut token_gone, mut record_gone) = (false, false);
    let forgot = (|| -> Result<bool, CliError> {
        let _config = lock_config(&cx.cfg_path)?;
        let lock = cx.store.lock(ctx, Duration::from_secs(LOCK_WAIT_SECS))?;
        if cx.store.files().load(ctx)?.is_none_or(|r| r.grant_id != id) {
            return Ok(false);
        }
        let mut cfg = load_config(&cx.cfg_path)?;
        let listed = cfg.contexts.remove(ctx).is_some();
        let current = cfg.current_context.as_deref() == Some(ctx);
        if current {
            cfg.current_context = None;
        }
        // A config that never names the context need not be writable.
        let staged = if listed || current { Some(stage_config(&cx.cfg_path, &cfg)?) } else { None };
        let cred_path = credentials_path(&cx.cfg_path);
        let mut creds = load_credentials(&cred_path)?;
        if creds.token(ctx).is_some() {
            creds.remove(ctx);
            save_credentials(&cred_path, &creds)?;
            token_gone = true;
        }
        cx.store.delete_locked(ctx, &lock)?;
        record_gone = true;
        if let Some(s) = staged {
            s.commit()?;
        }
        Ok(true)
    })();
    forgot.map_err(|e| {
        let (id, ctx, why) = (sanitize_line(id), sanitize_line(ctx), e.message);
        CliError::usage(if record_gone {
            format!("grant {id} was revoked and its secret deleted, but saving config.toml failed: {why}; if context {ctx} is still listed, remove it with restact context rm")
        } else {
            let token = if token_gone { "; its stored token was already removed" } else { "" };
            format!("grant {id} was revoked on the host, but the local copy for context {ctx} was kept: {why}{token}; run this command again")
        })
    })
}

// ---- set ---------------------------------------------------------------------------------------------------------------

fn set(cli: &Cli, env: &Env, a: &SetArgs) -> Result<(), CliError> {
    let cx = UserCtx::resolve(env)?;
    let (id, holder) = cx.find(&a.target)?;
    check_id(&id)?;
    if let Some(l) = &a.label {
        if l.chars().count() > LABEL_MAX_CHARS {
            return Err(CliError::usage(format!("--label is at most {LABEL_MAX_CHARS} characters")));
        }
    }
    let mut body = Map::new();
    if a.read_only {
        body.insert("read_only".into(), json!(true));
    } else if a.write {
        body.insert("read_only".into(), json!(false));
    }
    if let Some(t) = a.ttl {
        body.insert("ttl_seconds".into(), json!(t));
    }
    if let Some(l) = &a.label {
        body.insert("label".into(), json!(l));
    }
    let bearer = cx.bearer(env, false)?;
    let client = cx.client(cli, bearer)?;
    let rt = crate::runtime()?;
    let reply = rt.block_on(client.request(
        "PATCH",
        &format!("/act/tokens/grants/{id}"),
        Opts {
            headers: vec![("content-type", "application/json".to_string()), ("accept", "application/json".to_string())],
            body: Some(Value::Object(body).to_string().into_bytes()),
            ..Opts::default()
        },
    ));
    let reply = reply.map_err(|mut e| {
        if let Some(problem) = &e.problem {
            e.message.push_str(&bound_by_lines(problem));
        }
        e
    })?;
    let v: Value =
        serde_json::from_slice(&reply.body).map_err(|_| CliError::transport("the grant reply was not understood"))?;
    let ctx_name = holder.as_ref().map(|(c, _)| c.clone());
    let mut view = GrantView::from_wire(&v, ctx_name.clone())
        .ok_or_else(|| CliError::transport("the grant reply was not understood"))?;
    if let Some(ctx) = &ctx_name {
        // The secret rotates under this lock, so the copy is changed inside it.
        // The record file alone: a Keychain secret is neither read nor rewritten.
        let _lock = cx.store.lock(ctx, Duration::from_secs(LOCK_WAIT_SECS))?;
        let files = cx.store.files();
        if let Some(mut rec) = files.load(ctx)?.filter(|r| r.grant_id == id) {
            rec.read_only = view.read_only;
            rec.expires_at = view.expires_at;
            rec.label = view.label.clone();
            files.save(ctx, &rec)?;
        } else {
            view.context = None;
        }
    }
    if cli.json {
        out(&format!("{}\n", json_text(&json!({ "grant": view.json() }), true)));
    } else {
        out(&view.lines(&format!("updated grant {}", sanitize_line(&view.id))));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{parse_ttl, utc, GrantView};
    use serde_json::json;

    #[test]
    fn a_grant_label_is_the_one_set_on_the_grant_or_else_the_client_s() {
        let label = |actor, top: Option<&str>| {
            let mut v = json!({"id": "g1", "actor": actor, "expires_at": 1});
            if let Some(l) = top {
                v["label"] = json!(l);
            }
            GrantView::from_wire(&v, None).expect("a grant").label
        };
        let client = json!({"kind": "client", "id": "client:1", "label": "docs agent"});
        assert_eq!(label(client.clone(), None).as_deref(), Some("docs agent"));
        assert_eq!(label(client, Some("renamed")).as_deref(), Some("renamed"));
        assert_eq!(label(json!({"kind": "principal", "sub": "bob"}), None), None);
    }

    #[test]
    fn a_duration_is_seconds_or_a_number_with_a_unit() {
        assert_eq!(parse_ttl("90"), Ok(90));
        assert_eq!(parse_ttl("90s"), Ok(90));
        assert_eq!(parse_ttl("30m"), Ok(1800));
        assert_eq!(parse_ttl("2h"), Ok(7200));
        assert_eq!(parse_ttl("7d"), Ok(604_800));
        for bad in ["", "h", "0", "0h", "-1", "1.5h", "2 h", "2w", "18446744073709551615d", "+5"] {
            assert!(parse_ttl(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_unix_time_prints_as_utc() {
        assert_eq!(utc(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc(1_000_000_000), "2001-09-09 01:46:40 UTC");
        assert_eq!(utc(1_782_864_000), "2026-07-01 00:00:00 UTC");
        assert_eq!(utc(951_782_400 + 86_399), "2000-02-29 23:59:59 UTC");
    }
}
