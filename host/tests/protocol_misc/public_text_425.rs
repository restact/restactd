//! restact#425: design-record ids (`ADR-0030` and friends) stay in code comments. They do not
//! reach a reader of the host's output: boot lines, fatal and warning lines, the output of a
//! `restactd` subcommand, or an RFC 9457 problem body.
//!
//! Black-box against the real binary. Each table row names a substring the output must carry,
//! so a row whose trigger stops firing (a renamed variable, a changed default) fails loudly
//! instead of passing because nothing was printed.
//!
//! Run with `cargo test -p restactd --test protocol_misc -- public_text_425::`.

use crate::drained;
use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const SECRET: &str = "public-text-425-secret-0123456789abcdef-xyz";
const MOUNT: &str = "ws/{ws}/secrets/{name}";
const PREFIX: &str = "ws/{ws}/connectors";

/// True when `s` carries a design-record id such as `ADR-0030`.
fn adr_ids(s: &str) -> Vec<String> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 8 <= b.len() {
        if &b[i..i + 4] == b"ADR-" && b[i + 4..i + 8].iter().all(u8::is_ascii_digit) {
            let start = i.saturating_sub(40);
            let end = (i + 60).min(b.len());
            out.push(String::from_utf8_lossy(&b[start..end]).replace('\n', " "));
            i += 8;
        } else {
            i += 1;
        }
    }
    out
}

fn assert_no_adr(what: &str, text: &str) {
    let hits = adr_ids(text);
    assert!(hits.is_empty(), "{what}: output carries {} design-record id(s):\n  {}", hits.len(), hits.join("\n  "));
}

/// A clean command: no RESTACT_*/OTEL_* variable from the surrounding shell leaks in.
fn base_cmd() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for (k, _) in std::env::vars() {
        if k.starts_with("RESTACT_") || k.starts_with("OTEL_") {
            c.env_remove(k);
        }
    }
    c.stdin(Stdio::null());
    c
}

type Log = drained::Log;

/// A boot's name, its environment and how often the line is printed.
type BootLine<'a> = (&'a str, Vec<(&'a str, &'a str)>, usize);

fn text(l: &Log) -> String {
    String::from_utf8_lossy(&l.lock().unwrap()).into_owned()
}

struct Proc {
    child: KillOnDrop,
    stdout: Log,
    stderr: Log,
    stdout_reader: Option<std::thread::JoinHandle<()>>,
    stderr_reader: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Proc {
    fn spawn(env: &[(&str, &str)]) -> Proc {
        let mut c = base_cmd();
        for (k, v) in env {
            c.env(k, v);
        }
        let mut child = c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn_owned().expect("spawn restactd");
        let (stdout, stdout_reader) = drained::spawn_reader(child.stdout.take().unwrap());
        let (stderr, stderr_reader) = drained::spawn_reader(child.stderr.take().unwrap());
        Proc { child, stdout, stderr, stdout_reader, stderr_reader }
    }

    fn both(&self) -> String {
        format!("{}\n{}", text(&self.stdout), text(&self.stderr))
    }

    /// Wait for the boot line; the port the OS chose. Panics with both streams if it never comes.
    fn serving_port(&mut self) -> u16 {
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(line) = text(&self.stdout).lines().find(|l| l.starts_with("REST:ACT host on http://")) {
                let port = line.rsplit(':').next().and_then(|t| t.parse::<u16>().ok()).expect("port in boot line");
                return port;
            }
            if let Some(st) = self.child.try_wait().unwrap() {
                panic!("restactd exited ({st}) before serving:\n{}", self.both());
            }
            assert!(Instant::now() < end, "restactd did not serve in 60s:\n{}", self.both());
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    /// Serve until the output carries every line in `wants` (bounded: a missing one is left for the
    /// caller's assertion to name), then stop the host and read both pipes to EOF. EOF follows every
    /// line the host wrote, so a check that something is absent sees all of it.
    fn stopped_output(&mut self, wants: &[&str]) -> String {
        let _ = self.serving_port();
        let end = Instant::now() + Duration::from_secs(30);
        while !wants.iter().all(|w| self.both().contains(w)) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        drained::finish(&mut self.stdout_reader, &self.stdout, "stdout");
        drained::finish(&mut self.stderr_reader, &self.stderr, "stderr");
        self.both()
    }

    /// Wait for the process to exit on its own; its exit code and both streams.
    fn exit(&mut self, what: &str) -> (Option<i32>, String) {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(st) = self.child.try_wait().unwrap() {
                drained::finish(&mut self.stdout_reader, &self.stdout, "stdout");
                drained::finish(&mut self.stderr_reader, &self.stderr, "stderr");
                return (st.code(), self.both());
            }
            assert!(
                Instant::now() < end,
                "{what}: restactd did not refuse in 20s (the trigger no longer fires):\n{}",
                self.both()
            );
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

/// A 0700 directory holding an empty 0600 secrets file; returns (tempdir guard, `file:` URL).
#[cfg(unix)]
fn secrets_file(mode_file: u32, mode_dir: u32) -> (tempfile::TempDir, String) {
    use std::os::unix::fs::PermissionsExt;
    let d = private_tempdir::private_tempdir();
    let p = d.path().join("secrets.json");
    std::fs::write(&p, "{}").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode_file)).unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(mode_dir)).unwrap();
    let url = format!("file:{}", p.display());
    (d, url)
}

fn repo_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

// ---- boot output --------------------------------------------------------------------------------

struct BootCase {
    name: &'static str,
    env: Vec<(String, String)>,
    /// Substrings the output must carry: proof the mode under test printed its extra lines.
    expect: &'static [&'static str],
}

fn s(k: &str, v: &str) -> (String, String) {
    (k.to_string(), v.to_string())
}

#[cfg(unix)]
fn no_boot_mode_prints_a_design_record_id() {
    let spec = repo_root().join("openapi/examples/library.openapi.yaml");
    let spec = spec.to_str().unwrap().to_string();
    let (_sd, secrets_url) = secrets_file(0o600, 0o700);
    let (_sd2, secrets_url2) = secrets_file(0o600, 0o700);
    let (_sd3, secrets_url3) = secrets_file(0o600, 0o700);

    let cases: Vec<BootCase> = vec![
        BootCase {
            name: "stock",
            env: vec![],
            expect: &["object binding:", "accessor dispatch:", "lifecycle hooks:", "mcp facet:", "schedules:"],
        },
        BootCase {
            name: "auth, implicit binding warning",
            env: vec![s("RESTACT_JWT_SECRET", SECRET), s("RESTACT_OBJECT_BINDING", "implicit")],
            expect: &["RESTACT_OBJECT_BINDING=implicit"],
        },
        BootCase {
            name: "unrecognized object binding",
            env: vec![s("RESTACT_OBJECT_BINDING", "bogus")],
            expect: &["RESTACT_OBJECT_BINDING='bogus'"],
        },
        BootCase {
            name: "host allowlist off and cors null warnings",
            env: vec![s("RESTACT_ALLOWED_HOSTS", "*"), s("RESTACT_CORS_ALLOW_ORIGIN", "null")],
            expect: &["RESTACT_ALLOWED_HOSTS=*", "RESTACT_CORS_ALLOW_ORIGIN"],
        },
        BootCase { name: "mcp on", env: vec![s("RESTACT_MCP", "1")], expect: &["mcp facet: on"] },
        BootCase {
            name: "admin reset, reown, checkpoint and interval",
            env: vec![
                s("RESTACT_JWT_SECRET", SECRET),
                s("RESTACT_ADMIN_RESET", "sub:ops"),
                s("RESTACT_ADMIN_REOWN", "sub:ops"),
                s("RESTACT_ADMIN_CHECKPOINT", "sub:ops"),
                s("RESTACT_CHECKPOINT_INTERVAL_SECS", "3600"),
            ],
            expect: &["admin reset: on", "admin reown: on", "admin checkpoint: on", "interval checkpoints:"],
        },
        BootCase {
            name: "refused reown matcher",
            env: vec![s("RESTACT_JWT_SECRET", SECRET), s("RESTACT_ADMIN_REOWN", "public")],
            expect: &["RESTACT_ADMIN_REOWN='public' refused"],
        },
        BootCase {
            name: "ancestor-creation guard on",
            env: vec![s("RESTACT_JWT_SECRET", SECRET), s("RESTACT_POLICY_INHERITANCE", "1")],
            expect: &["ancestor-creation guard: on"],
        },
        BootCase {
            name: "operator openapi base",
            env: vec![s("RESTACT_OPENAPI_SPEC", &spec)],
            expect: &["openapi: merging operator base spec"],
        },
        BootCase {
            name: "secrets file backend",
            env: vec![s("RESTACT_SECRETS_URL", &secrets_url), s("RESTACT_SECRETS_MOUNT", MOUNT)],
            expect: &["secrets: file backend"],
        },
        BootCase {
            name: "mediated egress",
            env: vec![
                s("RESTACT_JWT_SECRET", SECRET),
                s("RESTACT_POLICY_INHERITANCE", "1"),
                s("RESTACT_SECRETS_URL", &secrets_url2),
                s("RESTACT_SECRETS_MOUNT", MOUNT),
                s("RESTACT_EGRESS_ALLOW", "example.com:443"),
                s("RESTACT_EGRESS_CONNECTOR_PREFIX", PREFIX),
            ],
            expect: &["mediated egress: on"],
        },
        BootCase {
            name: "mediated egress, loopback acknowledged",
            env: vec![
                s("RESTACT_JWT_SECRET", SECRET),
                s("RESTACT_POLICY_INHERITANCE", "1"),
                s("RESTACT_SECRETS_URL", &secrets_url3),
                s("RESTACT_SECRETS_MOUNT", MOUNT),
                s("RESTACT_EGRESS_ALLOW", "localhost:9"),
                s("RESTACT_EGRESS_ALLOW_LOOPBACK", "1"),
                s("RESTACT_EGRESS_CONNECTOR_PREFIX", PREFIX),
            ],
            expect: &["RESTACT_EGRESS_ALLOW_LOOPBACK", "mediated egress: on"],
        },
    ];

    let mut failures = Vec::new();
    for c in cases {
        let data = private_tempdir::private_tempdir();
        let mut env: Vec<(&str, &str)> =
            vec![("RESTACT_BIND", "127.0.0.1:0"), ("RESTACT_DATA_DIR", data.path().to_str().unwrap())];
        env.extend(c.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        let mut p = Proc::spawn(&env);
        let out = p.stopped_output(c.expect);
        for want in c.expect {
            assert!(out.contains(want), "{}: the mode did not print {want:?}; output:\n{out}", c.name);
        }
        let hits = adr_ids(&out);
        if !hits.is_empty() {
            failures.push(format!("{}: {} id(s)\n    {}", c.name, hits.len(), hits.join("\n    ")));
        }
    }
    assert!(failures.is_empty(), "boot output carries design-record ids:\n  {}", failures.join("\n  "));
}

#[cfg(unix)]
fn isolation_process_boot_prints_no_design_record_id() {
    let data = private_tempdir::private_tempdir();
    let mut p = Proc::spawn(&[
        ("RESTACT_BIND", "127.0.0.1:0"),
        ("RESTACT_DATA_DIR", data.path().to_str().unwrap()),
        ("RESTACT_ISOLATION", "process"),
    ]);
    let out = p.stopped_output(&["isolation: per-request worker process", "coordinator:"]);
    assert!(out.contains("isolation: per-request worker process"), "the mode did not print its isolation line:\n{out}");
    assert!(out.contains("coordinator:"), "the mode did not print its coordinator line:\n{out}");
    assert_no_adr("isolation=process boot", &out);
}

// ---- fatal refusals ------------------------------------------------------------------------------

struct Refusal {
    name: &'static str,
    env: Vec<(String, String)>,
    /// A substring the refusal must carry, so a trigger that stops refusing fails the row.
    expect: &'static str,
}

#[cfg(unix)]
fn no_fatal_startup_refusal_carries_a_design_record_id() {
    let (_g1, perms_loose) = secrets_file(0o644, 0o700);
    let (_g2, dir_writable) = secrets_file(0o600, 0o777);
    let (_g3, ok_secrets) = secrets_file(0o600, 0o700);

    let mut rows: Vec<Refusal> = vec![
        Refusal {
            name: "governed creation without policy inheritance",
            env: vec![s("RESTACT_GOVERNED_CREATION", "1")],
            expect: "RESTACT_GOVERNED_CREATION",
        },
        Refusal {
            name: "allowed hosts with * combined with a name",
            env: vec![s("RESTACT_ALLOWED_HOSTS", "*,example.com")],
            expect: "cannot be combined",
        },
        Refusal {
            name: "non-loopback bind without an allowlist",
            env: vec![s("RESTACT_BIND", "0.0.0.0:0")],
            expect: "RESTACT_ALLOWED_HOSTS",
        },
        Refusal {
            name: "non-loopback bind with no authentication",
            env: vec![s("RESTACT_BIND", "0.0.0.0:0"), s("RESTACT_ALLOWED_HOSTS", "localhost")],
            expect: "RESTACT_ALLOW_UNAUTHENTICATED_BIND",
        },
        Refusal {
            name: "unauthenticated-bind switch that is not a boolean",
            env: vec![s("RESTACT_ALLOW_UNAUTHENTICATED_BIND", "please")],
            expect: "RESTACT_ALLOW_UNAUTHENTICATED_BIND",
        },
        Refusal {
            name: "egress allow without a secrets mount",
            env: vec![s("RESTACT_EGRESS_ALLOW", "example.com:443"), s("RESTACT_EGRESS_CONNECTOR_PREFIX", PREFIX)],
            expect: "RESTACT_SECRETS_MOUNT",
        },
        Refusal {
            name: "egress allow without a connector prefix",
            env: vec![
                s("RESTACT_EGRESS_ALLOW", "example.com:443"),
                s("RESTACT_SECRETS_URL", &ok_secrets),
                s("RESTACT_SECRETS_MOUNT", MOUNT),
            ],
            expect: "RESTACT_EGRESS_CONNECTOR_PREFIX",
        },
        Refusal {
            name: "egress allow entry that is not a destination",
            env: vec![
                s("RESTACT_EGRESS_ALLOW", "not a host!"),
                s("RESTACT_SECRETS_URL", &ok_secrets),
                s("RESTACT_SECRETS_MOUNT", MOUNT),
                s("RESTACT_EGRESS_CONNECTOR_PREFIX", PREFIX),
            ],
            expect: "RESTACT_EGRESS_ALLOW entry",
        },
        Refusal {
            name: "egress loopback entry without the acknowledgement",
            env: vec![
                s("RESTACT_EGRESS_ALLOW", "127.0.0.1:9"),
                s("RESTACT_SECRETS_URL", &ok_secrets),
                s("RESTACT_SECRETS_MOUNT", MOUNT),
                s("RESTACT_EGRESS_CONNECTOR_PREFIX", PREFIX),
            ],
            expect: "RESTACT_EGRESS_ALLOW_LOOPBACK",
        },
        Refusal {
            name: "secrets url without a mount",
            env: vec![s("RESTACT_SECRETS_URL", &ok_secrets)],
            expect: "RESTACT_SECRETS_URL",
        },
        Refusal {
            name: "secrets url with an unknown scheme",
            env: vec![s("RESTACT_SECRETS_URL", "ftp://vault.internal/secret"), s("RESTACT_SECRETS_MOUNT", MOUNT)],
            expect: "RESTACT_SECRETS_URL",
        },
        Refusal {
            name: "secrets file looser than 0600",
            env: vec![s("RESTACT_SECRETS_URL", &perms_loose), s("RESTACT_SECRETS_MOUNT", MOUNT)],
            expect: "looser than 0600",
        },
        Refusal {
            name: "secrets file in a writable directory",
            env: vec![s("RESTACT_SECRETS_URL", &dir_writable), s("RESTACT_SECRETS_MOUNT", MOUNT)],
            expect: "writable",
        },
    ];

    // An http(s) secrets URL selects the OpenBao backend. A default build cannot serve it.
    #[cfg(not(feature = "openbao"))]
    rows.push(Refusal {
        name: "openbao url on a build without the feature",
        env: vec![s("RESTACT_SECRETS_URL", "https://vault.internal/secret"), s("RESTACT_SECRETS_MOUNT", MOUNT)],
        expect: "without the `openbao` Cargo feature",
    });
    // These three reach the OpenBao URL checks, so they need `--features openbao`.
    #[cfg(feature = "openbao")]
    rows.extend([
        Refusal {
            name: "secrets url with userinfo",
            env: vec![s("RESTACT_SECRETS_URL", "https://u:p@vault.internal/secret"), s("RESTACT_SECRETS_MOUNT", MOUNT)],
            expect: "carries userinfo",
        },
        Refusal {
            name: "secrets url with a query",
            env: vec![s("RESTACT_SECRETS_URL", "https://vault.internal/secret?x=1"), s("RESTACT_SECRETS_MOUNT", MOUNT)],
            expect: "query string or fragment",
        },
        Refusal {
            name: "openbao url without a token file",
            env: vec![s("RESTACT_SECRETS_URL", "https://vault.internal/secret"), s("RESTACT_SECRETS_MOUNT", MOUNT)],
            expect: "RESTACT_SECRETS_TOKEN_FILE is not set",
        },
    ]);

    let mut failures = Vec::new();
    for r in rows {
        let data = private_tempdir::private_tempdir();
        let mut env: Vec<(&str, &str)> =
            vec![("RESTACT_BIND", "127.0.0.1:0"), ("RESTACT_DATA_DIR", data.path().to_str().unwrap())];
        env.extend(r.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        let mut p = Proc::spawn(&env);
        let (code, out) = p.exit(r.name);
        assert_eq!(code, Some(1), "{}: expected a startup refusal (exit 1), got {code:?}:\n{out}", r.name);
        assert!(out.contains(r.expect), "{}: the refusal did not name {:?}; output:\n{out}", r.name, r.expect);
        let hits = adr_ids(&out);
        if !hits.is_empty() {
            failures.push(format!("{}: {} id(s)\n    {}", r.name, hits.len(), hits.join("\n    ")));
        }
    }
    assert!(failures.is_empty(), "startup refusals carry design-record ids:\n  {}", failures.join("\n  "));
}

// ---- subcommand output ---------------------------------------------------------------------------

fn run_cmd(args: &[&str], data: &Path, extra: &[(&str, &str)]) -> Output {
    let mut c = base_cmd();
    c.args(args).env("RESTACT_DATA_DIR", data);
    for (k, v) in extra {
        c.env(k, v);
    }
    c.output().expect("spawn restactd")
}

fn combined(o: &Output) -> String {
    format!("{}\n{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

fn restactd_help_and_usage_errors_carry_no_design_record_id() {
    let argv: &[&[&str]] = &[
        &["--help"],
        &["healthcheck", "--help"],
        &["checkpoint", "--help"],
        &["restore", "--help"],
        &["reown", "--help"],
        &["audit", "--help"],
        &["audit", "ancestry", "--help"],
        &["token", "--help"],
        &["token", "mint", "--help"],
        // Usage errors print the usage block, not the long help.
        &["reown"],
        &["restore"],
        &["audit", "bogus"],
        &["token", "mint"],
    ];
    let mut failures = Vec::new();
    for args in argv {
        let d = private_tempdir::private_tempdir();
        let o = run_cmd(args, &d.path().join("must-not-exist"), &[("RESTACT_BIND", "not-an-address")]);
        let out = combined(&o);
        assert!(!out.trim().is_empty(), "{args:?}: no output at all (exit {:?})", o.status.code());
        let hits = adr_ids(&out);
        if !hits.is_empty() {
            failures.push(format!("{args:?}: {} id(s)\n    {}", hits.len(), hits.join("\n    ")));
        }
    }
    assert!(failures.is_empty(), "restactd help or usage text carries design-record ids:\n  {}", failures.join("\n  "));
}

fn audit_ancestry_output_carries_no_design_record_id() {
    // Without authentication the ancestor-creation guard is off, so the audit prints its one
    // explanatory note; that note is the user-facing line under test.
    // The audit reads an existing store root, so a host boots once on the directory to make one.
    let d = private_tempdir::private_tempdir();
    {
        let mut h = Proc::spawn(&[("RESTACT_BIND", "127.0.0.1:0"), ("RESTACT_DATA_DIR", d.path().to_str().unwrap())]);
        let _ = h.serving_port();
        let _ = h.child.kill();
        let _ = h.child.wait();
    }
    let o = run_cmd(&["audit", "ancestry"], d.path(), &[]);
    let out = combined(&o);
    assert_eq!(o.status.code(), Some(0), "audit ancestry on an empty store should succeed:\n{out}");
    assert!(out.contains("ancestry-audit: note:"), "the guard-off note was not printed:\n{out}");
    assert!(out.contains("ancestry-audit: done"), "the done line was not printed:\n{out}");
    assert_no_adr("audit ancestry", &out);
}

fn restactd_checkpoint_refusal_carries_no_design_record_id() {
    // No server is listening on the loopback port 1, so the command refuses with its own text.
    let d = private_tempdir::private_tempdir();
    let o = run_cmd(&["checkpoint"], d.path(), &[("RESTACT_BIND", "127.0.0.1:1"), ("RESTACT_JWT_SECRET", SECRET)]);
    let out = combined(&o);
    assert!(!o.status.success(), "checkpoint against nothing should fail:\n{out}");
    assert!(!out.trim().is_empty(), "checkpoint refused silently");
    assert_no_adr("checkpoint refusal", &out);
}

// ---- HTTP problem bodies -------------------------------------------------------------------------

fn http(port: u16, req: &str) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(req.as_bytes()).unwrap();
    let mut buf = Vec::new();
    let _ = s.read_to_end(&mut buf);
    let raw = String::from_utf8_lossy(&buf).into_owned();
    let status = raw.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    let body = raw.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default();
    (status, body)
}

fn mint(sub: &str) -> String {
    let o = base_cmd()
        .args(["token", "mint", "--sub", sub])
        .env("RESTACT_JWT_SECRET", SECRET)
        .env("RESTACT_BIND", "not-an-address")
        .output()
        .expect("mint");
    assert!(o.status.success(), "token mint failed: {}", combined(&o));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

#[cfg(unix)]
fn problem_bodies_carry_no_design_record_id() {
    let data = private_tempdir::private_tempdir();
    let (_sg, secrets_url) = secrets_file(0o600, 0o700);
    let mut p = Proc::spawn(&[
        ("RESTACT_BIND", "127.0.0.1:0"),
        ("RESTACT_DATA_DIR", data.path().to_str().unwrap()),
        ("RESTACT_JWT_SECRET", SECRET),
        ("RESTACT_POLICY_INHERITANCE", "1"),
        ("RESTACT_SECRETS_URL", &secrets_url),
        ("RESTACT_SECRETS_MOUNT", MOUNT),
    ]);
    let port = p.serving_port();
    let tok = mint("alice");

    // (name, request, expected status, a substring that proves the intended refusal fired)
    let cases: Vec<(&str, String, u16, &str)> = vec![
        (
            "forged Host header",
            "GET /act HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n".to_string(),
            403,
            "RESTACT_ALLOWED_HOSTS",
        ),
        (
            "cross-origin unsafe request",
            format!(
                "PUT /act/probe HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://evil.example\r\n\
                 Authorization: Bearer {tok}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            ),
            403,
            "RESTACT_CORS_ALLOW_ORIGIN",
        ),
        (
            "binary PUT on a secrets mount path",
            format!(
                "PUT /act/ws/w1/secrets/s1 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {tok}\r\n\
                 Content-Type: application/octet-stream\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc"
            ),
            0,
            "secrets mount",
        ),
    ];
    let mut failures = Vec::new();
    for (name, req, want_status, proof) in cases {
        let (status, body) = http(port, &req);
        assert!(status >= 400, "{name}: expected a refusal, got {status}: {body}");
        if want_status != 0 {
            assert_eq!(status, want_status, "{name}: {body}");
        }
        assert!(body.contains(proof), "{name}: the intended refusal did not fire (status {status}); body: {body}");
        let hits = adr_ids(&body);
        if !hits.is_empty() {
            failures.push(format!("{name}: {} id(s) in a {status} body\n    {}", hits.len(), hits.join("\n    ")));
        }
    }
    assert!(failures.is_empty(), "problem bodies carry design-record ids:\n  {}", failures.join("\n  "));
}

const READ_DEFAULT_LINE: &str = "objects: a new object is readable by its owner only; $policy.read shares it, and inherit [\"read\"] on a folder shares what is below it";

/// With sign-in configured one stdout line states who reads a new object; without it, none.
fn boot_states_who_reads_a_new_object() {
    let auth = ("RESTACT_JWT_SECRET", SECRET);
    let cases: [BootLine; 5] = [
        ("no sign-in", vec![], 0),
        ("strict binding", vec![auth], 1),
        ("implicit binding", vec![auth, ("RESTACT_OBJECT_BINDING", "implicit")], 1),
        ("folder rules on", vec![auth, ("RESTACT_POLICY_INHERITANCE", "1")], 1),
        (
            "implicit binding, folder rules on",
            vec![auth, ("RESTACT_OBJECT_BINDING", "implicit"), ("RESTACT_POLICY_INHERITANCE", "1")],
            1,
        ),
    ];
    for (name, extra, want) in cases {
        let data = private_tempdir::private_tempdir();
        let mut env: Vec<(&str, &str)> =
            vec![("RESTACT_BIND", "127.0.0.1:0"), ("RESTACT_DATA_DIR", data.path().to_str().unwrap())];
        env.extend(extra);
        let mut p = Proc::spawn(&env);
        let out = p.stopped_output(&["ancestor-creation guard:"]);
        assert!(out.contains("ancestor-creation guard:"), "{name}: the boot posture was not captured:\n{out}");
        let stdout = text(&p.stdout);
        let found = stdout.lines().filter(|l| *l == READ_DEFAULT_LINE).count();
        assert_eq!(found, want, "{name}: stdout:\n{stdout}");
        assert_eq!(out.matches("a new object is readable by").count(), want, "{name}: both streams:\n{out}");
    }
}

#[cfg(unix)]
#[test]
fn public_text_425_batch_01() {
    batch!(
        no_boot_mode_prints_a_design_record_id,
        isolation_process_boot_prints_no_design_record_id,
        no_fatal_startup_refusal_carries_a_design_record_id,
    );
}

#[cfg(unix)]
#[test]
fn public_text_425_batch_02() {
    batch!(problem_bodies_carry_no_design_record_id,);
}

#[test]
fn public_text_425_batch_03() {
    batch!(
        restactd_help_and_usage_errors_carry_no_design_record_id,
        audit_ancestry_output_carries_no_design_record_id,
        restactd_checkpoint_refusal_carries_no_design_record_id,
        boot_states_who_reads_a_new_object,
    );
}
