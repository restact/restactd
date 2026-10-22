//! `restact context add|use|ls|rm|show`: the local config commands. None of them talks to a
//! server.

use crate::client::CliError;
use crate::Env;
use restact::config::{
    credentials_path, load_config, load_credentials, parse_server_url, save_config,
    save_credentials, ConfigFile, ContextEntry, Credentials,
};
use restact::output::{json_text, sanitize};
use serde_json::{json, Value};
use std::io::Read as _;
use std::path::PathBuf;

/// What a context command prints: human text, or one JSON document under `--json`.
pub struct Printed {
    pub human: String,
    pub json: Value,
}

fn config_location(env: &Env) -> Result<PathBuf, CliError> {
    env.config_path().ok_or_else(|| {
        CliError::usage(
            "cannot find a config location: set RESTACT_CONFIG, XDG_CONFIG_HOME or HOME",
        )
    })
}

fn valid_name(name: &str) -> Result<(), CliError> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if ok {
        Ok(())
    } else {
        Err(CliError::usage(format!(
            "invalid context name {:?}: use 1 to 64 letters, digits, '-', '_' or '.'",
            sanitize(name)
        )))
    }
}

/// One line from stdin, without its line ending.
fn read_token_line() -> Result<String, CliError> {
    let mut buf = Vec::new();
    std::io::stdin()
        .take(8192)
        .read_until_newline(&mut buf)
        .map_err(|e| CliError::usage(format!("cannot read the token from stdin: {e}")))?;
    let line = String::from_utf8_lossy(&buf);
    Ok(line.trim_end_matches(['\n', '\r']).to_string())
}

trait ReadUntilNewline {
    fn read_until_newline(self, buf: &mut Vec<u8>) -> std::io::Result<()>;
}

impl<R: std::io::Read> ReadUntilNewline for std::io::Take<R> {
    fn read_until_newline(self, buf: &mut Vec<u8>) -> std::io::Result<()> {
        use std::io::BufRead as _;
        std::io::BufReader::new(self)
            .read_until(b'\n', buf)
            .map(|_| ())
    }
}

/// A token is one line of visible characters; anything else could never be a valid header value.
pub fn check_token(token: &str, what: &str) -> Result<(), CliError> {
    if token.is_empty() {
        return Err(CliError::usage(format!("{what} is empty")));
    }
    if token.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(CliError::usage(format!(
            "{what} contains whitespace or control characters"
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
    parse_server_url(url)?;
    let cfg_path = config_location(env)?;
    let mut cfg = load_config(&cfg_path)?;
    let mut creds = None;
    if token_stdin {
        let token = read_token_line()?;
        check_token(&token, "the token read from stdin")?;
        let mut c = load_credentials(&credentials_path(&cfg_path))?;
        c.set(name, &token);
        creds = Some(c);
    }
    cfg.contexts.insert(
        name.to_string(),
        ContextEntry {
            url: url.to_string(),
            allow_plaintext,
        },
    );
    if use_it {
        cfg.current_context = Some(name.to_string());
    }
    if let Some(c) = &creds {
        save_credentials(&credentials_path(&cfg_path), c)?;
    }
    save_config(&cfg_path, &cfg)?;
    Ok(Printed {
        human: String::new(),
        json: json!({ "context": { "name": name, "url": url, "current": cfg.current_context.as_deref() == Some(name) } }),
    })
}

pub fn use_context(env: &Env, name: &str) -> Result<Printed, CliError> {
    let cfg_path = config_location(env)?;
    let mut cfg = load_config(&cfg_path)?;
    if !cfg.contexts.contains_key(name) {
        return Err(CliError::usage(format!(
            "no context named {:?}; see `restact context ls`",
            sanitize(name)
        )));
    }
    cfg.current_context = Some(name.to_string());
    save_config(&cfg_path, &cfg)?;
    Ok(Printed {
        human: String::new(),
        json: json!({ "currentContext": name }),
    })
}

pub fn ls(env: &Env) -> Result<Printed, CliError> {
    let cfg = match env.config_path() {
        Some(p) => load_config(&p)?,
        None => ConfigFile::default(),
    };
    let cur = cfg.current_context.as_deref();
    let mut human = String::new();
    if !cfg.contexts.is_empty() {
        let width = cfg
            .contexts
            .keys()
            .map(|k| k.chars().count())
            .max()
            .unwrap_or(0)
            .max(4);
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
    Ok(Printed {
        human,
        json: json!({ "currentContext": cur, "contexts": list }),
    })
}

pub fn rm(env: &Env, name: &str) -> Result<Printed, CliError> {
    let cfg_path = config_location(env)?;
    let mut cfg = load_config(&cfg_path)?;
    if cfg.contexts.remove(name).is_none() {
        return Err(CliError::usage(format!(
            "no context named {:?}; see `restact context ls`",
            sanitize(name)
        )));
    }
    if cfg.current_context.as_deref() == Some(name) {
        cfg.current_context = None;
    }
    let cred_path = credentials_path(&cfg_path);
    let creds = if cred_path.exists() {
        let mut c: Credentials = load_credentials(&cred_path)?;
        c.remove(name);
        Some(c)
    } else {
        None
    };
    if let Some(c) = &creds {
        save_credentials(&cred_path, c)?;
    }
    save_config(&cfg_path, &cfg)?;
    Ok(Printed {
        human: String::new(),
        json: json!({ "removed": name }),
    })
}

pub fn show(env: &Env, name: Option<&str>) -> Result<Printed, CliError> {
    let cfg_path = config_location(env)?;
    let cfg = load_config(&cfg_path)?;
    let name = name
        .or(env.context_flag.as_deref().filter(|s| !s.is_empty()))
        .or(env.env_context.as_deref().filter(|s| !s.is_empty()))
        .or(cfg.current_context.as_deref())
        .ok_or_else(|| {
            CliError::usage("no current context; name one: `restact context show NAME`")
        })?
        .to_string();
    let entry = cfg.contexts.get(&name).ok_or_else(|| {
        CliError::usage(format!(
            "no context named {:?}; see `restact context ls`",
            sanitize(&name)
        ))
    })?;
    let (token_human, token_json) = if env.token.as_deref().is_some_and(|t| !t.is_empty()) {
        ("from RESTACT_TOKEN", "env")
    } else if load_credentials(&credentials_path(&cfg_path))?
        .token(&name)
        .is_some()
    {
        ("stored", "stored")
    } else {
        ("none", "none")
    };
    let mut human = format!("name:  {name}\nurl:   {}\n", entry.url);
    if entry.allow_plaintext {
        human.push_str("allow-plaintext: true\n");
    }
    human.push_str(&format!("token: {token_human}\n"));
    Ok(Printed {
        human: sanitize(&human),
        json: json!({ "name": name, "url": entry.url, "allowPlaintext": entry.allow_plaintext,
                      "token": token_json, "current": cfg.current_context.as_deref() == Some(name.as_str()) }),
    })
}

/// Print a context command's result.
pub fn emit(p: &Printed, json: bool) {
    if json {
        crate::out(&format!("{}\n", json_text(&p.json, true)));
    } else {
        crate::out(&p.human);
    }
}
