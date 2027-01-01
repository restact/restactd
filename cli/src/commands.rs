//! The deploy, call, ls, get, put and rm commands: argument checks, requests and output.
//!
//! Every command validates its own arguments before it sends anything, builds URLs only through
//! `restact::cmdargs` (which goes through the one route builder), and prints what the server sent
//! through the same sanitizers the skeleton uses.

use crate::client::{CliError, Client, Opts, Reply};
use crate::out;
use clap::{Args, Subcommand, ValueEnum};
use restact::cmdargs::{
    base64_encode, call_method, data_url_path, default_content_type, language_for_path, read_capped, rm_url_path,
    route_url_path, with_query, write_scope_echo_confirms, write_scope_value,
};
use restact::discovery::{DiscoveryDoc, VerbKind};
use restact::exit;
use restact::host::RouteProbe;
use restact::http_verb::is_script_default_produces;
use restact::output::{json_text, sanitize, sanitize_line, sanitize_text};
use restact::route::{drop_empty_segments, resolve_route_kind, CatalogEntry, RouteKind};
use serde_json::{json, Value};
use std::io::{BufRead as _, IsTerminal as _, Read as _, Write as _};

/// The most pages `ls objects` follows before it gives up on a server that never stops.
const MAX_PAGES: usize = 1000;
/// The most entries `ls objects` collects.
const MAX_ENTRIES: usize = 1_000_000;

#[derive(Clone, Copy, ValueEnum)]
pub enum KindArg {
    Function,
    Action,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum ExecArg {
    Public,
    Owner,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum DenyArg {
    Object,
    Compose,
    Event,
    Llm,
    Webhook,
}

/// The capabilities a deploy grants only when asked.
#[derive(Clone, Copy, ValueEnum)]
pub enum AllowArg {
    Object,
    Compose,
    Event,
    Llm,
    Webhook,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum RunsAsArg {
    Owner,
    Caller,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum RedirectsArg {
    None,
    SameOrigin,
    ListedOrigins,
}

#[derive(Args)]
pub struct DeployArgs {
    /// The verb source: a .wasm component, a .js script or a .py script
    pub file: String,
    /// The verb's route, ROUTE:NAME (for example docs:summarize or items/{id}:get)
    #[arg(long, value_name = "ROUTE:NAME")]
    pub verb: String,
    /// function (safe, cacheable) or action; required, except with --update
    #[arg(long, value_enum)]
    pub kind: Option<KindArg>,
    /// Verbs this one composes (repeat, or comma-separated)
    #[arg(long, value_name = "ROUTE:VERB", value_delimiter = ',')]
    pub calls: Vec<String>,
    /// Feature tokens the verb needs (repeat, or comma-separated); an empty value clears the list
    #[arg(long, value_name = "TOKEN,...", value_delimiter = ',')]
    pub requires: Option<Vec<String>>,
    /// The media type of the verb's output
    #[arg(long, value_name = "TYPE")]
    pub produces: Option<String>,
    /// A description for people and models
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,
    /// JSON Schema (draft 2020-12) file for the verb's JSON input (needs verb-schemas on the server)
    #[arg(long, value_name = "FILE")]
    pub input_schema: Option<String>,
    /// JSON Schema (draft 2020-12) file for the verb's JSON output (needs verb-schemas on the server)
    #[arg(long, value_name = "FILE")]
    pub output_schema: Option<String>,
    /// Who may invoke it: public, or owner (the default)
    #[arg(long, value_enum)]
    pub exec: Option<ExecArg>,
    /// Grant a capability the verb declares; event, llm and webhook are granted only when named (repeatable)
    #[arg(long, value_enum, value_name = "CAP")]
    pub allow: Vec<AllowArg>,
    /// Withhold a capability (repeatable)
    #[arg(long, value_enum, value_name = "CAP")]
    pub deny: Vec<DenyArg>,
    /// Fuel budget
    #[arg(long, value_name = "N")]
    pub fuel: Option<u64>,
    /// Memory limit in MiB
    #[arg(long, value_name = "N")]
    pub mem_mb: Option<u64>,
    /// Wall-clock limit in milliseconds
    #[arg(long, value_name = "N")]
    pub wall_ms: Option<u64>,
    /// Run with the owner's authority, or (the default) the caller's
    #[arg(long, value_enum)]
    pub runs_as: Option<RunsAsArg>,
    /// Declare an HTTP-shaped verb: it answers an HTTP request as one (needs verb-http-handler)
    #[arg(long)]
    pub http: bool,
    /// A request header the HTTP verb reads (repeatable; needs --http)
    #[arg(long, value_name = "NAME")]
    pub request_header: Vec<String>,
    /// A query parameter the HTTP verb reads, or * to accept and drop the rest (repeatable; needs --http)
    #[arg(long, value_name = "NAME")]
    pub request_query: Vec<String>,
    /// A media type the HTTP verb answers in (repeatable, one per flag; needs --http)
    #[arg(long, value_name = "TYPE")]
    pub http_produces: Vec<String>,
    /// Where the HTTP verb may redirect: none, same-origin or listed-origins (needs --http)
    #[arg(long, value_enum, value_name = "POLICY")]
    pub redirects: Option<RedirectsArg>,
    /// Prepend a library file to a .js or .py source (repeatable; each is followed by a newline)
    #[arg(long, value_name = "FILE")]
    pub lib: Vec<String>,
    /// Replace a verb's code (PUT .../code); over an inherited verb this creates your own definition
    #[arg(long)]
    pub update: bool,
    /// Fail with 412 if the verb already exists
    #[arg(long, conflicts_with = "update")]
    pub create_only: bool,
    /// Replace the verb only while its deployment tag is this (412 otherwise; * is any existing verb)
    #[arg(long, value_name = "TAG", conflicts_with_all = ["exec", "create_only", "update"])]
    pub if_match: Option<String>,
}

/// The invocation write scope (feature `invocation-write-scope`): the paths a call may write under.
#[derive(Args, Default)]
pub struct WriteScopeArgs {
    /// Refuse every write outside this object path, as a prefix by segment (repeatable, at most 16)
    #[arg(long, value_name = "PATH", conflicts_with = "write_scope_none")]
    pub write_scope: Vec<String>,
    /// Refuse every write
    #[arg(long)]
    pub write_scope_none: bool,
}

/// An operator's choice where their object write would reach an accessor (the reference host's operator header).
#[derive(Args, Default)]
pub struct AccessorArgs {
    /// As an operator, run an accessor that somebody else owns or wrote
    #[arg(long, conflicts_with = "skip_accessor")]
    pub run_accessor: bool,
    /// As an operator, act on the stored object without looking for an accessor
    #[arg(long)]
    pub skip_accessor: bool,
}

/// The operator header for `put` and `rm`, which carry it on object-data routes only.
fn accessor_header(a: &AccessorArgs, path: &str) -> Result<Option<(&'static str, String)>, CliError> {
    let value = match (a.run_accessor, a.skip_accessor) {
        (true, _) => "run-accessor",
        (_, true) => "skip-accessor",
        _ => return Ok(None),
    };
    if path.contains(':') {
        return Err(CliError::usage(
            "--run-accessor and --skip-accessor apply to object paths, not to a verb or a verb property; nothing was sent",
        ));
    }
    Ok(Some(("X-Restact-Operator-Exempt", value.to_string())))
}

/// The header value to send after the local checks, so a bad option fails before any prompt, read or request.
fn scope_value(w: &WriteScopeArgs) -> Result<Option<String>, CliError> {
    write_scope_value(&w.write_scope, w.write_scope_none).map_err(CliError::usage)
}

/// A host that does not advertise the feature ignores the field, so the call is refused rather than sent unbounded.
fn require_scope_feature(doc: &DiscoveryDoc) -> Result<(), CliError> {
    if doc.service.has_feature("invocation-write-scope") {
        return Ok(());
    }
    Err(unsupported(
        "this server does not advertise invocation-write-scope, so --write-scope and --write-scope-none are not available; nothing was sent",
    ))
}

/// `put` and `rm` read the field on object-data routes only; a verb-property path is refused here, as the host refuses it.
async fn scope_for_object(cx: &Ctx<'_>, w: &WriteScopeArgs, path: &str) -> Result<Option<String>, CliError> {
    let Some(v) = scope_value(w)? else {
        return Ok(None);
    };
    if path.contains(':') {
        return Err(CliError::usage(
            "--write-scope applies to object paths, not to a verb or a verb property; nothing was sent",
        ));
    }
    require_scope_feature(&read_discovery(cx.client).await?)?;
    Ok(Some(v))
}

/// A scoped request's answer should echo the scope it ran under; a missing or different echo means the
/// bound may not be the one asked for (an `Idempotency-Key` replay carries its original's scope).
fn warn_missing_echo(reply: &Reply, sent: &Option<String>) {
    let Some(sent) = sent else { return };
    match reply.write_scope.as_deref() {
        None => eprintln!(
            "warning: the server did not echo Restact-Write-Scope, so the write scope may not have been applied"
        ),
        applied @ Some(text) if !write_scope_echo_confirms(sent, applied) => eprintln!(
            "warning: the server applied a different Restact-Write-Scope ({}) than the one sent ({}); the call ran under the applied scope",
            sanitize_line(text),
            sanitize_line(sent)
        ),
        Some(_) => {}
    }
}

/// Add to a write's `--json` document the scope the server says it applied, and a `warnings` member
/// where [`warn_missing_echo`] warns.
fn add_write_scope(doc: &mut Value, reply: &Reply, sent: &Option<String>) {
    let shown = reply.write_scope.as_deref().map(|s| sanitize_line(s.trim()));
    if let Some(sent) = sent.as_deref().filter(|s| !write_scope_echo_confirms(s, reply.write_scope.as_deref())) {
        let warning = json!({ "code": "write-scope-unconfirmed", "sent": sent, "applied": shown });
        match doc.get_mut("warnings").and_then(Value::as_array_mut) {
            Some(list) => list.push(warning),
            None => doc["warnings"] = json!([warning]),
        }
    }
    doc["writeScope"] = json!(shown);
}

#[derive(Args)]
pub struct CallArgs {
    /// The verb, ROUTE:VERB (a {id} segment is sent as written)
    pub route: String,
    /// Read the input from stdin (a function takes it as the GET body)
    #[arg(value_name = "-", value_parser = ["-"], conflicts_with_all = ["input", "input_file"])]
    pub dash: Option<String>,
    /// The input, as text (a function takes it as the `input` query parameter, an action as the body)
    #[arg(long, value_name = "TEXT", conflicts_with = "input_file")]
    pub input: Option<String>,
    /// Read the input from a file (a function takes it as the GET body)
    #[arg(long, value_name = "FILE")]
    pub input_file: Option<String>,
    /// A query parameter, K=V (repeatable); checked against the verb's declared names when discovery lists it
    #[arg(long, value_name = "K=V")]
    pub query: Vec<String>,
    /// Call it with GET
    #[arg(long, conflicts_with = "post")]
    pub get: bool,
    /// Call it with POST
    #[arg(long)]
    pub post: bool,
    /// The Accept header
    #[arg(long, value_name = "TYPE")]
    pub accept: Option<String>,
    /// The Idempotency-Key header
    #[arg(long, value_name = "KEY")]
    pub idempotency_key: Option<String>,
    /// A request header, NAME=VALUE (repeatable); a verb that declares its headers refuses others
    #[arg(long, value_name = "NAME=VALUE")]
    pub header: Vec<String>,
    /// Write the response body to a file
    #[arg(short = 'o', value_name = "FILE")]
    pub output: Option<String>,
    #[command(flatten)]
    pub scope: WriteScopeArgs,
}

#[derive(Subcommand)]
pub enum LsCmd {
    /// List the verbs the server advertises
    Verbs {
        /// Only routes that start with this
        prefix: Option<String>,
    },
    /// List stored objects, following every page
    Objects {
        /// Only objects whose path starts with this (ends in '/')
        #[arg(long, value_name = "P")]
        prefix: Option<String>,
        /// Only objects whose property matches, K=V
        #[arg(long, value_name = "K=V")]
        filter: Option<String>,
        /// Stop after this many entries
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
        limit: Option<u64>,
    },
}

#[derive(Args)]
pub struct GetArgs {
    /// An object path, or a verb property such as docs:summarize/policy
    pub path: String,
    /// Write the response body to a file
    #[arg(short = 'o', value_name = "FILE")]
    pub output: Option<String>,
}

#[derive(Args)]
pub struct PutArgs {
    /// The object path
    pub path: String,
    /// The file to store, or - (or nothing) to read stdin
    pub file: Option<String>,
    /// The Content-Type (default: application/json for a .json file, else application/octet-stream)
    #[arg(long, value_name = "T")]
    pub content_type: Option<String>,
    /// Only write if the object's ETag is this
    #[arg(long, value_name = "ETAG")]
    pub if_match: Option<String>,
    #[command(flatten)]
    pub scope: WriteScopeArgs,
    #[command(flatten)]
    pub accessor: AccessorArgs,
}

#[derive(Args)]
pub struct RmArgs {
    /// An object path, or ROUTE:VERB to remove a verb
    pub path: String,
    /// Do not ask
    #[arg(long)]
    pub yes: bool,
    #[command(flatten)]
    pub scope: WriteScopeArgs,
    #[command(flatten)]
    pub accessor: AccessorArgs,
}

/// What every command reads from the global flags.
pub struct Ctx<'a> {
    pub client: &'a Client,
    pub json: bool,
    pub max_bytes: u64,
    /// `--timeout` in seconds: the whole-request limit, and the idle limit of a stream.
    pub timeout_secs: u64,
}

/// The name clap gives a `ValueEnum` variant, which is the word the server takes.
fn value_name<T: ValueEnum>(v: &T) -> String {
    v.to_possible_value().map(|p| p.get_name().to_string()).unwrap_or_default()
}

pub(crate) fn print_json(v: &Value) {
    out(&format!("{}\n", json_text(v, true)));
}

/// The discovery body as JSON, or a transport error that names `base`.
pub fn discovery_value(base: &str, body: &[u8]) -> Result<Value, CliError> {
    serde_json::from_slice(body)
        .map_err(|_| CliError::transport(format!("{base} did not return a JSON discovery document")))
}

/// The typed discovery document, or a transport error that names `base`.
pub fn discovery_doc(base: &str, value: Value) -> Result<DiscoveryDoc, CliError> {
    serde_json::from_value(value).map_err(|e| {
        CliError::transport(format!(
            "{base} returned a discovery document restact cannot read: {}",
            sanitize_line(&e.to_string())
        ))
    })
}

pub async fn read_discovery(client: &Client) -> Result<DiscoveryDoc, CliError> {
    let reply = client.get("/.well-known/restact").await?;
    let base = client.base();
    discovery_doc(base, discovery_value(base, &reply.body)?)
}

pub(crate) fn header_ok(name: &str, v: &str) -> Result<(), CliError> {
    if v.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        Ok(())
    } else {
        Err(CliError::usage(format!("the {name} value must be printable ASCII on one line")))
    }
}

/// Read a local file for upload, within the byte cap. A non-regular file is refused before it
/// is opened (opening a FIFO blocks until a writer appears); the type is checked again on the
/// open handle, and the read goes through the cap, so a file swapped or grown after the first
/// check cannot get past either.
fn read_file(path: &str, max: u64) -> Result<Vec<u8>, CliError> {
    read_file_within(path, max)?
        .ok_or_else(|| CliError::usage(format!("{} is larger than --max-bytes ({max} bytes)", sanitize_line(path))))
}

/// Reads `path`, or `None` when it is larger than `budget` bytes (nothing past the budget is read).
fn read_file_within(path: &str, budget: u64) -> Result<Option<Vec<u8>>, CliError> {
    let cannot = |e: std::io::Error| CliError::usage(format!("cannot read {}: {e}", sanitize_line(path)));
    let not_a_file = || CliError::usage(format!("{} is not a file", sanitize_line(path)));
    if !std::fs::metadata(path).map_err(cannot)?.is_file() {
        return Err(not_a_file());
    }
    let f = std::fs::File::open(path).map_err(cannot)?;
    if !f.metadata().map_err(cannot)?.is_file() {
        return Err(not_a_file());
    }
    read_capped(f, budget).map_err(cannot)
}

fn read_stdin(max: u64) -> Result<Vec<u8>, CliError> {
    read_capped(std::io::stdin().lock(), max)
        .map_err(|e| CliError::usage(format!("cannot read stdin: {e}")))?
        .ok_or_else(|| CliError::usage(format!("stdin is larger than --max-bytes ({max} bytes)")))
}

fn is_json(body: &[u8]) -> bool {
    serde_json::from_slice::<Value>(body).is_ok()
}

/// The verb is there, but the server lost the code it stored: a `404` that differs from an absent verb only in
/// its detail.
pub(crate) fn is_lost_code(e: &CliError) -> bool {
    let member = |name: &str| e.problem.as_ref().and_then(|p| p.get(name)).and_then(Value::as_str);
    e.status == Some(404)
        && member("restact_code") == Some("not-found")
        && matches!(member("detail"), Some("no code stored" | "no source stored"))
}

/// 404 and 405 where the registry says absence is not proof (deploy, verb properties) mean the
/// server does not support this: exit 3 with a hint. A `404` for lost code is passed on as it is.
pub(crate) fn unsupported_on_absent(mut e: CliError, what: &str) -> CliError {
    if matches!(e.status, Some(404 | 405)) && !is_lost_code(&e) {
        e.exit = exit::UNSUPPORTED;
        e.message.push_str(&format!(" ({what})"));
    }
    e
}

// ---- deploy ------------------------------------------------------------------------------

/// A bare `414` to a deploy POST says the query string is the long part, not the URL.
fn deploy_414(mut e: CliError) -> CliError {
    let Some(raw) = e.problem.clone().filter(|_| e.status == Some(414)) else { return e };
    let before = restact::problem::Problem::from_raw(414, raw);
    let after = before.clone().for_deploy();
    if after.detail != before.detail {
        e.message = crate::client::problem_message(&after);
        e.problem = Some(after.raw);
    }
    e
}

pub async fn deploy(cx: &Ctx<'_>, a: &DeployArgs) -> Result<(), CliError> {
    let route_path = route_url_path(&a.verb).map_err(CliError::usage)?;
    let lang = language_for_path(&a.file).ok_or_else(|| {
        CliError::usage(format!(
            "cannot tell the language of {}: deploy takes a .wasm, .js or .py file",
            sanitize_line(&a.file)
        ))
    })?;
    let has_http_flags = a.http
        || !a.request_header.is_empty()
        || !a.request_query.is_empty()
        || !a.http_produces.is_empty()
        || a.redirects.is_some();
    let has_options = a.kind.is_some()
        || !a.calls.is_empty()
        || a.requires.is_some()
        || a.produces.is_some()
        || a.description.is_some()
        || a.input_schema.is_some()
        || a.output_schema.is_some()
        || a.exec.is_some()
        || !a.deny.is_empty()
        || !a.allow.is_empty()
        || a.fuel.is_some()
        || a.mem_mb.is_some()
        || a.wall_ms.is_some()
        || a.runs_as.is_some()
        || has_http_flags;
    if a.update && has_options {
        return Err(CliError::usage(
            "--update replaces only the code (PUT .../code); the other deploy options cannot be sent with it",
        ));
    }
    if !a.update && a.kind.is_none() {
        return Err(CliError::usage(
            "--kind is required: function or action (not with --update, which keeps the kind)",
        ));
    }
    // Read and parse before any network call; sent compact.
    let schema = |f: &Option<String>| -> Result<Option<String>, CliError> {
        let Some(f) = f else { return Ok(None) };
        let v: Value = serde_json::from_slice(&read_file(f, cx.max_bytes)?)
            .map_err(|e| CliError::usage(format!("{} is not valid JSON: {e}", sanitize_line(f))))?;
        Ok(Some(v.to_string()))
    };
    let input_schema = schema(&a.input_schema)?;
    let output_schema = schema(&a.output_schema)?;
    let has_schema = input_schema.is_some() || output_schema.is_some();
    for h in &a.request_header {
        if !is_field_name(h) {
            return Err(CliError::usage(format!(
                "--request-header takes one header field name, got {}",
                sanitize_line(h)
            )));
        }
    }
    for n in &a.request_query {
        if n.is_empty() || n.contains(',') || n.chars().any(char::is_whitespace) {
            return Err(CliError::usage(format!(
                "--request-query takes one parameter name (or *) per flag, got {}",
                sanitize_line(n)
            )));
        }
    }
    for t in &a.http_produces {
        if !is_one_media_type(t) {
            return Err(CliError::usage(format!(
                "--http-produces takes one media type per flag, got {}",
                sanitize_line(t)
            )));
        }
    }
    if !a.lib.is_empty() && lang == "application/wasm" {
        return Err(CliError::usage("--lib is for script tiers only (.js or .py); a .wasm component has no libraries"));
    }
    // Script tiers have no module system, so the upload is each lib then the source, every lib
    // followed by one newline.
    // Nothing read yet: the file alone is over the cap, so name it. After that the refusal is about
    // the total.
    let too_big = |path: &str, read_so_far: usize| {
        if read_so_far == 0 {
            CliError::usage(format!("{} is larger than --max-bytes ({} bytes)", sanitize_line(path), cx.max_bytes))
        } else {
            CliError::usage(format!(
                "the libraries and {} together are larger than --max-bytes ({} bytes)",
                sanitize_line(path),
                cx.max_bytes
            ))
        }
    };
    let mut body = Vec::new();
    for lib in &a.lib {
        let budget = cx.max_bytes.saturating_sub(body.len() as u64);
        let read = read_file_within(lib, budget)?.ok_or_else(|| too_big(lib, body.len()))?;
        body.extend(read);
        body.push(b'\n');
    }
    let budget = cx.max_bytes.saturating_sub(body.len() as u64);
    body.extend(read_file_within(&a.file, budget)?.ok_or_else(|| too_big(&a.file, body.len()))?);
    if body.len() as u64 > cx.max_bytes {
        return Err(too_big(&a.file, body.len()));
    }
    // application/wasm is REQUIRED of every server (restact/restact registries/source-languages.md),
    // so a .wasm upload is never checked against acceptedSourceLanguages; only source is.
    let source = lang != "application/wasm";
    let mut deploy_doc: Option<DiscoveryDoc> = None;
    if let Some(v) = &a.if_match {
        header_ok("--if-match", v)?;
    }
    if source || a.create_only || a.if_match.is_some() || has_schema || has_http_flags {
        let doc = read_discovery(cx.client).await?;
        if source && !doc.service.accepted_source_languages.iter().any(|l| l == lang) {
            let accepted = if doc.service.accepted_source_languages.is_empty() {
                "none".to_string()
            } else {
                sanitize_line(&doc.service.accepted_source_languages.join(", "))
            };
            return Err(CliError::new(
                exit::UNSUPPORTED,
                format!("this server does not accept {lang} (accepted source languages: {accepted})"),
            ));
        }
        if has_schema && !doc.service.has_feature("verb-schemas") {
            return Err(CliError::new(
                exit::UNSUPPORTED,
                "this server does not advertise verb-schemas, so --input-schema/--output-schema are not available",
            ));
        }
        if has_http_flags && !doc.service.has_feature("verb-http-handler") {
            return Err(CliError::new(
                exit::UNSUPPORTED,
                "this server does not advertise verb-http-handler, so --http, --request-header, --http-produces and --redirects (and --request-query) are not available",
            ));
        }
        if !a.request_query.is_empty() && !doc.service.has_feature("verb-http-query") {
            return Err(CliError::new(
                exit::UNSUPPORTED,
                "this server does not advertise verb-http-query, so --request-query is not available",
            ));
        }
        if a.create_only && !doc.service.has_feature("verb-conditional-requests") {
            return Err(CliError::new(
                exit::UNSUPPORTED,
                "this server does not advertise verb-conditional-requests, so --create-only is not available",
            ));
        }
        if a.if_match.is_some() && !doc.service.has_feature(restact::host::VERB_CONDITIONAL_DEPLOYMENT) {
            return Err(CliError::new(
                exit::UNSUPPORTED,
                "this server does not advertise verb-conditional-deployment, so --if-match is not available",
            ));
        }
        deploy_doc = Some(doc);
    }
    if !a.http
        && (!a.request_header.is_empty()
            || !a.request_query.is_empty()
            || !a.http_produces.is_empty()
            || a.redirects.is_some())
    {
        return Err(CliError::usage(
            "--request-header, --request-query, --http-produces and --redirects declare an HTTP verb; add --http",
        ));
    }
    let mut headers = vec![("Content-Type", lang.to_string())];
    let (method, path) = if a.update {
        ("PUT", format!("{route_path}/code"))
    } else {
        let mut q: Vec<(String, String)> = vec![("verb".into(), a.verb.clone())];
        if let Some(k) = a.kind {
            q.push(("kind".into(), value_name(&k)));
        }
        if source {
            q.push(("lang".into(), lang.into()));
        }
        if let Some(r) = &a.requires {
            // Sent as given: `--requires ''` is the explicit clear (`requires=`), and an empty
            // token among others reaches the host, which refuses the list.
            q.push(("requires".into(), r.join(",")));
        }
        if let Some(p) = &a.produces {
            q.push(("produces".into(), p.clone()));
        }
        if let Some(d) = &a.description {
            q.push(("description".into(), d.clone()));
        }
        for (k, v) in [("input_schema", input_schema), ("output_schema", output_schema)] {
            if let Some(v) = v {
                q.push((k.into(), v));
            }
        }
        if let Some(e) = a.exec {
            q.push(("exec".into(), value_name(&e)));
        }
        for c in &a.allow {
            if a.deny.iter().any(|d| value_name(d) == value_name(c)) {
                return Err(CliError::usage(format!(
                    "--allow {0} and --deny {0} contradict each other",
                    value_name(c)
                )));
            }
            q.push((value_name(c), "allow".into()));
        }
        for d in &a.deny {
            q.push((value_name(d), "deny".into()));
        }
        for (k, v) in [("fuel", a.fuel), ("mem_mb", a.mem_mb), ("wall_ms", a.wall_ms)] {
            if let Some(v) = v {
                q.push((k.into(), v.to_string()));
            }
        }
        if let Some(r) = a.runs_as {
            q.push(("runs_as".into(), value_name(&r)));
        }
        if a.http {
            q.push(("http".into(), "true".into()));
            if !a.request_header.is_empty() {
                q.push(("request_headers".into(), a.request_header.join(",")));
            }
            if !a.request_query.is_empty() {
                q.push(("request_query".into(), a.request_query.join(",")));
            }
            if !a.http_produces.is_empty() {
                q.push(("http_produces".into(), a.http_produces.join(",")));
            }
            if let Some(r) = a.redirects {
                q.push(("redirects".into(), value_name(&r)));
            }
        }
        if a.create_only {
            headers.push(("If-None-Match", "*".to_string()));
        }
        if let Some(t) = &a.if_match {
            headers.push(("If-Match", t.clone()));
        }
        let mut target = with_query("/act/modules", &q);
        if !a.calls.is_empty() {
            // Appended by hand: the entries are encoded one by one and joined by a raw comma (ADR-0043).
            target.push_str(&format!("&calls={}", restact::host::encode_calls(&a.calls)));
        }
        ("POST", target)
    };
    restact::cmdargs::check_request_url(cx.client.base(), &path)
        .map_err(|e| CliError::new(exit::USAGE, e.to_string()))?;
    // A redeploy re-declares the descriptor, so say what it would clear, once every local check has passed.
    // The read never gates the deploy.
    let cleared = if a.update || a.create_only {
        Vec::new()
    } else {
        redeploy_cleared(cx, a, &route_path, &mut deploy_doc).await.unwrap_or_default()
    };
    if !cleared.is_empty() && !cx.json {
        eprintln!(
            "warning: {} already holds a verb, and a redeploy resets every option it leaves out: {} would be cleared; repeat them, or use --update to replace only the code",
            sanitize_line(&a.verb),
            cleared.join(", ")
        );
    }
    let reply = cx
        .client
        .request(method, &path, Opts { headers, body: Some(body), ..Default::default() })
        .await
        .map_err(|e| if a.update { e } else { deploy_414(e) })
        .map_err(|e| {
            unsupported_on_absent(
                e,
                if a.update {
                    "the verb is not there, or the server does not accept code replacement"
                } else {
                    "the server does not accept verb deployment at POST /act/modules"
                },
            )
        })?;
    print_warnings(&reply);
    if !cx.json {
        print_deploy_warnings(&reply);
    }
    // A code write answers 201 when it defined the caller's own verb over an inherited one.
    let created = a.update && reply.status == 201;
    let action = match (created, a.update) {
        (true, _) => "created",
        (false, true) => "updated",
        (false, false) => "deployed",
    };
    if cx.json {
        let mut doc = json!({
            "route": a.verb,
            "action": action,
            "status": reply.status,
            "result": serde_json::from_slice::<Value>(&reply.body).unwrap_or(Value::Null),
        });
        add_warnings(&mut doc, &reply);
        if !cleared.is_empty() {
            let w = json!({"code": "redeploy-clears-options", "verb": a.verb, "options": cleared});
            match doc.get_mut("warnings").and_then(Value::as_array_mut) {
                Some(list) => list.insert(0, w),
                None => doc["warnings"] = json!([w]),
            }
        }
        print_json(&doc);
    } else {
        let over = if created { " (your own definition, over the inherited verb)" } else { "" };
        out(&format!("{action} {}{over}\n", sanitize_line(&a.verb)));
    }
    Ok(())
}

// ---- call, get: printing a response ------------------------------------------------------

/// The `--json` body fields: `body` for JSON or UTF-8 text, `bodyBase64` for anything else.
fn body_fields(r: &Reply) -> (&'static str, Value) {
    if r.body.is_empty() {
        return ("body", Value::Null);
    }
    let jsonish = r.content_type.as_deref().is_some_and(|c| c.to_ascii_lowercase().contains("json"));
    if jsonish {
        if let Ok(v) = serde_json::from_slice::<Value>(&r.body) {
            return ("body", v);
        }
    }
    match std::str::from_utf8(&r.body) {
        Ok(s) => ("body", Value::String(s.to_string())),
        Err(_) => ("bodyBase64", Value::String(base64_encode(&r.body))),
    }
}

fn is_text(body: &[u8]) -> bool {
    !body.contains(&0) && std::str::from_utf8(body).is_ok()
}

fn write_stdout_bytes(b: &[u8]) {
    let mut o = std::io::stdout().lock();
    let _ = o.write_all(b);
    let _ = o.flush();
}

/// Print a response body: to a file with `-o`, as one JSON document with `--json`, sanitized on a
/// terminal (binary refused), else as it is. `decorate` adds a command's own members to the document.
fn emit_reply(
    cx: &Ctx<'_>,
    r: &Reply,
    output: Option<&str>,
    decorate: impl FnOnce(&mut Value),
) -> Result<(), CliError> {
    if let Some(file) = output {
        std::fs::write(file, &r.body)
            .map_err(|e| CliError::usage(format!("cannot write {}: {e}", sanitize_line(file))))?;
        if cx.json {
            let mut doc = json!({
                "status": r.status,
                "contentType": r.content_type,
                "bytes": r.body.len(),
                "file": file,
            });
            if let Some(l) = &r.location {
                doc["location"] = json!(sanitize_line(l));
            }
            decorate(&mut doc);
            print_json(&doc);
        }
        return Ok(());
    }
    if cx.json {
        let (key, value) = body_fields(r);
        let mut doc = json!({ "status": r.status, "contentType": r.content_type });
        doc[key] = value;
        if let Some(l) = &r.location {
            doc["location"] = json!(sanitize_line(l));
        }
        decorate(&mut doc);
        print_json(&doc);
        return Ok(());
    }
    if std::io::stdout().is_terminal() {
        if !is_text(&r.body) {
            return Err(CliError::usage(format!(
                "the response is binary ({} bytes{}); write it to a file with -o FILE",
                r.body.len(),
                r.content_type.as_deref().map(|c| format!(", {}", sanitize_line(c))).unwrap_or_default()
            )));
        }
        if r.body.is_empty() {
            return Ok(());
        }
        let text = sanitize(&String::from_utf8_lossy(&r.body));
        out(&text);
        if !text.ends_with('\n') {
            out("\n");
        }
    } else {
        write_stdout_bytes(&r.body);
    }
    Ok(())
}

// ---- call --------------------------------------------------------------------------------

pub async fn call(cx: &Ctx<'_>, a: &CallArgs) -> Result<(), CliError> {
    let path = route_url_path(&a.route).map_err(CliError::usage)?;
    let mut q: Vec<(String, String)> = Vec::new();
    for kv in &a.query {
        let (k, v) = kv
            .split_once('=')
            .filter(|(k, _)| !k.is_empty())
            .ok_or_else(|| CliError::usage(format!("--query takes K=V, got {}", sanitize_line(kv))))?;
        // The credential and the protocol's own names never travel as a verb's parameter.
        if k == "access_token" {
            return Err(CliError::usage(
                "--query cannot carry access_token: it is the credential's name and is reserved by the protocol; \
                 the token comes from RESTACT_TOKEN or the selected context, never a parameter; nothing was sent",
            ));
        }
        if k.starts_with('_') {
            return Err(CliError::usage(format!(
                "--query cannot carry {}: names that start with '_' are reserved by the protocol; nothing was sent",
                sanitize_line(k)
            )));
        }
        q.push((k.to_string(), v.to_string()));
    }
    let user_query: Vec<String> = q.iter().map(|(k, _)| k.clone()).collect();
    let mut headers: Vec<(&'static str, String)> = Vec::new();
    if let Some(v) = &a.accept {
        header_ok("--accept", v)?;
        headers.push(("Accept", v.clone()));
    }
    if let Some(v) = &a.idempotency_key {
        header_ok("--idempotency-key", v)?;
        headers.push(("Idempotency-Key", v.clone()));
    }
    let scope = scope_value(&a.scope)?;
    if let Some(v) = &scope {
        headers.push(("Restact-Write-Scope", v.clone()));
    }
    let mut extra_headers: Vec<(String, String)> = Vec::new();
    for h in &a.header {
        let (name, value) = h
            .split_once('=')
            .filter(|(n, _)| is_field_name(n))
            .ok_or_else(|| CliError::usage(format!("--header takes NAME=VALUE, got {}", sanitize_line(h))))?;
        header_ok("--header", value)?;
        // The CLI owns the credential: its token is the only one sent.
        if ["authorization", "proxy-authorization", "cookie"].contains(&name.to_ascii_lowercase().as_str()) {
            return Err(CliError::usage(format!(
                "--header cannot set {}; restact sends its own token",
                sanitize_line(name)
            )));
        }
        let lower = name.to_ascii_lowercase();
        if lower == "restact-write-scope" {
            return Err(CliError::usage(format!(
                "--header cannot set {}; use --write-scope or --write-scope-none",
                sanitize_line(name)
            )));
        }
        if ["content-length", "transfer-encoding", "host", "connection", "te", "upgrade", "expect", "trailer"]
            .contains(&lower.as_str())
        {
            return Err(CliError::usage(format!(
                "--header cannot set {}; the request framing is restact's",
                sanitize_line(name)
            )));
        }
        for (flag, set) in [("--accept", &a.accept), ("--idempotency-key", &a.idempotency_key)] {
            if set.is_some() && lower == flag.trim_start_matches("--") {
                return Err(CliError::usage(format!(
                    "--header {} conflicts with {flag}; give it once",
                    sanitize_line(name)
                )));
            }
        }
        if extra_headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)) {
            return Err(CliError::usage(format!(
                "--header names {} twice; each field goes out once",
                sanitize_line(name)
            )));
        }
        extra_headers.push((name.to_string(), value.to_string()));
    }
    let mut doc: Option<DiscoveryDoc> = None;
    let kind = if a.get || a.post {
        if !extra_headers.is_empty() || scope.is_some() {
            let d = read_discovery(cx.client).await?;
            if scope.is_some() {
                require_scope_feature(&d)?;
            }
            doc = Some(d);
        }
        None
    } else {
        let d = read_discovery(cx.client).await?;
        let doc = doc.insert(d);
        if scope.is_some() {
            require_scope_feature(doc)?;
        }
        let entries: Vec<CatalogEntry> = doc
            .verbs
            .iter()
            .map(|v| CatalogEntry {
                host: 0,
                route: v.route.clone(),
                kind: v.verb.kind,
                wrapped_input: false,
                own_query: false,
                declared_output_schema: false,
            })
            .collect();
        let route = drop_empty_segments(&a.route);
        match resolve_route_kind(&entries, 0, &route) {
            RouteKind::Kind(kind) => Some(kind),
            // Not in this caller's discovery. A listing shows only what the caller may read or
            // invoke (ADR-0139), so absence says nothing about whether the verb is deployed:
            // ask the host, with no credential. A deployed route is invoked with the caller's
            // token, so the host's own 401/403 answers a caller who may not use it.
            RouteKind::NoMatch => match cx.client.route_probe(&path).await? {
                RouteProbe::Deployed { kind: Some(kind) } => Some(kind),
                RouteProbe::NotDeployed => {
                    let mut e = CliError::new(
                        restact::exit::FAILED,
                        format!(
                            "no verb is deployed at {} (the host answered 404 to OPTIONS)",
                            sanitize_line(&a.route)
                        ),
                    );
                    e.status = Some(404);
                    return Err(e);
                }
                _ => None,
            },
            conflict => {
                let why = conflict.conflict_message(&route).unwrap_or_default();
                return Err(CliError::usage(why));
            }
        }
    };
    let method = call_method(kind, a.get, a.post).map_err(CliError::usage)?;
    let route_key = drop_empty_segments(&a.route);
    if let Some(v) = doc.as_ref().and_then(|d| restact::http_verb::find_verb(d, &route_key)) {
        if !extra_headers.is_empty() {
            let declared: &[String] = v.http_verb.as_ref().map(|h| h.request_headers.as_slice()).unwrap_or(&[]);
            if let Some((bad, _)) =
                extra_headers.iter().find(|(n, _)| !declared.iter().any(|d| d.eq_ignore_ascii_case(n)))
            {
                let list = if declared.is_empty() { "none".to_string() } else { sanitize_line(&declared.join(", ")) };
                return Err(CliError::usage(format!(
                    "the verb does not declare the request header {} (declared: {list}); nothing was sent",
                    sanitize_line(bad)
                )));
            }
        }
    }
    if method == "POST" && user_query.iter().any(|k| k == "input") {
        return Err(CliError::usage(
            "--query input=... is refused on an action: its input is the body (--input, --input-file or -); nothing was sent",
        ));
    }
    if let Some(v) = doc.as_ref().and_then(|d| restact::http_verb::find_verb(d, &route_key)) {
        let declared: &[String] = v.http_verb.as_ref().map(|h| h.request_query.as_slice()).unwrap_or(&[]);
        if !declared.iter().any(|d| d == "*") {
            if let Some(bad) = user_query.iter().find(|k| *k != "input" && !declared.iter().any(|d| d == *k)) {
                let list = if declared.is_empty() { "none".to_string() } else { sanitize_line(&declared.join(", ")) };
                return Err(CliError::usage(format!(
                    "the verb does not declare the query parameter {} (declared: {list}); nothing was sent",
                    sanitize_line(bad)
                )));
            }
        }
    }
    let have_input = a.input.is_some() || a.input_file.is_some() || a.dash.is_some();
    // A function takes its input as `?input=` or as a GET body, never both (the host answers 400).
    let query_input = method == "GET" && q.iter().any(|(k, _)| k == "input");
    if have_input && query_input {
        let flag = if a.input.is_some() {
            "--input"
        } else if a.input_file.is_some() {
            "--input-file"
        } else {
            "- (stdin)"
        };
        return Err(CliError::usage(format!(
            "--query input=... and {flag} both give the function's input; use one of them; nothing was sent"
        )));
    }
    let body = if let Some(t) = &a.input {
        if method == "GET" {
            q.push(("input".into(), t.clone()));
            None
        } else {
            Some((t.clone().into_bytes(), None))
        }
    } else if let Some(f) = &a.input_file {
        Some((read_file(f, cx.max_bytes)?, Some(f.as_str())))
    } else if a.dash.is_some() {
        Some((read_stdin(cx.max_bytes)?, None))
    } else {
        None
    };
    let body = body.map(|(b, file)| {
        let ct = match file {
            Some(f) => default_content_type(Some(f), None),
            None if is_json(&b) => "application/json".to_string(),
            None => "text/plain".to_string(),
        };
        // A --header content-type replaces the one the input implies; a field goes out once.
        if !extra_headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("content-type")) {
            headers.push(("Content-Type", ct));
        }
        b
    });
    let target = with_query(&path, &q);
    if method == "GET" && a.input.is_some() {
        restact::cmdargs::check_request_url(cx.client.base(), &target).map_err(|e| {
            CliError::usage(format!("{e} A long input goes in the body: use --input-file FILE or - (stdin)."))
        })?;
    }
    let reply = match cx.client.request(method, &target, Opts { headers, extra_headers, body, redirect_ok: true }).await
    {
        Ok(r) => r,
        Err(e) => return Err(attribute_answer(cx, doc.as_ref(), &route_key, e).await),
    };
    if matches!(reply.status, 302 | 303) {
        // A redirect is the verb's answer only when its entry admits it; from a proxy or a plain
        // route it is the same refusal as any other 3xx. The entry is read here, not up front, so
        // the outcome never depends on which flags were given.
        let fetched;
        let doc = match doc.as_ref() {
            Some(d) => Some(d),
            None => {
                fetched = read_discovery(cx.client).await.ok();
                fetched.as_ref()
            }
        };
        let admitted = doc
            .and_then(|d| restact::http_verb::find_verb(d, &route_key))
            .is_some_and(|v| restact::http_verb::redirect_admitted(v, reply.status));
        if !admitted {
            return Err(crate::client::redirect_error(reply.status, &reply.url, reply.location.as_deref()));
        }
    }
    warn_missing_echo(&reply, &scope);
    if let Some(l) = &reply.location {
        eprintln!("Location: {}", sanitize_line(l));
    }
    emit_reply(cx, &reply, a.output.as_deref(), |doc| add_write_scope(doc, &reply, &scope))
}

/// An error answer that is the verb's own (three-part test) names itself and shows its body;
/// anything else keeps the host's "HTTP NNN" text.
async fn attribute_answer(cx: &Ctx<'_>, doc: Option<&DiscoveryDoc>, route: &str, mut e: CliError) -> CliError {
    let (Some(status), Some((ct, body))) = (e.status, e.answer.take()) else {
        return e;
    };
    // A status no verb can answer is never its own, so no discovery read is needed to say so.
    if !restact::http_verb::is_verb_status(status) {
        e.answer = None;
        return e;
    }
    let fetched;
    let doc = match doc {
        Some(d) => Some(d),
        None => {
            fetched = read_discovery(cx.client).await.ok();
            fetched.as_ref()
        }
    };
    let verb = doc.and_then(|d| restact::http_verb::find_verb(d, route));
    if restact::http_verb::is_verbs_own_error(verb, status, ct.as_deref()) {
        // Capped like a synthesized problem detail: a verb's body must not flood the terminal.
        let full = String::from_utf8_lossy(&body);
        let full = full.trim_end();
        let mut text: String = full.chars().take(restact::problem::SYNTHESIZED_DETAIL_LIMIT).collect();
        let cut = text.len() < full.len();
        text = sanitize_text(&text);
        if cut {
            text.push_str("... (truncated)");
        }
        e.message = format!("the verb answered {status}: {text}");
        e.problem = None;
        e.exit = exit::FAILED;
    }
    e
}

// ---- ls ----------------------------------------------------------------------------------

pub async fn ls(cx: &Ctx<'_>, c: &LsCmd) -> Result<(), CliError> {
    match c {
        LsCmd::Verbs { prefix } => ls_verbs(cx, prefix.as_deref()).await,
        LsCmd::Objects { prefix, filter, limit } => ls_objects(cx, prefix.as_deref(), filter.as_deref(), *limit).await,
    }
}

async fn ls_verbs(cx: &Ctx<'_>, prefix: Option<&str>) -> Result<(), CliError> {
    let doc = read_discovery(cx.client).await?;
    let shown: Vec<_> = doc.verbs.iter().filter(|v| prefix.is_none_or(|p| v.route.starts_with(p))).collect();
    let kind = |k: VerbKind| match k {
        VerbKind::Function => "function",
        VerbKind::Action => "action",
    };
    if cx.json {
        let list: Vec<Value> = shown
            .iter()
            .map(|v| {
                json!({
                    "route": v.route,
                    "kind": kind(v.verb.kind),
                    "description": v.verb.description,
                    "produces": v.verb.produces,
                })
            })
            .collect();
        print_json(&json!({ "verbs": list }));
        return Ok(());
    }
    let mut h = String::new();
    for v in shown {
        let desc = v.verb.description.as_deref().unwrap_or("").lines().next().unwrap_or("");
        let desc: String = desc.chars().take(80).collect();
        h.push_str(&format!("{}  {}  {}\n", sanitize_line(&v.route), kind(v.verb.kind), sanitize_line(&desc)));
    }
    out(&h);
    Ok(())
}

pub(crate) fn unsupported(m: impl Into<String>) -> CliError {
    CliError::new(exit::UNSUPPORTED, m)
}

async fn ls_objects(
    cx: &Ctx<'_>,
    prefix: Option<&str>,
    filter: Option<&str>,
    limit: Option<u64>,
) -> Result<(), CliError> {
    let doc = read_discovery(cx.client).await?;
    let s = &doc.service;
    if !s.has_feature("object-listing") {
        return Err(unsupported("this server does not advertise object-listing"));
    }
    if prefix.is_some() && !s.has_feature("object-listing-prefix") {
        return Err(unsupported("this server does not advertise object-listing-prefix, so --prefix is not available"));
    }
    if filter.is_some() && !s.has_feature("object-query") {
        return Err(unsupported("this server does not advertise object-query, so --filter is not available"));
    }
    let want = limit.map(|n| usize::try_from(n).unwrap_or(usize::MAX));
    let mut entries: Vec<Value> = Vec::new();
    let mut token: Option<String> = None;
    let mut seen: Vec<String> = Vec::new();
    let mut total: u64 = 0;
    for _ in 0..MAX_PAGES {
        let mut q: Vec<(String, String)> = Vec::new();
        if let Some(p) = prefix {
            q.push(("prefix".into(), p.into()));
        }
        if let Some(f) = filter {
            q.push(("filter".into(), f.into()));
        }
        if let Some(n) = limit {
            q.push(("pageSize".into(), n.min(100).to_string()));
        }
        if let Some(t) = &token {
            q.push(("pageToken".into(), t.clone()));
        }
        let reply = cx.client.get(&with_query("/act", &q)).await?;
        total = total.saturating_add(reply.body.len() as u64);
        if total > cx.max_bytes {
            return Err(CliError::transport(format!(
                "the listing is larger than --max-bytes ({} bytes); narrow it with --prefix or --limit",
                cx.max_bytes
            )));
        }
        let page: Value = serde_json::from_slice(&reply.body)
            .map_err(|_| CliError::transport(format!("{} did not return an object listing", cx.client.base())))?;
        let objs = page.get("objects").and_then(Value::as_array).ok_or_else(|| {
            CliError::transport(format!("{} returned a listing without an objects array", cx.client.base()))
        })?;
        entries.extend(objs.iter().cloned());
        if entries.len() > MAX_ENTRIES {
            return Err(CliError::transport(
                "the listing is larger than restact will collect; narrow it with --prefix or --limit",
            ));
        }
        if want.is_some_and(|w| entries.len() >= w) {
            break;
        }
        match page.get("nextPageToken").and_then(Value::as_str) {
            Some(t) if !t.is_empty() => {
                if seen.iter().any(|s| s == t) {
                    return Err(CliError::transport("the server repeated a page token; the listing does not end"));
                }
                seen.push(t.to_string());
                token = Some(t.to_string());
            }
            _ => break,
        }
        if seen.len() == MAX_PAGES {
            return Err(CliError::transport("the listing has too many pages; narrow it with --prefix or --limit"));
        }
    }
    if let Some(w) = want {
        entries.truncate(w);
    }
    if cx.json {
        print_json(&json!({ "objects": entries }));
        return Ok(());
    }
    let mut h = String::new();
    for e in &entries {
        let path = e.get("path").and_then(Value::as_str).unwrap_or("?");
        match e.get("properties").and_then(Value::as_u64) {
            Some(n) => h.push_str(&format!("{}  {n}\n", sanitize_line(path))),
            None => h.push_str(&format!("{}\n", sanitize_line(path))),
        }
    }
    out(&h);
    Ok(())
}

// ---- get, put, rm ------------------------------------------------------------------------

pub async fn get(cx: &Ctx<'_>, a: &GetArgs) -> Result<(), CliError> {
    let path = data_url_path(&a.path).map_err(CliError::usage)?;
    // A 404 on a verb property may be a server that names properties differently. On the verb
    // itself (`docs:summarize`, no `/property`) it is plain absence.
    let is_property = a.path.split_once(':').is_some_and(|(_, r)| r.contains('/'));
    let reply = cx.client.get(&path).await.map_err(|e| {
        if is_property {
            unsupported_on_absent(e, "a server may name verb properties differently")
        } else {
            e
        }
    })?;
    emit_reply(cx, &reply, a.output.as_deref(), |_| {})
}

pub async fn put(cx: &Ctx<'_>, a: &PutArgs) -> Result<(), CliError> {
    let path = data_url_path(&a.path).map_err(CliError::usage)?;
    if let Some(v) = &a.content_type {
        header_ok("--content-type", v)?;
    }
    if let Some(v) = &a.if_match {
        header_ok("--if-match", v)?;
    }
    let accessor = accessor_header(&a.accessor, &a.path)?;
    let scope = scope_for_object(cx, &a.scope, &a.path).await?;
    let (body, ct) = match a.file.as_deref() {
        None | Some("-") => (read_stdin(cx.max_bytes)?, default_content_type(None, a.content_type.as_deref())),
        Some(f) => (read_file(f, cx.max_bytes)?, default_content_type(Some(f), a.content_type.as_deref())),
    };
    let mut headers = vec![("Content-Type", ct)];
    if let Some(t) = &a.if_match {
        headers.push(("If-Match", t.clone()));
    }
    if let Some(v) = &scope {
        headers.push(("Restact-Write-Scope", v.clone()));
    }
    headers.extend(accessor);
    let reply =
        cx.client.request("PUT", &path, Opts { headers, body: Some(body), ..Default::default() }).await.map_err(
            |e| {
                if a.path.contains(':') {
                    unsupported_on_absent(e, "a server may name verb properties differently")
                } else {
                    e
                }
            },
        )?;
    print_warnings(&reply);
    warn_missing_echo(&reply, &scope);
    if cx.json {
        let mut doc = json!({ "path": a.path, "status": reply.status });
        add_warnings(&mut doc, &reply);
        add_write_scope(&mut doc, &reply, &scope);
        print_json(&doc);
    }
    Ok(())
}

/// The flags of the options a redeploy of `route_path` would clear: those the verb's stored descriptor
/// shows and this deploy leaves out. Any failed read, or a route nobody holds, answers `None` and the
/// deploy goes on unwarned. The result is fixed flag names, never anything the host stored.
async fn redeploy_cleared(
    cx: &Ctx<'_>,
    a: &DeployArgs,
    route_path: &str,
    doc: &mut Option<DiscoveryDoc>,
) -> Option<Vec<&'static str>> {
    let reply = cx.client.request("GET", &format!("{route_path}/meta"), Opts::default()).await.ok()?;
    let body: Value = serde_json::from_slice(&reply.body).ok()?;
    // /meta resolves up the ancestry, so a reply for another route is not a verb this deploy replaces.
    if canonical_route(body.get("route")?.as_str()?) != canonical_route(&a.verb) {
        return None;
    }
    let verb = body.get("verb")?;
    let caps =
        verb.get("capabilities").filter(|c| c.get("maxComputeUnits").is_some() || c.get("maxMemoryBytes").is_some());
    // Limits count only when they differ from the advertised defaults; none advertised, none named. An
    // operator ceiling below a default is stored as the ceiling, so it is named.
    let defaults = match caps {
        Some(_) if a.fuel.is_none() || a.mem_mb.is_none() || a.wall_ms.is_none() => {
            if doc.is_none() {
                *doc = read_discovery(cx.client).await.ok();
            }
            doc.as_ref().and_then(|d| d.service.default_capabilities.clone())
        }
        _ => None,
    };
    Some(cleared_flags(verb, defaults.as_ref(), a)).filter(|f| !f.is_empty())
}

/// A route spelled as the host renders it: empty path segments dropped, every `{name}` segment `{id}`.
fn canonical_route(route: &str) -> String {
    let (path, verb) = route.rsplit_once(':').unwrap_or((route, ""));
    let segs: Vec<&str> = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| if s.starts_with('{') && s.ends_with('}') { "{id}" } else { s })
        .collect();
    format!("{}:{verb}", segs.join("/"))
}

/// The deploy flags a stored descriptor sets and `a` leaves out (`defaults` is `service.defaultCapabilities`).
fn cleared_flags(verb: &Value, defaults: Option<&Value>, a: &DeployArgs) -> Vec<&'static str> {
    let non_empty = |k: &str| match verb.get(k) {
        Some(Value::Array(l)) => !l.is_empty(),
        Some(Value::Null) | None => false,
        Some(_) => true,
    };
    let default_produces = language_for_path(&a.file).is_some_and(|l| is_script_default_produces(verb, l));
    let http = verb.get("httpVerb").filter(|h| h.is_object());
    let listed = |k: &str| http.and_then(|h| h.get(k)).and_then(Value::as_array).filter(|l| !l.is_empty());
    let own_produces = verb.get("produces").and_then(Value::as_str);
    let extra_produces =
        listed("produces").is_some_and(|l| l.iter().filter_map(Value::as_str).any(|m| Some(m) != own_produces));
    let differs = |stored: Option<f64>, default: Option<f64>| matches!((stored, default), (Some(s), Some(d)) if s != d);
    let limit = |caps_key: &str, to_ms: bool| -> (Option<f64>, Option<f64>) {
        let num = |v: Option<&Value>| v.and_then(Value::as_f64).map(|n| if to_ms { (n * 1000.0).round() } else { n });
        (num(verb.get("capabilities").and_then(|c| c.get(caps_key))), num(defaults.and_then(|d| d.get(caps_key))))
    };
    let (fuel, mem, wall) =
        (limit("maxComputeUnits", false), limit("maxMemoryBytes", false), limit("maxDurationSeconds", true));
    // Grants are not listed: a redeploy that omits a grant flag keeps the stored grant.
    // A webhook verify gate keeps the whole stored http declaration across a redeploy that gives no
    // --http; one that does replaces it and keeps only the gate.
    let gated = !a.http && http.is_some_and(|h| h.get("verify").is_some());
    let checks: [(bool, bool, &'static str); 15] = [
        (non_empty("callGraph"), !a.calls.is_empty(), "--calls"),
        (non_empty("requiresFeatures"), a.requires.is_some(), "--requires"),
        (non_empty("produces") && !default_produces, a.produces.is_some(), "--produces"),
        (non_empty("description"), a.description.is_some(), "--description"),
        (non_empty("inputSchema"), a.input_schema.is_some(), "--input-schema"),
        (non_empty("outputSchema"), a.output_schema.is_some(), "--output-schema"),
        (verb.get("runsAs").and_then(Value::as_str) == Some("owner"), a.runs_as.is_some(), "--runs-as"),
        (differs(fuel.0, fuel.1), a.fuel.is_some(), "--fuel"),
        (differs(mem.0, mem.1), a.mem_mb.is_some(), "--mem-mb"),
        (differs(wall.0, wall.1), a.wall_ms.is_some(), "--wall-ms"),
        (!gated && http.is_some(), a.http, "--http"),
        (!gated && listed("requestHeaders").is_some(), !a.request_header.is_empty(), "--request-header"),
        (!gated && listed("requestQuery").is_some(), !a.request_query.is_empty(), "--request-query"),
        (!gated && extra_produces, !a.http_produces.is_empty(), "--http-produces"),
        (
            !gated && http.and_then(|h| h.get("redirects")).and_then(Value::as_str).is_some_and(|r| r != "none"),
            a.redirects.is_some(),
            "--redirects",
        ),
    ];
    let flags: Vec<&'static str> =
        checks.iter().filter(|(set, given, _)| *set && !*given).map(|(_, _, flag)| *flag).collect();
    flags
}

/// The host's own deploy `warnings` (a JSON array of strings in the reply body), one line each.
fn print_deploy_warnings(reply: &Reply) {
    let Ok(v) = serde_json::from_slice::<Value>(&reply.body) else { return };
    for w in v.get("warnings").and_then(Value::as_array).into_iter().flatten() {
        if let Some(w) = w.as_str() {
            eprintln!("warning: {}", sanitize_line(w));
        }
    }
}

/// A header field name: an RFC 9110 token.
fn is_field_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 256 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'+-.^_`|~".contains(&b))
}

/// One media type: printable ASCII, a single `type/subtype`, no list.
fn is_one_media_type(s: &str) -> bool {
    let base = s.split(';').next().unwrap_or("");
    s.bytes().all(|b| (0x20..0x7f).contains(&b))
        && !s.contains(',')
        && base.trim().matches('/').count() == 1
        && !base.trim().starts_with('/')
        && !base.trim().ends_with('/')
}

/// One `warning:` line per known `Restact-Warning` member; stdout and the exit status are untouched.
fn print_warnings(reply: &Reply) {
    for w in &reply.warnings {
        eprintln!("warning: {}", w.text());
    }
}

fn add_warnings(doc: &mut Value, reply: &Reply) {
    if !reply.warnings.is_empty() {
        doc["warnings"] = Value::Array(reply.warnings.iter().map(|w| w.json()).collect());
    }
}

/// Refuse early when a confirmation could not be asked: the prompt goes to stderr and the answer
/// comes from stdin, so both must be terminals. A piped `y` is not the user's consent.
pub(crate) fn need_terminal(refusal: String) -> Result<(), CliError> {
    if std::io::stdin().is_terminal() && std::io::stderr().is_terminal() {
        Ok(())
    } else {
        Err(CliError::usage(refusal))
    }
}

/// Ask `prompt` on the terminal; anything but `y` or `yes` is `declined`.
pub(crate) fn ask(prompt: &str, declined: &str) -> Result<(), CliError> {
    eprint!("{prompt} [y/N] ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().take(256).read_line(&mut line);
    if matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        Ok(())
    } else {
        Err(CliError::usage(declined))
    }
}

pub async fn rm(cx: &Ctx<'_>, a: &RmArgs) -> Result<(), CliError> {
    let path = rm_url_path(&a.path).map_err(CliError::usage)?;
    let accessor = accessor_header(&a.accessor, &a.path)?;
    let scope = scope_for_object(cx, &a.scope, &a.path).await?;
    if !a.yes {
        need_terminal(format!(
            "refusing to remove {} without confirmation: pass --yes when stdin is not a terminal",
            sanitize_line(&a.path)
        ))?;
        ask(&format!("Remove {}?", sanitize_line(&a.path)), "not confirmed; nothing was removed")?;
    }
    let mut headers: Vec<_> = scope.iter().map(|v| ("Restact-Write-Scope", v.clone())).collect();
    headers.extend(accessor);
    let reply = cx.client.request("DELETE", &path, Opts { headers, ..Default::default() }).await.map_err(|e| {
        if a.path.contains(':') {
            unsupported_on_absent(e, "the verb is not there, or the server names its code differently")
        } else if cx.json {
            e
        } else {
            list_blocking_verbs(e)
        }
    })?;
    warn_missing_echo(&reply, &scope);
    if cx.json {
        let mut doc = json!({ "removed": a.path, "status": reply.status });
        add_write_scope(&mut doc, &reply, &scope);
        print_json(&doc);
    }
    Ok(())
}

/// Append the verbs a refused object delete lists, one per line, so they can be removed first.
/// The member is server text: any other shape adds nothing.
fn list_blocking_verbs(mut e: CliError) -> CliError {
    let listed: Option<Vec<String>> = e
        .problem
        .as_ref()
        .and_then(|p| p.get("restact_blocking_verbs")?.as_array())
        .and_then(|list| list.iter().map(|v| v.as_str().map(sanitize_line)).collect());
    for verb in listed.into_iter().flatten() {
        e.message.push_str("\n  ");
        e.message.push_str(&verb);
    }
    e
}

#[cfg(test)]
mod tests {
    use super::read_file_within;

    #[test]
    fn read_file_within_gives_none_when_the_file_exceeds_the_budget() {
        let p = std::env::temp_dir().join(format!("restact-rfw-{}", std::process::id()));
        std::fs::write(&p, [b'x'; 10]).unwrap();
        let path = p.to_str().unwrap();
        assert_eq!(read_file_within(path, 9).unwrap(), None);
        assert_eq!(read_file_within(path, 10).unwrap().map(|b| b.len()), Some(10));
        let _ = std::fs::remove_file(&p);
    }
}
