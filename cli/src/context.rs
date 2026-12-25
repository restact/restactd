//! `restact context add|use|ls|rm|show`: the local config commands. None of them talks to a
//! server.

use crate::client::CliError;
use crate::grantcmd::{is_grant_context, local_record, GrantView};
use crate::Env;
use restact::config::{
    credentials_path, load_config, load_config_with_mode, load_credentials, lock_config, origin_of, parse_server_url,
    save_config, save_credentials, stage_config, ConfigFile, ContextEntry,
};
use restact::grant::{
    platform_store, GrantRecord, GrantStore as _, Lock, PlatformStore, SecretStore as _, LOCK_WAIT_SECS,
};
use restact::output::{json_text, sanitize, sanitize_line, utc};
use serde_json::{json, Value};
use std::io::{BufRead as _, Read as _};
use std::path::PathBuf;
use std::time::Duration;

/// What a context command prints: human text, or one JSON document under `--json`.
pub struct Printed {
    pub human: String,
    pub json: Value,
}

fn config_location(env: &Env) -> Result<PathBuf, CliError> {
    env.config_path()
        .ok_or_else(|| CliError::usage("cannot find a config location: set RESTACT_CONFIG, XDG_CONFIG_HOME or HOME"))
}

fn valid_name(name: &str) -> Result<(), CliError> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if ok {
        Ok(())
    } else {
        Err(CliError::usage(format!(
            "invalid context name {:?}: use 1 to 64 letters, digits, '-', '_' or '.'",
            sanitize(name)
        )))
    }
}

/// The most a token line may hold, in bytes, line ending excluded.
const MAX_TOKEN_LINE: u64 = 8192;

/// One line from stdin, without its line ending. A line longer than the limit is refused rather
/// than truncated.
pub(crate) fn read_token_line() -> Result<String, CliError> {
    let mut buf = Vec::new();
    std::io::stdin()
        .lock()
        .take(MAX_TOKEN_LINE + 2)
        .read_until(b'\n', &mut buf)
        .map_err(|e| CliError::usage(format!("cannot read the token from stdin: {e}")))?;
    let body = buf.strip_suffix(b"\n").map(|b| b.strip_suffix(b"\r").unwrap_or(b)).unwrap_or(&buf);
    if body.len() as u64 > MAX_TOKEN_LINE {
        return Err(CliError::usage("the token read from stdin is longer than 8192 bytes"));
    }
    // Never echo what was read: a failed parse names the problem, not the bytes.
    String::from_utf8(body.to_vec()).map_err(|_| CliError::usage("the token read from stdin is not text"))
}

/// A token is one non-empty run of visible ASCII (0x21 to 0x7e): anything else could not be a
/// header value. The token itself is never repeated in the error.
pub fn check_token(token: &str, what: &str) -> Result<(), CliError> {
    if token.is_empty() {
        return Err(CliError::usage(format!("{what} is empty")));
    }
    if !token.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err(CliError::usage(format!(
            "{what} must be visible ASCII characters with no spaces or control characters"
        )));
    }
    Ok(())
}

pub fn add(
    env: &Env,
    name: &str,
    url: &str,
    token_stdin: bool,
    use_it: bool,
    allow_plaintext: bool,
) -> Result<Printed, CliError> {
    valid_name(name)?;
    // Store the canonical spelling, never the text as typed.
    let url = parse_server_url(url)?.to_string();
    let url = url.as_str();
    let cfg_path = config_location(env)?;
    // Read before the lock, which is never held over a read of stdin.
    let token = if token_stdin {
        let token = read_token_line()?;
        check_token(&token, "the token read from stdin")?;
        Some(token)
    } else {
        None
    };
    let _lock = lock_config(&cfg_path)?;
    let mut cfg = load_config(&cfg_path)?;
    // A credential belongs to the origin it was stored for, so only an unchanged one keeps it.
    let keeps = cfg.contexts.get(name).is_some_and(|old| origin_of(&old.url) == origin_of(url));
    let cred_path = credentials_path(&cfg_path);
    let mut creds = if keeps && token.is_none() { None } else { Some(load_credentials(&cred_path)?) };
    cfg.contexts.insert(name.to_string(), ContextEntry { url: url.to_string(), allow_plaintext });
    if use_it {
        cfg.current_context = Some(name.to_string());
    }
    let store = platform_store(&cfg_path);
    // The wait for the grant's lock comes before the config is staged.
    let grant = if keeps { None } else { hold_grant(&store, name)? };
    let staged = stage_config(&cfg_path, &cfg)?;
    let mut dropped_token = false;
    if !keeps {
        // The token first, so one that cannot be removed keeps the grant record.
        if let Some(c) = creds.as_mut().filter(|c| c.token(name).is_some()) {
            c.remove(name);
            save_credentials(&cred_path, c)?;
            eprintln!("restact: removed the token stored for context {}", sanitize_line(name));
            dropped_token = true;
        }
        remove_grant(&store, name, grant)?;
    }
    let with_token = token.as_deref().zip(creds).map(|(t, mut c)| {
        c.set(name, t);
        c
    });
    // A kept origin takes its new token before the config is committed: it is for the same server
    // either way. A new origin gets one only once the config names it.
    if let (true, Some(c)) = (keeps, &with_token) {
        save_credentials(&cred_path, c)?;
    }
    staged.commit()?;
    if let (false, Some(c)) = (keeps, &with_token) {
        save_credentials(&cred_path, c).map_err(|e| {
            CliError::usage(format!(
                "context {} now has the new URL and no token: {e:#}; run this command again with --token-stdin",
                sanitize_line(name)
            ))
        })?;
    }
    if dropped_token && token.is_none() {
        eprintln!("restact: add a token for the new URL with --token-stdin");
    }
    Ok(Printed {
        human: String::new(),
        json: json!({ "context": { "name": name, "url": url, "current": cfg.current_context.as_deref() == Some(name) } }),
    })
}

pub fn use_context(env: &Env, name: &str) -> Result<Printed, CliError> {
    let cfg_path = config_location(env)?;
    let _lock = lock_config(&cfg_path)?;
    let mut cfg = load_config(&cfg_path)?;
    if !cfg.contexts.contains_key(name) {
        return Err(CliError::usage(format!("no context named {:?}; see `restact context ls`", sanitize(name))));
    }
    cfg.current_context = Some(name.to_string());
    save_config(&cfg_path, &cfg)?;
    Ok(Printed { human: String::new(), json: json!({ "currentContext": name }) })
}

pub fn ls(env: &Env) -> Result<Printed, CliError> {
    let cfg = match env.config_path() {
        Some(p) => load_config_with_mode(&p)?.0,
        None => ConfigFile::default(),
    };
    let cur = cfg.current_context.as_deref();
    let mut human = String::new();
    if !cfg.contexts.is_empty() {
        let width = cfg.contexts.keys().map(|k| k.chars().count()).max().unwrap_or(0).max(4);
        human.push_str(&format!("  {:width$}  URL\n", "NAME"));
        for (name, c) in &cfg.contexts {
            let mark = if cur == Some(name.as_str()) { '*' } else { ' ' };
            human.push_str(&sanitize(&format!("{mark} {name:width$}  {}\n", c.url)));
        }
    }
    let list: Vec<Value> = cfg
        .contexts
        .iter()
        .map(|(n, c)| json!({ "name": n, "url": c.url, "allowPlaintext": c.allow_plaintext, "current": cur == Some(n.as_str()) }))
        .collect();
    Ok(Printed { human, json: json!({ "currentContext": cur, "contexts": list }) })
}

pub fn rm(env: &Env, name: &str) -> Result<Printed, CliError> {
    let cfg_path = config_location(env)?;
    let _lock = lock_config(&cfg_path)?;
    let mut cfg = load_config(&cfg_path)?;
    if cfg.contexts.remove(name).is_none() {
        return Err(CliError::usage(format!("no context named {:?}; see `restact context ls`", sanitize(name))));
    }
    if cfg.current_context.as_deref() == Some(name) {
        cfg.current_context = None;
    }
    // Everything that can fail without changing anything comes first. Then the token, then the grant's record
    // and Keychain item. The host's grant is untouched.
    let store = platform_store(&cfg_path);
    let cred_path = credentials_path(&cfg_path);
    let creds = if cred_path.exists() {
        let mut c = load_credentials(&cred_path)?;
        c.token(name).is_some().then(|| {
            c.remove(name);
            c
        })
    } else {
        None
    };
    let grant = hold_grant(&store, name)?;
    let staged = stage_config(&cfg_path, &cfg)?;
    if let Some(c) = &creds {
        save_credentials(&cred_path, c)?;
    }
    remove_grant(&store, name, grant).map_err(|mut e| {
        if creds.is_some() {
            e.message.push_str(&format!("; the token stored for context {} was already removed", sanitize_line(name)));
        }
        e
    })?;
    staged.commit()?;
    Ok(Printed { human: String::new(), json: json!({ "removed": name }) })
}

/// The lock of the grant `name` holds, if any, and the record read under it.
fn hold_grant(store: &PlatformStore, name: &str) -> Result<Option<(Lock, Option<GrantRecord>)>, CliError> {
    if !is_grant_context(store.files(), name)? {
        return Ok(None);
    }
    let lock = store.lock(name, Duration::from_secs(LOCK_WAIT_SECS))?;
    let record = store.files().load(name).ok().flatten();
    Ok(Some((lock, record)))
}

/// Removes a held grant record and its secret.
fn remove_grant(store: &PlatformStore, name: &str, grant: Option<(Lock, Option<GrantRecord>)>) -> Result<(), CliError> {
    if let Some((lock, record)) = grant {
        store.delete_locked(name, &lock)?;
        // Said now, not at the end: the record is gone, so a later write that fails must not hide it.
        say_grant_stays_live(record.as_ref());
    }
    Ok(())
}

/// A removed grant context leaves its grant live on the host; say how to end it.
fn say_grant_stays_live(held: Option<&GrantRecord>) {
    match held {
        Some(r) => eprintln!(
            "restact: the grant {id} stays live on the host until {until}; `restact grant rm -- {id}` revokes it",
            id = sanitize_line(&r.grant_id),
            until = utc(r.expires_at)
        ),
        None => eprintln!(
            "restact: the grant this context held stays live on the host until it ends; find it with `restact grant ls` and revoke it with `restact grant rm -- GRANT_ID`"
        ),
    }
}

pub fn show(env: &Env, name: Option<&str>) -> Result<Printed, CliError> {
    let cfg_path = config_location(env)?;
    let cfg = load_config(&cfg_path)?;
    let name = name
        .or(env.context_flag.as_deref().filter(|s| !s.is_empty()))
        .or(env.env_context.as_deref().filter(|s| !s.is_empty()))
        .or(cfg.current_context.as_deref())
        .ok_or_else(|| CliError::usage("no current context; name one: `restact context show NAME`"))?
        .to_string();
    let entry = cfg
        .contexts
        .get(&name)
        .ok_or_else(|| CliError::usage(format!("no context named {:?}; see `restact context ls`", sanitize(&name))))?;
    let grant = local_record(&cfg_path, &name)?;
    let (token_human, token_json) = if grant.is_some() {
        ("grant, exchanged for short-lived tokens", "grant")
    } else if env.token.as_deref().is_some_and(|t| !t.is_empty()) {
        ("from RESTACT_TOKEN", "env")
    } else if load_credentials(&credentials_path(&cfg_path))?.token(&name).is_some() {
        ("stored", "stored")
    } else {
        ("none", "none")
    };
    let mut human = format!("name:  {name}\nurl:   {}\n", entry.url);
    if entry.allow_plaintext {
        human.push_str("allow-plaintext: true\n");
    }
    human.push_str(&format!("token: {token_human}\n"));
    let mut doc = json!({ "name": name, "url": entry.url, "allowPlaintext": entry.allow_plaintext,
                      "token": token_json, "current": cfg.current_context.as_deref() == Some(name.as_str()) });
    if let Some(r) = &grant {
        let view = GrantView::from_record(&name, r);
        human.push_str(&view.show_lines(r));
        doc["grant"] = view.show_json(r);
    }
    Ok(Printed { human: sanitize(&human), json: doc })
}

/// Print a context command's result.
pub fn emit(p: &Printed, json: bool) {
    if json {
        crate::out(&format!("{}\n", json_text(&p.json, true)));
    } else {
        crate::out(&p.human);
    }
}
