//! `restactd checkpoint` (restact#522, ADR-0125): a verified snapshot of the filesystem store.
//!
//! With the data directory free the command copies the store artifacts itself, under the
//! directory lock (the offline path). With a server holding it, the command asks that server
//! (`POST /admin/checkpoint` on the loopback form of `RESTACT_BIND`), so the endpoint's gate,
//! authentication and events all apply, then verifies what the server wrote. Diagnostics are the
//! caller's to print: this module returns the result or a [`Failure`].

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::healthcheck::{targets, Failure};
use crate::datadir_lock::{acquire_offline, FlockProbe, OfflineRefusal};
use crate::store::{copy_store_root, verify_store_root, PAGE_TOKEN_KEY_FILE, STORE_ARTIFACTS};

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
/// in-memory host with nothing durable. Nothing connects to a database. The directory must exist:
/// taking the lock would otherwise create it.
pub(super) fn data_dir(what: &str) -> Result<PathBuf, Failure> {
    if crate::env_opt("RESTACT_DATABASE_URL").is_some() {
        return Err(if cfg!(feature = "postgres") {
            fail(
                3,
                "PostgreSQL is backed up with its own tools, pg_dump and pg_restore; see docs/operate/storage.md",
            )
        } else {
            // The same refusal the server gives at boot (restact#477), without its `fatal:` prefix.
            fail(
                2,
                "RESTACT_DATABASE_URL is set but this binary was built without the `postgres` feature; use a PostgreSQL build (`make docker-build-pg` or `--features postgres`) or unset RESTACT_DATABASE_URL",
            )
        });
    }
    let Some(dir) = crate::env_opt("RESTACT_DATA_DIR") else {
        return Err(fail(
            2,
            format!("RESTACT_DATA_DIR is not set: an in-memory host has nothing durable to {what}"),
        ));
    };
    let dir = PathBuf::from(dir);
    match std::fs::metadata(&dir) {
        Ok(m) if m.is_dir() => Ok(dir),
        Ok(_) => Err(fail(2, format!("RESTACT_DATA_DIR {} is not a directory", dir.display()))),
        Err(e) => Err(fail(2, format!("RESTACT_DATA_DIR {} cannot be read: {e}", dir.display()))),
    }
}

/// Whether `path` is one of the store artifacts of `data` (or inside one). Both are canonical.
pub(super) fn inside_artifacts(path: &Path, data: &Path) -> bool {
    STORE_ARTIFACTS.iter().chain([PAGE_TOKEN_KEY_FILE].iter()).any(|a| path.starts_with(data.join(a)))
}

/// A path that does not exist yet, resolved through its parent: the parent must exist.
fn resolve_new(flag: &str, path: &Path) -> Result<PathBuf, Failure> {
    let name = path.file_name().ok_or_else(|| fail(2, format!("{flag} {} has no final name", path.display())))?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let parent = std::fs::canonicalize(parent).map_err(|e| {
        fail(2, format!("{flag} {}: the parent directory {} cannot be used: {e}", path.display(), parent.display()))
    })?;
    if !parent.is_dir() {
        return Err(fail(2, format!("{flag} {}: {} is not a directory", path.display(), parent.display())));
    }
    Ok(parent.join(name))
}

/// `--out`: it must not exist (a snapshot never merges into existing files), its parent must, and
/// it must not lie inside the store artifacts. Returns the path to write to.
fn check_out(out: &Path, data: &Path) -> Result<PathBuf, Failure> {
    if std::fs::symlink_metadata(out).is_ok() {
        return Err(fail(2, format!("--out {} already exists", out.display())));
    }
    let resolved = resolve_new("--out", out)?;
    if inside_artifacts(&resolved, data) {
        return Err(fail(2, format!("--out {} lies inside the store artifacts of {}", out.display(), data.display())));
    }
    Ok(resolved)
}

fn now() -> u64 {
    crate::store::now_unix()
}

/// A snapshot name in `dir` the way the server names them, with the first free sequence number.
fn fresh_name(dir: &Path, ts: u64) -> String {
    (0u64..)
        .map(|n| format!("checkpoint-{ts}-{n}"))
        .find(|name| std::fs::symlink_metadata(dir.join(name)).is_err())
        .unwrap_or_else(|| format!("checkpoint-{ts}-0"))
}

pub(super) fn run(args: Args) -> Result<Done, Failure> {
    let timeout = match args.timeout.as_deref().map(|t| super::duration::parse("--timeout", t)).transpose() {
        Ok(t) => t.unwrap_or(DEFAULT_TIMEOUT),
        Err(msg) => return Err(fail(2, msg)),
    };
    let dir = data_dir("checkpoint")?;
    let data = std::fs::canonicalize(&dir).map_err(|e| fail(2, format!("RESTACT_DATA_DIR {}: {e}", dir.display())))?;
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
        Err(e @ OfflineRefusal::Unsupported(_)) => Err(fail(e.exit_code() as u8, e.to_string())),
        Err(e) if e.held_by_command() => Err(fail(6, e.to_string())),
        Err(OfflineRefusal::Busy { .. }) => live(&dir, &args, out, timeout, started),
    }
}

/// The directory is free: copy the artifacts here, under the lock.
fn offline(
    dir: &Path,
    data: &Path,
    out: Option<(PathBuf, PathBuf)>,
    started: Instant,
) -> Result<Done, Failure> {
    let created = now();
    let (shown, dest, retention) = match out {
        Some((shown, resolved)) => (shown, resolved, None),
        None => {
            let ckpt = crate::checkpoint_dir_setting(Some(&dir.to_string_lossy()));
            std::fs::create_dir_all(&ckpt)
                .map_err(|e| fail(1, format!("cannot create the checkpoint directory {}: {e}", ckpt.display())))?;
            let canon = std::fs::canonicalize(&ckpt).unwrap_or_else(|_| ckpt.clone());
            if inside_artifacts(&canon, data) {
                return Err(fail(
                    2,
                    format!("RESTACT_CHECKPOINT_DIR {} lies inside the store artifacts of {}", ckpt.display(), data.display()),
                ));
            }
            let dest = ckpt.join(fresh_name(&ckpt, created));
            (dest.clone(), dest, Some(ckpt))
        }
    };
    copy_store_root(data, &dest).map_err(|e| fail(1, format!("copying the store failed: {e}")))?;
    let finish = || -> Result<(), String> {
        crate::checkpoint::write_stamp(&dest, created, "offline").map_err(|e| format!("cannot stamp the snapshot: {e}"))?;
        verify_store_root(&dest).map_err(|e| format!("the snapshot failed verification: {e}"))
    };
    if let Err(msg) = finish() {
        let _ = std::fs::remove_dir_all(&dest);
        return Err(fail(1, msg));
    }
    if let Some(ckpt) = retention {
        crate::checkpoint::prune_old(&ckpt);
    }
    Ok(Done { snapshot: shown, mode: "offline", duration_ms: started.elapsed().as_millis() })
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
fn detail(resp: ureq::Response) -> String {
    resp.into_string()
        .ok()
        .and_then(|b| serde_json::from_str::<serde_json::Value>(&b).ok())
        .and_then(|v| v.get("detail").and_then(|d| d.as_str()).map(str::to_string))
        .map(|d| format!(": {d}"))
        .unwrap_or_default()
}

/// A server holds the directory: ask it to checkpoint, then verify its snapshot.
fn live(
    dir: &Path,
    args: &Args,
    out: Option<(PathBuf, PathBuf)>,
    timeout: Duration,
    started: Instant,
) -> Result<Done, Failure> {
    let token = if args.token_stdin { Some(read_token()?) } else { None };
    let bind = crate::bind_setting();
    let addrs = targets(&bind)?;
    let agent = ureq::AgentBuilder::new()
        .timeout(timeout)
        .timeout_connect(timeout.min(Duration::from_secs(10)))
        .redirects(0)
        .build();
    let mut answered = None;
    for addr in &addrs {
        let mut req = agent.post(&format!("http://{addr}/admin/checkpoint"));
        if let Some(t) = &token {
            req = req.set("Authorization", &format!("Bearer {t}"));
        }
        match req.send_bytes(b"") {
            Err(ureq::Error::Transport(t)) if t.kind() == ureq::ErrorKind::ConnectionFailed => continue,
            other => {
                answered = Some(other);
                break;
            }
        }
    }
    let Some(answer) = answered else {
        return Err(fail(
            5,
            format!(
                "a server holds data directory {} but nothing answers at {bind:?} (RESTACT_BIND, probed on loopback)",
                dir.display()
            ),
        ));
    };
    let resp = match answer {
        Ok(r) => r,
        Err(ureq::Error::Status(code @ (401 | 403), r)) => {
            return Err(fail(4, format!("the server refused the credential (HTTP {code}){}", detail(r))))
        }
        Err(ureq::Error::Status(404, _)) => {
            return Err(fail(
                3,
                "the server has no checkpoint endpoint: set RESTACT_ADMIN_CHECKPOINT on it, or stop it and run the command again for an offline snapshot",
            ))
        }
        Err(ureq::Error::Status(code, r)) => {
            return Err(fail(1, format!("the server answered HTTP {code}{}", detail(r))))
        }
        Err(e) => {
            return Err(fail(
                1,
                format!("the checkpoint request failed: {e}; the server may still finish it and will announce it on @host/checkpoint"),
            ))
        }
    };
    let body: serde_json::Value = resp
        .into_string()
        .ok()
        .and_then(|b| serde_json::from_str(&b).ok())
        .ok_or_else(|| fail(1, "the server's answer was not JSON"))?;
    let name = body
        .get("snapshot")
        .and_then(|n| n.as_str())
        .filter(|n| n.starts_with("checkpoint-") && !n.contains(['/', '\\']) && !n.contains(".."))
        .ok_or_else(|| fail(1, "the server's answer names no usable snapshot"))?;
    let snapshot = crate::checkpoint_dir_setting(Some(&dir.to_string_lossy())).join(name);
    if !snapshot.is_dir() {
        return Err(fail(
            1,
            format!(
                "the server wrote snapshot {name}, but {} does not exist here; this command ran with a different environment from the server's (RESTACT_DATA_DIR, RESTACT_CHECKPOINT_DIR)",
                snapshot.display()
            ),
        ));
    }
    verify_store_root(&snapshot).map_err(|e| fail(1, format!("the snapshot failed verification: {e}")))?;
    let created = std::fs::read(snapshot.join("CHECKPOINT.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v.get("createdAt").and_then(|c| c.as_u64()))
        .unwrap_or_else(now);
    let reported = match out {
        None => {
            let _ = crate::checkpoint::write_stamp(&snapshot, created, "live");
            snapshot
        }
        Some((shown, resolved)) => {
            copy_store_root(&snapshot, &resolved).map_err(|e| fail(1, format!("copying the snapshot failed: {e}")))?;
            let finish = || -> Result<(), String> {
                crate::checkpoint::write_stamp(&resolved, created, "live")
                    .map_err(|e| format!("cannot stamp the copy: {e}"))?;
                verify_store_root(&resolved).map_err(|e| format!("the copy failed verification: {e}"))
            };
            if let Err(msg) = finish() {
                let _ = std::fs::remove_dir_all(&resolved);
                return Err(fail(1, msg));
            }
            shown
        }
    };
    Ok(Done { snapshot: reported, mode: "live", duration_ms: started.elapsed().as_millis() })
}
