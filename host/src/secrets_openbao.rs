//! The OpenBao adapter (ADR-0087 D2, tranche b): the primary documented
//! production [`SecretsBackend`]. Compiled only under the `openbao` Cargo
//! feature — a default build gains zero new dependencies (`ureq` + rustls are
//! already unconditional host dependencies, used today for OIDC JWKS fetch;
//! `secrets.rs::Selection` is what actually gates whether this module is ever
//! reached at runtime).
//!
//! Speaks OpenBao's KV v2 HTTP API (`GET/POST/DELETE /v1/<mount>/data|metadata/<key>`,
//! `GET /v1/auth/token/lookup-self` for the boot `ping()`) — OpenBao is API-compatible
//! with the HashiCorp Vault KV v2 engine it forked from, which is why this reads
//! like a "Vault client": the wire protocol is shared, the implementation and its
//! license (MPL-2.0, Linux Foundation) are not. **Never write `vault`-branded
//! client code or comments here** — see ADR-0087 D2's license paragraph.
//!
//! The backend credential (an OpenBao token) is read from the file named by
//! `RESTACT_SECRETS_TOKEN_FILE` — never inline env — and held only as
//! `Zeroizing<String>`. The same `0600`-or-refuse posture as the file backend's
//! secrets file applies to the token file (`secrets::check_secure_permissions`,
//! reused rather than duplicated).
//!
//! Values are JSON-embedded as base64 under a `value_b64` field (the exact
//! `secrets::base64_encode`/`base64_decode` convention the file backend uses),
//! so the D2b conformance suite's byte-for-byte round trip holds identically on
//! both backends.

use std::io::{self, Read};
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use zeroize::{Zeroize, Zeroizing};

use crate::secrets::{base64_decode, base64_encode, check_secure_permissions, SecretMeta, SecretsBackend};

/// Cap on any single HTTP response body we read (metadata/data/lookup-self are
/// all small) — the `oidc.rs` `MAX_JWKS_BYTES` precedent, sized down: nothing
/// here legitimately exceeds a few KiB.
const MAX_RESPONSE_BYTES: u64 = 1 << 16; // 64 KiB

/// The OpenBao adapter. `base_url` is the scheme+host(:port) portion of
/// `RESTACT_SECRETS_URL` (e.g. `https://vault.internal:8200`); `mount` is
/// everything after the first `/` (e.g. `secret`) — the KV v2 mount name R7
/// derives backend keys under. Not `Debug` (would risk one day printing the
/// token; the trait doesn't require it).
pub struct OpenBaoSecretsBackend {
    base_url: String,
    mount: String,
    token: Zeroizing<String>,
    agent: ureq::Agent,
}

impl OpenBaoSecretsBackend {
    /// Open the adapter: parse `url` into `(base_url, mount)`, read + validate
    /// `token_file` (D3: unset/unreadable/looser-than-0600 is the caller's job to
    /// treat as fatal — this returns `Err` either way, never panics). Performs NO
    /// network I/O — `ping()` is the fail-fast boot check, called separately by
    /// the caller (matching the file backend's `open()`/`ping()` split).
    pub fn open(url: &str, token_file: &str) -> io::Result<Self> {
        let (base_url, mount) = parse_openbao_url(url)?;
        if mount.chars().any(|c| c.is_control() || matches!(c, '?' | '#' | '%'))
            || mount.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "RESTACT_SECRETS_URL='{}' has a mount path that is not a plain run of path segments",
                    crate::telemetry::redact_secrets_url(url)
                ),
            ));
        }
        // ureq 3 dials `http::Uri`'s host; the A1 plaintext WARN reads `url::Url`'s.
        // Dial the `url::Url` origin so both name the same host (restact#502).
        let base_url = url::Url::parse(&base_url)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("RESTACT_SECRETS_URL='{}' is not a valid URL", crate::telemetry::redact_secrets_url(url)),
                )
            })?
            .origin()
            .ascii_serialization();
        let token = read_token_file(token_file)?;
        // Timeouts mirror `oidc.rs`'s `HttpJwksProvider` (the only other blocking
        // `ureq` client in this host): tight enough that a hung backend can't
        // occupy a blocking-pool thread indefinitely.
        //
        // F1 round 3 item 1: never follow a redirect. Every request here
        // carries `X-Vault-Token` (a CUSTOM header, so ureq 2's redirect
        // logic never strips it -- only `content-length`/`cookie`/
        // `authorization` ever are, `ureq-2.12.1/src/unit.rs:216-224`), so a
        // followed redirect would resend the real backend token to whatever
        // `Location` says, including a host never named in
        // `RESTACT_SECRETS_URL`. A fixed, operator-configured OpenBao
        // address has no legitimate need to redirect; every call below
        // (put, meta, resolve, delete, ping) refuses a status outside its
        // own allowlist via `require_status` (F1 round 4, R3-I1) —
        // fail-closed, never a silently-followed second hop that leaks the
        // token, and never a redirect response merely accepted because
        // nothing checked its status.
        let agent: ureq::Agent = crate::ureq_tls::agent_config()
            .max_redirects(0)
            // ureq 3 reads `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` by default; ureq 2 never did.
            .proxy(None)
            .timeout_connect(Some(Duration::from_secs(3)))
            .timeout_global(Some(Duration::from_secs(15)))
            .build()
            .into();
        Ok(Self { base_url, mount, token, agent })
    }

    fn data_url(&self, key: &str) -> io::Result<String> {
        self.key_url("data", key)
    }

    fn metadata_url(&self, key: &str) -> io::Result<String> {
        self.key_url("metadata", key)
    }

    /// Whether the adapter can address `key` at all. A key with an empty, `.` or `..`
    /// segment, or with a control character, is refused: URL parsing drops tab, CR and LF
    /// instead of encoding them and resolves dot segments, so such a key could name a
    /// different path than the one written.
    fn key_addressable(key: &str) -> bool {
        !key.chars().any(char::is_control) && !key.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
    }

    /// The request URL for `key` under `kind` (`data` / `metadata`), each segment pushed
    /// individually so `/`, `%`, `?`, `#`, `\`, space, controls and non-ASCII are
    /// percent-encoded and OpenBao's single decode yields exactly the key. A key that is not
    /// addressable (see `key_addressable`) is refused.
    fn key_url(&self, kind: &str, key: &str) -> io::Result<String> {
        let invalid = |msg: &'static str| io::Error::new(io::ErrorKind::InvalidInput, msg);
        if !Self::key_addressable(key) {
            return Err(invalid(
                "openbao: the secret key has an empty or relative path segment or a control character",
            ));
        }
        let mut url = url::Url::parse(&self.base_url).map_err(|_| invalid("openbao: the request URL is not valid"))?;
        {
            let mut segs = url.path_segments_mut().map_err(|_| invalid("openbao: the request URL is not valid"))?;
            segs.clear().push("v1");
            for seg in self.mount.split('/').filter(|s| !s.is_empty()) {
                segs.push(seg);
            }
            segs.push(kind);
            for seg in key.split('/') {
                segs.push(seg);
            }
        }
        Ok(url.into())
    }

    /// The `url::Url` serialization of a fixed request URL: the string ureq 3 dials, so
    /// path encoding matches what ureq 2 (which used `url::Url`) put on the wire.
    fn dial_url(&self, raw: String) -> io::Result<String> {
        url::Url::parse(&raw)
            .map(String::from)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "openbao: the request URL is not valid"))
    }

    /// Read + size-cap a response body as a UTF-8 string (the `oidc.rs::fetch`
    /// pattern) — avoids depending on `ureq`'s optional `json` Cargo feature for
    /// `Response::into_json`, keeping the feature surface this crate compiles
    /// exactly what `Cargo.toml` already declares.
    fn read_body(resp: ureq::http::Response<ureq::Body>) -> io::Result<String> {
        let mut body = String::new();
        resp.into_body().into_reader().take(MAX_RESPONSE_BYTES).read_to_string(&mut body).map_err(io::Error::other)?;
        Ok(body)
    }
}

/// F1 round 4 (R3-I1): the one status-allowlist helper every call below
/// applies. With `.redirects(0)` on the agent (round 3), ureq 2 returns a 3xx
/// as `Ok`, not `Err` — only status >= 400 is ever an `Err` from ureq's own
/// logic. Without this EXPLICIT check, a redirect response whose body merely
/// happens to parse (or a delete/put's response body, which is never even
/// read) would be silently accepted as success. `allowed` differs per call —
/// `resolve`/`meta`/`ping` take 200 only; `delete`/`put` take 200 OR 204,
/// OpenBao's normal write/purge-success shape, so a blanket `!= 200` would
/// wrongly refuse a legitimate 204. Never echoes the response body, the
/// token, or the URL's userinfo — only the numeric status and the allowlist.
fn require_status(resp: &ureq::http::Response<ureq::Body>, allowed: &[u16], action: &str) -> io::Result<()> {
    if allowed.contains(&resp.status().as_u16()) {
        return Ok(());
    }
    let wanted = allowed.iter().map(u16::to_string).collect::<Vec<_>>().join(" or ");
    Err(io::Error::other(format!(
        "openbao: unexpected status {} {action} (expected {wanted}; redirects are not \
         followed, so a 3xx here means the configured RESTACT_SECRETS_URL is not the final \
         address)",
        resp.status().as_u16()
    )))
}

impl SecretsBackend for OpenBaoSecretsBackend {
    fn put(&self, key: &str, value: &[u8]) -> io::Result<SecretMeta> {
        let mut value_b64 = Zeroizing::new(base64_encode(value));
        let mut body_json = Zeroizing::new(
            serde_json::to_vec(&serde_json::json!({"data": {"value_b64": value_b64.as_str()}}))
                .map_err(io::Error::other)?,
        );
        value_b64.zeroize();
        let result = self
            .agent
            .post(&self.data_url(key)?)
            .header("X-Vault-Token", self.token.as_str())
            .header("Content-Type", "application/json")
            .send(&body_json[..])
            .map_err(|e| map_ureq_err(e, &self.base_url));
        body_json.zeroize();
        let resp = result?;
        require_status(&resp, &[200, 204], "writing a secret")?;
        // The write response echoes only {"data":{"version":N,...}} — re-read the
        // authoritative metadata (birth + rotation timestamps, current version)
        // rather than trust two independently-shaped success bodies to agree.
        self.meta(key)?.ok_or_else(|| {
            io::Error::other(
                "openbao: put succeeded but a metadata read-back immediately after \
                 found nothing (unexpected — possible backend inconsistency)",
            )
        })
    }

    fn meta(&self, key: &str) -> io::Result<Option<SecretMeta>> {
        // Nothing can exist at a key this adapter cannot address.
        if !Self::key_addressable(key) {
            return Ok(None);
        }
        let resp = match self.agent.get(&self.metadata_url(key)?).header("X-Vault-Token", self.token.as_str()).call() {
            Ok(r) => r,
            Err(ureq::Error::StatusCode(404)) => return Ok(None),
            Err(e) => return Err(map_ureq_err(e, &self.base_url)),
        };
        require_status(&resp, &[200], "reading a secret's metadata")?;
        let body = Self::read_body(resp)?;
        let parsed: KvMetadataResponse = serde_json::from_str(&body).map_err(map_openbao_parse_err)?;
        let data = parsed.data;
        let current_key = data.current_version.to_string();
        let current_created = data.versions.get(&current_key).map(|v| v.created_time.clone()).ok_or_else(|| {
            io::Error::other(format!(
                "openbao: metadata response for current_version={} has no matching \
                     entry in its own versions map (unexpected shape)",
                data.current_version
            ))
        })?;
        // Version "1"'s created_time is the secret's birth — stable across every
        // later rotation (the D2b `created_at is birth-only` contract). Falls back
        // to the current version's own timestamp only in the defensive case where
        // version 1 was individually destroyed out-of-band (this adapter's own
        // `delete` always purges everything, so that never happens through it).
        let birth_created =
            data.versions.get("1").map(|v| v.created_time.clone()).unwrap_or_else(|| current_created.clone());
        Ok(Some(SecretMeta {
            version: data.current_version,
            created_at_unix: parse_rfc3339_to_unix(&birth_created)?,
            updated_at_unix: parse_rfc3339_to_unix(&current_created)?,
        }))
    }

    fn delete(&self, key: &str) -> io::Result<()> {
        // Nothing can exist at a key this adapter cannot address.
        if !Self::key_addressable(key) {
            return Ok(());
        }
        // The METADATA delete (not the versioned soft-delete) — a full purge of
        // every version, matching R5's "purge" semantics. Idempotent: OpenBao
        // itself returns success deleting an absent key, and a 404 is treated
        // the same way here defensively (a crashed half-delete completes on retry).
        let resp = match self.agent.delete(&self.metadata_url(key)?).header("X-Vault-Token", self.token.as_str()).call()
        {
            Ok(r) => r,
            Err(ureq::Error::StatusCode(404)) => return Ok(()),
            Err(e) => return Err(map_ureq_err(e, &self.base_url)),
        };
        require_status(&resp, &[200, 204], "deleting a secret")
    }

    fn resolve(&self, key: &str) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        // Nothing can exist at a key this adapter cannot address.
        if !Self::key_addressable(key) {
            return Ok(None);
        }
        let resp = match self.agent.get(&self.data_url(key)?).header("X-Vault-Token", self.token.as_str()).call() {
            Ok(r) => r,
            Err(ureq::Error::StatusCode(404)) => return Ok(None),
            Err(e) => return Err(map_ureq_err(e, &self.base_url)),
        };
        require_status(&resp, &[200], "reading a secret")?;
        let body = Self::read_body(resp)?;
        let parsed: KvDataReadResponse = serde_json::from_str(&body).map_err(map_openbao_parse_err)?;
        // `data.data` is JSON `null` for a soft-deleted version; this adapter never
        // produces that state (delete() always fully purges), but treat it as
        // absent defensively rather than erroring.
        let Some(inner) = parsed.data.data else {
            return Ok(None);
        };
        let mut value_b64 =
            Zeroizing::new(inner.get("value_b64").and_then(|v| v.as_str()).map(str::to_string).ok_or_else(|| {
                io::Error::other(
                    "openbao: stored secret is missing its value_b64 field \
                         (unexpected shape — was this key written by something \
                         other than this adapter?)",
                )
            })?);
        let bytes = base64_decode(&value_b64).map_err(io::Error::other);
        value_b64.zeroize();
        Ok(Some(Zeroizing::new(bytes?)))
    }

    fn ping(&self) -> io::Result<()> {
        // An AUTHENTICATED round-trip (ADR-0087 D3) that needs no KV-mount ACL
        // grant beyond the default "read own token" every OpenBao token has —
        // so `ping()` validates network reachability + token validity without
        // assuming anything about how narrowly the token's policy is scoped to
        // the configured mount.
        let url = format!("{}/v1/auth/token/lookup-self", self.base_url);
        let resp =
            self.agent.get(&self.dial_url(url.clone())?).header("X-Vault-Token", self.token.as_str()).call().map_err(
                |e| match e {
                    ureq::Error::StatusCode(_) => map_ureq_err(e, &self.base_url),
                    // A refused connection's text does not name the address. Only the operator reads this one, so it
                    // can; `map_ureq_err` also feeds a 503 `detail` any caller can read, so it must not.
                    other => io::Error::other(format!(
                        "openbao: {}: {}",
                        crate::telemetry::redact_secrets_url(&url),
                        crate::telemetry::redact_secrets_url_in(&other.to_string(), &self.base_url)
                    )),
                },
            )?;
        require_status(&resp, &[200], "the boot ping")
    }

    fn label(&self) -> &'static str {
        "openbao"
    }
}

// ---------------------------------------------------------------------------
// URL / token-file parsing.
// ---------------------------------------------------------------------------

/// Split `RESTACT_SECRETS_URL` into `(base_url, mount)`. The KV v2 mount name is
/// everything after the host — R7: "for OpenBao, the KV v2 key under the mount
/// named in RESTACT_SECRETS_URL". `RESTACT_SECRETS_MOUNT` (the OTHER env var) is
/// a distinct thing entirely — the mediated object-path pattern (D4, tranche c) —
/// and is not consulted here.
fn parse_openbao_url(url: &str) -> io::Result<(String, String)> {
    // ADR-0100 D10: every error path below quotes the
    // operator's URL back at them; `redacted` is a display-only copy so a
    // `RESTACT_SECRETS_URL` with an embedded `user:password@` never reaches
    // an error message (and, transitively, `open_openbao_backend`'s "cannot
    // open" fatal line in `secrets.rs`, which quotes `e`'s `Display`). The
    // real `url` is left untouched for the actual scheme/host/mount split —
    // this is a logging fix, not a change to what gets parsed or connected.
    //
    // ADR-0100 D10: `redact_secrets_url` (not
    // plain `redact_url`) so a query string riding along `url` (e.g. a
    // mount-less `http://host:8200?tok=...`) never rides into one of this
    // function's own error messages either.
    let redacted = crate::telemetry::redact_secrets_url(url);
    let (scheme, rest) = if let Some(r) = url.strip_prefix("https://") {
        ("https://", r)
    } else if let Some(r) = url.strip_prefix("http://") {
        ("http://", r)
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("RESTACT_SECRETS_URL='{redacted}' has an unrecognized scheme (expected http:// or https://)"),
        ));
    };
    let slash = rest.find('/').ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "RESTACT_SECRETS_URL='{redacted}' must include the KV v2 mount path after the \
                 host, e.g. https://vault.internal:8200/secret"
            ),
        )
    })?;
    let host = &rest[..slash];
    let mount = rest[slash + 1..].trim_matches('/');
    if host.is_empty() || mount.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "RESTACT_SECRETS_URL='{redacted}' must include both a host and the KV v2 mount \
                 path, e.g. https://vault.internal:8200/secret"
            ),
        ));
    }
    Ok((format!("{scheme}{host}"), mount.to_string()))
}

/// Read + validate the OpenBao token file (D3: the SAME `0600`-or-refuse posture
/// as the file backend's secrets file — reuses `check_secure_permissions` rather
/// than a second copy of that check).
fn read_token_file(path: &str) -> io::Result<Zeroizing<String>> {
    check_secure_permissions(Path::new(path))?;
    let mut raw = Zeroizing::new(std::fs::read(path)?);
    let token = Zeroizing::new(
        String::from_utf8(std::mem::take(&mut *raw))
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{path} (RESTACT_SECRETS_TOKEN_FILE) is not valid UTF-8"),
                )
            })?
            .trim()
            .to_string(),
    );
    if token.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{path} (RESTACT_SECRETS_TOKEN_FILE) is empty"),
        ));
    }
    Ok(token)
}

/// The rustls error behind a failed handshake: ureq hands it on inside the I/O error of the read that met it.
fn rustls_error(e: &ureq::Error) -> Option<&rustls::Error> {
    match e {
        ureq::Error::Rustls(e) => Some(e),
        ureq::Error::Io(e) => e.get_ref()?.downcast_ref(),
        _ => None,
    }
}

/// Map a `ureq` error from a live OpenBao call to an `io::Error` fit to reach
/// stderr AND, via `InvokeError::Unavailable`, an HTTP 503 `detail` seen by
/// any caller, so it never names the backend's address. ADR-0100 D10:
/// - a status error's response BODY is operator/OpenBao-controlled content
///   (e.g. a policy-engine error naming an internal path) that this adapter
///   has no business echoing to an arbitrary invoker; replaced with the HTTP
///   status code plus a short FIXED class, never the body text itself.
/// - a certificate for another host makes rustls name both hosts, so that one
///   gets a fixed text.
/// - any other error may quote a URL, so the userinfo, query and fragment of
///   one are removed.
fn map_ureq_err(e: ureq::Error, base_url: &str) -> io::Error {
    use rustls::CertificateError::{NotValidForName, NotValidForNameContext};
    if let Some(rustls::Error::InvalidCertificate(NotValidForName | NotValidForNameContext { .. })) = rustls_error(&e) {
        return io::Error::other("openbao: the certificate is not valid for the configured host");
    }
    match e {
        ureq::Error::StatusCode(code) => {
            io::Error::other(format!("openbao: status={code} ({})", openbao_status_class(code)))
        }
        other => io::Error::other(format!(
            "openbao: {}",
            crate::telemetry::redact_secrets_url_in(&other.to_string(), base_url)
        )),
    }
}

/// Map a `serde_json::Error` from parsing a 200-body OpenBao response
/// to an
/// `io::Error` fit to reach the same two destinations `map_ureq_err`'s
/// errors reach (stderr, and an anonymous caller's HTTP 503 `detail`). A
/// `Category::Data` error (a wrong-typed field, e.g. `current_version` sent
/// as a string) Displays the offending 200-body SCALAR verbatim -- content a
/// non-conformant server or proxy controls, not this adapter -- so it is
/// replaced with a shape-only, position-only message, the same S-1 pattern
/// `oidc.rs::fetch`'s JWKS parse arm and `pg/store.rs::map_deployment_row_err`
/// use. Every other category (`Syntax`/`Eof`) never quotes input scalars, so
/// those keep serde's own text.
fn map_openbao_parse_err(e: serde_json::Error) -> io::Error {
    if e.classify() == serde_json::error::Category::Data {
        io::Error::other(format!("openbao: unexpected response shape at line {} column {}", e.line(), e.column()))
    } else {
        io::Error::other(format!("openbao: malformed response: {e}"))
    }
}

/// A short, fixed class name for an OpenBao HTTP status — never the response
/// body, which may quote policy paths or other operator-controlled content.
fn openbao_status_class(code: u16) -> &'static str {
    match code {
        403 => "permission denied",
        404 => "not found",
        503 => "sealed",
        500..=599 => "server error",
        _ => "request denied",
    }
}

// ---------------------------------------------------------------------------
// KV v2 response shapes (only the fields this adapter reads).
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct KvMetadataResponse {
    data: KvMetadataData,
}

#[derive(Deserialize)]
struct KvMetadataData {
    current_version: u64,
    versions: std::collections::BTreeMap<String, KvVersionMeta>,
}

#[derive(Deserialize)]
struct KvVersionMeta {
    created_time: String,
}

#[derive(Deserialize)]
struct KvDataReadResponse {
    data: KvDataReadData,
}

#[derive(Deserialize)]
struct KvDataReadData {
    /// `null` for a soft-deleted version; the object under it holds our own
    /// `value_b64` field alongside whatever else, so parsed generically.
    data: Option<serde_json::Map<String, serde_json::Value>>,
}

// ---------------------------------------------------------------------------
// RFC3339 (OpenBao/Vault always emits UTC `...Z` timestamps) → Unix seconds.
// Hand-rolled rather than a new dependency (`chrono`/`time` are not in this
// tree): the input shape is fixed by the API we're parsing, and the calendar
// math is the well-known Howard Hinnant `days_from_civil` algorithm (public
// domain), ~10 lines, with unit tests pinning known values.
// ---------------------------------------------------------------------------

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let mp = (m + 9) % 12; // [0, 11]
    let doy = (153 * mp + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146097 + doe - 719468
}

/// Parse `YYYY-MM-DDTHH:MM:SS[.fraction]Z` to Unix seconds (fraction truncated —
/// `SecretMeta` timestamps are second-resolution, matching the file backend's
/// `store::now_unix()`).
fn parse_rfc3339_to_unix(s: &str) -> io::Result<u64> {
    // ADR-0100 D10: `s` is a
    // 200-body scalar a non-conformant server or proxy controls -- never
    // echoed, matching `map_openbao_parse_err`'s shape-only sibling.
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "openbao: not a valid RFC3339 UTC timestamp");
    let s = s.strip_suffix('Z').ok_or_else(bad)?;
    let (date, time) = s.split_once('T').ok_or_else(bad)?;
    let mut date_parts = date.splitn(3, '-');
    let y: i64 = date_parts.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
    let mo: i64 = date_parts.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
    let d: i64 = date_parts.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
    // Strip fractional seconds, if any.
    let time = time.split('.').next().ok_or_else(bad)?;
    let mut time_parts = time.splitn(3, ':');
    let hh: i64 = time_parts.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
    let mm: i64 = time_parts.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
    let ss: i64 = time_parts.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
    let days = days_from_civil(y, mo, d);
    let secs = days * 86400 + hh * 3600 + mm * 60 + ss;
    u64::try_from(secs).map_err(|_| bad())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::test_support::TlsListener;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};
    use std::thread;

    // --- ADR-0100 hardening fix round 1 (I-2, 2026-09-28): map_ureq_err's
    // Transport arm, guarded DIRECTLY -- I-2 flagged
    // this redaction as unguarded once I-1 makes it impossible to construct
    // a live boot with a query/fragment/userinfo in RESTACT_SECRETS_URL at
    // all (I-1 refuses it at the front door, before any network call). This
    // exercises the real function against a real `ureq::Error::Transport`
    // (a closed local port), bypassing that front door entirely, so the
    // redaction itself stays guarded. -----------------------------------

    /// The module's test-side HTTP agent. ureq 3 reads `*_PROXY` by default, so go direct
    /// (restact#1045).
    fn test_agent() -> ureq::Agent {
        ureq::Agent::config_builder().proxy(None).timeout_connect(Some(Duration::from_secs(2))).build().into()
    }

    #[test]
    fn map_ureq_err_transport_arm_never_leaks_userinfo_query_or_fragment() {
        // Held (bound, never listening) through the dial: the port refuses and no other test gets it.
        let reserved = crate::tests::test_support::ClosedPort::bind();
        let closed = reserved.port();
        let base_url = format!("http://u:SENTINELPW@127.0.0.1:{closed}");
        let dial_url = format!("{base_url}/secret?tok=SENTINELQ#SENTINELF");
        let agent = test_agent();
        let err = agent.get(&dial_url).call().expect_err("a closed port must fail to connect");
        let io_err = map_ureq_err(err, &base_url);
        let msg = io_err.to_string();
        assert!(!msg.contains("SENTINELPW"), "userinfo leaked: {msg:?}");
        assert!(!msg.contains("SENTINELQ"), "query token leaked: {msg:?}");
        assert!(!msg.contains("SENTINELF"), "fragment leaked: {msg:?}");
    }

    /// rustls names the dialed host when the certificate is for another; a caller may read this text.
    #[test]
    fn map_ureq_err_never_names_the_host_of_a_certificate_mismatch() {
        // A real handshake failure carries the rustls error the mapping looks for.
        let origin = TlsListener::start("localhost");
        let agent: ureq::Agent = crate::ureq_tls::agent_config().proxy(None).build().into();
        let real = agent.get(&format!("https://localhost:{}/", origin.port)).call().expect_err("self-signed");
        assert!(rustls_error(&real).is_some(), "a handshake failure is not recognised: {real:?}");

        let mismatch = rustls::Error::InvalidCertificate(rustls::CertificateError::NotValidForNameContext {
            expected: rustls::pki_types::ServerName::try_from("vault.internal").unwrap(),
            presented: vec!["DnsName(\"other.internal\")".into()],
        });
        for e in [ureq::Error::Rustls(mismatch.clone()), ureq::Error::Io(io::Error::other(mismatch))] {
            assert!(e.to_string().contains("vault.internal"), "control: rustls names the host");
            let text = map_ureq_err(e, "https://vault.internal:8200").to_string();
            assert!(!text.contains("internal"), "a host name reached the mapped error: {text}");
            assert_eq!(text, "openbao: the certificate is not valid for the configured host");
        }
    }

    /// restact#1045: the test agents in this module must go direct. ureq 3 reads `*_PROXY` by
    /// default, so a variable another test sets would route them through it. `test_agent()` is
    /// the no-proxy agent the transport test dials with.
    #[test]
    fn the_test_agent_ignores_proxy_environment_variables() {
        let base = start_mock_server();
        let _env = crate::tests::test_support::ProxyEnv::route_all_to("http://127.0.0.1:1");
        let agent = test_agent();
        let resp = agent
            .get(&format!("{base}/v1/auth/token/lookup-self"))
            .header("X-Vault-Token", MOCK_TOKEN)
            .call()
            .expect("the test agent must reach the local mock directly, not via a dead proxy");
        assert_eq!(resp.status().as_u16(), 200);
    }

    // ureq gets no default provider from its features, so an agent without one panics on `https`.
    #[test]
    fn an_https_ping_reports_a_certificate_error() {
        use std::os::unix::fs::PermissionsExt;
        let origin = TlsListener::start("localhost");
        let dir = tempfile::tempdir().expect("tempdir");
        let token = dir.path().join("token");
        std::fs::write(&token, "test-token").expect("write token");
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).expect("chmod token");
        let url = format!("https://localhost:{}/secret", origin.port);
        let backend = OpenBaoSecretsBackend::open(&url, token.to_str().expect("utf-8 path")).expect("open");
        let e = backend.ping().expect_err("a self-signed certificate must be refused");
        assert!(e.to_string().contains("certificate"), "not a certificate error: {e}");
        let saw = origin.server_saw();
        assert_eq!(saw.sni.as_deref(), Some("localhost"), "no TLS ClientHello reached the listener: {saw:?}");
        assert!(!saw.completed, "the handshake must not complete");
        assert!(rustls::crypto::CryptoProvider::get_default().is_none(), "a process-wide provider was installed");
    }

    // --- pure parsing: URL + RFC3339 -----------------------------------------

    #[test]
    fn parse_openbao_url_splits_host_and_mount() {
        assert_eq!(
            parse_openbao_url("https://vault.internal:8200/secret").unwrap(),
            ("https://vault.internal:8200".to_string(), "secret".to_string())
        );
        assert_eq!(
            parse_openbao_url("http://127.0.0.1:8200/secret/").unwrap(),
            ("http://127.0.0.1:8200".to_string(), "secret".to_string())
        );
    }

    #[test]
    fn parse_openbao_url_supports_a_nested_mount_path() {
        assert_eq!(
            parse_openbao_url("https://vault.internal/team/secret").unwrap(),
            ("https://vault.internal".to_string(), "team/secret".to_string())
        );
    }

    #[test]
    fn parse_openbao_url_rejects_a_url_with_no_mount_path() {
        assert!(parse_openbao_url("https://vault.internal:8200").is_err());
        assert!(parse_openbao_url("https://vault.internal:8200/").is_err());
    }

    #[test]
    fn parse_openbao_url_rejects_an_unrecognized_scheme() {
        assert!(parse_openbao_url("ftp://vault.internal/secret").is_err());
    }

    #[test]
    fn parse_rfc3339_to_unix_pins_known_values() {
        assert_eq!(parse_rfc3339_to_unix("1970-01-01T00:00:00Z").unwrap(), 0);
        assert_eq!(parse_rfc3339_to_unix("1970-01-02T00:00:00Z").unwrap(), 86400);
        // 2018-03-22T02:36:43Z, cross-checked against `date -u -d @1521686203`.
        assert_eq!(parse_rfc3339_to_unix("2018-03-22T02:36:43Z").unwrap(), 1_521_686_203);
        // Fractional seconds are truncated, not rounded or rejected.
        assert_eq!(parse_rfc3339_to_unix("2018-03-22T02:36:43.986212308Z").unwrap(), 1_521_686_203);
        // 2000-01-01T00:00:00Z is a well-known anchor (Y2K).
        assert_eq!(parse_rfc3339_to_unix("2000-01-01T00:00:00Z").unwrap(), 946_684_800);
    }

    #[test]
    fn parse_rfc3339_to_unix_rejects_malformed_input() {
        assert!(parse_rfc3339_to_unix("not-a-timestamp").is_err());
        assert!(parse_rfc3339_to_unix("2018-03-22T02:36:43").is_err()); // missing Z
        assert!(parse_rfc3339_to_unix("2018-03-22 02:36:43Z").is_err()); // missing T
    }

    // --- token file 0600 posture ----------------------------------------------

    #[test]
    fn read_token_file_refuses_a_group_readable_file() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("token");
            std::fs::write(&path, "s.abc123\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
            let err = read_token_file(path.to_str().unwrap()).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        }
    }

    #[test]
    fn read_token_file_reads_and_trims_a_valid_0600_file() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("token");
            std::fs::write(&path, "s.abc123\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            let token = read_token_file(path.to_str().unwrap()).unwrap();
            assert_eq!(&*token, "s.abc123");
        }
    }

    #[test]
    fn read_token_file_refuses_an_empty_file() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("token");
            std::fs::write(&path, "").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            let err = read_token_file(path.to_str().unwrap()).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn read_token_file_refuses_a_missing_file() {
        let err = read_token_file("/nonexistent/path/token").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    // --- stub HTTP server: a minimal in-process KV v2 mock ---------------------
    //
    // Exercises the real `ureq` client against a real (loopback) TCP listener, so
    // the adapter's request construction, response parsing, 404/error mapping,
    // and the FULL D2b conformance suite are covered without a live OpenBao —
    // "the adapter's unit surface is testable with a stub HTTP server where
    // practical" (ADR-0087 tranche b brief). The live-OpenBao-vs-compose-harness
    // proof is a SEPARATE, opt-in test below that skips (never fails) with no
    // live backend configured — this suite is what runs in ordinary
    // `cargo test --features openbao`.

    #[derive(Default)]
    struct MockKvState {
        /// key -> Unix-seconds `created_time` per version, index 0 = version 1.
        versions: HashMap<String, Vec<u64>>,
        /// key -> current version's `value_b64`.
        values: HashMap<String, String>,
    }

    const MOCK_TOKEN: &str = "s.test-token";

    /// Start the mock KV v2 server on an OS-assigned loopback port. Returns the
    /// base URL (e.g. `http://127.0.0.1:54321`) and the shared state, which tests
    /// don't need to inspect directly (the adapter is the only consumer) but is
    /// kept alive via the `Arc` held by the spawned thread.
    fn start_mock_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock openbao listener");
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(MockKvState::default()));
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let state = state.clone();
                // One thread per connection: ureq's non-keepalive-by-default
                // usage against this server means connections are short-lived,
                // so this stays cheap for a test-only server.
                thread::spawn(move || handle_mock_conn(stream, &state));
            }
        });
        format!("http://{addr}")
    }

    fn handle_mock_conn(mut stream: TcpStream, state: &Arc<Mutex<MockKvState>>) {
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let mut reader = BufReader::new(match stream.try_clone() {
            Ok(s) => s,
            Err(_) => return,
        });
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
            return;
        }
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("").to_string();

        let mut content_length: usize = 0;
        let mut token = String::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                match k.trim().to_ascii_lowercase().as_str() {
                    "content-length" => content_length = v.trim().parse().unwrap_or(0),
                    "x-vault-token" => token = v.trim().to_string(),
                    _ => {}
                }
            }
        }
        let mut body = vec![0u8; content_length];
        if content_length > 0 && reader.read_exact(&mut body).is_err() {
            return;
        }
        let body_str = String::from_utf8_lossy(&body).to_string();

        let (status, resp_body) = mock_route(&method, &path, &token, &body_str, state);
        let response = format!(
            "HTTP/1.1 {status} status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            resp_body.len(),
            resp_body
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    }

    fn mock_route(method: &str, path: &str, token: &str, body: &str, state: &Arc<Mutex<MockKvState>>) -> (u16, String) {
        if token != MOCK_TOKEN {
            return (403, r#"{"errors":["permission denied"]}"#.to_string());
        }
        if method == "GET" && path == "/v1/auth/token/lookup-self" {
            return (200, r#"{"data":{"id":"mock"}}"#.to_string());
        }
        let Some(rest) = path.strip_prefix("/v1/secret/") else {
            return (404, r#"{"errors":[]}"#.to_string());
        };
        let Some((kind, key)) = rest.split_once('/') else {
            return (404, r#"{"errors":[]}"#.to_string());
        };
        let mut st = state.lock().unwrap();
        match (method, kind) {
            ("POST", "data") | ("PUT", "data") => {
                let value_b64 = extract_value_b64(body).unwrap_or_default();
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let entry = st.versions.entry(key.to_string()).or_default();
                entry.push(now);
                let version = entry.len() as u64;
                st.values.insert(key.to_string(), value_b64);
                (200, format!(r#"{{"data":{{"version":{version}}}}}"#))
            }
            ("GET", "data") => match st.versions.get(key) {
                None => (404, r#"{"errors":[]}"#.to_string()),
                Some(_) => {
                    let value_b64 = st.values.get(key).cloned().unwrap_or_default();
                    (200, format!(r#"{{"data":{{"data":{{"value_b64":"{value_b64}"}},"metadata":{{}}}}}}"#))
                }
            },
            ("GET", "metadata") => match st.versions.get(key) {
                None => (404, r#"{"errors":[]}"#.to_string()),
                Some(created_times) => {
                    let versions_json: Vec<String> = created_times
                        .iter()
                        .enumerate()
                        .map(|(i, unix)| format!(r#""{}":{{"created_time":"{}"}}"#, i + 1, unix_to_rfc3339(*unix)))
                        .collect();
                    (
                        200,
                        format!(
                            r#"{{"data":{{"current_version":{},"versions":{{{}}}}}}}"#,
                            created_times.len(),
                            versions_json.join(",")
                        ),
                    )
                }
            },
            ("DELETE", "metadata") => {
                // Idempotent full purge, matching real OpenBao/Vault: succeeds
                // whether or not the key existed.
                st.versions.remove(key);
                st.values.remove(key);
                (204, String::new())
            }
            _ => (404, r#"{"errors":[]}"#.to_string()),
        }
    }

    fn extract_value_b64(body: &str) -> Option<String> {
        let v: serde_json::Value = serde_json::from_str(body).ok()?;
        v.get("data")?.get("value_b64")?.as_str().map(str::to_string)
    }

    /// Inverse of `days_from_civil` (Howard Hinnant `civil_from_days`, public
    /// domain) — test-only: production code only ever PARSES RFC3339, it never
    /// formats it. Used to build fixture `created_time` strings for the mock.
    fn unix_to_rfc3339(unix: u64) -> String {
        let mut secs = unix as i64;
        let days = secs.div_euclid(86400);
        secs = secs.rem_euclid(86400);
        let (hh, mm, ss) = (secs / 3600, (secs / 60) % 60, secs % 60);
        let z = days + 719468;
        let era = if z >= 0 { z } else { z - 146096 } / 146097;
        let doe = z - era * 146097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = if m <= 2 { y + 1 } else { y };
        format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
    }

    #[test]
    fn unix_to_rfc3339_round_trips_through_the_parser() {
        for unix in [0u64, 86400, 1_521_686_203, 946_684_800, 1_755_000_000] {
            let s = unix_to_rfc3339(unix);
            assert_eq!(parse_rfc3339_to_unix(&s).unwrap(), unix, "round trip for {unix} via {s}");
        }
    }

    // --- Request-URL construction: each segment is pushed individually, so reserved
    // characters are percent-encoded; empty, dot and control-character keys are refused.

    fn url_backend() -> OpenBaoSecretsBackend {
        let dir = tempfile::tempdir().unwrap();
        let token_path = write_test_token(dir.path(), "s.test-token\n");
        OpenBaoSecretsBackend::open("http://127.0.0.1:8200/secret", &token_path).unwrap()
    }

    #[test]
    fn key_urls_for_a_plain_key_are_unchanged() {
        let b = url_backend();
        assert_eq!(
            b.data_url("ws/w1/secrets/github").unwrap(),
            "http://127.0.0.1:8200/v1/secret/data/ws/w1/secrets/github"
        );
        assert_eq!(
            b.metadata_url("ws/w1/secrets/github").unwrap(),
            "http://127.0.0.1:8200/v1/secret/metadata/ws/w1/secrets/github"
        );
    }

    #[test]
    fn key_urls_encode_reserved_characters_per_segment() {
        let b = url_backend();
        let cases = [
            ("ws/w1/secrets/x#z", "ws/w1/secrets/x%23z"),
            ("ws/w1/secrets/x?version=1", "ws/w1/secrets/x%3Fversion=1"),
            ("ws/w1/secrets/%2e%2e", "ws/w1/secrets/%252e%252e"),
            ("ws/w1/secrets/%78", "ws/w1/secrets/%2578"),
            ("ws/w1/secrets/a b", "ws/w1/secrets/a%20b"),
            ("ws/w1/secrets/a\\b", "ws/w1/secrets/a%5Cb"),
            ("ws/w1/secrets/x%2Fy", "ws/w1/secrets/x%252Fy"),
            ("ws/w1/secrets/%2E%2e", "ws/w1/secrets/%252E%252e"),
            ("ws/w1/secrets/caf\u{e9}", "ws/w1/secrets/caf%C3%A9"),
        ];
        for (key, enc) in cases {
            assert_eq!(b.data_url(key).unwrap(), format!("http://127.0.0.1:8200/v1/secret/data/{enc}"), "{key}");
            assert_eq!(
                b.metadata_url(key).unwrap(),
                format!("http://127.0.0.1:8200/v1/secret/metadata/{enc}"),
                "{key}"
            );
        }
    }

    #[test]
    fn key_urls_refuse_empty_dot_and_dotdot_segments() {
        let b = url_backend();
        for key in [
            "ws/../secrets/x",
            "a/b/../../../../sys/mounts",
            "ws/./x",
            "ws//x",
            "/ws/x",
            "ws/x/",
            ".",
            "..",
            "",
            "ws/w1/secrets/git\thub",
            "ws/w1/secrets/git\nhub",
            "ws/w1/secrets/git\rhub",
            "ws/w1/secrets/.\t.",
            "ws/w1/secrets/\u{0}x",
        ] {
            let e = b.data_url(key).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{key}");
            assert!(!e.to_string().contains("sys/mounts"), "{key}");
            assert!(b.metadata_url(key).is_err(), "{key}");
        }
    }

    #[test]
    fn a_refused_key_is_absent_for_meta_resolve_and_delete_and_sends_no_request() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let b = open_test_backend(&base);
        let key = "ws/../x";
        assert_eq!(b.put(key, b"v").unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert!(b.delete(key).is_ok());
        assert!(b.meta(key).unwrap().is_none());
        assert!(b.resolve(key).unwrap().is_none());
        assert!(listener.accept().is_err(), "the adapter dialled the backend for a refused key");
    }

    #[test]
    fn a_refused_key_on_the_mock_server_behaves_the_same() {
        let b = mock_backend();
        assert_eq!(b.put("ws/../x", b"v").unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert!(b.delete("ws/../x").is_ok());
        assert!(b.meta("ws/../x").unwrap().is_none());
    }

    #[test]
    fn open_refuses_a_mount_that_would_not_survive_url_building() {
        let dir = tempfile::tempdir().unwrap();
        let token_path = write_test_token(dir.path(), "s.test-token\n");
        for mount in ["a/../b", "a/./b", "a%2Fb", "a?b", "a#b", "a\tb", "a\u{0}b", "a/%2e%2e"] {
            let url = format!("http://127.0.0.1:8200/{mount}");
            let e = OpenBaoSecretsBackend::open(&url, &token_path).err().expect(mount);
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{mount:?}");
        }
        assert!(OpenBaoSecretsBackend::open("http://127.0.0.1:8200/team/kv", &token_path).is_ok());
    }

    #[test]
    fn key_urls_keep_a_nested_mount_as_segments() {
        let dir = tempfile::tempdir().unwrap();
        let token_path = write_test_token(dir.path(), "s.test-token\n");
        let b = OpenBaoSecretsBackend::open("http://127.0.0.1:8200/team/kv", &token_path).unwrap();
        assert_eq!(b.data_url("a/b").unwrap(), "http://127.0.0.1:8200/v1/team/kv/data/a/b");
    }

    fn mock_backend() -> OpenBaoSecretsBackend {
        let base = start_mock_server();
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("token");
        std::fs::write(&token_path, MOCK_TOKEN).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        // Leak the tempdir for the test's lifetime (it's dropped at process exit,
        // same trade-off as the detached server thread above — acceptable for a
        // short-lived test binary).
        std::mem::forget(dir);
        OpenBaoSecretsBackend::open(&format!("{base}/secret"), token_path.to_str().unwrap()).unwrap()
    }

    #[test]
    fn openbao_ping_succeeds_against_the_mock_server() {
        let backend = mock_backend();
        backend.ping().unwrap();
    }

    #[test]
    fn openbao_ping_fails_with_a_wrong_token() {
        let base = start_mock_server();
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("token");
        std::fs::write(&token_path, "s.wrong-token").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let backend = OpenBaoSecretsBackend::open(&format!("{base}/secret"), token_path.to_str().unwrap()).unwrap();
        assert!(backend.ping().is_err());
    }

    #[test]
    fn openbao_put_meta_resolve_delete_round_trip_against_the_mock_server() {
        let backend = mock_backend();
        assert!(backend.meta("k1").unwrap().is_none());
        let m1 = backend.put("k1", b"hello").unwrap();
        assert_eq!(m1.version, 1);
        let resolved = backend.resolve("k1").unwrap().unwrap();
        assert_eq!(&resolved[..], b"hello");
        let m2 = backend.put("k1", b"world").unwrap();
        assert_eq!(m2.version, 2);
        assert_eq!(m2.created_at_unix, m1.created_at_unix, "birth timestamp stable across rotation");
        let resolved = backend.resolve("k1").unwrap().unwrap();
        assert_eq!(&resolved[..], b"world", "resolve returns the LAST put's bytes");
        backend.delete("k1").unwrap();
        assert!(backend.meta("k1").unwrap().is_none());
        assert!(backend.resolve("k1").unwrap().is_none());
        // Idempotent.
        backend.delete("k1").unwrap();
    }

    #[test]
    fn openbao_conformance_suite_against_the_mock_server() {
        let backend = mock_backend();
        crate::secrets::conformance::run(&backend);
    }

    // --- F1 round 3 item 1: the OpenBao read must not follow a redirect -------
    //
    // `X-Vault-Token` (:106/:171/:184/:225) is a CUSTOM header, so ureq 2's
    // redirect logic never strips it (only `content-length`/`cookie`/
    // `authorization` are ever stripped on a followed redirect,
    // `ureq-2.12.1/src/unit.rs:216-224`) -- a followed redirect resends the
    // real backend token to whatever `Location` says, including a
    // completely different host. Two independent loopback listeners prove
    // this: the FIRST (the configured `RESTACT_SECRETS_URL`) answers a read
    // with a 302 to the SECOND (a different port -- an unvalidated
    // redirect target that was never named in config). The second listener
    // records whether it was EVER contacted, and what (if any)
    // `X-Vault-Token` it saw, and would otherwise serve up a
    // perfectly-shaped KV response -- so a client that (wrongly) followed
    // the redirect would succeed silently instead of raising anything.

    /// ("was the second listener ever contacted", "the X-Vault-Token it saw, if any").
    type SecondListenerState = Arc<Mutex<(bool, Option<String>)>>;

    fn start_redirect_leak_pair() -> (String, SecondListenerState) {
        let second_state: SecondListenerState = Arc::new(Mutex::new((false, None)));

        let second = TcpListener::bind("127.0.0.1:0").expect("bind second listener");
        let second_addr = second.local_addr().expect("addr");
        {
            let state = second_state.clone();
            thread::spawn(move || {
                if let Ok((mut stream, _)) = second.accept() {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let token = req.lines().find_map(|l| {
                        l.split_once(':').and_then(|(k, v)| {
                            k.trim().eq_ignore_ascii_case("x-vault-token").then(|| v.trim().to_string())
                        })
                    });
                    *state.lock().unwrap() = (true, token);
                    // A perfectly valid KV read response -- if a client
                    // followed the redirect here, it would succeed silently.
                    let body = r#"{"data":{"data":{"value_b64":"bGVhaw=="},"metadata":{}}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            });
        }

        let first = TcpListener::bind("127.0.0.1:0").expect("bind first listener");
        let first_addr = first.local_addr().expect("addr");
        thread::spawn(move || {
            if let Ok((mut stream, _)) = first.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let location = format!("http://{second_addr}/v1/secret/data/leak");
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        (format!("http://{first_addr}"), second_state)
    }

    fn write_test_token(dir: &std::path::Path, contents: &str) -> String {
        let path = dir.join("token");
        std::fs::write(&path, contents).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        path.to_str().unwrap().to_string()
    }

    #[test]
    fn openbao_resolve_does_not_follow_a_redirect() {
        let (base, second_state) = start_redirect_leak_pair();
        let dir = tempfile::tempdir().unwrap();
        let token_path = write_test_token(dir.path(), "s.REDIRECT-LEAK-SENTINEL\n");
        let backend = OpenBaoSecretsBackend::open(&format!("{base}/secret"), &token_path).unwrap();
        let result = backend.resolve("leak");
        assert!(
            result.is_err(),
            "a redirected OpenBao read must fail closed, not silently follow to an unvalidated \
             second host: {result:?}"
        );
        let (hit, token_seen) = second_state.lock().unwrap().clone();
        assert!(!hit, "the redirect target must NEVER be requested");
        assert!(
            token_seen.is_none(),
            "the redirect target must never see X-Vault-Token, even if somehow contacted: \
             {token_seen:?}"
        );
    }

    // --- F1 round 3 item 2 (R2-m1): a non-200 status must never be accepted ---
    //
    // With `.redirects(0)` in place, ureq 2 returns a 3xx as `Ok`, not `Err`
    // (only status >= 400 is ever an `Err`) -- so without an EXPLICIT status
    // check, a read that gets a 302 back (even with no actual redirect
    // followed) with a body shaped like a real KV response would be
    // silently accepted as a found secret.

    #[test]
    fn openbao_resolve_refuses_a_non_200_status() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let body = r#"{"data":{"data":{"value_b64":"bGVhaw=="},"metadata":{}}}"#;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: /elsewhere\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let token_path = write_test_token(dir.path(), "s.test-token\n");
        let backend = OpenBaoSecretsBackend::open(&format!("http://{addr}/secret"), &token_path).unwrap();
        let result = backend.resolve("leak");
        assert!(
            result.is_err(),
            "a non-200 status (here 302, with a body shaped like a valid KV read) must be \
             refused, never silently accepted as a found secret: {result:?}"
        );
    }

    // --- F1 round 4 (R3-I1): the same status-allowlist discipline applies to
    // EVERY call, not just resolve() --------------------------------------
    //
    // The review's executed probe (against a 302 stub answering every call)
    // found `delete=Ok(()) ping=Ok(()) meta=Ok(Some(1)) put=Ok(1)` -- only
    // resolve() checked status. That means `delete` can report a purge that
    // never happened, and `ping` can pass the boot check against a
    // redirecting URL without ever validating the token. The fix: resolve,
    // meta and ping accept 200 only; delete and put accept 200 OR 204 (a
    // blanket `!= 200` would break OpenBao's legitimate 204). A response
    // outside that allowlist is refused as `io::Error`, same as resolve's
    // existing behavior; the pre-existing 404 handling (resolve -> `Ok(None)`,
    // meta -> `Ok(None)`, delete -> `Ok(())`) is untouched.

    /// A loopback stub that answers each accepted connection with the next
    /// `(status_line, body)` pair in `responses`, in order, forever repeating
    /// the LAST one once the list is exhausted (covers `put()`'s two
    /// sequential requests -- the POST, then `meta()`'s own GET read-back --
    /// with a single stub server). No `Location` header is sent: `.redirects(0)`
    /// on the agent means it is never consulted, so its absence changes
    /// nothing about what is under test here (status-code handling, not
    /// redirect-following, which round 3 already covers).
    fn start_sequenced_stub(responses: Vec<(&'static str, &'static str)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        thread::spawn(move || {
            for (i, stream) in listener.incoming().flatten().enumerate() {
                let mut stream = stream;
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let (status_line, body) = responses[i.min(responses.len() - 1)];
                let resp = format!(
                    "{status_line}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        format!("http://{addr}")
    }

    /// A metadata body shaped well enough for `meta()`'s parser to succeed --
    /// used to prove a 3xx (or any refused status) is accepted ONLY because
    /// nothing checks the status, never because the body was unparsable.
    const VALID_METADATA_BODY: &str =
        r#"{"data":{"current_version":1,"versions":{"1":{"created_time":"2024-01-01T00:00:00Z"}}}}"#;

    fn open_test_backend(base: &str) -> OpenBaoSecretsBackend {
        // `open()` reads the token file's contents synchronously before
        // returning, so `dir` can be (and is) dropped at the end of this
        // function -- the returned backend never touches the file again.
        let dir = tempfile::tempdir().unwrap();
        let token_path = write_test_token(dir.path(), "s.test-token\n");
        OpenBaoSecretsBackend::open(&format!("{base}/secret"), &token_path).unwrap()
    }

    #[test]
    fn openbao_put_refuses_a_non_200_status() {
        // The POST gets the bad status (302); the SUBSEQUENT meta() read-back
        // gets a normal 200 with a valid body. This isolates put()'s OWN
        // status check on the POST response: a stub that answered 302 to
        // BOTH requests would still make this test pass even with put()'s
        // own check deleted, because meta()'s independent check would happen
        // to catch the second (redirected) request instead -- a mutation
        // attack on put()'s check alone must not survive that gap.
        let base = start_sequenced_stub(vec![("HTTP/1.1 302 Found", ""), ("HTTP/1.1 200 OK", VALID_METADATA_BODY)]);
        let backend = open_test_backend(&base);
        let result = backend.put("k", b"v");
        assert!(
            result.is_err(),
            "a 302 on the write itself, even though a later read-back would succeed, must be \
             refused, never silently accepted as success: {result:?}"
        );
    }

    #[test]
    fn openbao_meta_refuses_a_non_200_status() {
        let base = start_sequenced_stub(vec![("HTTP/1.1 302 Found", VALID_METADATA_BODY)]);
        let backend = open_test_backend(&base);
        let result = backend.meta("k");
        assert!(
            result.is_err(),
            "a 302 on the metadata read, even with a well-formed body, must be refused, never \
             silently accepted as success: {result:?}"
        );
    }

    #[test]
    fn openbao_delete_refuses_a_non_200_status() {
        let base = start_sequenced_stub(vec![("HTTP/1.1 302 Found", "")]);
        let backend = open_test_backend(&base);
        let result = backend.delete("k");
        assert!(
            result.is_err(),
            "a 302 on delete must be refused as an error, never reported as a purge that never \
             happened: {result:?}"
        );
    }

    #[test]
    fn openbao_delete_refuses_a_redirect_with_an_empty_body() {
        // The review's named concrete case: an ordinary proxy http->https 301
        // or 308 with NO body at all -- delete() ignores the response body
        // entirely today, so this is the shape that must be caught by the
        // status check alone.
        for status_line in ["HTTP/1.1 301 Moved Permanently", "HTTP/1.1 308 Permanent Redirect"] {
            let base = start_sequenced_stub(vec![(status_line, "")]);
            let backend = open_test_backend(&base);
            let result = backend.delete("k");
            assert!(
                result.is_err(),
                "delete must refuse {status_line} with an empty body, never report a purge \
                 that never happened: {result:?}"
            );
        }
    }

    #[test]
    fn openbao_ping_refuses_a_non_200_status() {
        let base = start_sequenced_stub(vec![("HTTP/1.1 302 Found", "")]);
        let backend = open_test_backend(&base);
        let result = backend.ping();
        assert!(
            result.is_err(),
            "ping must refuse a 302, never pass the boot check against a redirecting URL \
             without validating the token: {result:?}"
        );
    }

    #[test]
    fn openbao_delete_accepts_a_204() {
        let base = start_sequenced_stub(vec![("HTTP/1.1 204 No Content", "")]);
        let backend = open_test_backend(&base);
        assert!(backend.delete("k").is_ok(), "a 204 on delete is OpenBao's normal success shape");
    }

    #[test]
    fn openbao_put_accepts_a_204() {
        // put() issues two requests in sequence: the POST (204, no body --
        // OpenBao's normal write-success shape), then meta()'s own GET
        // read-back (200, with a real metadata body) to build the returned
        // `SecretMeta`.
        let base =
            start_sequenced_stub(vec![("HTTP/1.1 204 No Content", ""), ("HTTP/1.1 200 OK", VALID_METADATA_BODY)]);
        let backend = open_test_backend(&base);
        assert!(backend.put("k", b"v").is_ok(), "a 204 on put's write is OpenBao's normal success shape");
    }

    // --- opt-in: the real proof against a live OpenBao (docker-compose.openbao.yml) --
    //
    // Never wired into CI (ADR-0087 D2: "No CI dependency on OpenBao — the compose
    // harness is out-of-CI, exactly like the postgres one"). With no live backend
    // configured this SKIPS with a printed reason rather than failing — a killed
    // network must never turn this red.

    #[test]
    fn openbao_conformance_against_a_live_compose_harness() {
        let (Ok(url), Ok(token_file)) = (
            std::env::var("RESTACT_SECRETS_TEST_OPENBAO_URL"),
            std::env::var("RESTACT_SECRETS_TEST_OPENBAO_TOKEN_FILE"),
        ) else {
            eprintln!(
                "skipping openbao_conformance_against_a_live_compose_harness: set \
                 RESTACT_SECRETS_TEST_OPENBAO_URL and RESTACT_SECRETS_TEST_OPENBAO_TOKEN_FILE \
                 to a live OpenBao started via `docker compose -f docker-compose.openbao.yml up` \
                 to run this locally — deliberately never wired into CI (ADR-0087 D2)"
            );
            return;
        };
        let backend = OpenBaoSecretsBackend::open(&url, &token_file)
            .expect("open the live OpenBao backend named by RESTACT_SECRETS_TEST_OPENBAO_URL");
        backend.ping().expect("ping the live OpenBao backend");
        crate::secrets::conformance::run(&backend);
    }
}
