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
    // `cursor`), yet the reference host defaults `GET /v1`'s own page size to 1000 —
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
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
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
        let file_root = get("RESTACT_MCP_FILE_ROOT")
            .filter(|raw| !raw.trim().is_empty())
            .map(std::path::PathBuf::from);
        let request_timeout_secs = match get("RESTACT_MCP_REQUEST_TIMEOUT_SECS") {
            None => None,
            Some(raw) if raw.is_empty() => None,
            Some(raw) => match raw.parse::<u64>() {
                Ok(secs) if secs > 0 => Some(secs),
                _ => anyhow::bail!(
                    "RESTACT_MCP_REQUEST_TIMEOUT_SECS must be a positive integer, got '{raw}'"
                ),
            },
        };
        let foreign_actions = match get(crate::mcp::foreign::VARIABLE) {
            None => crate::mcp::foreign::ForeignActions::ReadOnly,
            Some(raw) => crate::mcp::foreign::ForeignActions::parse(&raw).map_err(anyhow::Error::msg)?,
        };
        let max_source_bytes = match get("RESTACT_MCP_MAX_SOURCE_BYTES") {
            None => crate::mcp::verb_admin::DEFAULT_MAX_SOURCE_BYTES,
            Some(raw) if raw.is_empty() => crate::mcp::verb_admin::DEFAULT_MAX_SOURCE_BYTES,
            Some(raw) => match raw.parse::<usize>() {
                Ok(bytes) if bytes > 0 => bytes,
                _ => anyhow::bail!(
                    "RESTACT_MCP_MAX_SOURCE_BYTES must be a positive integer, got '{raw}'"
                ),
            },
        };
        let max_blob_bytes = match get("RESTACT_MCP_MAX_BLOB_BYTES") {
            None => crate::mcp::blobs::DEFAULT_MAX_BLOB_BYTES,
            Some(raw) if raw.is_empty() => crate::mcp::blobs::DEFAULT_MAX_BLOB_BYTES,
            Some(raw) => match raw.parse::<usize>() {
                Ok(bytes) if bytes > 0 => bytes,
                _ => anyhow::bail!(
                    "RESTACT_MCP_MAX_BLOB_BYTES must be a positive integer, got '{raw}'"
                ),
            },
        };
        // Unset or empty => host default (None). Anything else must be a positive
        // integer; garbage or 0 fails startup rather than silently falling back — a
        // config error here is a startup error, matching the rest of this module.
        let page_size = match get("RESTACT_MCP_PAGE_SIZE") {
            None => None,
            Some(raw) if raw.is_empty() => None,
            Some(raw) => {
                let size: u32 = raw.parse().map_err(|_| {
                    anyhow::anyhow!("RESTACT_MCP_PAGE_SIZE must be a positive integer, got '{raw}'")
                })?;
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
                let addr: std::net::SocketAddr = raw.parse().map_err(|_| {
                    anyhow::anyhow!(
                        "RESTACT_MCP_LISTEN must be a host:port socket address"
                    )
                })?;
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
            anyhow::bail!(
                "RESTACT_MCP_HOSTS has a duplicate host name (case-insensitive): '{name}'"
            );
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
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.to_string())
        }
    }

    /// Like `vars`, but for values computed at test time (e.g. a generated long host
    /// name) that can't be `'static` string literals.
    fn vars_owned(pairs: Vec<(String, String)>) -> impl Fn(&str) -> Option<String> {
        move |key| pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    #[test]
    fn the_built_in_default_target_takes_no_mcp_bearer() {
        let d = Some(ContextDefault {
            url: DEFAULT_HOST_URL.to_string(),
            bearer: None,
            is_default: true,
            grant: None,
        });
        let cfg = Config::from_vars_with_default(&vars(&[("RESTACT_MCP_BEARER", "tok")]), d).unwrap();
        assert_eq!(cfg.bearer, None);
        assert_eq!(cfg.hosts[0].bearer, None);
    }

    fn ctx(url: &str, bearer: Option<&str>) -> Option<ContextDefault> {
        Some(ContextDefault {
            url: url.to_string(),
            bearer: bearer.map(str::to_string),
            is_default: false,
            grant: None,
        })
    }

    #[test]
    fn context_default_supplies_url_and_bearer() {
        let c = Config::from_vars_with_default(&vars(&[]), ctx("https://ctx.example", Some("tok")))
            .unwrap();
        assert_eq!(c.hosts[0].url, "https://ctx.example");
        assert_eq!(c.hosts[0].bearer.as_deref(), Some("tok"));
        assert_eq!(c.bearer.as_deref(), Some("tok"));
    }

    #[test]
    fn explicit_bearer_beats_the_context_token() {
        let c = Config::from_vars_with_default(
            &vars(&[("RESTACT_MCP_BEARER", "env")]),
            ctx("https://ctx.example", Some("tok")),
        )
        .unwrap();
        assert_eq!(c.hosts[0].url, "https://ctx.example");
        assert_eq!(c.hosts[0].bearer.as_deref(), Some("env"));
    }

    #[test]
    fn explicit_host_url_ignores_the_context_entirely() {
        let c = Config::from_vars_with_default(
            &vars(&[("RESTACT_MCP_HOST_URL", "http://env:1")]),
            ctx("https://ctx.example", Some("tok")),
        )
        .unwrap();
        assert_eq!(c.hosts[0].url, "http://env:1");
        assert_eq!(c.hosts[0].bearer, None);
        assert_eq!(c.bearer, None);
    }

    #[test]
    fn explicit_hosts_ignore_the_context_entirely() {
        let c = Config::from_vars_with_default(
            &vars(&[("RESTACT_MCP_HOSTS", "a=http://a:1")]),
            ctx("https://ctx.example", Some("tok")),
        )
        .unwrap();
        assert_eq!(c.hosts[0].url, "http://a:1");
        assert_eq!(c.hosts[0].bearer, None);
    }

    #[test]
    fn defaults_with_no_vars_set() {
        let config = Config::from_vars(&vars(&[])).unwrap();
        assert_eq!(config.hosts.len(), 1);
        assert_eq!(config.hosts[0].name, "default");
        assert_eq!(config.hosts[0].url, DEFAULT_HOST_URL);
        assert_eq!(config.bearer, None);
        assert!(config.allow_deploy);
        assert!(config.allow_data_writes);
    }

    #[test]
    fn custom_host_url() {
        let config = Config::from_vars(&vars(&[(
            "RESTACT_MCP_HOST_URL",
            "https://host.example:9090",
        )]))
        .unwrap();
        assert_eq!(config.hosts[0].url, "https://host.example:9090");
    }

    #[test]
    fn bearer_set_when_present() {
        let config = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOST_URL", "https://host.example:9090"),
            ("RESTACT_MCP_BEARER", "secret-token"),
        ]))
        .unwrap();
        assert_eq!(config.bearer, Some("secret-token".to_string()));
    }

    // restact#713: with no host chosen at all (no explicit target variable, no context default)
    // the host is the built-in 127.0.0.1:8080, which RESTACT_MCP_BEARER must not reach.
    #[test]
    fn no_host_chosen_takes_no_mcp_bearer() {
        let config = Config::from_vars_with_default(
            &vars(&[("RESTACT_MCP_BEARER", "secret-token")]),
            None,
        )
        .unwrap();
        assert_eq!(config.hosts[0].url, DEFAULT_HOST_URL);
        assert_eq!(config.bearer, None);
        assert_eq!(config.hosts[0].bearer, None);
    }

    #[test]
    fn allow_deploy_false_disables() {
        let config = Config::from_vars(&vars(&[("RESTACT_MCP_ALLOW_DEPLOY", "false")])).unwrap();
        assert!(!config.allow_deploy);
    }

    #[test]
    fn allow_deploy_zero_disables() {
        let config = Config::from_vars(&vars(&[("RESTACT_MCP_ALLOW_DEPLOY", "0")])).unwrap();
        assert!(!config.allow_deploy);
    }

    #[test]
    fn allow_deploy_unset_stays_true() {
        let config = Config::from_vars(&vars(&[])).unwrap();
        assert!(config.allow_deploy);
    }

    #[test]
    fn allow_deploy_true_stays_true() {
        let config = Config::from_vars(&vars(&[("RESTACT_MCP_ALLOW_DEPLOY", "true")])).unwrap();
        assert!(config.allow_deploy);
    }

    #[test]
    fn allow_deploy_uppercase_true_stays_true() {
        let config = Config::from_vars(&vars(&[("RESTACT_MCP_ALLOW_DEPLOY", "TRUE")])).unwrap();
        assert!(config.allow_deploy);
    }

    // --- the four ALLOW_* switches parse strictly (restact#650) -------------------------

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

    #[test]
    fn every_switch_accepts_the_full_boolean_spellings() {
        for key in SWITCHES {
            for raw in ["1", "true", "on", "yes", "YES", " On "] {
                let cfg = Config::from_vars(&vars_owned(vec![(key.into(), raw.into())])).unwrap();
                assert!(switch_value(&cfg, key), "{key}={raw:?} must be on");
            }
            for raw in ["0", "false", "off", "no", "NO", " Off "] {
                let cfg = Config::from_vars(&vars_owned(vec![(key.into(), raw.into())])).unwrap();
                assert!(!switch_value(&cfg, key), "{key}={raw:?} must be off");
            }
        }
    }

    #[test]
    fn every_switch_refuses_an_empty_value() {
        for key in SWITCHES {
            for raw in ["", "  "] {
                let err = Config::from_vars(&vars_owned(vec![(key.into(), raw.into())]))
                    .expect_err("an empty switch value must be a configuration error");
                let msg = format!("{err:#}");
                assert!(msg.contains(key), "message must name {key} for {raw:?}: {msg}");
            }
        }
    }

    #[test]
    fn every_switch_rejects_other_values_naming_the_variable_not_the_value() {
        for key in SWITCHES {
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

    // --- M7: RESTACT_MCP_ALLOW_DATA_WRITES ----------------------------------------------

    #[test]
    fn allow_data_writes_false_disables() {
        let config = Config::from_vars(&vars(&[("RESTACT_MCP_ALLOW_DATA_WRITES", "false")])).unwrap();
        assert!(!config.allow_data_writes);
    }

    #[test]
    fn allow_data_writes_zero_disables() {
        let config = Config::from_vars(&vars(&[("RESTACT_MCP_ALLOW_DATA_WRITES", "0")])).unwrap();
        assert!(!config.allow_data_writes);
    }

    #[test]
    fn allow_data_writes_unset_stays_true() {
        let config = Config::from_vars(&vars(&[])).unwrap();
        assert!(config.allow_data_writes);
    }

    #[test]
    fn allow_data_writes_true_stays_true() {
        let config = Config::from_vars(&vars(&[("RESTACT_MCP_ALLOW_DATA_WRITES", "true")])).unwrap();
        assert!(config.allow_data_writes);
    }

    #[test]
    fn allow_data_writes_uppercase_true_stays_true() {
        let config = Config::from_vars(&vars(&[("RESTACT_MCP_ALLOW_DATA_WRITES", "TRUE")])).unwrap();
        assert!(config.allow_data_writes);
    }

    /// The two gates are independent: disabling deploy must not disable data writes,
    /// and vice versa.
    #[test]
    fn allow_deploy_and_allow_data_writes_are_independent_knobs() {
        let config = Config::from_vars(&vars(&[
            ("RESTACT_MCP_ALLOW_DEPLOY", "false"),
            ("RESTACT_MCP_ALLOW_DATA_WRITES", "true"),
        ]))
        .unwrap();
        assert!(!config.allow_deploy);
        assert!(config.allow_data_writes);

        let config = Config::from_vars(&vars(&[
            ("RESTACT_MCP_ALLOW_DEPLOY", "true"),
            ("RESTACT_MCP_ALLOW_DATA_WRITES", "false"),
        ]))
        .unwrap();
        assert!(config.allow_deploy);
        assert!(!config.allow_data_writes);
    }

    #[test]
    fn page_size_unset_is_none() {
        let config = Config::from_vars(&vars(&[])).unwrap();
        assert_eq!(config.page_size, None);
    }

    #[test]
    fn page_size_empty_is_none() {
        let config = Config::from_vars(&vars(&[("RESTACT_MCP_PAGE_SIZE", "")])).unwrap();
        assert_eq!(config.page_size, None);
    }

    #[test]
    fn page_size_valid_positive_integer() {
        let config = Config::from_vars(&vars(&[("RESTACT_MCP_PAGE_SIZE", "2")])).unwrap();
        assert_eq!(config.page_size, Some(2));
    }

    #[test]
    fn page_size_zero_is_a_startup_error() {
        let err = Config::from_vars(&vars(&[("RESTACT_MCP_PAGE_SIZE", "0")])).unwrap_err();
        assert!(err.to_string().contains("RESTACT_MCP_PAGE_SIZE"));
    }

    #[test]
    fn page_size_non_numeric_is_a_startup_error() {
        let err = Config::from_vars(&vars(&[("RESTACT_MCP_PAGE_SIZE", "x")])).unwrap_err();
        assert!(err.to_string().contains("RESTACT_MCP_PAGE_SIZE"));
    }

    // --- M4: RESTACT_MCP_HOSTS / multi-host --------------------------------------------

    #[test]
    fn hosts_env_parses_two_hosts_in_declaration_order() {
        let config = Config::from_vars(&vars(&[(
            "RESTACT_MCP_HOSTS",
            "alpha=http://a:8080,beta=http://b:8080",
        )]))
        .unwrap();
        assert_eq!(config.hosts.len(), 2);
        assert_eq!(config.hosts[0].name, "alpha");
        assert_eq!(config.hosts[0].url, "http://a:8080");
        assert_eq!(config.hosts[1].name, "beta");
        assert_eq!(config.hosts[1].url, "http://b:8080");
        assert!(config.multi_host);
    }

    #[test]
    fn hosts_env_replaces_host_url_entirely() {
        let config = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOST_URL", "http://ignored:1"),
            ("RESTACT_MCP_HOSTS", "alpha=http://a:8080"),
        ]))
        .unwrap();
        assert_eq!(config.hosts.len(), 1);
        assert_eq!(config.hosts[0].name, "alpha");
        assert_eq!(config.hosts[0].url, "http://a:8080");
    }

    #[test]
    fn single_named_host_still_enables_multi_host_naming() {
        let config =
            Config::from_vars(&vars(&[("RESTACT_MCP_HOSTS", "alpha=http://a:8080")])).unwrap();
        assert_eq!(config.hosts.len(), 1);
        assert!(config.multi_host);
    }

    #[test]
    fn no_hosts_env_stays_single_unnamed_host() {
        let config = Config::from_vars(&vars(&[])).unwrap();
        assert!(!config.multi_host);
        assert_eq!(config.hosts[0].name, "default");
    }

    #[test]
    fn hosts_env_invalid_name_chars_is_a_startup_error() {
        let err =
            Config::from_vars(&vars(&[("RESTACT_MCP_HOSTS", "al pha=http://a:8080")])).unwrap_err();
        assert!(err.to_string().contains("RESTACT_MCP_HOSTS"));
    }

    #[test]
    fn hosts_env_name_over_32_chars_is_a_startup_error() {
        let long_name = "a".repeat(33);
        let raw = format!("{long_name}=http://a:8080");
        let err =
            Config::from_vars(&vars_owned(vec![("RESTACT_MCP_HOSTS".to_string(), raw)])).unwrap_err();
        assert!(err.to_string().contains("RESTACT_MCP_HOSTS"));
    }

    #[test]
    fn hosts_env_duplicate_name_is_a_startup_error() {
        let err = Config::from_vars(&vars(&[(
            "RESTACT_MCP_HOSTS",
            "alpha=http://a:8080,alpha=http://b:8080",
        )]))
        .unwrap_err();
        assert!(err.to_string().contains("duplicate"));
    }

    #[test]
    fn hosts_env_duplicate_name_differing_only_in_case_is_a_startup_error() {
        // "alpha" and "Alpha" would otherwise silently share one
        // RESTACT_MCP_BEARER_ALPHA override (both upper-case to the same env key) — the
        // duplicate check must catch this, not just byte-for-byte-identical names.
        let err = Config::from_vars(&vars(&[(
            "RESTACT_MCP_HOSTS",
            "alpha=http://a:8080,Alpha=http://b:8080",
        )]))
        .unwrap_err();
        assert!(err.to_string().contains("duplicate"));
        assert!(err.to_string().contains("case-insensitive"));
    }

    #[test]
    fn hosts_env_empty_url_is_a_startup_error() {
        let err = Config::from_vars(&vars(&[("RESTACT_MCP_HOSTS", "alpha=")])).unwrap_err();
        assert!(err.to_string().contains("RESTACT_MCP_HOSTS"));
    }

    #[test]
    fn hosts_env_empty_name_is_a_startup_error() {
        let err = Config::from_vars(&vars(&[("RESTACT_MCP_HOSTS", "=http://a:8080")])).unwrap_err();
        assert!(err.to_string().contains("RESTACT_MCP_HOSTS"));
    }

    // Two or more hosts: the global token is only ever applied to a host that has no token of
    // its own when the operator acknowledged sharing it; otherwise the bridge refuses to start.
    const TWO_HOSTS: &str = "alpha=http://a:8080,beta=http://b:8080";

    #[test]
    fn bearer_per_host_override_beats_the_shared_global_and_the_global_fills_the_rest() {
        let config = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOSTS", TWO_HOSTS),
            ("RESTACT_MCP_BEARER_ALPHA", "alpha-token"),
            ("RESTACT_MCP_BEARER", "global-token"),
            ("RESTACT_MCP_SHARED_BEARER", "1"),
        ]))
        .unwrap();
        assert_eq!(config.hosts[0].bearer.as_deref(), Some("alpha-token"));
        assert_eq!(config.hosts[1].bearer.as_deref(), Some("global-token"));
    }

    #[test]
    fn two_hosts_with_a_global_bearer_and_a_host_lacking_its_own_refuse() {
        let err = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOSTS", TWO_HOSTS),
            ("RESTACT_MCP_BEARER_ALPHA", "alpha-token"),
            ("RESTACT_MCP_BEARER", "global-token"),
        ]))
        .expect_err("the global token must not silently reach a host with no token of its own");
        let msg = err.to_string();
        assert!(msg.contains("beta"), "must name the host: {msg}");
        assert!(msg.contains("RESTACT_MCP_BEARER_BETA"), "must name the per-host fix: {msg}");
        assert!(msg.contains("RESTACT_MCP_SHARED_BEARER"), "must name the opt-in fix: {msg}");
        assert!(!msg.contains("RESTACT_MCP_BEARER_ALPHA"), "alpha has its own token: {msg}");
        assert!(!msg.contains("global-token") && !msg.contains("alpha-token"), "no token value: {msg}");
    }

    #[test]
    fn the_refusal_names_every_host_without_its_own_token() {
        let msg = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOSTS", "alpha=http://a:8080,beta=http://b:8080,gamma=http://c:8080"),
            ("RESTACT_MCP_BEARER_BETA", "beta-token"),
            ("RESTACT_MCP_BEARER", "global-token"),
        ]))
        .expect_err("alpha and gamma have no token of their own")
        .to_string();
        assert!(msg.contains("RESTACT_MCP_BEARER_ALPHA"), "{msg}");
        assert!(msg.contains("RESTACT_MCP_BEARER_GAMMA"), "{msg}");
        assert!(!msg.contains("RESTACT_MCP_BEARER_BETA"), "{msg}");
    }

    #[test]
    fn shared_bearer_off_spellings_still_refuse() {
        for off in ["0", "false", "off", "no"] {
            let pairs = vec![
                ("RESTACT_MCP_HOSTS".to_string(), TWO_HOSTS.to_string()),
                ("RESTACT_MCP_BEARER".to_string(), "global-token".to_string()),
                ("RESTACT_MCP_SHARED_BEARER".to_string(), off.to_string()),
            ];
            assert!(Config::from_vars(&vars_owned(pairs)).is_err(), "{off}");
        }
    }

    #[test]
    fn shared_bearer_on_spellings_are_accepted_and_give_the_global_token_to_every_host() {
        for on in ["1", "true", "on", "yes", "TRUE"] {
            let pairs = vec![
                ("RESTACT_MCP_HOSTS".to_string(), TWO_HOSTS.to_string()),
                ("RESTACT_MCP_BEARER".to_string(), "global-token".to_string()),
                ("RESTACT_MCP_SHARED_BEARER".to_string(), on.to_string()),
            ];
            let config = Config::from_vars(&vars_owned(pairs)).unwrap_or_else(|e| panic!("{on}: {e}"));
            assert_eq!(config.hosts[0].bearer.as_deref(), Some("global-token"), "{on}");
            assert_eq!(config.hosts[1].bearer.as_deref(), Some("global-token"), "{on}");
        }
    }

    #[test]
    fn a_malformed_shared_bearer_value_is_an_error_naming_the_variable_and_not_the_value() {
        // Every host has its own token, so the only possible refusal is the switch parser's.
        let err = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOSTS", TWO_HOSTS),
            ("RESTACT_MCP_BEARER", "global-token"),
            ("RESTACT_MCP_BEARER_ALPHA", "a-token"),
            ("RESTACT_MCP_BEARER_BETA", "b-token"),
            ("RESTACT_MCP_SHARED_BEARER", "maybe-sorta"),
        ]))
        .expect_err("a non-boolean switch is a startup error");
        let msg = err.to_string();
        assert!(msg.contains("RESTACT_MCP_SHARED_BEARER is not a boolean"), "{msg}");
        assert!(!msg.contains("maybe-sorta"), "{msg}");
    }

    #[test]
    fn a_listener_with_the_shared_listener_ack_still_refuses_a_global_token_for_a_tokenless_host() {
        let base = vec![
            ("RESTACT_MCP_LISTEN".to_string(), "127.0.0.1:9310".to_string()),
            ("RESTACT_MCP_ALLOW_SHARED_LISTENER".to_string(), "1".to_string()),
            ("RESTACT_MCP_HOSTS".to_string(), TWO_HOSTS.to_string()),
            ("RESTACT_MCP_BEARER".to_string(), "global-token".to_string()),
            ("RESTACT_MCP_BEARER_ALPHA".to_string(), "alpha-token".to_string()),
        ];
        let msg = Config::from_vars(&vars_owned(base.clone()))
            .expect_err("the shared-listener ack does not share a token across hosts")
            .to_string();
        assert!(msg.contains("RESTACT_MCP_BEARER_BETA"), "{msg}");
        assert!(msg.contains("RESTACT_MCP_SHARED_BEARER"), "{msg}");

        let mut shared = base;
        shared.push(("RESTACT_MCP_SHARED_BEARER".to_string(), "1".to_string()));
        let cfg = Config::from_vars(&vars_owned(shared)).unwrap();
        assert_eq!(cfg.hosts[1].token_source, TokenSource::Shared);
    }

    #[test]
    fn a_listener_missing_both_switches_names_both_in_one_error() {
        let msg = Config::from_vars(&vars(&[
            ("RESTACT_MCP_LISTEN", "127.0.0.1:9310"),
            ("RESTACT_MCP_HOSTS", TWO_HOSTS),
            ("RESTACT_MCP_BEARER", "g"),
            ("RESTACT_MCP_BEARER_ALPHA", "ta"),
        ]))
        .expect_err("refuses")
        .to_string();
        assert!(msg.contains("RESTACT_MCP_ALLOW_SHARED_LISTENER") && msg.contains("RESTACT_MCP_SHARED_BEARER"), "{msg}");
    }

    #[test]
    fn one_host_labels_its_global_token_own_by_either_form() {
        let a = Config::from_vars(&vars(&[("RESTACT_MCP_HOSTS", "a=http://a:1"), ("RESTACT_MCP_BEARER", "g")])).unwrap();
        let b = Config::from_vars(&vars(&[("RESTACT_MCP_HOST_URL", "http://a:1"), ("RESTACT_MCP_BEARER", "g")])).unwrap();
        assert_eq!(a.hosts[0].token_source, TokenSource::Own);
        assert_eq!(b.hosts[0].token_source, TokenSource::Own);
    }

    #[test]
    fn each_host_records_where_its_token_came_from() {
        let cfg = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOSTS", "a=http://a:1,b=http://b:1,c=http://c:1"),
            ("RESTACT_MCP_BEARER", "g"),
            ("RESTACT_MCP_BEARER_A", "ta"),
            ("RESTACT_MCP_SHARED_BEARER", "1"),
        ]))
        .unwrap();
        assert_eq!(cfg.hosts[0].token_source, TokenSource::Own);
        assert_eq!(cfg.hosts[1].token_source, TokenSource::Shared);
        let cfg = Config::from_vars(&vars(&[("RESTACT_MCP_HOSTS", TWO_HOSTS)])).unwrap();
        assert_eq!(cfg.hosts[0].token_source, TokenSource::None);
        let cfg = Config::from_vars(&vars(&[("RESTACT_MCP_HOST_URL", "http://a:1"), ("RESTACT_MCP_BEARER", "g")])).unwrap();
        assert_eq!(cfg.hosts[0].token_source, TokenSource::Own);
    }

    #[test]
    fn host_names_that_make_a_tool_prefix_ambiguous_are_refused() {
        for (hosts, named) in [
            ("a=http://a:1,a--b=http://b:1", "a--b"),
            ("a=http://a:1,a-=http://b:1", "a-"),
        ] {
            let msg = Config::from_vars(&vars_owned(vec![("RESTACT_MCP_HOSTS".to_string(), hosts.to_string())]))
                .expect_err("ambiguous prefix")
                .to_string();
            assert!(msg.contains(named) && msg.contains("--"), "{msg}");
        }
    }

    #[test]
    fn every_host_with_its_own_token_is_accepted_beside_a_global_token() {
        let config = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOSTS", TWO_HOSTS),
            ("RESTACT_MCP_BEARER_ALPHA", "alpha-token"),
            ("RESTACT_MCP_BEARER_BETA", "beta-token"),
            ("RESTACT_MCP_BEARER", "global-token"),
        ]))
        .unwrap();
        assert_eq!(config.hosts[0].bearer.as_deref(), Some("alpha-token"));
        assert_eq!(config.hosts[1].bearer.as_deref(), Some("beta-token"));
    }

    #[test]
    fn two_hosts_without_any_global_token_are_accepted_and_a_tokenless_host_stays_anonymous() {
        let config = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOSTS", TWO_HOSTS),
            ("RESTACT_MCP_BEARER_ALPHA", "alpha-token"),
        ]))
        .unwrap();
        assert_eq!(config.hosts[1].bearer, None);
    }

    #[test]
    fn one_named_host_with_a_global_token_never_refuses() {
        let config = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOSTS", "alpha=http://a:8080"),
            ("RESTACT_MCP_BEARER", "global-token"),
        ]))
        .unwrap();
        assert_eq!(config.hosts[0].bearer.as_deref(), Some("global-token"));
    }

    #[test]
    fn single_host_bearer_still_uses_global_fallback() {
        let config = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"),
            ("RESTACT_MCP_BEARER", "global-token"),
        ]))
        .unwrap();
        assert_eq!(config.hosts[0].bearer.as_deref(), Some("global-token"));
    }

    // --- M4: RESTACT_MCP_LISTEN ---------------------------------------------------------

    #[test]
    fn listen_unset_is_none() {
        let config = Config::from_vars(&vars(&[])).unwrap();
        assert_eq!(config.listen, None);
    }

    #[test]
    fn listen_valid_socket_addr_parses() {
        let config = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"),
            ("RESTACT_MCP_LISTEN", "127.0.0.1:9310"),
        ]))
        .unwrap();
        assert_eq!(config.listen, Some("127.0.0.1:9310".parse().unwrap()));
    }

    #[test]
    fn listen_invalid_socket_addr_is_a_startup_error() {
        let err =
            Config::from_vars(&vars(&[("RESTACT_MCP_LISTEN", "not-a-socket-addr")])).unwrap_err();
        assert!(err.to_string().contains("RESTACT_MCP_LISTEN"));
    }

    // --- Network-mode lock: RESTACT_MCP_LISTEN off loopback needs an acknowledgement ----
    //
    // Hardening item 1 (Chris, 2026-09-23). Loopback = 127.0.0.0/8 and ::1, decided by
    // PARSING the address (never a "localhost" string match). Everything else refuses
    // unless `RESTACT_MCP_ALLOW_NONLOOPBACK` is `1` or `true` (a strict switch; any other value
    // is a configuration error). The `warning:` line on boot is pinned at process
    // level in `cli/tests/mcp_listen_guard.rs`.

    const ACK: &str = "RESTACT_MCP_ALLOW_NONLOOPBACK";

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

    #[test]
    fn listen_non_loopback_refuses_without_the_acknowledgement() {
        for addr in [
            "0.0.0.0:9310",
            "192.168.1.20:9310",
            "10.0.0.5:9310",
            "[::]:9310",
            "[2001:db8::1]:9310",
            // IPv4-mapped IPv6 is NOT treated as loopback, even when it maps 127.0.0.1:
            // `Ipv6Addr::is_loopback` is false for it and a segment-exact definition
            // keeps one rule. Operators who mean loopback write 127.0.0.1 or [::1].
            "[::ffff:127.0.0.1]:9310",
        ] {
            let err = listen_result(addr, false)
                .expect_err(&format!("{addr} is off loopback and must be refused"));
            let msg = err.to_string();
            assert!(msg.contains("RESTACT_MCP_LISTEN"), "{addr}: {msg}");
            assert!(
                msg.contains(ACK),
                "{addr}: refusal must name the ack var: {msg}"
            );
        }
    }

    fn listen_with_ack(addr: &str, value: &str) -> anyhow::Result<Option<std::net::SocketAddr>> {
        Config::from_vars(&vars_owned(vec![
            ("RESTACT_MCP_HOST_URL".to_string(), "http://127.0.0.1:8080".to_string()),
            ("RESTACT_MCP_LISTEN".to_string(), addr.to_string()),
            (ACK.to_string(), value.to_string()),
        ]))
        .map(|c| c.listen)
    }

    // restact#640: the acknowledgement is a strict switch, `1` or `true` (any case, trimmed).
    #[test]
    fn nonloopback_ack_accepts_only_one_or_true() {
        for value in ["1", "true", "TRUE", "True", " true ", " 1 "] {
            assert!(listen_with_ack("0.0.0.0:9310", value).is_ok(), "{value:?} must open it");
        }
    }

    #[test]
    fn nonloopback_ack_refuses_every_other_value_naming_the_variable() {
        for value in ["", "  ", "0", "false", "no", "yes", "on", "off", "garbage", "2"] {
            let err = listen_with_ack("0.0.0.0:9310", value)
                .expect_err(&format!("{value:?} must be refused"));
            let msg = err.to_string();
            assert!(msg.contains(ACK), "{value:?}: {msg}");
            assert!(msg.contains("1") && msg.contains("true"), "{value:?}: {msg}");
            assert!(!msg.contains("garbage"), "never echo the value: {msg}");
        }
    }

    #[test]
    fn nonloopback_ack_bad_value_is_refused_on_loopback_too() {
        // Like every other `RESTACT_MCP_ALLOW_*` switch, a bad value is a configuration error
        // whether or not its gate is in play.
        for value in ["", "0", "false", "yes", "garbage"] {
            assert!(listen_with_ack("127.0.0.1:9310", value).is_err(), "{value:?}");
            assert!(
                Config::from_vars(&vars_owned(vec![(ACK.to_string(), value.to_string())])).is_err(),
                "{value:?} with no listen"
            );
        }
        assert!(listen_with_ack("127.0.0.1:9310", "1").is_ok());
    }

    #[test]
    fn listen_non_loopback_with_the_acknowledgement_boots() {
        for addr in [
            "0.0.0.0:9310",
            "192.168.1.20:9310",
            "[::]:9310",
            "[::ffff:127.0.0.1]:9310",
        ] {
            let got = listen_result(addr, true).unwrap();
            assert_eq!(got, Some(addr.parse().unwrap()), "{addr}");
        }
    }

    #[test]
    fn listen_loopback_never_needs_the_acknowledgement() {
        for addr in [
            "127.0.0.1:9310",
            // The whole 127.0.0.0/8 block is loopback, not just .1.
            "127.0.0.2:9310",
            "127.255.255.254:9310",
            "[::1]:9310",
        ] {
            let got = listen_result(addr, false).unwrap();
            assert_eq!(got, Some(addr.parse().unwrap()), "{addr}");
        }
    }

    #[test]
    fn listen_hostname_is_refused_even_with_the_acknowledgement() {
        // A hostname cannot be proven loopback without resolving it, and resolution is
        // attacker-influenceable config-time state. The address must be a literal IP
        // socket address; `localhost` is not special-cased. (Already true via the
        // SocketAddr parse — pinned so a "friendlier" resolver never relaxes it.)
        for ack in [false, true] {
            let err = listen_result("localhost:9310", ack).unwrap_err();
            assert!(err.to_string().contains("RESTACT_MCP_LISTEN"));
        }
    }

    #[test]
    fn listen_ack_is_not_needed_when_listen_is_unset_or_blank() {
        assert_eq!(
            Config::from_vars(&vars(&[(ACK, "1")])).unwrap().listen,
            None
        );
        assert_eq!(listen_result("   ", false).unwrap(), None);
    }

    // --- A listening bridge shares its local authority with every local process -------------
    //
    // `RESTACT_MCP_LISTEN` (loopback included) is reachable by every local user and process, and
    // a request without its own `Authorization` falls back to the bridge's bearer, while
    // `RESTACT_MCP_FILE_ROOT` gates file reads and overwrites as the bridge's uid. So LISTEN with
    // either part refuses to start unless `RESTACT_MCP_ALLOW_SHARED_LISTENER` acknowledges it (a
    // strict switch like the other `ALLOW_*` ones). LISTEN with neither part, and stdio, are
    // unchanged.

    const SHARED: &str = "RESTACT_MCP_ALLOW_SHARED_LISTENER";
    const LISTEN_LOOPBACK: (&str, &str) = ("RESTACT_MCP_LISTEN", "127.0.0.1:9310");

    type SharedCase = (
        &'static str,
        Vec<(&'static str, &'static str)>,
        Option<ContextDefault>,
    );

    fn shared_cfg(
        extra: &[(&str, &str)],
        default: Option<ContextDefault>,
    ) -> anyhow::Result<Config> {
        let mut pairs: Vec<(String, String)> = vec![(
            LISTEN_LOOPBACK.0.to_string(),
            LISTEN_LOOPBACK.1.to_string(),
        )];
        pairs.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        Config::from_vars_with_default(&vars_owned(pairs), default)
    }

    fn shared_cfg_owned(extra: Vec<(String, String)>) -> anyhow::Result<Config> {
        let mut pairs: Vec<(String, String)> = vec![(
            LISTEN_LOOPBACK.0.to_string(),
            LISTEN_LOOPBACK.1.to_string(),
        )];
        pairs.extend(extra);
        Config::from_vars_with_default(&vars_owned(pairs), None)
    }

    /// Each way a listener can share its authority: (name, env, context default).
    fn shared_parts() -> Vec<SharedCase> {
        vec![
            (
                "file root",
                vec![
                    ("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"),
                    ("RESTACT_MCP_FILE_ROOT", "/srv/files"),
                ],
                None,
            ),
            (
                "global bearer",
                vec![
                    ("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"),
                    ("RESTACT_MCP_BEARER", "tok"),
                ],
                None,
            ),
            (
                "per-host bearer",
                vec![
                    ("RESTACT_MCP_HOSTS", "alpha=http://127.0.0.1:8080"),
                    ("RESTACT_MCP_BEARER_ALPHA", "tok"),
                ],
                None,
            ),
            (
                "context default bearer",
                vec![],
                ctx("http://127.0.0.1:8080", Some("tok")),
            ),
        ]
    }

    #[test]
    fn a_listener_that_shares_its_authority_refuses_without_the_acknowledgement() {
        for (name, extra, default) in shared_parts() {
            let err = shared_cfg(&extra, default)
                .err()
                .unwrap_or_else(|| panic!("{name}: LISTEN must refuse to start"));
            let msg = err.to_string();
            assert!(msg.contains("RESTACT_MCP_LISTEN"), "{name}: {msg}");
            assert!(msg.contains(SHARED), "{name}: must name the acknowledgement: {msg}");
            assert!(msg.contains("local"), "{name}: must say who can reach it: {msg}");
        }
    }

    #[test]
    fn the_refusal_names_the_variable_that_caused_it() {
        let cases: [(usize, &str); 4] = [
            (0, "RESTACT_MCP_FILE_ROOT"),
            (1, "RESTACT_MCP_BEARER"),
            (2, "RESTACT_MCP_BEARER_ALPHA"),
            (3, "context"),
        ];
        for (i, wanted) in cases {
            let (name, extra, default) = shared_parts().swap_remove(i);
            let msg = shared_cfg(&extra, default).expect_err(name).to_string();
            assert!(msg.contains(wanted), "{name}: wanted {wanted:?} in {msg}");
        }
    }

    #[test]
    fn a_shared_listener_starts_with_the_acknowledgement() {
        for value in ["1", "true", "on", "yes", "TRUE", "On", "YES"] {
            for (name, mut extra, default) in shared_parts() {
                extra.push((SHARED, value));
                let cfg = shared_cfg(&extra, default)
                    .unwrap_or_else(|e| panic!("{name} with {SHARED}={value}: {e}"));
                assert_eq!(cfg.listen, Some("127.0.0.1:9310".parse().unwrap()), "{name}");
            }
        }
    }

    #[test]
    fn a_false_acknowledgement_does_not_lift_the_refusal() {
        for value in ["0", "false", "off", "no", "FALSE"] {
            for (name, mut extra, default) in shared_parts() {
                extra.push((SHARED, value));
                let err = shared_cfg(&extra, default)
                    .err()
                    .unwrap_or_else(|| panic!("{name} with {SHARED}={value} must still refuse"));
                assert!(err.to_string().contains("RESTACT_MCP_LISTEN"), "{name}: {err}");
            }
        }
    }

    #[test]
    fn an_invalid_shared_listener_acknowledgement_is_a_config_error_naming_the_variable() {
        // Strict like the other ALLOW_* switches: empty and unknown values are errors, with or
        // without a listener, and the value is never echoed.
        for value in ["", "  ", "2", "maybe", "garbage"] {
            for listening in [false, true] {
                let mut pairs: Vec<(String, String)> = vec![
                    ("RESTACT_MCP_HOST_URL".to_string(), "http://127.0.0.1:8080".to_string()),
                    (SHARED.to_string(), value.to_string()),
                ];
                if listening {
                    pairs.push((LISTEN_LOOPBACK.0.to_string(), LISTEN_LOOPBACK.1.to_string()));
                }
                let err = Config::from_vars(&vars_owned(pairs))
                    .err()
                    .unwrap_or_else(|| panic!("{value:?} (listening {listening}) must be an error"));
                let msg = err.to_string();
                assert!(msg.contains(SHARED), "{value:?}: {msg}");
                assert!(!msg.contains("garbage") && !msg.contains("maybe"), "never echo the value: {msg}");
            }
        }
    }

    #[test]
    fn the_shared_listener_acknowledgement_is_independent_of_the_nonloopback_one() {
        // It does not open an off-loopback listener...
        let err = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"),
            ("RESTACT_MCP_LISTEN", "0.0.0.0:9310"),
            ("RESTACT_MCP_FILE_ROOT", "/srv/files"),
            (SHARED, "1"),
        ]))
        .expect_err("off loopback still needs its own acknowledgement")
        .to_string();
        assert!(err.contains(ACK), "{err}");
        // ...and the other acknowledgement does not accept a shared authority.
        let err = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"),
            ("RESTACT_MCP_LISTEN", "0.0.0.0:9310"),
            ("RESTACT_MCP_FILE_ROOT", "/srv/files"),
            (ACK, "1"),
        ]))
        .expect_err("the non-loopback acknowledgement does not cover a shared file root")
        .to_string();
        assert!(err.contains(SHARED), "{err}");
        // Both together start it.
        assert!(Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"),
            ("RESTACT_MCP_LISTEN", "0.0.0.0:9310"),
            ("RESTACT_MCP_FILE_ROOT", "/srv/files"),
            (ACK, "1"),
            (SHARED, "1"),
        ]))
        .is_ok());
    }

    #[test]
    fn a_listener_with_neither_part_starts_without_the_acknowledgement() {
        let cfg = shared_cfg(&[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080")], None).unwrap();
        assert_eq!(cfg.listen, Some("127.0.0.1:9310".parse().unwrap()));
        // A context with no token, and a blank file root, share nothing.
        assert!(shared_cfg(&[], ctx("http://127.0.0.1:8080", None)).is_ok());
        assert!(shared_cfg(
            &[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"), ("RESTACT_MCP_FILE_ROOT", "  ")],
            None
        )
        .is_ok());
    }

    #[test]
    fn hosts_with_only_the_global_bearer_refuse() {
        let msg = shared_cfg(
            &[
                ("RESTACT_MCP_HOSTS", "alpha=http://127.0.0.1:8080"),
                ("RESTACT_MCP_BEARER", "tok"),
            ],
            None,
        )
        .expect_err("global bearer over HOSTS must refuse")
        .to_string();
        assert!(msg.contains("RESTACT_MCP_BEARER"), "{msg}");
    }

    #[test]
    fn shared_bearer_does_not_lift_the_listen_refusal_of_a_global_bearer_over_hosts() {
        for hosts in ["alpha=http://127.0.0.1:8080", "alpha=http://127.0.0.1:8080,beta=http://127.0.0.1:8081"] {
            let pairs = vec![
                ("RESTACT_MCP_HOSTS".to_string(), hosts.to_string()),
                ("RESTACT_MCP_BEARER".to_string(), "tok".to_string()),
                ("RESTACT_MCP_SHARED_BEARER".to_string(), "1".to_string()),
            ];
            let msg = shared_cfg_owned(pairs)
                .expect_err("LISTEN + global bearer must still refuse")
                .to_string();
            assert!(msg.contains("RESTACT_MCP_BEARER"), "{msg}");
            assert!(msg.contains(SHARED), "{msg}");
        }
    }

    #[test]
    fn a_set_but_empty_bearer_still_refuses() {
        let msg = shared_cfg(
            &[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"), ("RESTACT_MCP_BEARER", "")],
            None,
        )
        .expect_err("an empty bearer is still sent")
        .to_string();
        assert!(msg.contains("RESTACT_MCP_BEARER"), "{msg}");
    }

    #[test]
    fn the_refusal_never_echoes_a_bearer_and_names_only_the_present_part() {
        let msg = shared_cfg(
            &[
                ("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"),
                ("RESTACT_MCP_BEARER", "s3cret-value"),
            ],
            None,
        )
        .expect_err("refuses")
        .to_string();
        assert!(!msg.contains("s3cret-value"), "{msg}");
        assert!(!msg.contains("FILE_ROOT") && !msg.contains("file root"), "{msg}");
        let msg = shared_cfg(
            &[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"), ("RESTACT_MCP_FILE_ROOT", "/srv/f")],
            None,
        )
        .expect_err("refuses")
        .to_string();
        assert!(!msg.contains("fallback bearer"), "{msg}");
    }

    #[test]
    fn an_acknowledged_listener_records_the_shared_parts() {
        let cfg = shared_cfg(
            &[
                ("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"),
                ("RESTACT_MCP_FILE_ROOT", "/srv/f"),
                (SHARED, "1"),
            ],
            None,
        )
        .unwrap();
        assert_eq!(cfg.shared_listener, vec!["RESTACT_MCP_FILE_ROOT".to_string()]);
    }

    #[test]
    fn stdio_with_a_file_root_and_a_bearer_starts() {
        let cfg = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"),
            ("RESTACT_MCP_FILE_ROOT", "/srv/files"),
            ("RESTACT_MCP_BEARER", "tok"),
        ]))
        .unwrap();
        assert_eq!(cfg.listen, None);
        assert!(cfg.file_root.is_some());
    }

    // --- M5: RESTACT_MCP_OPENAPI / RESTACT_MCP_OPENAPI_<NAME> ----------------------------

    #[test]
    fn openapi_unset_is_none_single_host() {
        let config = Config::from_vars(&vars(&[])).unwrap();
        assert_eq!(config.hosts[0].openapi, None);
    }

    #[test]
    fn openapi_single_host_reads_the_global_var() {
        let config = Config::from_vars(&vars(&[("RESTACT_MCP_OPENAPI", "./openapi.yaml")])).unwrap();
        assert_eq!(config.hosts[0].openapi.as_deref(), Some("./openapi.yaml"));
    }

    #[test]
    fn openapi_multi_host_reads_the_per_name_var() {
        let config = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOSTS", "alpha=http://a:8080,beta=http://b:8080"),
            ("RESTACT_MCP_OPENAPI_ALPHA", "./alpha.openapi.yaml"),
        ]))
        .unwrap();
        assert_eq!(
            config.hosts[0].openapi.as_deref(),
            Some("./alpha.openapi.yaml")
        );
        // beta has no RESTACT_MCP_OPENAPI_BETA of its own — stays None (see the
        // no-fallback proof below for why it must NOT pick up a global value either).
        assert_eq!(config.hosts[1].openapi, None);
    }

    #[test]
    fn openapi_multi_host_two_named_hosts_each_with_their_own_doc() {
        let config = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOSTS", "alpha=http://a:8080,beta=http://b:8080"),
            ("RESTACT_MCP_OPENAPI_ALPHA", "./alpha.openapi.yaml"),
            ("RESTACT_MCP_OPENAPI_BETA", "./beta.openapi.json"),
        ]))
        .unwrap();
        assert_eq!(
            config.hosts[0].openapi.as_deref(),
            Some("./alpha.openapi.yaml")
        );
        assert_eq!(
            config.hosts[1].openapi.as_deref(),
            Some("./beta.openapi.json")
        );
    }

    #[test]
    fn openapi_multi_host_has_no_global_fallback() {
        // Unlike `RESTACT_MCP_BEARER`, a global `RESTACT_MCP_OPENAPI` must NOT leak into a
        // named host's resolved value in multi-host mode — one OpenAPI document
        // describes one service, so falling back here would silently attribute one
        // host's schemas to every other host that didn't name its own document.
        let config = Config::from_vars(&vars(&[
            ("RESTACT_MCP_HOSTS", "alpha=http://a:8080"),
            ("RESTACT_MCP_OPENAPI", "./global.openapi.yaml"),
        ]))
        .unwrap();
        assert_eq!(config.hosts[0].openapi, None);
    }

    // --- M9: opt-in flags, file root, request timeout (DESIGN.md D22) ------------------
    //
    // Unlike `allow_deploy`/`allow_data_writes` (default ON), every M9 gate is OPT-IN:
    // unset means closed. Only a true spelling opens a boolean flag.

    #[test]
    fn m9_flags_are_closed_when_unset() {
        let config = Config::from_vars(&vars(&[])).unwrap();
        assert!(!config.allow_verb_admin);
        assert!(!config.allow_registrations);
        assert_eq!(config.file_root, None);
        assert_eq!(config.request_timeout_secs, None);
    }

    #[test]
    fn m9_flags_stay_closed_for_false_spellings() {
        for raw in ["0", "false", "FALSE", "off", "no"] {
            let config = Config::from_vars(&vars_owned(vec![
                ("RESTACT_MCP_ALLOW_VERB_ADMIN".into(), raw.into()),
                ("RESTACT_MCP_ALLOW_REGISTRATIONS".into(), raw.into()),
            ]))
            .unwrap();
            assert!(
                !config.allow_verb_admin,
                "ALLOW_VERB_ADMIN={raw:?} must be closed"
            );
            assert!(
                !config.allow_registrations,
                "ALLOW_REGISTRATIONS={raw:?} must be closed"
            );
        }
    }

    #[test]
    fn m9_flags_open_for_one_and_true_any_case() {
        for raw in ["1", "true", "TRUE", "True"] {
            let config = Config::from_vars(&vars_owned(vec![
                ("RESTACT_MCP_ALLOW_VERB_ADMIN".into(), raw.into()),
                ("RESTACT_MCP_ALLOW_REGISTRATIONS".into(), raw.into()),
            ]))
            .unwrap();
            assert!(
                config.allow_verb_admin,
                "ALLOW_VERB_ADMIN={raw:?} must open"
            );
            assert!(
                config.allow_registrations,
                "ALLOW_REGISTRATIONS={raw:?} must open"
            );
        }
    }

    #[test]
    fn m9_flags_are_independent_of_each_other_and_of_deploy() {
        let config = Config::from_vars(&vars(&[("RESTACT_MCP_ALLOW_VERB_ADMIN", "1")])).unwrap();
        assert!(config.allow_verb_admin);
        assert!(!config.allow_registrations);
        assert!(config.allow_deploy, "existing default must be untouched");

        let config =
            Config::from_vars(&vars(&[("RESTACT_MCP_ALLOW_REGISTRATIONS", "true")])).unwrap();
        assert!(config.allow_registrations);
        assert!(!config.allow_verb_admin);
    }

    #[test]
    fn file_root_set_is_carried_and_empty_is_unset() {
        let config = Config::from_vars(&vars(&[("RESTACT_MCP_FILE_ROOT", "/srv/blobs")])).unwrap();
        assert_eq!(
            config.file_root,
            Some(std::path::PathBuf::from("/srv/blobs"))
        );
        let config = Config::from_vars(&vars(&[("RESTACT_MCP_FILE_ROOT", "")])).unwrap();
        assert_eq!(config.file_root, None);
    }

    #[test]
    fn max_blob_bytes_defaults_parses_and_rejects_garbage() {
        let config = Config::from_vars(&vars(&[])).unwrap();
        assert_eq!(config.max_blob_bytes, 25 * 1024 * 1024);
        let config = Config::from_vars(&vars(&[("RESTACT_MCP_MAX_BLOB_BYTES", "")])).unwrap();
        assert_eq!(config.max_blob_bytes, 25 * 1024 * 1024);
        let config = Config::from_vars(&vars(&[("RESTACT_MCP_MAX_BLOB_BYTES", "2048")])).unwrap();
        assert_eq!(config.max_blob_bytes, 2048);
        for bad in ["0", "-1", "lots", "1.5"] {
            let get = vars_owned(vec![(
                "RESTACT_MCP_MAX_BLOB_BYTES".to_string(),
                bad.to_string(),
            )]);
            let err = Config::from_vars(&get).expect_err(bad);
            assert!(
                err.to_string().contains("RESTACT_MCP_MAX_BLOB_BYTES"),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn max_source_bytes_defaults_parses_and_rejects_garbage() {
        let config = Config::from_vars(&vars(&[])).unwrap();
        assert_eq!(config.max_source_bytes, 256 * 1024);
        let config = Config::from_vars(&vars(&[("RESTACT_MCP_MAX_SOURCE_BYTES", "64")])).unwrap();
        assert_eq!(config.max_source_bytes, 64);
        let zero = Config::from_vars(&vars(&[("RESTACT_MCP_MAX_SOURCE_BYTES", "0")]));
        let negative = Config::from_vars(&vars(&[("RESTACT_MCP_MAX_SOURCE_BYTES", "-1")]));
        let garbage = Config::from_vars(&vars(&[("RESTACT_MCP_MAX_SOURCE_BYTES", "lots")]));
        for err in [zero, negative, garbage] {
            let err = err.unwrap_err();
            assert!(
                err.to_string().contains("RESTACT_MCP_MAX_SOURCE_BYTES"),
                "{err}"
            );
        }
    }

    #[test]
    fn request_timeout_secs_parses_a_positive_integer() {
        let config = Config::from_vars(&vars(&[("RESTACT_MCP_REQUEST_TIMEOUT_SECS", "7")])).unwrap();
        assert_eq!(config.request_timeout_secs, Some(7));
    }

    #[test]
    fn request_timeout_secs_zero_or_garbage_is_a_startup_error_naming_the_var() {
        for raw in ["0", "x", "-3", "1.5"] {
            let err = Config::from_vars(&vars_owned(vec![(
                "RESTACT_MCP_REQUEST_TIMEOUT_SECS".into(),
                raw.into(),
            )]))
            .unwrap_err();
            assert!(
                err.to_string().contains("RESTACT_MCP_REQUEST_TIMEOUT_SECS"),
                "{raw:?}: {err}"
            );
        }
    }

    // --- RESTACT_MCP_FOREIGN_ACTIONS (ADR-0190) ---

    #[test]
    fn foreign_actions_unset_is_read_only() {
        use crate::mcp::foreign::ForeignActions;
        let config = Config::from_vars(&vars(&[])).unwrap();
        assert_eq!(config.foreign_actions, ForeignActions::ReadOnly);
    }

    #[test]
    fn foreign_actions_parses_each_mode() {
        use crate::mcp::foreign::ForeignActions;
        for (raw, want) in [
            ("refuse", ForeignActions::Refuse),
            ("read-only", ForeignActions::ReadOnly),
            ("allow", ForeignActions::Allow),
        ] {
            let config = Config::from_vars(&vars_owned(vec![(
                "RESTACT_MCP_FOREIGN_ACTIONS".into(),
                raw.into(),
            )]))
            .unwrap();
            assert_eq!(config.foreign_actions, want, "{raw}");
        }
    }

    #[test]
    fn foreign_actions_any_other_value_is_a_startup_error_naming_the_variable_not_the_value() {
        // `confirm` is not a mode yet: it must be refused, not read as one of the three.
        for raw in ["", "true", "readonly", "confirm", "refuse,allow", "deny"] {
            let err = Config::from_vars(&vars_owned(vec![(
                "RESTACT_MCP_FOREIGN_ACTIONS".into(),
                raw.into(),
            )]))
            .expect_err(raw);
            let msg = err.to_string();
            assert!(msg.contains("RESTACT_MCP_FOREIGN_ACTIONS"), "{raw:?}: {msg}");
            if !raw.is_empty() {
                assert!(!msg.contains(raw), "the message must not echo the value {raw:?}: {msg}");
            }
        }
    }
}
