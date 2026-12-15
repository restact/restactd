//! `restact`, the REST:ACT command line: context commands, `discover`, the deploy, call, ls, get, put and rm commands,
//! history, rollback, events tail and admin, and the grant commands;
//! the grammar is in docs/cli.md.
//!
//! clap never prints or exits by itself here: help, version and usage errors are rendered
//! explicitly so stdout and stderr stay predictable.

mod client;
mod commands;
mod context;
mod grantcmd;
#[cfg(feature = "mcp")]
mod mcp;
mod ops;

use clap::{Parser, Subcommand};
use client::{CliError, Client};
use restact::config::{
    check_config_file, check_plaintext, config_path, credentials_path, load_config_with_mode,
    load_credentials, parse_server_url, resolve_target, resolve_token, ConfigFile, Credentials,
    FileMeta, Target, TargetInputs, TokenSource,
};
use restact::exit;
use restact::grant::{platform_store, refuse_env_token, GrantSession, GrantStore as _};
use restact::output::{json_text, sanitize, sanitize_line};
use std::io::Write as _;
use std::process::ExitCode;
use std::time::Duration;

const VERSION_LINE: &str = env!("RESTACTD_BUILD_INFO");

/// restact talks to a REST:ACT server.
#[derive(Parser)]
#[command(
    name = "restact",
    bin_name = "restact",
    version = VERSION_LINE,
    about = "restact talks to a REST:ACT server.",
    arg_required_else_help = true,
    disable_version_flag = true,
    help_template = "{about}\n\n{usage-heading} {usage}\n\n{all-args}\n\nThe target is --url, else --context, else RESTACT_URL, else RESTACT_CONTEXT,\nelse the current context, else http://127.0.0.1:8080. Tokens come from\nRESTACT_TOKEN or the credentials file, never from argv."
)]
struct Cli {
    /// Print the version and build information
    #[arg(short = 'V', long, action = clap::ArgAction::Version)]
    version: (),
    /// Server URL for this command only (no stored token is sent)
    #[arg(long, global = true, value_name = "URL")]
    url: Option<String>,
    /// Use this named context
    #[arg(long, global = true, value_name = "NAME")]
    context: Option<String>,
    /// One JSON document on stdout per command; failures are {"error": {...}}
    #[arg(
        long,
        global = true,
        value_name = "BOOL",
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        default_value_t = false
    )]
    json: bool,
    /// Log each request line and response status on stderr (never a token)
    #[arg(short = 'v', long, global = true)]
    verbose: bool,
    /// Whole-request timeout in seconds (the idle timeout for events tail)
    #[arg(long, global = true, value_name = "SECS", default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..))]
    timeout: u64,
    /// Largest body in bytes; caps request and response bodies, and the total of a listing
    #[arg(long, global = true, value_name = "N", default_value_t = 64 * 1024 * 1024)]
    max_bytes: u64,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Manage named server contexts
    Context {
        #[command(subcommand)]
        action: ContextCmd,
    },
    /// Show what the server advertises: version, features, languages, verbs
    Discover {
        /// Print the discovery document itself
        #[arg(long)]
        raw: bool,
    },
    /// Deploy a verb from a .wasm, .js or .py file
    Deploy(commands::DeployArgs),
    /// Call a verb; a function is a GET, an action a POST, from discovery
    Call(commands::CallArgs),
    /// List verbs or stored objects
    Ls {
        #[command(subcommand)]
        what: commands::LsCmd,
    },
    /// Read an object, or a verb property such as docs:summarize/policy
    Get(commands::GetArgs),
    /// Store a file as an object
    Put(commands::PutArgs),
    /// Remove an object, or a verb (ROUTE:VERB)
    Rm(commands::RmArgs),
    /// List a verb's superseded versions
    History(ops::HistoryArgs),
    /// Restore a verb's earlier code
    Rollback(ops::RollbackArgs),
    /// Follow object events
    Events {
        #[command(subcommand)]
        what: ops::EventsCmd,
    },
    /// Operator commands: reset, checkpoint, reown
    Admin {
        #[command(subcommand)]
        what: ops::AdminCmd,
    },
    /// Serve the MCP bridge over stdio (RESTACT_MCP_LISTEN: Streamable HTTP)
    Mcp,
    /// Let an agent act for you under a grant of its own
    Grant {
        #[command(subcommand)]
        action: grantcmd::GrantCmd,
    },
}

#[derive(Subcommand)]
enum ContextCmd {
    /// Add or update a context
    Add {
        /// Context name
        name: String,
        /// Server URL (http:// or https://)
        #[arg(long, value_name = "URL")]
        url: String,
        /// Read the context's token from one line of stdin
        #[arg(long)]
        token_stdin: bool,
        /// Make this the current context
        #[arg(long = "use")]
        use_it: bool,
        /// Allow sending the token over plain http:// to a non-loopback host
        #[arg(long)]
        allow_plaintext: bool,
    },
    /// Make a context current
    Use { name: String },
    /// List contexts
    Ls,
    /// Remove a context and its stored token
    Rm { name: String },
    /// Show a context (the current one by default)
    Show { name: Option<String> },
}

/// The process environment and global flags the commands consult.
pub struct Env {
    restact_config: Option<String>,
    xdg_config_home: Option<String>,
    home: Option<String>,
    pub token: Option<String>,
    pub mcp_bearer: Option<String>,
    env_url: Option<String>,
    pub env_context: Option<String>,
    url_flag: Option<String>,
    pub context_flag: Option<String>,
}

impl Env {
    fn read(cli: &Cli) -> Env {
        let var = |k: &str| std::env::var(k).ok();
        Env {
            restact_config: var("RESTACT_CONFIG"),
            xdg_config_home: var("XDG_CONFIG_HOME"),
            home: var("HOME"),
            token: var("RESTACT_TOKEN"),
            mcp_bearer: var("RESTACT_MCP_BEARER"),
            env_url: var("RESTACT_URL"),
            env_context: var("RESTACT_CONTEXT"),
            url_flag: cli.url.clone(),
            context_flag: cli.context.clone(),
        }
    }

    pub fn config_path(&self) -> Option<std::path::PathBuf> {
        config_path(
            self.restact_config.as_deref(),
            self.xdg_config_home.as_deref(),
            self.home.as_deref(),
        )
    }

    fn inputs(&self) -> TargetInputs<'_> {
        TargetInputs {
            url_flag: self.url_flag.as_deref(),
            context_flag: self.context_flag.as_deref(),
            env_url: self.env_url.as_deref(),
            env_context: self.env_context.as_deref(),
        }
    }
}

/// Write to stdout, ignoring a closed pipe.
pub fn out(s: &str) {
    let mut o = std::io::stdout().lock();
    let _ = o.write_all(s.as_bytes());
    let _ = o.flush();
}

/// Whether the first positional argument (the subcommand) is `mcp`, for a command line clap
/// refused to parse. The global flags that take a value are skipped over.
fn is_mcp_invocation() -> bool {
    let mut args = std::env::args_os().skip(1);
    while let Some(a) = args.next() {
        let a = a.to_string_lossy().into_owned();
        match a.as_str() {
            "--url" | "--context" | "--timeout" | "--max-bytes" => {
                args.next();
            }
            _ if a.starts_with('-') => {}
            _ => return a == "mcp",
        }
    }
    false
}

/// The message a `--json` usage error carries: clap's whole text minus the `error: ` prefix and the
/// trailing usage block and help hint (always the LAST `\n\nUsage:`, so a user-supplied value that
/// contains that text is kept). A missing subcommand, which clap answers with the command's help,
/// is rewritten to say what is missing.
fn usage_message(e: &clap::Error, msg: &str) -> String {
    use clap::error::ErrorKind;
    if e.kind() == ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand {
        let path: Vec<&str> = msg
            .lines()
            .find_map(|l| l.strip_prefix("Usage: "))
            .map(|u| u.split_whitespace().take_while(|t| !t.starts_with(['[', '<'])).collect())
            .unwrap_or_default();
        let mut names = Vec::new();
        let mut in_cmds = false;
        for l in msg.lines() {
            if l == "Commands:" {
                in_cmds = true;
            } else if in_cmds {
                match l.strip_prefix("  ").and_then(|r| r.split_whitespace().next()) {
                    Some(n) if n != "help" && !l.starts_with("   ") => names.push(n),
                    _ if l.trim().is_empty() => break,
                    _ => {}
                }
            }
        }
        if !path.is_empty() && !names.is_empty() {
            return format!("`{}` requires a subcommand: {}", path.join(" "), names.join(", "));
        }
    }
    let body = msg.strip_prefix("error: ").unwrap_or(msg);
    if e.kind() == ErrorKind::MissingSubcommand {
        // The same wording when extra flags keep clap from answering with the command's help.
        let path = body.strip_prefix('\'').and_then(|r| r.split_once('\'')).map(|(p, _)| p);
        let names: Vec<&str> = body
            .lines()
            .find_map(|l| l.trim().strip_prefix("[subcommands: ")?.strip_suffix(']'))
            .map(|l| l.split(", ").filter(|n| *n != "help").collect())
            .unwrap_or_default();
        if let (Some(path), false) = (path, names.is_empty()) {
            return format!("`{path}` requires a subcommand: {}", names.join(", "));
        }
    }
    // Strip only clap's own trailer: the help hint is one line, and the usage block is the text
    // clap itself holds for this error, so a value containing either phrase is left whole.
    let body = match body.rfind("\n\nFor more information") {
        Some(i) if !body[i + 2..].trim_end().contains('\n') => &body[..i],
        _ => body,
    };
    let body = match e.get(clap::error::ContextKind::Usage) {
        Some(clap::error::ContextValue::StyledStr(u)) => {
            let usage = u.to_string();
            body.strip_suffix(usage.trim_end()).map_or(body, |b| b.trim_end_matches('\n'))
        }
        _ => body,
    };
    let body = body.trim();
    if body.is_empty() { "usage error".to_string() } else { body.to_string() }
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse_from(std::env::args_os()) {
        Ok(c) => c,
        Err(e) => {
            if e.use_stderr() {
                if std::env::args_os().any(|a| a == "--json" || a == "--json=true")
                    && !is_mcp_invocation()
                {
                    // Usage errors keep the --json contract: one error document on stdout.
                    let msg = e.render().to_string();
                    let err = CliError::usage(usage_message(&e, &msg));
                    out(&format!("{}\n", json_text(&err.envelope(), true)));
                } else {
                    eprint!("{}", e.render());
                }
            } else {
                out(&e.render().to_string());
            }
            return ExitCode::from(u8::try_from(e.exit_code()).unwrap_or(exit::USAGE));
        }
    };
    // stdout of `restact mcp` is the MCP wire: its startup errors never print the envelope there.
    let json = cli.json && !matches!(cli.command, Cmd::Mcp);
    let is_mcp = matches!(cli.command, Cmd::Mcp);
    match run(cli) {
        Ok(()) => ExitCode::from(exit::OK),
        Err(e) => {
            if e.exit == exit::INTERRUPTED {
                // Ctrl-C is the user's own doing: no message, and no envelope in the output.
            } else if json {
                if !e.reported {
                    out(&format!("{}\n", json_text(&e.envelope(), true)));
                }
            } else {
                let who = if is_mcp { "restact mcp" } else { "restact" };
                eprintln!("{who}: {}", sanitize(&e.message));
            }
            ExitCode::from(e.exit)
        }
    }
}

fn run(cli: Cli) -> Result<(), CliError> {
    let env = Env::read(&cli);
    match &cli.command {
        Cmd::Context { action } => {
            let printed = match action {
                ContextCmd::Add {
                    name,
                    url,
                    token_stdin,
                    use_it,
                    allow_plaintext,
                } => context::add(&env, name, url, *token_stdin, *use_it, *allow_plaintext)?,
                ContextCmd::Use { name } => context::use_context(&env, name)?,
                ContextCmd::Ls => context::ls(&env)?,
                ContextCmd::Rm { name } => context::rm(&env, name)?,
                ContextCmd::Show { name } => context::show(&env, name.as_deref())?,
            };
            context::emit(&printed, cli.json);
            Ok(())
        }
        Cmd::Discover { raw } => {
            let client = connect(&cli, &env)?;
            let rt = runtime()?;
            let reply = rt.block_on(client.get("/.well-known/restact"))?;
            discover(&cli, *raw, client.base(), &reply.body)
        }
        Cmd::Mcp => run_mcp(&cli, &env),
        Cmd::Grant { action } => grantcmd::run(&cli, &env, action),
        cmd => {
            let client = connect(&cli, &env)?;
            let cx = commands::Ctx {
                client: &client,
                json: cli.json,
                max_bytes: cli.max_bytes,
                timeout_secs: cli.timeout,
            };
            let rt = runtime()?;
            match cmd {
                Cmd::Deploy(a) => rt.block_on(commands::deploy(&cx, a)),
                Cmd::Call(a) => rt.block_on(commands::call(&cx, a)),
                Cmd::Ls { what } => rt.block_on(commands::ls(&cx, what)),
                Cmd::Get(a) => rt.block_on(commands::get(&cx, a)),
                Cmd::Put(a) => rt.block_on(commands::put(&cx, a)),
                Cmd::Rm(a) => rt.block_on(commands::rm(&cx, a)),
                Cmd::History(a) => rt.block_on(ops::history(&cx, a)),
                Cmd::Rollback(a) => rt.block_on(ops::rollback(&cx, a)),
                Cmd::Events { what } => match what {
                    ops::EventsCmd::Tail(a) => rt.block_on(ops::events_tail(&cx, a)),
                },
                Cmd::Admin { what } => rt.block_on(ops::admin(&cx, what)),
                Cmd::Context { .. } | Cmd::Discover { .. } | Cmd::Mcp | Cmd::Grant { .. } => {
                    unreachable!("context, discover, mcp and grant are handled in the outer match")
                }
            }
        }
    }
}

/// `restact mcp` on a build without the bridge.
#[cfg(not(feature = "mcp"))]
fn run_mcp(_cli: &Cli, _env: &Env) -> Result<(), CliError> {
    Err(CliError::usage(
        "this restact was built without the `mcp` feature; rebuild with `--features mcp` (a default build has it)",
    ))
}

/// Start the bridge. Its own `RESTACT_MCP_*` variables win, unchanged; otherwise the host and
/// bearer come from the selected context, by the same target precedence as every command.
#[cfg(feature = "mcp")]
fn run_mcp(cli: &Cli, env: &Env) -> Result<(), CliError> {
    let default = mcp::resolve_default(env, cli.verbose)?;
    mcp::run(default)
}

fn runtime() -> Result<tokio::runtime::Runtime, CliError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| CliError::usage(format!("cannot start the runtime: {e}")))
}

/// Resolve the target and token, run the local refusals, and build the HTTP client. Nothing is
/// sent before every refusal has had its say.
fn connect(cli: &Cli, env: &Env) -> Result<Client, CliError> {
    let cfg_path = env.config_path();
    let (cfg, cfg_meta) = match &cfg_path {
        Some(p) => load_config_with_mode(p)?,
        None => (
            ConfigFile::default(),
            FileMeta {
                mode: 0o600,
                owner_is_self: true,
            },
        ),
    };
    let target = resolve_target(&env.inputs(), &cfg)?;
    let url = parse_server_url(&target.url)?;
    let target = Target {
        url: url.to_string(),
        ..target
    };
    let env_token = env.token.as_deref().filter(|t| !t.is_empty());
    // A context with a grant file acts with its grant only: neither RESTACT_TOKEN nor a stored
    // token may stand in for it, or the grant would limit nothing.
    let store = cfg_path.as_deref().map(platform_store);
    let grant_context = match (&store, &target.context) {
        (Some(s), Some(c)) if grantcmd::is_grant_context(s.files(), c)? => Some(c.clone()),
        _ => None,
    };
    if let Some(c) = &grant_context {
        refuse_env_token(c, env_token)?;
    }
    if let Some(t) = env_token {
        context::check_token(t, "RESTACT_TOKEN")?;
    }
    // The credentials file is read, and its permissions enforced, only when a stored token could be used.
    let creds = match (&cfg_path, &target.context, env_token) {
        (Some(p), Some(_), None) => load_credentials(&credentials_path(p))?,
        _ => Credentials::default(),
    };
    if let Some(c) = &grant_context {
        if creds.token(c).is_some() {
            return Err(CliError::usage(format!(
                "context {} has a grant and a stored token, and the token would let an agent bypass the grant; remove the token from the credentials file, or run `restact context rm {}`",
                sanitize_line(c),
                sanitize_line(c)
            )));
        }
    }
    let token = if grant_context.is_some() {
        None
    } else {
        resolve_token(&target, env_token, &creds)
    };
    if target.is_default && env_token.is_some() {
        eprintln!("restact: {}", restact::config::held_back_hint("RESTACT_TOKEN"));
    }
    // Any token sent to a URL that came from the config needs a trusted config file.
    let uses_token = token.is_some() || grant_context.is_some();
    if let (true, Some(_), Some(p)) = (uses_token, &target.context, &cfg_path) {
        check_config_file(p, cfg_meta)?;
    }
    if let Some((t, _)) = &token {
        context::check_token(t, "the stored token")?;
    }
    check_plaintext(
        &target.url,
        uses_token,
        target.allow_plaintext,
        target.context.is_some(),
    )?;
    if cli.verbose {
        let how = match &token {
            None if grant_context.is_some() => "grant context, exchanged token",
            Some((_, TokenSource::Env)) => "token from RESTACT_TOKEN",
            Some((_, TokenSource::Stored)) => "stored token",
            None if target.is_default && env_token.is_some() => {
                "no token; RESTACT_TOKEN not sent to the default"
            }
            None => "no token",
        };
        eprintln!("* target {} ({how})", sanitize(&target.url));
    }
    let client = Client::new(
        &target.url,
        token.map(|(t, _)| t),
        Duration::from_secs(cli.timeout),
        cli.max_bytes,
        cli.verbose,
    )?;
    match (grant_context, store) {
        (Some(c), Some(s)) => {
            Ok(client.with_grant(GrantSession::new(s, &c, &target.url, target.allow_plaintext)))
        }
        _ => Ok(client),
    }
}

fn discover(cli: &Cli, raw: bool, base: &str, body: &[u8]) -> Result<(), CliError> {
    let value = commands::discovery_value(base, body)?;
    if cli.json || raw {
        out(&format!("{}\n", json_text(&value, true)));
        return Ok(());
    }
    let doc = commands::discovery_doc(base, value)?;
    let s = &doc.service;
    let line = |v: &str| sanitize_line(v);
    let mut h = format!("url:       {}\n", line(base));
    h.push_str(&format!(
        "version:   {}\n",
        line(s.version.as_deref().unwrap_or("-"))
    ));
    h.push_str(&format!(
        "binding:   {}\n",
        line(s.object_binding.as_deref().unwrap_or("-"))
    ));
    h.push_str(&format!(
        "features:  {}\n",
        line(&join_or_dash(&s.features))
    ));
    h.push_str(&format!(
        "languages: {}\n",
        line(&join_or_dash(&s.accepted_source_languages))
    ));
    h.push_str(&format!("verbs:     {}\n", doc.verbs.len()));
    const SHOWN: usize = 50;
    for v in doc.verbs.iter().take(SHOWN) {
        let kind = match v.verb.kind {
            restact::discovery::VerbKind::Function => "function",
            restact::discovery::VerbKind::Action => "action",
        };
        let desc = v
            .verb
            .description
            .as_deref()
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("");
        let desc: String = line(&desc.chars().take(80).collect::<String>());
        h.push_str(&format!("  {}  {kind}  {desc}\n", line(&v.route)));
    }
    if doc.verbs.len() > SHOWN {
        h.push_str(&format!(
            "  ... and {} more (see --raw)\n",
            doc.verbs.len() - SHOWN
        ));
    }
    out(&h);
    Ok(())
}

fn join_or_dash(v: &[String]) -> String {
    if v.is_empty() {
        "-".to_string()
    } else {
        v.join(", ")
    }
}
