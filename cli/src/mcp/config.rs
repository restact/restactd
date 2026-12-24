//! Bridge configuration — env, plus the selected `restact` context as the default target
//! (see cli/CLAUDE.md "Configuration surface"). No server-side config lives here: host knobs
//! keep their `RESTACT_*` names and live in the host, not in `restact mcp`.

/// Parse a boolean switch the way the host parses `RESTACT_PG_ALLOW_PLAINTEXT`
/// (`host/src/lib.rs` `parse_switch`): `1/true/on/yes` and `0/false/off/no`, anything else an
/// error that names the variable and never the value.
pub(crate) fn parse_switch(key: &str, raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Ok(true),
        "0" | "false" | "off" | "no" => Ok(false),
        _ => Err(format!("{key} is not a boolean; use 1/true/on/yes or 0/false/off/no")),
    }
}

/// Parse an acknowledgement switch: only `1` or `true` (any case, trimmed) turns it on. Every other
/// value, an empty one included, is an error that names the variable and never the value. Unset is
/// the caller's `false`.
pub(crate) fn parse_ack(key: &str, raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" => Ok(true),
        _ => Err(format!("{key} is not an acknowledgement; use 1 or true, or leave it unset")),
    }
}

/// The host URL and bearer of the selected `restact` context (or `--url`), used only when
/// neither `RESTACT_MCP_HOSTS` nor `RESTACT_MCP_HOST_URL` is set. `bearer` is the token the
/// target is entitled to (a context's own stored token, or `RESTACT_TOKEN`); `RESTACT_MCP_BEARER`,
/// when set, still wins over it, except on the built-in default target (`is_default`), which
/// takes no environment bearer at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextDefault {
    pub url: String,
    pub bearer: Option<String>,
    /// Nothing named a server and the built-in default address was used.
    pub is_default: bool,
    /// The context is a grant context and the bridge is on stdio: its token is exchanged on demand.
    pub grant: Option<GrantTarget>,
}

/// The grant a stdio bridge exchanges for its own short-lived token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantTarget {
    pub context: String,
    pub config_path: std::path::PathBuf,
    pub allow_plaintext: bool,
}

/// Which token a host holds: its own variable, the one global token, or none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenSource {
    Own,
    Shared,
    None,
}

impl TokenSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Own => "own",
            Self::Shared => "shared",
            Self::None => "none (anonymous)",
        }
    }
}

/// One REST:ACT host the bridge talks to. Single-host (`RESTACT_MCP_HOST_URL`, one entry
/// named `"default"`) is the M0–M3 shape; M4's `RESTACT_MCP_HOSTS` populates real
/// multiple named entries — the field was already `Vec` so `tools::build_catalog`
/// didn't need to change shape when M4 landed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostConfig {
    pub name: String,
    pub url: String,
    // This host's bearer at startup: `RESTACT_MCP_BEARER_<NAME>` if set, else the global
    // `RESTACT_MCP_BEARER` (with one host, or when `RESTACT_MCP_SHARED_BEARER` allows it across
    // several), else anonymous. It is what the bridge sends when it acts for itself: always on
    // stdio, and on a listener for every multi-host fan-out, where the client's header is dropped.
    pub bearer: Option<String>,
    /// Where `bearer` came from, recorded by the read that picked it.
    pub token_source: TokenSource,
    // M5: this host's OpenAPI document location, if configured — `RESTACT_MCP_OPENAPI`
    // in single-host mode, `RESTACT_MCP_OPENAPI_<NAME>` per host in multi-host mode.
    // Deliberately NO global fallback the way `bearer` has one: one OpenAPI document
    // describes one service, so a multi-host `RESTACT_MCP_OPENAPI` set globally would
    // wrongly attribute one host's schemas to every other host — every named host
    // must name its own document or go without. Interpretation (file path vs. URL,
    // JSON vs. YAML, schema extraction) all happens in `openapi.rs`; this field is
    // just the resolved string.
    pub openapi: Option<String>,
    /// The variable `openapi` was read from (`RESTACT_MCP_OPENAPI`, or
    /// `RESTACT_MCP_OPENAPI_<NAME>` in multi-host mode), for messages that name it.
    pub openapi_var: String,
}

/// The variable that names the bridge's target explicitly, if one does: a non-blank
/// `RESTACT_MCP_HOSTS` first, else `RESTACT_MCP_HOST_URL`. Without either the target comes from the
/// selected context.
pub fn explicit_target_var(get: &dyn Fn(&str) -> Option<String>) -> Option<&'static str> {
    if get("RESTACT_MCP_HOSTS").is_some_and(|raw| !raw.trim().is_empty()) {
        Some("RESTACT_MCP_HOSTS")
    } else if get("RESTACT_MCP_HOST_URL").is_some() {
        Some("RESTACT_MCP_HOST_URL")
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// True when `RESTACT_MCP_HOSTS` or `RESTACT_MCP_HOST_URL` named the target, so `hosts` came
    /// from the environment and not from the selected context (see [`explicit_target_var`]).
    pub explicit_target: bool,
    pub hosts: Vec<HostConfig>,
    pub bearer: Option<String>,
    pub allow_deploy: bool,
    // M7: gates the two data-plane WRITE built-in tools (`put_object`/`delete_object`)
    // out of the catalog when `false` — `list_objects`/`get_object` (reads) are never
    // gated by this flag. Parsed exactly like `allow_deploy` (strict boolean, default
    // allowed); independent knob, so an operator can disable deploy without
    // disabling data writes or vice versa.
    pub allow_data_writes: bool,
    // MCP's `resources/list` request carries no page-size parameter (only an opaque
    // `cursor`), yet the reference host defaults `GET /act`'s own page size to 1000 —
    // without a bridge-side knob, cursor paging (`nextPageToken`/`next_cursor`
    // passthrough) would be untestable end-to-end with any reasonably small fixture.
    // Also lets operators bound how many resources a single `resources/list` returns.
    pub page_size: Option<u32>,
    // `Some` => serve Streamable HTTP at `/mcp` on this address (M4); `None` => stdio,
    // exactly the M0–M3 default. See `transport.rs`.
    pub listen: Option<std::net::SocketAddr>,
    // True iff `RESTACT_MCP_HOSTS` supplied at least one named host — even a single
    // named entry turns on multi-host naming (tool name prefixing, resource name
    // prefixing, the built-ins' `host` argument). Kept as an explicit flag rather than
    // derived from `hosts.len() > 1`: a single `RESTACT_MCP_HOSTS` entry is deliberately
    // still "multi-host mode" per the M4 brief, even though there's only one host.
    pub multi_host: bool,
    // M9 (DESIGN.md D22): the opt-in flags. Unlike `allow_deploy`/`allow_data_writes`
    // (default ON), these are default OFF: only a true spelling (`1/true/on/yes`) opens them.
    // `allow_verb_admin` gates `set_verb_policy`/`set_verb_props` and `deploy_verb`'s
    // `runs_as`/`invoker`/`exec` arguments; `allow_registrations` gates
    // `create_schedule`/`create_subscription`/`delete_registration`.
    pub allow_verb_admin: bool,
    pub allow_registrations: bool,
    // `RESTACT_MCP_FILE_ROOT`: the directory `put_blob`/`get_blob` are confined to. Unset
    // or empty => those tools are absent.
    pub file_root: Option<std::path::PathBuf>,
    // The names (never values) of the parts a listener shares with every local process, set only
    // when `RESTACT_MCP_ALLOW_SHARED_LISTENER` acknowledged it; startup prints one warning.
    pub shared_listener: Vec<String>,
    // `RESTACT_MCP_MAX_BLOB_BYTES`: the largest file `put_blob` sends (default 25 MiB,
    // `blobs::DEFAULT_MAX_BLOB_BYTES`).
    pub max_blob_bytes: usize,
    // `RESTACT_MCP_REQUEST_TIMEOUT_SECS`: per-request HTTP timeout; `None` keeps the
    // client's built-in default.
    pub request_timeout_secs: Option<u64>,
    // `RESTACT_MCP_MAX_SOURCE_BYTES`: the largest source `get_verb` returns (default 256 KiB;
    // over it is a tool error, never a truncation).
    pub max_source_bytes: usize,
    // `RESTACT_MCP_FOREIGN_ACTIONS` (ADR-0190).
    pub foreign_actions: crate::mcp::foreign::ForeignActions,
    /// `RESTACT_MCP_WRITE_SCOPE` (ADR-0187): bounds every host request that can carry one.
    pub write_scope: Option<crate::mcp::write_scope::WriteScope>,
    /// Set only for a stdio bridge on a grant context; its hosts then hold no bearer of their own.
    pub grant: Option<GrantTarget>,
}

/// Loopback means a parsed IP in 127.0.0.0/8 or `::1`. An IPv4-mapped IPv6 address
/// (`::ffff:127.0.0.1`) is deliberately NOT loopback (one segment-exact rule; write
/// `127.0.0.1` or `[::1]`).
pub fn is_loopback(addr: &std::net::SocketAddr) -> bool {
    addr.ip().is_loopback()
}

/// The `RESTACT_MCP_LISTEN` acknowledgement variable (a strict switch: `1` or `true`).
pub const ALLOW_NONLOOPBACK_VAR: &str = "RESTACT_MCP_ALLOW_NONLOOPBACK";

/// Acknowledges that a listening bridge shares its file root and fallback bearer with every
/// local user and process (a strict switch, `parse_switch`).
pub const ALLOW_SHARED_LISTENER_VAR: &str = "RESTACT_MCP_ALLOW_SHARED_LISTENER";

/// Lets one `RESTACT_MCP_BEARER` reach every host of a multi-host bridge (a strict switch). A
/// listener also needs `RESTACT_MCP_ALLOW_SHARED_LISTENER`; neither implies the other.
pub const SHARED_BEARER_VAR: &str = "RESTACT_MCP_SHARED_BEARER";

const DEFAULT_HOST_URL: &str = "http://127.0.0.1:8080";

/// `RESTACT_MCP_HOSTS` host names must match this alphabet/length (hand-rolled rather
/// than pulling in the `regex` crate for one check — same posture as `tools.rs`'s MCP
/// tool-name alphabet check).
fn is_valid_host_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 32
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

impl Config {
    /// Read configuration from an injectable lookup function, so unit tests can supply
    /// fake env vars without mutating (and racing on) real process env.
    #[cfg(test)]
    pub fn from_vars(get: &dyn Fn(&str) -> Option<String>) -> anyhow::Result<Config> {
        Self::from_vars_with_default(get, None)
    }

    /// Like [`Config::from_vars`], with the selected context's URL and token as the fallback
    /// for the single-host target. `RESTACT_MCP_HOSTS` and `RESTACT_MCP_HOST_URL` ignore it.
    pub fn from_vars_with_default(
        get: &dyn Fn(&str) -> Option<String>,
        default: Option<ContextDefault>,
    ) -> anyhow::Result<Config> {
        // An explicit target variable keeps today's meaning: the context supplies nothing then.
        let explicit_target = explicit_target_var(get).is_some();
        let default = if explicit_target { None } else { default };
        let grant = default.as_ref().and_then(|d| d.grant.clone());
        // Nothing named a server: the target is the built-in default address, which takes no
        // environment bearer, and which a listening bridge may not forward client tokens to.
        let no_host_chosen = !explicit_target && default.as_ref().is_none_or(|d| d.is_default);
        let bearer = if no_host_chosen {
            None
        } else {
            get("RESTACT_MCP_BEARER").or_else(|| default.as_ref().and_then(|d| d.bearer.clone()))
        };

        let (hosts, multi_host) = match (explicit_target_var(get), get("RESTACT_MCP_HOSTS")) {
            // `RESTACT_MCP_HOSTS` REPLACES `RESTACT_MCP_HOST_URL` entirely when set to a
            // non-empty value — single-host configs (the common case) never even look
            // at this branch, so their behavior can't drift from M0–M3.
            (Some("RESTACT_MCP_HOSTS"), Some(raw)) => (parse_hosts(&raw, get, &bearer)?, true),
            _ => {
                let url = get("RESTACT_MCP_HOST_URL")
                    .or_else(|| default.map(|d| d.url))
                    .unwrap_or_else(|| DEFAULT_HOST_URL.to_string());
                (
                    vec![HostConfig {
                        name: "default".to_string(),
                        url,
                        token_source: if bearer.is_some() { TokenSource::Own } else { TokenSource::None },
                        bearer: bearer.clone(),
                        openapi: get("RESTACT_MCP_OPENAPI"),
                        openapi_var: "RESTACT_MCP_OPENAPI".to_string(),
                    }],
                    false,
                )
            }
        };

        // The four ALLOW_* switches parse strictly (`1/true/on/yes`, `0/false/off/no`, any case):
        // any other value, an empty one included, is a configuration error naming the variable.
        // Unset keeps the default (deploy and data writes allowed; verb admin and registrations
        // closed). An empty value is never read as a default: it would leave a write gate open.
        let switch = |key: &str, default: bool| -> anyhow::Result<bool> {
            match get(key) {
                None => Ok(default),
                Some(raw) => parse_switch(key, &raw).map_err(anyhow::Error::msg),
            }
        };
        let allow_deploy = switch("RESTACT_MCP_ALLOW_DEPLOY", true)?;
        let allow_data_writes = switch("RESTACT_MCP_ALLOW_DATA_WRITES", true)?;
        let allow_verb_admin = switch("RESTACT_MCP_ALLOW_VERB_ADMIN", false)?;
        let allow_registrations = switch("RESTACT_MCP_ALLOW_REGISTRATIONS", false)?;
        let file_root = get("RESTACT_MCP_FILE_ROOT").filter(|raw| !raw.trim().is_empty()).map(std::path::PathBuf::from);
        let request_timeout_secs = match get("RESTACT_MCP_REQUEST_TIMEOUT_SECS") {
            None => None,
            Some(raw) if raw.is_empty() => None,
            Some(raw) => match raw.parse::<u64>() {
                Ok(secs) if secs > 0 => Some(secs),
                _ => anyhow::bail!("RESTACT_MCP_REQUEST_TIMEOUT_SECS must be a positive integer, got '{raw}'"),
            },
        };
        let foreign_actions = match get(crate::mcp::foreign::VARIABLE) {
            None => crate::mcp::foreign::ForeignActions::ReadOnly,
            Some(raw) => crate::mcp::foreign::ForeignActions::parse(&raw).map_err(anyhow::Error::msg)?,
        };
        let write_scope = match get(crate::mcp::write_scope::VARIABLE) {
            None => None,
            Some(raw) => Some(crate::mcp::write_scope::WriteScope::parse(&raw).map_err(anyhow::Error::msg)?),
        };
        let max_source_bytes = match get("RESTACT_MCP_MAX_SOURCE_BYTES") {
            None => crate::mcp::verb_admin::DEFAULT_MAX_SOURCE_BYTES,
            Some(raw) if raw.is_empty() => crate::mcp::verb_admin::DEFAULT_MAX_SOURCE_BYTES,
            Some(raw) => match raw.parse::<usize>() {
                Ok(bytes) if bytes > 0 => bytes,
                _ => anyhow::bail!("RESTACT_MCP_MAX_SOURCE_BYTES must be a positive integer, got '{raw}'"),
            },
        };
        let max_blob_bytes = match get("RESTACT_MCP_MAX_BLOB_BYTES") {
            None => crate::mcp::blobs::DEFAULT_MAX_BLOB_BYTES,
            Some(raw) if raw.is_empty() => crate::mcp::blobs::DEFAULT_MAX_BLOB_BYTES,
            Some(raw) => match raw.parse::<usize>() {
                Ok(bytes) if bytes > 0 => bytes,
                _ => anyhow::bail!("RESTACT_MCP_MAX_BLOB_BYTES must be a positive integer, got '{raw}'"),
            },
        };
        // Unset or empty => host default (None). Anything else must be a positive
        // integer; garbage or 0 fails startup rather than silently falling back — a
        // config error here is a startup error, matching the rest of this module.
        let page_size = match get("RESTACT_MCP_PAGE_SIZE") {
            None => None,
            Some(raw) if raw.is_empty() => None,
            Some(raw) => {
                let size: u32 = raw
                    .parse()
                    .map_err(|_| anyhow::anyhow!("RESTACT_MCP_PAGE_SIZE must be a positive integer, got '{raw}'"))?;
                if size == 0 {
                    anyhow::bail!("RESTACT_MCP_PAGE_SIZE must be a positive integer, got '0'");
                }
                Some(size)
            }
        };
        // Parsed whether or not the listen address needs it, like the other `ALLOW_*` switches.
        let allow_nonloopback = match get(ALLOW_NONLOOPBACK_VAR) {
            None => false,
            Some(raw) => parse_ack(ALLOW_NONLOOPBACK_VAR, &raw).map_err(anyhow::Error::msg)?,
        };
        let allow_shared_listener = match get(ALLOW_SHARED_LISTENER_VAR) {
            None => false,
            Some(raw) => parse_switch(ALLOW_SHARED_LISTENER_VAR, &raw).map_err(anyhow::Error::msg)?,
        };
        let listen = match get("RESTACT_MCP_LISTEN") {
            None => None,
            Some(raw) if raw.trim().is_empty() => None,
            Some(raw) => {
                let addr: std::net::SocketAddr = raw
                    .parse()
                    .map_err(|_| anyhow::anyhow!("RESTACT_MCP_LISTEN must be a host:port socket address"))?;
                if !is_loopback(&addr) && !allow_nonloopback {
                    anyhow::bail!(
                        "RESTACT_MCP_LISTEN '{raw}' is off loopback: the bridge has no \
                         authentication of its own, so RESTACT_MCP_BEARER becomes the identity \
                         of anyone who can reach the port; set {ALLOW_NONLOOPBACK_VAR} \
                         to 1 or true to acknowledge serving beyond this machine"
                    );
                }
                Some(addr)
            }
        };

        if listen.is_some() && no_host_chosen {
            anyhow::bail!(
                "RESTACT_MCP_LISTEN needs a chosen host: each HTTP client's own Authorization is \
                 forwarded to the target, and none was chosen (the built-in {DEFAULT_HOST_URL} is \
                 only a fallback). Set RESTACT_URL or RESTACT_MCP_HOST_URL"
            );
        }

        // A global token would silently reach every host that has no token of its own, on stdio
        // and on a listener alike: the shared-listener ack covers local users, not other hosts.
        let shared_bearer = match get(SHARED_BEARER_VAR) {
            None => false,
            Some(raw) => parse_switch(SHARED_BEARER_VAR, &raw).map_err(anyhow::Error::msg)?,
        };
        let lacking: Vec<String> = if multi_host && hosts.len() > 1 && !shared_bearer && bearer.is_some() {
            hosts
                .iter()
                .map(|h| (h, format!("RESTACT_MCP_BEARER_{}", h.name.to_ascii_uppercase())))
                .filter(|(_, key)| get(key).is_none())
                .map(|(h, key)| format!("'{}' ({key})", h.name))
                .collect()
        } else {
            Vec::new()
        };
        let lacking_msg = format!(
            "RESTACT_MCP_BEARER would be sent to every host in RESTACT_MCP_HOSTS that has \
             no token of its own, and these have none: {}. Set a per-host token for each, \
             or set {SHARED_BEARER_VAR}=1 to share the one token across all hosts",
            lacking.join(", ")
        );

        // A listener, loopback included, is reachable by every local user and process, and a
        // request without its own `Authorization` falls back to the bridge's bearer while the
        // file root gates reads and overwrites as the bridge's uid. Refuse to share either unless
        // the operator says so; stdio and a listener with neither part are unchanged.
        let mut shared_listener: Vec<String> = Vec::new();
        if listen.is_some() {
            let mut files: Vec<String> = Vec::new();
            let mut bearers: Vec<String> = Vec::new();
            if file_root.is_some() {
                files.push("RESTACT_MCP_FILE_ROOT".to_string());
            }
            if get("RESTACT_MCP_BEARER").is_some() && bearer.is_some() {
                bearers.push("RESTACT_MCP_BEARER".to_string());
            }
            for h in &hosts {
                let key = format!("RESTACT_MCP_BEARER_{}", h.name.to_ascii_uppercase());
                if multi_host && h.bearer.is_some() && get(&key).is_some() {
                    bearers.push(key);
                }
            }
            // Backstop: `target::resolve_default` withholds the context token under LISTEN, so
            // this clause only guards a future change there.
            if bearer.is_some() && get("RESTACT_MCP_BEARER").is_none() {
                bearers.push("the selected context's token".to_string());
            }
            // Backstop: any other bearer a host ends up holding (a future source) still counts.
            if bearers.is_empty() && hosts.iter().any(|h| h.bearer.is_some()) {
                bearers.push("a fallback bearer".to_string());
            }
            let mut what = Vec::new();
            if !files.is_empty() {
                what.push("its file root");
            }
            if !bearers.is_empty() {
                what.push("its fallback bearer");
            }
            shared_listener.extend(files);
            shared_listener.extend(bearers);
            if !shared_listener.is_empty() && !allow_shared_listener {
                anyhow::bail!(
                    "RESTACT_MCP_LISTEN with {}: a listener, loopback included, is reachable by \
                     every local user and process, and each would act with the bridge's own \
                     authority ({}). Set {ALLOW_SHARED_LISTENER_VAR} to 1 or true to \
                     acknowledge that, or drop the variable(s){}",
                    shared_listener.join(", "),
                    what.join(" and "),
                    if lacking.is_empty() { String::new() } else { format!(". Also: {lacking_msg}") }
                );
            }
            if !allow_shared_listener {
                shared_listener.clear();
            }
        }

        if !lacking.is_empty() {
            anyhow::bail!("{lacking_msg}");
        }

        Ok(Config {
            explicit_target,
            hosts,
            bearer,
            allow_deploy,
            allow_data_writes,
            page_size,
            listen,
            multi_host,
            allow_verb_admin,
            allow_registrations,
            file_root,
            max_blob_bytes,
            request_timeout_secs,
            max_source_bytes,
            shared_listener,
            foreign_actions,
            write_scope,
            grant,
        })
    }
}

/// Parse `RESTACT_MCP_HOSTS=alpha=http://a:8080,beta=http://b:8080` into ordered,
/// validated `HostConfig`s. `global_bearer` is the already-read `RESTACT_MCP_BEARER`
/// fallback for hosts with no `RESTACT_MCP_BEARER_<NAME>` override of their own.
fn parse_hosts(
    raw: &str,
    get: &dyn Fn(&str) -> Option<String>,
    global_bearer: &Option<String>,
) -> anyhow::Result<Vec<HostConfig>> {
    let mut hosts = Vec::new();
    let mut seen_names = std::collections::HashSet::new();

    for (index, entry) in raw.split(',').enumerate() {
        // An entry is named by position, and by its name only once the name passed the rule:
        // the raw text may hold a credential (`https://user:pw@host`).
        let position = index + 1;
        let entry = entry.trim();
        let Some((name, url)) = entry.split_once('=') else {
            anyhow::bail!("RESTACT_MCP_HOSTS entry {position} must be in 'name=url' form");
        };
        let name = name.trim();
        let url = url.trim();

        if name.is_empty() {
            anyhow::bail!("RESTACT_MCP_HOSTS entry {position} has an empty host name");
        }
        if !is_valid_host_name(name) {
            anyhow::bail!(
                "RESTACT_MCP_HOSTS entry {position} has an invalid host name; it must match ^[a-zA-Z0-9_-]{{1,32}}$"
            );
        }
        // A tool name is `<host>--<rest>`. A name with no `--` and no trailing `-` is the text
        // before the first `--` of every one of its tool names, so no host's prefix can match
        // another host's tools and a call is routed to exactly one host.
        if name.ends_with('-') || name.contains("--") {
            anyhow::bail!(
                "RESTACT_MCP_HOSTS host '{name}' (entry {position}) must not contain '--' or end \
                 in '-': tool names are '<host>--<tool>', so it could be mistaken for another host"
            );
        }
        if url.is_empty() {
            anyhow::bail!("RESTACT_MCP_HOSTS host '{name}' (entry {position}) has an empty url");
        }
        // Case-insensitive: names feed `RESTACT_MCP_BEARER_<NAME>` via `to_ascii_uppercase`
        // below, so "alpha" and "Alpha" would silently share one `RESTACT_MCP_BEARER_ALPHA`
        // override — a clash worth failing startup over even though the two names are
        // technically distinct strings.
        if !seen_names.insert(name.to_ascii_lowercase()) {
            anyhow::bail!("RESTACT_MCP_HOSTS has a duplicate host name (case-insensitive): '{name}'");
        }

        let bearer_key = format!("RESTACT_MCP_BEARER_{}", name.to_ascii_uppercase());
        let own = get(&bearer_key);
        let (bearer, token_source) = match (own, global_bearer) {
            (Some(own), _) => (Some(own), TokenSource::Own),
            (None, Some(global)) => (Some(global.clone()), TokenSource::Shared),
            (None, None) => (None, TokenSource::None),
        };
        // Deliberately NOT `.or_else(|| get("RESTACT_MCP_OPENAPI"))` — see `HostConfig::
        // openapi`'s doc comment: no global fallback, one doc describes one service.
        let openapi_key = format!("RESTACT_MCP_OPENAPI_{}", name.to_ascii_uppercase());
        let openapi = get(&openapi_key);
        hosts.push(HostConfig {
            name: name.to_string(),
            url: url.to_string(),
            bearer,
            token_source,
            openapi,
            openapi_var: openapi_key,
        });
    }

    // Nothing is shared with a single host, so its global token reads as its own.
    if let [only] = hosts.as_mut_slice() {
        if only.token_source == TokenSource::Shared {
            only.token_source = TokenSource::Own;
        }
    }
    if hosts.is_empty() {
        anyhow::bail!("RESTACT_MCP_HOSTS must contain at least one 'name=url' entry");
    }
    Ok(hosts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |key| pairs.iter().find(|(k, _)| *k == key).map(|(_, v)| v.to_string())
    }

    fn vars_owned(pairs: Vec<(String, String)>) -> impl Fn(&str) -> Option<String> {
        move |key| pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    fn ctx(url: &str, bearer: Option<&str>) -> Option<ContextDefault> {
        Some(ContextDefault {
            url: url.to_string(),
            bearer: bearer.map(str::to_string),
            is_default: false,
            grant: None,
        })
    }

    const SWITCHES: [&str; 4] = [
        "RESTACT_MCP_ALLOW_DEPLOY",
        "RESTACT_MCP_ALLOW_DATA_WRITES",
        "RESTACT_MCP_ALLOW_VERB_ADMIN",
        "RESTACT_MCP_ALLOW_REGISTRATIONS",
    ];

    fn switch_value(cfg: &Config, key: &str) -> bool {
        match key {
            "RESTACT_MCP_ALLOW_DEPLOY" => cfg.allow_deploy,
            "RESTACT_MCP_ALLOW_DATA_WRITES" => cfg.allow_data_writes,
            "RESTACT_MCP_ALLOW_VERB_ADMIN" => cfg.allow_verb_admin,
            _ => cfg.allow_registrations,
        }
    }

    const TWO_HOSTS: &str = "alpha=http://a:8080,beta=http://b:8080";
    const ACK: &str = "RESTACT_MCP_ALLOW_NONLOOPBACK";
    const SHARED: &str = "RESTACT_MCP_ALLOW_SHARED_LISTENER";
    const LISTEN_LOOPBACK: (&str, &str) = ("RESTACT_MCP_LISTEN", "127.0.0.1:9310");

    type SharedCase = (&'static str, Vec<(&'static str, &'static str)>, Option<ContextDefault>);

    fn listen_result(addr: &str, ack: bool) -> anyhow::Result<Option<std::net::SocketAddr>> {
        let mut pairs = vec![
            ("RESTACT_MCP_HOST_URL".to_string(), "http://127.0.0.1:8080".to_string()),
            ("RESTACT_MCP_LISTEN".to_string(), addr.to_string()),
        ];
        if ack {
            pairs.push((ACK.to_string(), "1".to_string()));
        }
        Config::from_vars(&vars_owned(pairs)).map(|c| c.listen)
    }

    fn listen_with_ack(addr: &str, value: &str) -> anyhow::Result<Option<std::net::SocketAddr>> {
        Config::from_vars(&vars_owned(vec![
            ("RESTACT_MCP_HOST_URL".to_string(), "http://127.0.0.1:8080".to_string()),
            ("RESTACT_MCP_LISTEN".to_string(), addr.to_string()),
            (ACK.to_string(), value.to_string()),
        ]))
        .map(|c| c.listen)
    }

    fn shared_cfg(extra: &[(&str, &str)], default: Option<ContextDefault>) -> anyhow::Result<Config> {
        let mut pairs: Vec<(String, String)> = vec![(LISTEN_LOOPBACK.0.to_string(), LISTEN_LOOPBACK.1.to_string())];
        pairs.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        Config::from_vars_with_default(&vars_owned(pairs), default)
    }

    fn shared_cfg_owned(extra: Vec<(String, String)>) -> anyhow::Result<Config> {
        let mut pairs: Vec<(String, String)> = vec![(LISTEN_LOOPBACK.0.to_string(), LISTEN_LOOPBACK.1.to_string())];
        pairs.extend(extra);
        Config::from_vars_with_default(&vars_owned(pairs), None)
    }

    fn shared_parts() -> Vec<SharedCase> {
        vec![
            (
                "file root",
                vec![("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"), ("RESTACT_MCP_FILE_ROOT", "/srv/files")],
                None,
            ),
            (
                "global bearer",
                vec![("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"), ("RESTACT_MCP_BEARER", "tok")],
                None,
            ),
            (
                "per-host bearer",
                vec![("RESTACT_MCP_HOSTS", "alpha=http://127.0.0.1:8080"), ("RESTACT_MCP_BEARER_ALPHA", "tok")],
                None,
            ),
            ("context default bearer", vec![], ctx("http://127.0.0.1:8080", Some("tok"))),
        ]
    }

    #[test]
    fn target_and_context_default_precedence() {
        let built_in_default =
            Some(ContextDefault { url: DEFAULT_HOST_URL.to_string(), bearer: None, is_default: true, grant: None });
        #[allow(clippy::type_complexity)]
        let cases: &[(&str, &[(&str, &str)], Option<ContextDefault>, &str, Option<&str>, Option<&str>)] = &[
            (
                "built-in default drops MCP bearer",
                &[("RESTACT_MCP_BEARER", "tok")],
                built_in_default,
                DEFAULT_HOST_URL,
                None,
                None,
            ),
            (
                "no host chosen drops MCP bearer",
                &[("RESTACT_MCP_BEARER", "secret-token")],
                None,
                DEFAULT_HOST_URL,
                None,
                None,
            ),
            (
                "context supplies url and bearer",
                &[],
                ctx("https://ctx.example", Some("tok")),
                "https://ctx.example",
                Some("tok"),
                Some("tok"),
            ),
            (
                "explicit bearer beats context token",
                &[("RESTACT_MCP_BEARER", "env")],
                ctx("https://ctx.example", Some("tok")),
                "https://ctx.example",
                Some("env"),
                Some("env"),
            ),
            (
                "explicit HOST_URL ignores context",
                &[("RESTACT_MCP_HOST_URL", "http://env:1")],
                ctx("https://ctx.example", Some("tok")),
                "http://env:1",
                None,
                None,
            ),
            (
                "explicit HOSTS ignores context",
                &[("RESTACT_MCP_HOSTS", "a=http://a:1")],
                ctx("https://ctx.example", Some("tok")),
                "http://a:1",
                None,
                None,
            ),
            (
                "custom HOST_URL",
                &[("RESTACT_MCP_HOST_URL", "https://host.example:9090")],
                None,
                "https://host.example:9090",
                None,
                None,
            ),
            (
                "chosen HOST_URL gets global bearer",
                &[("RESTACT_MCP_HOST_URL", "https://host.example:9090"), ("RESTACT_MCP_BEARER", "secret-token")],
                None,
                "https://host.example:9090",
                Some("secret-token"),
                Some("secret-token"),
            ),
            (
                "loopback HOST_URL gets global bearer",
                &[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"), ("RESTACT_MCP_BEARER", "global-token")],
                None,
                "http://127.0.0.1:8080",
                Some("global-token"),
                Some("global-token"),
            ),
        ];
        for (label, env, default, want_url, want_host_bearer, want_cfg_bearer) in cases {
            let pairs = env.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
            let cfg = Config::from_vars_with_default(&vars_owned(pairs), default.clone())
                .unwrap_or_else(|e| panic!("{label}: {e}"));
            assert_eq!(cfg.hosts[0].url, *want_url, "{label}");
            assert_eq!(cfg.hosts[0].bearer.as_deref(), *want_host_bearer, "{label}");
            assert_eq!(cfg.bearer.as_deref(), *want_cfg_bearer, "{label}");
        }

        let d = Config::from_vars(&vars(&[])).unwrap();
        assert_eq!(d.hosts.len(), 1);
        assert_eq!(d.hosts[0].name, "default");
        assert_eq!(d.hosts[0].url, DEFAULT_HOST_URL);
        assert_eq!(d.bearer, None);
        assert!(d.allow_deploy);
        assert!(d.allow_data_writes);
        assert!(!d.allow_verb_admin);
        assert!(!d.allow_registrations);
        assert_eq!(d.file_root, None);
        assert_eq!(d.request_timeout_secs, None);
        assert!(!d.multi_host);
        assert_eq!(d.listen, None);
        assert_eq!(d.page_size, None);
    }

    #[test]
    fn allow_switches_defaults_spellings_and_independence() {
        for key in SWITCHES {
            for raw in ["1", "true", "TRUE", "True", "on", "yes", "YES", " On "] {
                let cfg = Config::from_vars(&vars_owned(vec![(key.into(), raw.into())])).unwrap();
                assert!(switch_value(&cfg, key), "{key}={raw:?} must be on");
            }
            for raw in ["0", "false", "FALSE", "off", "no", "NO", " Off "] {
                let cfg = Config::from_vars(&vars_owned(vec![(key.into(), raw.into())])).unwrap();
                assert!(!switch_value(&cfg, key), "{key}={raw:?} must be off");
            }
        }
        #[allow(clippy::type_complexity)]
        let combos: &[(&str, &[(&str, &str)], (bool, bool, bool, bool))] = &[
            (
                "deploy off only",
                &[("RESTACT_MCP_ALLOW_DEPLOY", "false"), ("RESTACT_MCP_ALLOW_DATA_WRITES", "true")],
                (false, true, false, false),
            ),
            (
                "data_writes off only",
                &[("RESTACT_MCP_ALLOW_DEPLOY", "true"), ("RESTACT_MCP_ALLOW_DATA_WRITES", "false")],
                (true, false, false, false),
            ),
            ("verb_admin on only", &[("RESTACT_MCP_ALLOW_VERB_ADMIN", "1")], (true, true, true, false)),
            ("registrations on only", &[("RESTACT_MCP_ALLOW_REGISTRATIONS", "true")], (true, true, false, true)),
        ];
        for (label, env, (deploy, writes, admin, regs)) in combos {
            let pairs = env.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
            let cfg = Config::from_vars(&vars_owned(pairs)).unwrap();
            assert_eq!(
                (cfg.allow_deploy, cfg.allow_data_writes, cfg.allow_verb_admin, cfg.allow_registrations),
                (*deploy, *writes, *admin, *regs),
                "{label}"
            );
        }
    }

    #[test]
    fn allow_switches_reject_empty_and_invalid_values_without_echo() {
        for key in SWITCHES {
            for raw in ["", "  "] {
                let err = Config::from_vars(&vars_owned(vec![(key.into(), raw.into())]))
                    .expect_err("an empty switch value must be a configuration error");
                let msg = format!("{err:#}");
                assert!(msg.contains(key), "message must name {key} for {raw:?}: {msg}");
            }
            for raw in ["maybe", "2", "enabled", "ja"] {
                let err = Config::from_vars(&vars_owned(vec![(key.into(), raw.into())]))
                    .expect_err("an unrecognised switch value must be a configuration error");
                let msg = format!("{err:#}");
                assert!(msg.contains(key), "message must name {key}: {msg}");
                assert!(msg.contains("1/true/on/yes"), "message must list the spellings: {msg}");
                assert!(!msg.contains(raw), "message must not echo the value {raw:?}: {msg}");
            }
        }
    }

    #[test]
    fn page_size_file_root_byte_caps_and_timeout_parsing() {
        assert_eq!(Config::from_vars(&vars(&[("RESTACT_MCP_PAGE_SIZE", "")])).unwrap().page_size, None);
        assert_eq!(Config::from_vars(&vars(&[("RESTACT_MCP_PAGE_SIZE", "2")])).unwrap().page_size, Some(2));
        for bad in ["0", "x"] {
            let err = Config::from_vars(&vars_owned(vec![("RESTACT_MCP_PAGE_SIZE".into(), bad.into())])).unwrap_err();
            assert!(err.to_string().contains("RESTACT_MCP_PAGE_SIZE"), "page_size={bad}: {err}");
        }

        assert_eq!(
            Config::from_vars(&vars(&[("RESTACT_MCP_FILE_ROOT", "/srv/blobs")])).unwrap().file_root,
            Some(std::path::PathBuf::from("/srv/blobs"))
        );
        assert_eq!(Config::from_vars(&vars(&[("RESTACT_MCP_FILE_ROOT", "")])).unwrap().file_root, None);

        assert_eq!(Config::from_vars(&vars(&[])).unwrap().max_blob_bytes, 25 * 1024 * 1024);
        assert_eq!(
            Config::from_vars(&vars(&[("RESTACT_MCP_MAX_BLOB_BYTES", "")])).unwrap().max_blob_bytes,
            25 * 1024 * 1024
        );
        assert_eq!(Config::from_vars(&vars(&[("RESTACT_MCP_MAX_BLOB_BYTES", "2048")])).unwrap().max_blob_bytes, 2048);
        for bad in ["0", "-1", "lots", "1.5"] {
            let err =
                Config::from_vars(&vars_owned(vec![("RESTACT_MCP_MAX_BLOB_BYTES".into(), bad.into())])).expect_err(bad);
            assert!(err.to_string().contains("RESTACT_MCP_MAX_BLOB_BYTES"), "{bad}: {err}");
        }

        assert_eq!(Config::from_vars(&vars(&[])).unwrap().max_source_bytes, 256 * 1024);
        assert_eq!(Config::from_vars(&vars(&[("RESTACT_MCP_MAX_SOURCE_BYTES", "64")])).unwrap().max_source_bytes, 64);
        for bad in ["0", "-1", "lots"] {
            let err = Config::from_vars(&vars_owned(vec![("RESTACT_MCP_MAX_SOURCE_BYTES".into(), bad.into())]))
                .expect_err(bad);
            assert!(err.to_string().contains("RESTACT_MCP_MAX_SOURCE_BYTES"), "{bad}: {err}");
        }

        assert_eq!(
            Config::from_vars(&vars(&[("RESTACT_MCP_REQUEST_TIMEOUT_SECS", "7")])).unwrap().request_timeout_secs,
            Some(7)
        );
        for bad in ["0", "x", "-3", "1.5"] {
            let err = Config::from_vars(&vars_owned(vec![("RESTACT_MCP_REQUEST_TIMEOUT_SECS".into(), bad.into())]))
                .unwrap_err();
            assert!(err.to_string().contains("RESTACT_MCP_REQUEST_TIMEOUT_SECS"), "{bad:?}: {err}");
        }
    }

    #[test]
    fn hosts_env_valid_parsing_and_multi_host_flag() {
        let two = Config::from_vars(&vars(&[("RESTACT_MCP_HOSTS", TWO_HOSTS)])).unwrap();
        assert_eq!(two.hosts.len(), 2);
        assert_eq!((two.hosts[0].name.as_str(), two.hosts[0].url.as_str()), ("alpha", "http://a:8080"));
        assert_eq!((two.hosts[1].name.as_str(), two.hosts[1].url.as_str()), ("beta", "http://b:8080"));
        assert!(two.multi_host);

        let replaces = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOST_URL", "http://ignored:1"),
            ("RESTACT_MCP_HOSTS", "alpha=http://a:8080"),
        ]))
        .unwrap();
        assert_eq!(replaces.hosts.len(), 1);
        assert_eq!((replaces.hosts[0].name.as_str(), replaces.hosts[0].url.as_str()), ("alpha", "http://a:8080"));
        assert!(replaces.multi_host, "single named host still enables multi_host naming");
    }

    #[test]
    fn hosts_env_validation_errors() {
        let long = format!("{}=http://a:8080", "a".repeat(33));
        let cases: &[(&str, &str, &[&str])] = &[
            ("invalid chars", "al pha=http://a:8080", &["RESTACT_MCP_HOSTS"]),
            ("name over 32 chars", &long, &["RESTACT_MCP_HOSTS"]),
            ("duplicate exact", "alpha=http://a:8080,alpha=http://b:8080", &["duplicate"]),
            (
                "duplicate case-insensitive",
                "alpha=http://a:8080,Alpha=http://b:8080",
                &["duplicate", "case-insensitive"],
            ),
            ("empty url", "alpha=", &["RESTACT_MCP_HOSTS"]),
            ("empty name", "=http://a:8080", &["RESTACT_MCP_HOSTS"]),
            ("ambiguous double dash", "a=http://a:1,a--b=http://b:1", &["a--b", "--"]),
            ("ambiguous trailing dash", "a=http://a:1,a-=http://b:1", &["a-", "--"]),
        ];
        for (label, raw, needles) in cases {
            let msg = Config::from_vars(&vars_owned(vec![("RESTACT_MCP_HOSTS".into(), (*raw).into())]))
                .expect_err(label)
                .to_string();
            for needle in *needles {
                assert!(msg.contains(needle), "{label}: expected {needle:?} in {msg}");
            }
        }
    }

    #[test]
    fn multi_host_bearer_resolution_and_token_sources() {
        let cfg = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOSTS", TWO_HOSTS),
            ("RESTACT_MCP_BEARER_ALPHA", "alpha-token"),
            ("RESTACT_MCP_BEARER", "global-token"),
            ("RESTACT_MCP_SHARED_BEARER", "1"),
        ]))
        .unwrap();
        assert_eq!(cfg.hosts[0].bearer.as_deref(), Some("alpha-token"));
        assert_eq!(cfg.hosts[1].bearer.as_deref(), Some("global-token"));

        let cfg = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOSTS", TWO_HOSTS),
            ("RESTACT_MCP_BEARER_ALPHA", "alpha-token"),
            ("RESTACT_MCP_BEARER_BETA", "beta-token"),
            ("RESTACT_MCP_BEARER", "global-token"),
        ]))
        .unwrap();
        assert_eq!(cfg.hosts[0].bearer.as_deref(), Some("alpha-token"));
        assert_eq!(cfg.hosts[1].bearer.as_deref(), Some("beta-token"));

        let cfg =
            Config::from_vars(&vars(&[("RESTACT_MCP_HOSTS", TWO_HOSTS), ("RESTACT_MCP_BEARER_ALPHA", "alpha-token")]))
                .unwrap();
        assert_eq!(cfg.hosts[1].bearer, None);

        let a = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOSTS", "alpha=http://a:8080"),
            ("RESTACT_MCP_BEARER", "global-token"),
        ]))
        .unwrap();
        let b =
            Config::from_vars(&vars(&[("RESTACT_MCP_HOST_URL", "http://a:1"), ("RESTACT_MCP_BEARER", "g")])).unwrap();
        assert_eq!(a.hosts[0].bearer.as_deref(), Some("global-token"));
        assert_eq!(a.hosts[0].token_source, TokenSource::Own);
        assert_eq!(b.hosts[0].token_source, TokenSource::Own);

        let cfg = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOSTS", "a=http://a:1,b=http://b:1,c=http://c:1"),
            ("RESTACT_MCP_BEARER", "g"),
            ("RESTACT_MCP_BEARER_A", "ta"),
            ("RESTACT_MCP_SHARED_BEARER", "1"),
        ]))
        .unwrap();
        assert_eq!(cfg.hosts[0].token_source, TokenSource::Own);
        assert_eq!(cfg.hosts[1].token_source, TokenSource::Shared);
        assert_eq!(
            Config::from_vars(&vars(&[("RESTACT_MCP_HOSTS", TWO_HOSTS)])).unwrap().hosts[0].token_source,
            TokenSource::None
        );

        for on in ["1", "true", "on", "yes", "TRUE"] {
            let pairs = vec![
                ("RESTACT_MCP_HOSTS".to_string(), TWO_HOSTS.to_string()),
                ("RESTACT_MCP_BEARER".to_string(), "global-token".to_string()),
                ("RESTACT_MCP_SHARED_BEARER".to_string(), on.to_string()),
            ];
            let cfg = Config::from_vars(&vars_owned(pairs)).unwrap_or_else(|e| panic!("{on}: {e}"));
            assert_eq!(cfg.hosts[0].bearer.as_deref(), Some("global-token"), "{on}");
            assert_eq!(cfg.hosts[1].bearer.as_deref(), Some("global-token"), "{on}");
        }
    }

    #[test]
    fn multi_host_shared_bearer_refusals_and_listener_interactions() {
        let msg = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOSTS", TWO_HOSTS),
            ("RESTACT_MCP_BEARER_ALPHA", "alpha-token"),
            ("RESTACT_MCP_BEARER", "global-token"),
        ]))
        .expect_err("global token must not silently reach a tokenless host")
        .to_string();
        assert!(
            msg.contains("beta")
                && msg.contains("RESTACT_MCP_BEARER_BETA")
                && msg.contains("RESTACT_MCP_SHARED_BEARER"),
            "{msg}"
        );
        assert!(!msg.contains("RESTACT_MCP_BEARER_ALPHA"), "{msg}");
        assert!(!msg.contains("global-token") && !msg.contains("alpha-token"), "{msg}");

        let msg = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOSTS", "alpha=http://a:8080,beta=http://b:8080,gamma=http://c:8080"),
            ("RESTACT_MCP_BEARER_BETA", "beta-token"),
            ("RESTACT_MCP_BEARER", "global-token"),
        ]))
        .expect_err("alpha and gamma have no token")
        .to_string();
        assert!(msg.contains("RESTACT_MCP_BEARER_ALPHA") && msg.contains("RESTACT_MCP_BEARER_GAMMA"), "{msg}");
        assert!(!msg.contains("RESTACT_MCP_BEARER_BETA"), "{msg}");

        for off in ["0", "false", "off", "no"] {
            let pairs = vec![
                ("RESTACT_MCP_HOSTS".to_string(), TWO_HOSTS.to_string()),
                ("RESTACT_MCP_BEARER".to_string(), "global-token".to_string()),
                ("RESTACT_MCP_SHARED_BEARER".to_string(), off.to_string()),
            ];
            assert!(Config::from_vars(&vars_owned(pairs)).is_err(), "{off}");
        }

        let msg = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOSTS", TWO_HOSTS),
            ("RESTACT_MCP_BEARER", "global-token"),
            ("RESTACT_MCP_BEARER_ALPHA", "a-token"),
            ("RESTACT_MCP_BEARER_BETA", "b-token"),
            ("RESTACT_MCP_SHARED_BEARER", "maybe-sorta"),
        ]))
        .expect_err("malformed switch")
        .to_string();
        assert!(msg.contains("RESTACT_MCP_SHARED_BEARER is not a boolean"), "{msg}");
        assert!(!msg.contains("maybe-sorta"), "{msg}");

        let base = vec![
            ("RESTACT_MCP_LISTEN".to_string(), "127.0.0.1:9310".to_string()),
            (SHARED.to_string(), "1".to_string()),
            ("RESTACT_MCP_HOSTS".to_string(), TWO_HOSTS.to_string()),
            ("RESTACT_MCP_BEARER".to_string(), "global-token".to_string()),
            ("RESTACT_MCP_BEARER_ALPHA".to_string(), "alpha-token".to_string()),
        ];
        let msg = Config::from_vars(&vars_owned(base.clone())).expect_err("still refuses").to_string();
        assert!(msg.contains("RESTACT_MCP_BEARER_BETA") && msg.contains("RESTACT_MCP_SHARED_BEARER"), "{msg}");
        let mut shared = base;
        shared.push(("RESTACT_MCP_SHARED_BEARER".to_string(), "1".to_string()));
        assert_eq!(Config::from_vars(&vars_owned(shared)).unwrap().hosts[1].token_source, TokenSource::Shared);

        let msg = Config::from_vars(&vars(&[
            ("RESTACT_MCP_LISTEN", "127.0.0.1:9310"),
            ("RESTACT_MCP_HOSTS", TWO_HOSTS),
            ("RESTACT_MCP_BEARER", "g"),
            ("RESTACT_MCP_BEARER_ALPHA", "ta"),
        ]))
        .expect_err("refuses")
        .to_string();
        assert!(msg.contains(SHARED) && msg.contains("RESTACT_MCP_SHARED_BEARER"), "{msg}");
    }

    #[test]
    fn listen_address_loopback_and_nonloopback_rules() {
        let err = Config::from_vars(&vars(&[("RESTACT_MCP_LISTEN", "not-a-socket-addr")])).unwrap_err();
        assert!(err.to_string().contains("RESTACT_MCP_LISTEN"));
        for ack in [false, true] {
            let err = listen_result("localhost:9310", ack).unwrap_err();
            assert!(err.to_string().contains("RESTACT_MCP_LISTEN"), "localhost ack={ack}");
        }

        assert_eq!(Config::from_vars(&vars(&[(ACK, "1")])).unwrap().listen, None);
        assert_eq!(listen_result("   ", false).unwrap(), None);

        for addr in ["127.0.0.1:9310", "127.0.0.2:9310", "127.255.255.254:9310", "[::1]:9310"] {
            assert_eq!(listen_result(addr, false).unwrap(), Some(addr.parse().unwrap()), "{addr}");
        }

        for addr in [
            "0.0.0.0:9310",
            "192.168.1.20:9310",
            "10.0.0.5:9310",
            "[::]:9310",
            "[2001:db8::1]:9310",
            "[::ffff:127.0.0.1]:9310",
        ] {
            let msg = listen_result(addr, false).expect_err(addr).to_string();
            assert!(msg.contains("RESTACT_MCP_LISTEN") && msg.contains(ACK), "{addr}: {msg}");
            assert_eq!(listen_result(addr, true).unwrap(), Some(addr.parse().unwrap()), "{addr} with ack");
        }
    }

    #[test]
    fn listen_nonloopback_ack_switch_parsing() {
        for value in ["1", "true", "TRUE", "True", " true ", " 1 "] {
            assert!(listen_with_ack("0.0.0.0:9310", value).is_ok(), "{value:?} must open it");
        }
        for value in ["", "  ", "0", "false", "no", "yes", "on", "off", "garbage", "2"] {
            let msg =
                listen_with_ack("0.0.0.0:9310", value).expect_err(&format!("{value:?} must be refused")).to_string();
            assert!(msg.contains(ACK) && msg.contains("1") && msg.contains("true"), "{value:?}: {msg}");
            assert!(!msg.contains("garbage"), "never echo the value: {msg}");
        }
        for value in ["", "0", "false", "yes", "garbage"] {
            assert!(listen_with_ack("127.0.0.1:9310", value).is_err(), "{value:?}");
            assert!(Config::from_vars(&vars_owned(vec![(ACK.into(), value.into())])).is_err(), "{value:?}");
        }
        assert!(listen_with_ack("127.0.0.1:9310", "1").is_ok());
    }

    #[test]
    fn shared_listener_guard_refuses_and_accepts_parts() {
        let wanted = ["RESTACT_MCP_FILE_ROOT", "RESTACT_MCP_BEARER", "RESTACT_MCP_BEARER_ALPHA", "context"];
        for ((name, extra, default), want_var) in shared_parts().into_iter().zip(wanted) {
            let msg = shared_cfg(&extra, default).expect_err(name).to_string();
            assert!(
                msg.contains("RESTACT_MCP_LISTEN") && msg.contains(SHARED) && msg.contains("local"),
                "{name}: {msg}"
            );
            assert!(msg.contains(want_var), "{name}: wanted {want_var:?} in {msg}");
        }

        for value in ["1", "true", "on", "yes", "TRUE", "On", "YES"] {
            for (name, mut extra, default) in shared_parts() {
                extra.push((SHARED, value));
                let cfg = shared_cfg(&extra, default).unwrap_or_else(|e| panic!("{name}={value}: {e}"));
                assert_eq!(cfg.listen, Some("127.0.0.1:9310".parse().unwrap()), "{name}");
            }
        }
        for value in ["0", "false", "off", "no", "FALSE"] {
            for (name, mut extra, default) in shared_parts() {
                extra.push((SHARED, value));
                let msg = shared_cfg(&extra, default).expect_err(name).to_string();
                assert!(msg.contains("RESTACT_MCP_LISTEN"), "{name}={value}: {msg}");
            }
        }

        assert_eq!(
            shared_cfg(&[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080")], None).unwrap().listen,
            Some("127.0.0.1:9310".parse().unwrap())
        );
        assert!(shared_cfg(&[], ctx("http://127.0.0.1:8080", None)).is_ok());
        assert!(shared_cfg(
            &[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"), ("RESTACT_MCP_FILE_ROOT", "  ")],
            None
        )
        .is_ok());
        let acked = shared_cfg(
            &[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"), ("RESTACT_MCP_FILE_ROOT", "/srv/f"), (SHARED, "1")],
            None,
        )
        .unwrap();
        assert_eq!(acked.shared_listener, vec!["RESTACT_MCP_FILE_ROOT".to_string()]);
        let stdio = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"),
            ("RESTACT_MCP_FILE_ROOT", "/srv/files"),
            ("RESTACT_MCP_BEARER", "tok"),
        ]))
        .unwrap();
        assert_eq!(stdio.listen, None);
        assert!(stdio.file_root.is_some());
    }

    #[test]
    fn shared_listener_switch_validation_independence_and_redaction() {
        for value in ["", "  ", "2", "maybe", "garbage"] {
            for listening in [false, true] {
                let mut pairs = vec![
                    ("RESTACT_MCP_HOST_URL".to_string(), "http://127.0.0.1:8080".to_string()),
                    (SHARED.to_string(), value.to_string()),
                ];
                if listening {
                    pairs.push((LISTEN_LOOPBACK.0.to_string(), LISTEN_LOOPBACK.1.to_string()));
                }
                let msg = Config::from_vars(&vars_owned(pairs)).expect_err(value).to_string();
                assert!(msg.contains(SHARED), "{value:?}: {msg}");
                assert!(!msg.contains("garbage") && !msg.contains("maybe"), "never echo: {msg}");
            }
        }

        let err1 = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"),
            ("RESTACT_MCP_LISTEN", "0.0.0.0:9310"),
            ("RESTACT_MCP_FILE_ROOT", "/srv/files"),
            (SHARED, "1"),
        ]))
        .expect_err("needs nonloopback ack")
        .to_string();
        assert!(err1.contains(ACK), "{err1}");
        let err2 = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"),
            ("RESTACT_MCP_LISTEN", "0.0.0.0:9310"),
            ("RESTACT_MCP_FILE_ROOT", "/srv/files"),
            (ACK, "1"),
        ]))
        .expect_err("needs shared ack")
        .to_string();
        assert!(err2.contains(SHARED), "{err2}");
        assert!(Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"),
            ("RESTACT_MCP_LISTEN", "0.0.0.0:9310"),
            ("RESTACT_MCP_FILE_ROOT", "/srv/files"),
            (ACK, "1"),
            (SHARED, "1"),
        ]))
        .is_ok());

        let msg =
            shared_cfg(&[("RESTACT_MCP_HOSTS", "alpha=http://127.0.0.1:8080"), ("RESTACT_MCP_BEARER", "tok")], None)
                .expect_err("hosts+global")
                .to_string();
        assert!(msg.contains("RESTACT_MCP_BEARER"), "{msg}");
        for hosts in ["alpha=http://127.0.0.1:8080", "alpha=http://127.0.0.1:8080,beta=http://127.0.0.1:8081"] {
            let msg = shared_cfg_owned(vec![
                ("RESTACT_MCP_HOSTS".into(), hosts.into()),
                ("RESTACT_MCP_BEARER".into(), "tok".into()),
                ("RESTACT_MCP_SHARED_BEARER".into(), "1".into()),
            ])
            .expect_err("still refuses")
            .to_string();
            assert!(msg.contains("RESTACT_MCP_BEARER") && msg.contains(SHARED), "{msg}");
        }
        let msg = shared_cfg(&[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"), ("RESTACT_MCP_BEARER", "")], None)
            .expect_err("empty bearer")
            .to_string();
        assert!(msg.contains("RESTACT_MCP_BEARER"), "{msg}");

        let msg = shared_cfg(
            &[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"), ("RESTACT_MCP_BEARER", "s3cret-value")],
            None,
        )
        .expect_err("refuses")
        .to_string();
        assert!(!msg.contains("s3cret-value") && !msg.contains("FILE_ROOT") && !msg.contains("file root"), "{msg}");
        let msg =
            shared_cfg(&[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"), ("RESTACT_MCP_FILE_ROOT", "/srv/f")], None)
                .expect_err("refuses")
                .to_string();
        assert!(!msg.contains("fallback bearer"), "{msg}");
    }

    #[test]
    fn openapi_env_resolution_single_and_multi_host() {
        assert_eq!(Config::from_vars(&vars(&[])).unwrap().hosts[0].openapi, None);
        assert_eq!(
            Config::from_vars(&vars(&[("RESTACT_MCP_OPENAPI", "./openapi.yaml")])).unwrap().hosts[0].openapi.as_deref(),
            Some("./openapi.yaml")
        );
        let one = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOSTS", TWO_HOSTS),
            ("RESTACT_MCP_OPENAPI_ALPHA", "./alpha.openapi.yaml"),
        ]))
        .unwrap();
        assert_eq!(one.hosts[0].openapi.as_deref(), Some("./alpha.openapi.yaml"));
        assert_eq!(one.hosts[1].openapi, None);

        let both = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOSTS", TWO_HOSTS),
            ("RESTACT_MCP_OPENAPI_ALPHA", "./alpha.openapi.yaml"),
            ("RESTACT_MCP_OPENAPI_BETA", "./beta.openapi.json"),
        ]))
        .unwrap();
        assert_eq!(both.hosts[0].openapi.as_deref(), Some("./alpha.openapi.yaml"));
        assert_eq!(both.hosts[1].openapi.as_deref(), Some("./beta.openapi.json"));

        let no_fb = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOSTS", "alpha=http://a:8080"),
            ("RESTACT_MCP_OPENAPI", "./global.openapi.yaml"),
        ]))
        .unwrap();
        assert_eq!(no_fb.hosts[0].openapi, None);
    }

    #[test]
    fn write_scope_variable_parsing_and_rejection() {
        const VAR: &str = "RESTACT_MCP_WRITE_SCOPE";
        let sixteen = (0..16).map(|i| format!("\"p{i}\"")).collect::<Vec<_>>().join(", ");
        let seventeen = (0..17).map(|i| format!("\"p{i}\"")).collect::<Vec<_>>().join(", ");
        assert!(Config::from_vars(&vars(&[])).is_ok(), "unset is no scope");
        for raw in
            ["none", " none ", "\"a\"", "\"agent/notes\"", "  \"a/b\" ,\"c\"\t", "\"a/b\",\"c\"", sixteen.as_str()]
        {
            let got = Config::from_vars(&vars_owned(vec![(VAR.into(), raw.into())]));
            assert!(got.is_ok(), "{raw:?} is a scope the host accepts: {:?}", got.err());
        }
        for raw in [
            "",
            "   ",
            "agent/notes",
            "\"agent/notes",
            "\"a\", ",
            "\"a\",,\"b\"",
            "none, \"a\"",
            "\"a\", none",
            "None",
            "NONE",
            "none;x=1",
            "\"a\";x=1",
            "(\"a\" \"b\")",
            "\"a\" \"b\"",
            "\"\"",
            "\"a/\"",
            "\"/a\"",
            "\"a//b\"",
            "\"a/../b\"",
            "\"a/./b\"",
            "\"a/@b\"",
            "\"demo:act\"",
            "\"a/*\"",
            "\"a/{id}\"",
            "\"a b\"",
            "\"é\"",
            seventeen.as_str(),
        ] {
            let msg = Config::from_vars(&vars_owned(vec![(VAR.into(), raw.into())])).expect_err(raw).to_string();
            assert!(msg.contains(VAR), "{raw:?}: {msg}");
        }
    }

    #[test]
    fn foreign_actions_mode_parsing_and_rejection() {
        use crate::mcp::foreign::ForeignActions;
        assert_eq!(Config::from_vars(&vars(&[])).unwrap().foreign_actions, ForeignActions::ReadOnly);
        for (raw, want) in [
            ("refuse", ForeignActions::Refuse),
            ("read-only", ForeignActions::ReadOnly),
            ("allow", ForeignActions::Allow),
        ] {
            let cfg = Config::from_vars(&vars_owned(vec![("RESTACT_MCP_FOREIGN_ACTIONS".into(), raw.into())])).unwrap();
            assert_eq!(cfg.foreign_actions, want, "{raw}");
        }
        for raw in ["", "true", "readonly", "confirm", "refuse,allow", "deny"] {
            let msg = Config::from_vars(&vars_owned(vec![("RESTACT_MCP_FOREIGN_ACTIONS".into(), raw.into())]))
                .expect_err(raw)
                .to_string();
            assert!(msg.contains("RESTACT_MCP_FOREIGN_ACTIONS"), "{raw:?}: {msg}");
            if !raw.is_empty() {
                assert!(!msg.contains(raw), "must not echo {raw:?}: {msg}");
            }
        }
    }
}
