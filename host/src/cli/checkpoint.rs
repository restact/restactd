//! `restactd checkpoint` (restact#522, ADR-0125): a verified snapshot of the filesystem store.
//!
//! With the data directory free the command copies the store artifacts itself, under the
//! directory lock (the offline path). With a server holding it, the command asks that server
//! (`POST /admin/checkpoint` on the loopback form of `RESTACT_BIND`), so the endpoint's gate,
//! authentication and events all apply, then verifies what the server wrote.
//!
//! A snapshot mirrors the data directory: the store's artifacts under `store/`, the webhook replay
//! log (a parent-only file at the data-directory root) beside it, and the `CHECKPOINT.json` stamp.
//! It never carries `store/page-token.key` or the `identity.key` beside `store/`. Diagnostics are the
//! caller's to print: this module returns the result or a [`Failure`].

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::healthcheck::Failure;
use crate::checkpoint::{remove_stale_partials, write_stamp, PARTIAL_PREFIX};
use crate::datadir_lock::{acquire_offline, one_line, restore_marker_present, FlockProbe, OfflineRefusal};
use crate::store::{
    copy_of_snapshot, copy_snapshot, fs_store_root, old_layout_refusal, resolve_loose, sync_dir, sync_tree,
    under_store_root, verify_snapshot, wipe_unfinished, FORMAT_FILE, STORE_FORMAT, STORE_SUBDIR, WEBHOOK_REPLAY_LOG,
};

/// What the command line asked for.
pub(super) struct Args {
    pub(super) out: Option<PathBuf>,
    pub(super) token_stdin: bool,
    pub(super) timeout: Option<String>,
}

/// A finished checkpoint.
pub(super) struct Done {
    pub(super) snapshot: PathBuf,
    pub(super) mode: &'static str,
    pub(super) duration_ms: u128,
}

/// Longest the live request may take unless `--timeout` says otherwise: a large store takes a while.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15 * 60);

pub(super) fn fail(code: u8, msg: impl Into<String>) -> Failure {
    Failure { code, msg: msg.into() }
}

/// The store decision both commands share: PostgreSQL is backed up with its own tools, a build
/// without PostgreSQL refuses the variable as the server does, and no `RESTACT_DATA_DIR` means an
/// in-memory host with nothing durable. Nothing connects to a database. The directory must exist
/// (taking the lock would otherwise create it) unless `may_be_missing`, which `restore` sets: it
/// creates a missing one.
pub(super) fn data_dir(what: &str, may_be_missing: bool) -> Result<PathBuf, Failure> {
    if crate::env_opt("RESTACT_DATABASE_URL").is_some() {
        return Err(if cfg!(feature = "postgres") {
            fail(3, "PostgreSQL is backed up with its own tools, pg_dump and pg_restore; see docs/operate/storage.md")
        } else {
            // The same refusal the server gives at boot (restact#477), without its `fatal:` prefix.
            fail(2, crate::NO_POSTGRES_MESSAGE)
        });
    }
    let Some(dir) = crate::env_opt("RESTACT_DATA_DIR") else {
        return Err(fail(2, format!("RESTACT_DATA_DIR is not set: an in-memory host has nothing durable to {what}")));
    };
    let dir = PathBuf::from(dir);
    let shown = one_line(&dir.display().to_string());
    match std::fs::metadata(&dir) {
        Ok(m) if m.is_dir() => Ok(dir),
        Ok(_) => Err(fail(2, format!("RESTACT_DATA_DIR {shown} is not a directory"))),
        Err(e) if may_be_missing && e.kind() == std::io::ErrorKind::NotFound => Ok(dir),
        Err(e) => Err(fail(2, format!("RESTACT_DATA_DIR {shown} cannot be read: {e}"))),
    }
}

/// Whether `dir` holds a regular `format.json`: the mark of a filesystem store root. Callers pass the
/// store root (`fs_store_root` of the data directory), not the data directory.
pub(super) fn is_store_root(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(FORMAT_FILE)).map(|m| m.is_file()).unwrap_or(false)
}

/// The checks an offline command makes on a filesystem data directory before it opens the store
/// (ADR-0124 D1's order): the restore marker (exit 1), the old layout (exit 2), a store root this
/// binary reads (exit 2), and the `blobs/` and `state/` directories a server creates on its first
/// open (exit 2), because opening the store would create them. `doing` completes "before ..." in the restore message:
/// "auditing" for the audit, "running reown" for reown. `who` names the command in "creates nothing".
pub(super) fn check_offline_root(dir: &Path, doing: &str, who: &str) -> Result<(), Failure> {
    let name = shown(dir);
    if restore_marker_present(dir) {
        return Err(fail(
            1,
            format!("{name} holds an interrupted restore (RESTORE-IN-PROGRESS.json); finish it with `restactd restore` before {doing}"),
        ));
    }
    if let Some(msg) = old_layout_refusal(dir) {
        return Err(fail(2, msg));
    }
    let store = fs_store_root(dir);
    if !is_store_root(&store) {
        return Err(fail(2, format!("RESTACT_DATA_DIR {name} is not a store root: it is missing, empty or has no {STORE_SUBDIR}/{FORMAT_FILE}")));
    }
    let stamp = std::fs::read_to_string(store.join(FORMAT_FILE))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
    if stamp.as_ref().and_then(|v| v.get("format")).and_then(|f| f.as_str()) != Some(STORE_FORMAT) {
        return Err(fail(2, format!("RESTACT_DATA_DIR {name} holds a {STORE_SUBDIR}/{FORMAT_FILE} that does not name {STORE_FORMAT}, the format this binary reads")));
    }
    for sub in ["blobs", "state"] {
        if !store.join(sub).is_dir() {
            // A failed reset can leave no `state/`; a server start makes it.
            let then = match sub == "state" && wipe_unfinished(&store).unwrap_or(false) {
                true => ". It holds an interrupted reset: start the server once",
                false => "",
            };
            return Err(fail(2, format!("RESTACT_DATA_DIR {name} has no {sub}/ directory, so it is not a complete store; {who} creates nothing{then}")));
        }
    }
    Ok(())
}

/// A path for a message: control characters escaped, so it stays on one line.
pub(super) fn shown(p: &Path) -> String {
    one_line(&p.display().to_string())
}

/// A path that does not exist yet, resolved through its parent: the parent must exist.
fn resolve_new(flag: &str, path: &Path) -> Result<PathBuf, Failure> {
    let name = path.file_name().ok_or_else(|| fail(2, format!("{flag} {} has no final name", shown(path))))?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let parent_arg = parent.to_path_buf();
    let parent = std::fs::canonicalize(parent).map_err(|e| {
        fail(2, format!("{flag} {}: the parent directory {} cannot be used: {e}", shown(path), shown(&parent_arg)))
    })?;
    if !parent.is_dir() {
        return Err(fail(2, format!("{flag} {}: {} is not a directory", shown(path), shown(&parent))));
    }
    Ok(parent.join(name))
}

/// `--out`: it must not exist (a snapshot never merges into existing files), its parent must, and
/// it must not lie under `store/`, the tree workers are granted. Returns the path to write to.
fn check_out(out: &Path, data: &Path) -> Result<PathBuf, Failure> {
    if std::fs::symlink_metadata(out).is_ok() {
        return Err(fail(2, format!("--out {} already exists", shown(out))));
    }
    let resolved = resolve_new("--out", out)?;
    if under_store_root(&resolved, data) {
        return Err(fail(2, format!("--out {} lies inside the store directory of {}", shown(out), shown(data))));
    }
    Ok(resolved)
}

pub(super) fn run(args: Args) -> Result<Done, Failure> {
    let timeout = match args.timeout.as_deref().map(|t| super::duration::parse("--timeout", t)).transpose() {
        Ok(t) => t.unwrap_or(DEFAULT_TIMEOUT),
        Err(msg) => return Err(fail(2, msg)),
    };
    let dir = data_dir("checkpoint", false)?;
    // Before the lock file or anything else is created (ADR-0125 D2): a restore marker, then a
    // directory that is not a store root.
    if restore_marker_present(&dir) {
        return Err(fail(
            1,
            format!(
                "data directory {} holds {}, an interrupted restore; finish or roll it back with `restactd restore --from <snapshot>` first",
                shown(&dir),
                crate::datadir_lock::RESTORE_MARKER
            ),
        ));
    }
    if let Some(msg) = old_layout_refusal(&dir) {
        return Err(fail(2, msg));
    }
    if !is_store_root(&fs_store_root(&dir)) {
        return Err(fail(
            2,
            format!("RESTACT_DATA_DIR {} is not a store root (it has no {STORE_SUBDIR}/{FORMAT_FILE})", shown(&dir)),
        ));
    }
    let data = std::fs::canonicalize(&dir).map_err(|e| fail(2, format!("RESTACT_DATA_DIR {}: {e}", shown(&dir))))?;
    let out = match &args.out {
        Some(o) => Some((o.clone(), check_out(o, &data)?)),
        None => None,
    };
    let started = Instant::now();
    match acquire_offline(&dir, "checkpoint", &FlockProbe) {
        Ok(lock) => {
            let r = offline(&dir, &data, out, started);
            drop(lock);
            r
        }
        Err(OfflineRefusal::Busy { holder: Some(h), .. }) if h == "server" => live(&dir, &args, out, timeout),
        // Any other holder text (`starting`, `stopping`, an offline command, nothing readable) is
        // another holder, never a server to send a bearer to.
        Err(e) => Err(fail(e.exit_code() as u8, e.to_string())),
    }
}

fn now() -> u64 {
    crate::store::now_unix()
}

/// A snapshot name in `dir` the way the server names them, with the first free sequence number.
fn fresh_name(dir: &Path, ts: u64) -> String {
    (0u64..)
        .map(|n| format!("checkpoint-{ts}-{n}"))
        .find(|name| {
            std::fs::symlink_metadata(dir.join(name)).is_err()
                && std::fs::symlink_metadata(dir.join(format!("{PARTIAL_PREFIX}{name}"))).is_err()
        })
        .unwrap_or_else(|| format!("checkpoint-{ts}-0"))
}

/// Where a snapshot is written and what it is called: `dest` takes its name from a rename of
/// `partial`, a sibling in the same directory (ADR-0125 D2).
struct Target {
    shown: PathBuf,
    dest: PathBuf,
    partial: PathBuf,
    /// The checkpoint directory to prune, for a snapshot named by the server's scheme.
    retention: Option<PathBuf>,
}

/// The sibling a `--out` copy is written into.
fn out_target(shown: PathBuf, resolved: PathBuf) -> Target {
    let name = resolved.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let parent = resolved.parent().map(Path::to_path_buf).unwrap_or_default();
    let partial = parent.join(format!(".{name}.partial-{}", std::process::id()));
    Target { shown, dest: resolved, partial, retention: None }
}

/// Copy with `fill`, then stamp, verify, flush and give the snapshot its name. A failure removes
/// the partial directory.
fn publish(
    t: &Target,
    created: u64,
    reason: &str,
    fill: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), Failure> {
    // Create-new: whatever stands at the partial path is not ours to extend or to delete.
    if let Err(e) = std::fs::create_dir(&t.partial) {
        return Err(fail(1, format!("cannot create {}: {e}", shown(&t.partial))));
    }
    let run = || -> Result<(), String> {
        fill(&t.partial)?;
        write_stamp(&t.partial, created, reason).map_err(|e| format!("cannot stamp the snapshot: {e}"))?;
        verify_snapshot(&t.partial).map_err(|e| format!("the snapshot failed verification: {e}"))?;
        sync_tree(&t.partial).map_err(|e| format!("cannot flush the snapshot: {e}"))?;
        std::fs::rename(&t.partial, &t.dest).map_err(|e| format!("cannot name the snapshot: {e}"))?;
        sync_dir(t.dest.parent().unwrap_or(Path::new(".")))
            .map_err(|e| format!("cannot flush the snapshot's directory: {e}"))
    };
    run().map_err(|msg| {
        let _ = std::fs::remove_dir_all(&t.partial);
        fail(1, msg)
    })
}

/// The directory is free: copy the artifacts here, under the lock.
fn offline(dir: &Path, data: &Path, out: Option<(PathBuf, PathBuf)>, started: Instant) -> Result<Done, Failure> {
    // A copy opens no store, so it cannot finish an interrupted reset and waits for a start.
    match wipe_unfinished(&fs_store_root(data)) {
        Ok(false) => {}
        Ok(true) => {
            return Err(fail(
                1,
                format!(
                    "data directory {} holds an interrupted reset: clear what blocks store/state.wiped, if anything (correct permissions, move away a directory inside it, or unmount what is mounted there) and keep the directory itself, then start the server once and run the checkpoint again; a checkpoint through the running server is not refused. A start removes only the remaining object data. To clear verbs, schedules and grants too, run POST /admin/reset, which also deletes everything written since",
                    shown(dir)
                ),
            ));
        }
        Err(e) => return Err(fail(1, format!("cannot read the store in {}: {e}", shown(dir)))),
    }
    let created = now();
    let target = match out {
        Some((shown, resolved)) => out_target(shown, resolved),
        None => {
            let ckpt = crate::checkpoint_dir_setting(Some(&dir.to_string_lossy()));
            // Checked before anything is created: a directory under `store/` would be copied into
            // itself or removed by `wipe_all`, and snapshots would sit inside the tree workers are granted.
            if under_store_root(&resolve_loose(&ckpt), data) {
                return Err(fail(
                    2,
                    format!(
                        "RESTACT_CHECKPOINT_DIR {} lies inside the store directory of {}",
                        shown(&ckpt),
                        shown(data)
                    ),
                ));
            }
            std::fs::create_dir_all(&ckpt)
                .map_err(|e| fail(1, format!("cannot create the checkpoint directory {}: {e}", shown(&ckpt))))?;
            remove_stale_partials(&ckpt);
            let name = fresh_name(&ckpt, created);
            let dest = ckpt.join(&name);
            Target {
                shown: dest.clone(),
                partial: ckpt.join(format!("{PARTIAL_PREFIX}{name}")),
                dest,
                retention: Some(ckpt),
            }
        }
    };
    publish(&target, created, "offline", |p| {
        copy_snapshot(&fs_store_root(data), Some(&data.join(WEBHOOK_REPLAY_LOG)), p)
            .map_err(|e| format!("copying the store failed: {e}"))
    })?;
    if let Some(ckpt) = &target.retention {
        crate::checkpoint::prune_old(ckpt);
    }
    Ok(Done { snapshot: target.shown, mode: "offline", duration_ms: started.elapsed().as_millis() })
}

/// One bearer line from stdin: visible ASCII only, so it can sit in a header.
fn read_token() -> Result<String, Failure> {
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| fail(2, format!("--token-stdin: cannot read stdin: {e}")))?;
    let token = line.trim().to_string();
    if token.is_empty() {
        return Err(fail(2, "--token-stdin: stdin held no token"));
    }
    if !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(fail(2, "--token-stdin: the token must be visible ASCII on one line"));
    }
    Ok(token)
}

/// The problem document's `detail`, when the server sent one.
fn detail(mut resp: ureq::http::Response<ureq::Body>) -> String {
    resp.body_mut()
        .read_to_string()
        .ok()
        .and_then(|b| serde_json::from_str::<serde_json::Value>(&b).ok())
        .and_then(|v| v.get("detail").and_then(|d| d.as_str()).map(str::to_string))
        .map(|d| format!(": {d}"))
        .unwrap_or_default()
}

/// The one address the bearer goes to (ADR-0125 D2): `RESTACT_BIND` must be an IP literal, an
/// unspecified address maps to its loopback, and a host name (`localhost` included) is refused,
/// because a name could resolve to an address another process holds.
fn live_target(bind: &str) -> Result<std::net::SocketAddr, Failure> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    let Ok(addr) = bind.parse::<std::net::SocketAddr>() else {
        return Err(fail(
            2,
            format!(
                "RESTACT_BIND {} is not an IP address and port, and the live path sends the bearer to exactly one address: write 127.0.0.1:PORT or [::1]:PORT",
                one_line(&format!("{bind:?}"))
            ),
        ));
    };
    if addr.port() == 0 {
        return Err(fail(2, "RESTACT_BIND has port 0, so the port to send the request to is not known"));
    }
    let ip = match addr.ip() {
        IpAddr::V4(v4) if v4.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(v6) if v6.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        other => other,
    };
    Ok(std::net::SocketAddr::new(ip, addr.port()))
}

/// True when no connection was made. ureq 3 reports a refused connect and a later read or write
/// failure as the same `Io` error, so an I/O error counts unless its kind can only arise on a
/// connection that was already made (reset, aborted, broken pipe, unexpected end of stream),
/// which is a dropped connection and exit 1.
fn no_connection(e: &ureq::Error) -> bool {
    match e {
        ureq::Error::ConnectionFailed => true,
        ureq::Error::Io(io) => !matches!(
            io.kind(),
            std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::TimedOut
                | std::io::ErrorKind::WouldBlock
        ),
        _ => false,
    }
}

/// Whether an error is the `--timeout` passing (or the socket's own timeout).
fn timed_out(e: &ureq::Error) -> bool {
    match e {
        ureq::Error::Timeout(_) => true,
        ureq::Error::Io(io) => matches!(io.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock),
        _ => false,
    }
}

/// A server holds the directory: ask it to checkpoint, then verify its snapshot.
fn live(dir: &Path, args: &Args, out: Option<(PathBuf, PathBuf)>, timeout: Duration) -> Result<Done, Failure> {
    let token = if args.token_stdin { Some(read_token()?) } else { None };
    let bind = crate::bind_setting();
    let addr = live_target(&bind)?;
    // A 3xx or 4xx/5xx is an answer to map, not an error; no redirect is followed and no proxy
    // variable is read (ureq 3 reads them unless told not to).
    let agent: ureq::Agent = crate::ureq_tls::agent_config()
        .timeout_global(Some(timeout))
        .timeout_connect(Some(timeout.min(Duration::from_secs(10))))
        .max_redirects(0)
        .http_status_as_error(false)
        .proxy(None)
        .build()
        .into();
    // The address may be an IP that ADR-0117's allowlist does not name, so the request says it is
    // for `localhost`; it sends no `Origin`.
    let mut req =
        agent.post(&format!("http://{addr}/admin/checkpoint")).header("Host", &format!("localhost:{}", addr.port()));
    if let Some(t) = &token {
        req = req.header("Authorization", &format!("Bearer {t}"));
    }
    // The clock covers the request, not the lock or the stdin read before it.
    let started = Instant::now();
    let mut resp = match req.send(&b""[..]) {
        Ok(r) => r,
        Err(e) if no_connection(&e) => {
            return Err(fail(
                5,
                format!(
                    "a server holds data directory {} but nothing answers at {addr} (RESTACT_BIND)",
                    shown(dir)
                ),
            ))
        }
        Err(e) if timed_out(&e) || started.elapsed() >= timeout => {
            return Err(fail(
                5,
                "--timeout passed before the server replied; the server will still finish the snapshot and announce it on @host/checkpoint",
            ))
        }
        Err(e) => {
            return Err(fail(
                1,
                format!("the checkpoint request failed: {e}; the server may still finish it and will announce it on @host/checkpoint"),
            ))
        }
    };
    match resp.status().as_u16() {
        200..=299 => {}
        code @ (401 | 403) => {
            return Err(fail(4, format!("the server refused the credential (HTTP {code}){}", detail(resp))))
        }
        404 => {
            return Err(fail(
                3,
                "the server has no checkpoint endpoint: set RESTACT_ADMIN_CHECKPOINT on it, or stop it and run the command again for an offline snapshot",
            ))
        }
        409 => {
            return Err(fail(6, format!("the server is busy with a reset or another checkpoint (HTTP 409){}", detail(resp))))
        }
        code => return Err(fail(1, format!("the server answered HTTP {code}{}", detail(resp)))),
    }
    let body: serde_json::Value = resp
        .body_mut()
        .read_to_string()
        .ok()
        .and_then(|b| serde_json::from_str(&b).ok())
        .ok_or_else(|| fail(1, "the server's answer was not JSON"))?;
    // One path component, so the answer cannot point outside the checkpoint directory.
    let name = body
        .get("snapshot")
        .and_then(|n| n.as_str())
        .filter(|n| !n.is_empty() && *n != "." && *n != ".." && !n.contains(['/', '\\', '\0']))
        .ok_or_else(|| fail(1, "the server's answer names no usable snapshot"))?;
    let snapshot = crate::checkpoint_dir_setting(Some(&dir.to_string_lossy())).join(name);
    if !is_real_dir(&snapshot) {
        return Err(fail(
            1,
            format!(
                "the server wrote snapshot {}, but {} does not exist here; this command ran with a different environment from the server's (RESTACT_DATA_DIR, RESTACT_CHECKPOINT_DIR)",
                one_line(name),
                shown(&snapshot)
            ),
        ));
    }
    verify_snapshot(&snapshot).map_err(|e| fail(1, format!("the snapshot failed verification: {e}")))?;
    let created = std::fs::read(snapshot.join("CHECKPOINT.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v.get("createdAt").and_then(|c| c.as_u64()))
        .unwrap_or_else(now);
    let reported = match out {
        None => {
            // The stamp records how the snapshot was asked for.
            write_stamp(&snapshot, created, "live").map_err(|e| fail(1, format!("cannot stamp the snapshot: {e}")))?;
            snapshot
        }
        Some((shown_out, resolved)) => {
            let target = out_target(shown_out, resolved);
            publish(&target, created, "live", |p| {
                copy_of_snapshot(&snapshot, p).map_err(|e| format!("copying the snapshot failed: {e}"))
            })?;
            target.shown
        }
    };
    Ok(Done { snapshot: reported, mode: "live", duration_ms: started.elapsed().as_millis() })
}

fn is_real_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p).map(|m| m.is_dir()).unwrap_or(false)
}
