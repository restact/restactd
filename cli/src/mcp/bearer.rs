//! The bridge's second bearer source: the Streamable HTTP transport's own per-request
//! `Authorization` header, read off the MCP request's extensions. The client core
//! (`restact::host::HostClient::with_bearer`) takes the resolved token; this module is the
//! rmcp-aware adapter that finds it.

/// Extract the caller's own bearer from a Streamable HTTP MCP request, if this request
/// arrived that way at all: rmcp's `StreamableHttpService` injects the raw
/// `http::request::Parts` of the POST that carried this JSON-RPC request into
/// `RequestContext.extensions` — absent entirely on stdio, where `extensions`
/// never gets this typed entry, so callers degrade to the env-configured bearer with
/// no transport-specific branching of their own.
///
/// Only the `Bearer` scheme is honored: REST:ACT's HTTP surface speaks Bearer only
/// (`docs/http-api.md`), so a `Basic`/`Digest`/other-scheme `Authorization`
/// header is treated as absent rather than forwarded raw — the host would never accept
/// that scheme anyway, and silently mangling it into a "bearer" would be worse than
/// just falling through to the env-configured fallback.
///
/// The scheme token itself (`Bearer`) is matched case-insensitively, per RFC 9110
/// §11.1 ("auth-scheme" is case-insensitive) — a client sending `bearer <token>` or
/// `BEARER <token>` is still honored. The token after the single separating space is
/// extracted verbatim, never case-folded — only the scheme name is case-insensitive,
/// not the credential itself.
pub fn bearer_override(extensions: &rmcp::model::Extensions) -> Option<String> {
    extensions
        .get::<http::request::Parts>()
        .and_then(|parts| parts.headers.get(http::header::AUTHORIZATION))
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            let (scheme, token) = value.split_once(' ')?;
            if scheme.eq_ignore_ascii_case("bearer") {
                Some(token.to_owned())
            } else {
                None
            }
        })
}

/// Where the bridge gets the bearer for each MCP request.
pub enum BearerSource {
    /// The per-request HTTP bearer, else the host's configured one.
    Static,
    /// stdio on a grant context: one shared session, so concurrent calls share one exchange.
    Grant(std::sync::Arc<restact::grant::GrantSession<restact::grant::PlatformStore>>),
}

impl BearerSource {
    /// The bearer for one MCP request; call once per request and use it for every host call of it.
    pub async fn bearer(&self, client: Option<String>) -> Result<Option<String>, restact::grant::GrantError> {
        match self {
            Self::Static => Ok(client),
            Self::Grant(session) => Ok(Some(session.token().await?.value.expose().to_string())),
        }
    }

    /// Whether a 401 can be answered with a new token (so the caller keeps its arguments for a retry).
    pub fn renews(&self) -> bool {
        matches!(self, Self::Grant(_))
    }

    /// After a 401 on a call that carried `failed`: a token from one exchange shared by every call
    /// that failed on it. `None` when there is nothing to renew.
    pub async fn after_401(&self, failed: &str) -> Result<Option<String>, restact::grant::GrantError> {
        match self {
            Self::Static => Ok(None),
            Self::Grant(session) => {
                Ok(Some(session.refresh_after(failed).await?.value.expose().to_string()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use restact::discovery::VerbKind;
    use restact::host::HostClient;
    use restact::testing::mock_once;

    // --- M4: `bearer_override` extraction (Parts -> bearer) --------------------------

    #[test]
    fn bearer_override_extracts_the_token_from_synthetic_extensions() {
        let request = http::Request::builder()
            .header(http::header::AUTHORIZATION, "Bearer secret-token")
            .body(())
            .unwrap();
        let (parts, ()) = request.into_parts();
        let mut extensions = rmcp::model::Extensions::new();
        extensions.insert(parts);

        assert_eq!(
            bearer_override(&extensions).as_deref(),
            Some("secret-token")
        );
    }

    #[test]
    fn bearer_override_is_absent_with_no_parts_in_extensions() {
        // The stdio transport's `RequestContext.extensions` never gets a `Parts` entry
        // at all (see the module doc) — this is that case, simulated directly.
        let extensions = rmcp::model::Extensions::new();
        assert_eq!(bearer_override(&extensions), None);
    }

    #[test]
    fn bearer_override_matches_the_bearer_scheme_case_insensitively() {
        // RFC 9110 §11.1: auth-scheme is case-insensitive. The credential itself is
        // extracted verbatim regardless (never case-folded) — only "bearer" here is
        // lowercase to prove the scheme match doesn't require exact-case "Bearer".
        let request = http::Request::builder()
            .header(http::header::AUTHORIZATION, "bearer secret-token")
            .body(())
            .unwrap();
        let (parts, ()) = request.into_parts();
        let mut extensions = rmcp::model::Extensions::new();
        extensions.insert(parts);

        assert_eq!(
            bearer_override(&extensions).as_deref(),
            Some("secret-token")
        );
    }

    #[test]
    fn bearer_override_ignores_non_bearer_schemes() {
        let request = http::Request::builder()
            .header(http::header::AUTHORIZATION, "Basic dXNlcjpwYXNz")
            .body(())
            .unwrap();
        let (parts, ()) = request.into_parts();
        let mut extensions = rmcp::model::Extensions::new();
        extensions.insert(parts);

        assert_eq!(bearer_override(&extensions), None);
    }

    // --- M4 review finding: per-host bearer resolution reaching the wire -------------
    //
    // Everything above this point proves each piece in isolation: `config.rs`'s own
    // tests assert `HostConfig.bearer` struct fields (never touch HTTP), and
    // `with_bearer_*` above proves ONE client's per-request override beats ITS OWN
    // configured bearer. Neither proves the thing `main.rs` actually does across
    // MULTIPLE hosts: build one `HostClient` per `config.hosts` entry from that
    // entry's own resolved `bearer`. The implementer's self-review caught main.rs
    // originally wiring the single raw `config.bearer` (global) into every host's
    // client instead of each `host_config.bearer` (the resolved per-host value) — a
    // regression none of the existing tests would have caught, since none of them
    // build more than one `HostClient` from a parsed multi-host `Config` and compare
    // what actually lands in each one's `Authorization` header.
    //
    // This test closes that gap: it runs the real `config::from_vars` parsing path
    // (not hand-built `HostConfig` literals) over a `RESTACT_MCP_HOSTS` env with a
    // per-host override for one host and a global fallback for the other, builds a
    // `HostClient` per entry exactly as `main.rs`'s loop does
    // (`HostClient::new(&host_config.url, host_config.bearer.clone())`), fires one
    // call from each client at its own captured mock, and asserts the wire
    // `authorization` headers differ accordingly.
    #[tokio::test]
    async fn main_wiring_gives_each_host_client_its_own_resolved_bearer_on_the_wire() {
        let get = |key: &str| -> Option<String> {
            match key {
                "RESTACT_MCP_HOSTS" => Some("alpha=http://a:8080,beta=http://b:8080".to_string()),
                "RESTACT_MCP_BEARER_ALPHA" => Some("alpha-token".to_string()),
                "RESTACT_MCP_BEARER" => Some("global-token".to_string()),
                "RESTACT_MCP_SHARED_BEARER" => Some("1".to_string()),
                _ => None,
            }
        };
        let config = crate::mcp::config::Config::from_vars(&get).unwrap();
        assert_eq!(config.hosts.len(), 2, "test fixture assumes alpha + beta");

        let (alpha_url, alpha_handle) =
            mock_once(200, "content-type: application/json\r\n", b"{}").await;
        let (beta_url, beta_handle) =
            mock_once(200, "content-type: application/json\r\n", b"{}").await;

        // Same construction as `main.rs`'s `for host_config in &config.hosts` loop:
        // one `HostClient` per entry, built from THAT entry's own `.bearer`, not from
        // `config.bearer` (the raw global value) uniformly — that uniform-global
        // wiring is exactly the regression this test exists to catch. See this
        // module's `mock` doc comment for why each host gets its own one-shot
        // listener rather than sharing one.
        let mut clients = Vec::with_capacity(config.hosts.len());
        for host_config in &config.hosts {
            let url = match host_config.name.as_str() {
                "alpha" => &alpha_url,
                "beta" => &beta_url,
                other => panic!("unexpected host name '{other}' in test fixture"),
            };
            clients.push(HostClient::new(url, host_config.bearer.clone()).unwrap());
        }

        for client in &clients {
            client
                .with_bearer(None)
                .invoke("docs:summarize", VerbKind::Function, None)
                .await
                .unwrap();
        }

        let alpha_captured = alpha_handle.await.unwrap();
        let beta_captured = beta_handle.await.unwrap();
        // Discriminating assertion: if `main.rs` (or this test's setup) instead built
        // every client from the raw global bearer, alpha's captured header would read
        // `Bearer global-token` here too and this assertion would fail. (Verified by
        // temporarily changing the loop above to
        // `HostClient::new(url, config.bearer.clone())` — the global field, not
        // `host_config.bearer` — which fails this exact assertion with
        // `Some("Bearer global-token") != Some("Bearer alpha-token")`; see the fix
        // commit's report for the captured failing run.)
        assert_eq!(
            alpha_captured.header("authorization"),
            Some("Bearer alpha-token"),
            "alpha's per-host RESTACT_MCP_BEARER_ALPHA override must win over the global bearer"
        );
        assert_eq!(
            beta_captured.header("authorization"),
            Some("Bearer global-token"),
            "beta has no per-host override, so it must fall back to the global bearer"
        );
    }

    /// Companion to the above at the anonymous level: no `RESTACT_MCP_BEARER` anywhere
    /// (global or per-host) means the wire request carries no `Authorization` header
    /// at all — same `config::from_vars` → per-host-`HostClient` construction path,
    /// just with nothing configured. Composes trivially off the same real parsing
    /// path, so it's included as the cheap third rung of the resolution order
    /// (per-host override > global fallback > anonymous) rather than left implicit.
    #[tokio::test]
    async fn main_wiring_is_anonymous_when_no_bearer_is_configured_anywhere() {
        let get = |_key: &str| -> Option<String> { None };
        let config = crate::mcp::config::Config::from_vars(&get).unwrap();
        assert_eq!(
            config.hosts.len(),
            1,
            "test fixture assumes single default host"
        );

        let (url, handle) = mock_once(200, "content-type: application/json\r\n", b"{}").await;
        let host_config = &config.hosts[0];
        let client = HostClient::new(&url, host_config.bearer.clone()).unwrap();
        client
            .with_bearer(None)
            .invoke("docs:summarize", VerbKind::Function, None)
            .await
            .unwrap();

        let captured = handle.await.unwrap();
        assert_eq!(captured.header("authorization"), None);
    }
}
