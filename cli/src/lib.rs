//! The `restact` client core: a protocol-generic HTTP client for REST:ACT hosts.
//!
//! [`host::HostClient`] speaks the data plane and the verb plane of one host, [`discovery`]
//! models `GET /.well-known/restact`, [`problem`] parses RFC 9457 problem responses with the
//! REST:ACT extension members, and [`route`] is the one safe route builder every URL goes
//! through. The library has no MCP dependency; the MCP bridge (`restact mcp`, in the binary) builds
//! on it.
//!
//! The API is not yet a promise to outside users.

mod civil;
pub mod cmdargs;
pub mod discovery;
pub mod exit;
pub mod history;
pub mod host;
pub mod http_verb;
mod invisible;
pub mod output;
pub mod problem;
pub mod route;
pub mod sse;
pub mod warning;

/// The `restact` command line's config, credentials and target resolution.
#[cfg(feature = "cli")]
#[doc(hidden)]
pub mod config;

/// Grant contexts: a delegated grant, its secret store and the exchange for short-lived tokens.
#[cfg(feature = "cli")]
#[doc(hidden)]
pub mod grant;

/// A request-capturing mock host for tests, behind the `testing` feature.
#[cfg(feature = "testing")]
#[doc(hidden)]
pub mod testing;
