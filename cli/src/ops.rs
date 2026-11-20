//! The history, rollback, events tail and admin commands.
//!
//! Each one gates on its discovery feature token before it sends anything that changes state,
//! builds its URLs only through `restact::cmdargs`, and prints what the server sent through the
//! same sanitizers as the other commands.

use crate::client::{CliError, Opts};
use crate::commands::{
    ask, header_ok, need_terminal, print_json, read_discovery, unsupported, unsupported_on_absent,
    Ctx,
};
use crate::out;
use clap::{Args, Subcommand};
use restact::cmdargs::{data_url_path, route_url_path};
use restact::exit;
use restact::history::{History, TargetError};
use restact::output::{json_text, sanitize_line, sanitize_text};
use restact::sse::{is_event_stream, SseError, SseParser};
use serde_json::{json, Value};
use std::io::Write as _;
use std::time::Duration;

#[derive(Args)]
pub struct HistoryArgs {
    /// The verb, ROUTE:VERB
    pub route: String,
}

#[derive(Args)]
pub struct RollbackArgs {
    /// The verb, ROUTE:VERB
    pub route: String,
    /// The version to restore: a row number from `restact history`, or a hash prefix (4 or more digits)
    #[arg(long, value_name = "N|HASH")]
    pub to: String,
    /// Do not ask
    #[arg(long)]
    pub yes: bool,
}

#[derive(Subcommand)]
pub enum EventsCmd {
    /// Follow an object's event stream, reconnecting from the last event seen
    Tail(TailArgs),
}

#[derive(Args)]
pub struct TailArgs {
    /// The object path
    pub path: String,
    /// Resume after this event id (digits)
    #[arg(long, value_name = "ID")]
    pub after: Option<String>,
}

#[derive(Subcommand)]
pub enum AdminCmd {
    /// Wipe all tenant state on the server (the operator's clean reset)
    Reset {
        /// Required: this empties the whole store
        #[arg(long)]
        yes: bool,
    },
    /// Take a durable checkpoint of the server's store
    Checkpoint,
    /// Move the verbs and objects one subject owns to another subject
    Reown {
        /// The current owner
        #[arg(long, value_name = "SUBJECT")]
        from: String,
        /// The new owner
        #[arg(long, value_name = "SUBJECT")]
        to: String,
        /// The object path to move
        #[arg(long, value_name = "P")]
        path: Option<String>,
        /// Include everything under the path
        #[arg(long)]
        subtree: bool,
        /// Report what would move and change nothing
        #[arg(long)]
        dry_run: bool,
        /// Do not ask (a real move asks, a dry run does not)
        #[arg(long)]
        yes: bool,
    },
}

async fn gate(cx: &Ctx<'_>, token: &str) -> Result<(), CliError> {
    let doc = read_discovery(cx.client).await?;
    if doc.service.has_feature(token) {
        Ok(())
    } else {
        Err(unsupported(format!(
            "this server does not advertise {token}"
        )))
    }
}

// ---- history -----------------------------------------------------------------------------

/// `unix` as `YYYY-MM-DD HH:MM:SS` in UTC.
fn utc(unix: u64) -> String {
    let days = (unix / 86_400) as i64;
    let rem = unix % 86_400;
    // Civil date from a day count (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn short(h: &str) -> String {
    sanitize_line(&h.chars().take(16).collect::<String>())
}

/// The longest free-text cell shown; a longer one is cut and ends in an ellipsis.
const CELL_MAX: usize = 24;

fn history_table(h: &History) -> String {
    let cell = |s: Option<&str>| {
        let t = sanitize_line(s.unwrap_or("-"));
        if t.chars().count() > CELL_MAX {
            let mut c: String = t.chars().take(CELL_MAX - 1).collect();
            c.push('…');
            c
        } else {
            t
        }
    };
    let mut t = String::from("#  HASH              KIND      BY        WHEN (UTC)\n");
    t.push_str(&format!(
        "0  {:<16}  {:<8}  {:<8}  current{}\n",
        short(h.current_display_hash()),
        cell(h.current_kind.as_deref()),
        cell(h.current_deployed_by.as_deref()),
        h.current_deployed_at_unix
            .map(|u| format!(" since {}", utc(u)))
            .unwrap_or_default()
    ));
    for (i, e) in h.entries.iter().enumerate() {
        t.push_str(&format!(
            "{}  {:<16}  {:<8}  {:<8}  superseded {}\n",
            i + 1,
            short(e.display_hash()),
            cell(e.kind.as_deref()),
            cell(e.deployed_by.as_deref()),
            e.superseded_at_unix
                .map(utc)
                .unwrap_or_else(|| "-".to_string())
        ));
    }
    t
}

async fn read_history(cx: &Ctx<'_>, base: &str) -> Result<(History, Value), CliError> {
    let reply = cx
        .client
        .get(&format!("{base}/history"))
        .await
        .map_err(|e| {
            unsupported_on_absent(
                e,
                "the verb is not there, or the server names its history differently",
            )
        })?;
    let h = History::parse(&reply.body).map_err(|_| {
        CliError::transport(format!(
            "{} did not return a verb history document",
            cx.client.base()
        ))
    })?;
    let v = serde_json::from_slice(&reply.body).unwrap_or(Value::Null);
    Ok((h, v))
}

pub async fn history(cx: &Ctx<'_>, a: &HistoryArgs) -> Result<(), CliError> {
    let base = route_url_path(&a.route).map_err(CliError::usage)?;
    gate(cx, "verb-history").await?;
    let (h, doc) = read_history(cx, &base).await?;
    if cx.json {
        print_json(&doc);
    } else {
        out(&history_table(&h));
    }
    Ok(())
}

// ---- rollback ----------------------------------------------------------------------------

/// `--to` is a row number (1-3 digits) or a hash prefix (4 or more hex digits); anything else
/// is refused before a request is made.
fn check_to_form(to: &str) -> Result<(), CliError> {
    let digits = to.bytes().all(|b| b.is_ascii_digit());
    let ok = !to.is_empty()
        && ((to.len() <= 3 && digits)
            || (to.len() >= 4 && to.bytes().all(|b| b.is_ascii_hexdigit())));
    if ok {
        Ok(())
    } else {
        Err(CliError::usage(format!(
            "--to {}: that is not a row number (1 to 3 digits) or a hash prefix (4 or more hex digits) from `restact history`",
            sanitize_line(to)
        )))
    }
}

pub async fn rollback(cx: &Ctx<'_>, a: &RollbackArgs) -> Result<(), CliError> {
    let base = route_url_path(&a.route).map_err(CliError::usage)?;
    if !a.yes {
        need_terminal(format!(
            "refusing to roll back {} without confirmation: pass --yes when stdin is not a terminal",
            sanitize_line(&a.route)
        ))?;
    }
    check_to_form(&a.to)?;
    gate(cx, "verb-history").await?;
    // The code tag is read first, so any change after it makes the rollback a 412.
    let code = cx.client.get(&format!("{base}/code")).await.map_err(|e| {
        unsupported_on_absent(
            e,
            "the verb is not there, or the server names its code differently",
        )
    })?;
    let etag = code.etag.filter(|t| !t.is_empty()).ok_or_else(|| {
        unsupported("the server sent no ETag for the verb's code (it should advertise verb-conditional-requests), and rollback needs the code ETag for its race check")
    })?;
    header_ok("ETag", &etag)
        .map_err(|_| CliError::transport("the server sent an ETag restact cannot send back"))?;
    let (h, _) = read_history(cx, &base).await?;
    let entry = h.resolve(&a.to).map_err(|e| {
        let why = match e {
            TargetError::OutOfRange => "there is no such row; `restact history` lists the versions",
            TargetError::Ambiguous => "that hash prefix fits more than one version; type more of it, or use the row number from `restact history`",
            TargetError::Unknown => {
                "that is not a row number or a hash prefix of 4 or more digits from `restact history`"
            }
            TargetError::Current => "that is the current version, which is already live",
        };
        CliError::usage(format!("--to {}: {why}", sanitize_line(&a.to)))
    })?;
    if !a.yes {
        ask(
            &format!(
                "Roll {} back to {}?",
                sanitize_line(&a.route),
                short(entry.display_hash())
            ),
            "not confirmed; nothing was rolled back",
        )?;
    }
    let body = serde_json::to_vec(&entry.rollback_body()).unwrap_or_default();
    let reply = cx
        .client
        .request(
            "POST",
            &format!("{base}/rollback"),
            Opts {
                headers: vec![
                    ("Content-Type", "application/json".to_string()),
                    ("If-Match", etag),
                ],
                body: Some(body),
                ..Default::default()
            },
        )
        .await
        .map_err(|mut e| {
            if e.status == Some(412) {
                e.message.push_str(
                    "; the verb's code changed since it was read, so nothing was rolled back. Run `restact history` and try again",
                );
            }
            unsupported_on_absent(e, "the verb is not there, or the server names rollback differently")
        })?;
    if cx.json {
        print_json(&json!({
            "route": a.route,
            "rolledBackTo": entry.display_hash(),
            "status": reply.status,
        }));
    } else {
        out(&format!(
            "rolled {} back to {}\n",
            sanitize_line(&a.route),
            short(entry.display_hash())
        ));
    }
    Ok(())
}

// ---- admin -------------------------------------------------------------------------------

/// The server's JSON answer, else a small document naming the status.
fn reply_json(body: &[u8], status: u16) -> Value {
    serde_json::from_slice(body)
        .unwrap_or_else(|_| json!({ "status": status, "bytes": body.len() }))
}

async fn admin_post(
    cx: &Ctx<'_>,
    path: &str,
    body: Option<Vec<u8>>,
) -> Result<(u16, Value), CliError> {
    let headers = if body.is_some() {
        vec![("Content-Type", "application/json".to_string())]
    } else {
        Vec::new()
    };
    let reply = cx
        .client
        .request("POST", path, Opts { headers, body, ..Default::default() })
        .await?;
    Ok((reply.status, reply_json(&reply.body, reply.status)))
}

pub async fn admin(cx: &Ctx<'_>, c: &AdminCmd) -> Result<(), CliError> {
    match c {
        AdminCmd::Reset { yes } => {
            if !yes {
                return Err(CliError::usage(
                    "admin reset empties the whole store: pass --yes (it is never asked on a terminal)",
                ));
            }
            gate(cx, "admin-reset").await?;
            let (_, v) = admin_post(cx, "/admin/reset", None).await?;
            if cx.json {
                print_json(&v);
            } else {
                out("reset\n");
            }
            Ok(())
        }
        AdminCmd::Checkpoint => {
            gate(cx, "admin-checkpoint").await?;
            let (_, v) = admin_post(cx, "/admin/checkpoint", None).await?;
            if cx.json {
                print_json(&v);
            } else {
                let snap = v
                    .get("snapshot")
                    .and_then(Value::as_str)
                    .map(sanitize_line)
                    .unwrap_or_else(|| "(unnamed)".to_string());
                let ms = v
                    .get("durationMs")
                    .and_then(Value::as_u64)
                    .map(|m| format!(" ({m} ms)"))
                    .unwrap_or_default();
                out(&format!("checkpoint {snap}{ms}\n"));
            }
            Ok(())
        }
        AdminCmd::Reown {
            from,
            to,
            path,
            subtree,
            dry_run,
            yes,
        } => {
            if !dry_run && !yes {
                need_terminal(format!(
                    "refusing to move ownership from {} to {} without confirmation: pass --yes when stdin is not a terminal, or --dry-run to see the plan",
                    sanitize_line(from),
                    sanitize_line(to)
                ))?;
            }
            gate(cx, "admin-reown").await?;
            if !dry_run && !yes {
                ask(
                    &format!(
                        "Move what {} owns{} to {}?",
                        sanitize_line(from),
                        path.as_deref()
                            .map(|p| format!(" under {}", sanitize_line(p)))
                            .unwrap_or_default(),
                        sanitize_line(to)
                    ),
                    "not confirmed; nothing was moved",
                )?;
            }
            let mut b = serde_json::Map::new();
            b.insert("from".into(), json!(from));
            b.insert("to".into(), json!(to));
            if let Some(p) = path {
                b.insert("path".into(), json!(p));
            }
            b.insert("subtree".into(), json!(subtree));
            b.insert("dryRun".into(), json!(dry_run));
            let body = serde_json::to_vec(&Value::Object(b)).unwrap_or_default();
            let (_, v) = admin_post(cx, "/admin/reown", Some(body)).await?;
            if cx.json {
                print_json(&v);
            } else {
                out(&reown_plan(&v, *dry_run));
            }
            Ok(())
        }
    }
}

fn reown_plan(v: &Value, dry_run: bool) -> String {
    let s = |k: &str| sanitize_line(v.get(k).and_then(Value::as_str).unwrap_or("-"));
    let dry = v.get("dryRun").and_then(Value::as_bool).unwrap_or(dry_run);
    let mut t = format!(
        "{} from {} to {}, path {}{}\n",
        if dry {
            "plan (nothing changed)"
        } else {
            "moved"
        },
        s("from"),
        s("to"),
        s("path"),
        if v.get("subtree").and_then(Value::as_bool).unwrap_or(false) {
            " (subtree)"
        } else {
            ""
        }
    );
    t.push_str(&format!(
        "objects: {}\n",
        v.get("objects").and_then(Value::as_u64).unwrap_or(0)
    ));
    let verbs = v
        .get("verbs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    t.push_str(&format!("verbs: {}\n", verbs.len()));
    for e in verbs.iter().take(100) {
        let flag = |k: &str, label: &str| {
            if e.get(k).and_then(Value::as_bool).unwrap_or(false) {
                format!("  {label}")
            } else {
                String::new()
            }
        };
        t.push_str(&format!(
            "  {}{}{}{}\n",
            sanitize_line(e.get("route").and_then(Value::as_str).unwrap_or("?")),
            flag("runsAsCleared", "runs-as cleared"),
            flag("invokerCleared", "invoker cleared"),
            flag("paused", "paused")
        ));
    }
    if verbs.len() > 100 {
        t.push_str(&format!(
            "  ... and {} more (see --json)\n",
            verbs.len() - 100
        ));
    }
    if let Some(sk) = v.get("skipped").and_then(Value::as_object) {
        for (k, n) in sk {
            let n = match n {
                Value::String(x) => x.clone(),
                other => other.to_string(),
            };
            t.push_str(&format!(
                "skipped {}: {}\n",
                sanitize_line(k),
                sanitize_line(&n)
            ));
        }
    }
    t
}

// ---- events tail -------------------------------------------------------------------------

/// The longest `--after` accepted.
const MAX_AFTER: usize = 40;
/// Reconnect delay when the server named none, and its bounds.
const DEFAULT_RETRY_MS: u64 = 1000;
const MIN_RETRY_MS: u64 = 100;
const MAX_RETRY_MS: u64 = 30_000;
/// Connections in a row that fail, or close at once, before the tail gives up.
const MAX_BARREN: u32 = 5;
/// A connection that lasts this long without a byte still counts as healthy.
const QUIET_OK: Duration = Duration::from_millis(500);

fn write_stdout(s: &str) -> bool {
    let mut o = std::io::stdout().lock();
    o.write_all(s.as_bytes()).and_then(|()| o.flush()).is_ok()
}

fn event_line(json: bool, id: Option<&str>, event: &str, data: &str) -> String {
    if json {
        format!(
            "{}\n",
            json_text(&json!({ "id": id, "event": event, "data": data }), false)
        )
    } else {
        format!(
            "{}  {}  {}\n",
            sanitize_line(id.unwrap_or("-")),
            sanitize_line(event),
            sanitize_text(data)
        )
    }
}

pub async fn events_tail(cx: &Ctx<'_>, a: &TailArgs) -> Result<(), CliError> {
    let r = tokio::select! {
        r = tail_inner(cx, a) => r,
        _ = tokio::signal::ctrl_c() => Err(CliError::new(exit::INTERRUPTED, "interrupted")),
    };
    match r {
        Err(mut e) if cx.json && e.exit != exit::INTERRUPTED => {
            write_stdout(&format!("{}\n", json_text(&e.envelope(), false)));
            e.reported = true;
            Err(e)
        }
        other => other,
    }
}

async fn tail_inner(cx: &Ctx<'_>, a: &TailArgs) -> Result<(), CliError> {
    if a.path.contains(':') {
        return Err(CliError::usage(format!(
            "{}: events tail follows an object path; a verb route (with a `:`) has no event topic",
            sanitize_line(&a.path)
        )));
    }
    let path = data_url_path(&a.path).map_err(CliError::usage)?;
    if let Some(after) = &a.after {
        if after.is_empty() || after.len() > MAX_AFTER || !after.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(CliError::usage("--after takes an event id made of digits"));
        }
    }
    gate(cx, "event-subscriptions").await?;
    let idle = Duration::from_secs(cx.timeout_secs);
    let cap = usize::try_from(cx.max_bytes).unwrap_or(usize::MAX);
    let mut cursor: Option<String> = a.after.clone();
    let mut retry_ms = DEFAULT_RETRY_MS;
    let mut barren: u32 = 0;
    let mut first = true;
    let mut opened = false;
    loop {
        if !first {
            let backoff = retry_ms
                .saturating_mul(1u64 << barren.min(5))
                .min(MAX_RETRY_MS);
            tokio::time::sleep(Duration::from_millis(backoff)).await;
        }
        first = false;
        let mut headers = vec![("Accept", "text/event-stream".to_string())];
        if let Some(c) = &cursor {
            if header_ok("Last-Event-ID", c).is_err() {
                return Err(CliError::new(
                    exit::FAILED,
                    "the server sent an event id restact cannot send back",
                ));
            }
            headers.push(("Last-Event-ID", c.clone()));
        }
        let mut resp = match cx
            .client
            .open_stream(&path, &headers, idle, is_event_stream, "text/event-stream")
            .await
        {
            Ok(r) => r,
            Err(e) if e.exit == exit::TRANSPORT && opened => {
                barren += 1;
                if barren >= MAX_BARREN {
                    return Err(e);
                }
                continue;
            }
            Err(e) => return Err(e),
        };
        opened = true;
        let mut parser = SseParser::new(cap);
        let mut delivered = false;
        let started = std::time::Instant::now();
        loop {
            match tokio::time::timeout(idle, resp.chunk()).await {
                Err(_) => {
                    return Err(CliError::transport(format!(
                        "no data from the server for {} s (--timeout)",
                        cx.timeout_secs
                    )))
                }
                Ok(Err(_)) | Ok(Ok(None)) => break,
                Ok(Ok(Some(chunk))) => {
                    let events = parser.feed(&chunk).map_err(|SseError::EventTooLarge| {
                        CliError::transport(format!(
                            "an event is larger than --max-bytes ({} bytes)",
                            cx.max_bytes
                        ))
                    })?;
                    // Only a printed event counts; a frame that just moves the cursor does not.
                    delivered |= !events.is_empty();
                    for ev in events {
                        if !write_stdout(&event_line(
                            cx.json,
                            ev.id.as_deref(),
                            &ev.event,
                            &ev.data,
                        )) {
                            return Ok(());
                        }
                    }
                    if let Some(id) = parser.last_event_id() {
                        cursor = Some(id.to_string());
                    }
                    if let Some(r) = parser.retry_ms() {
                        retry_ms = r.clamp(MIN_RETRY_MS, MAX_RETRY_MS);
                    }
                }
            }
        }
        // A stream that stayed open (the server ends each one after its maximum lifetime) is
        // healthy even when it was quiet. Comment bytes alone do not count.
        if delivered || started.elapsed() >= QUIET_OK {
            barren = 0;
        } else {
            barren += 1;
            if barren >= MAX_BARREN {
                return Err(CliError::transport(
                    "the server keeps closing the event stream without sending anything",
                ));
            }
        }
    }
}
