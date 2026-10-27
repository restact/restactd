//! The exit codes of the `restact` command line (design: oss-readiness cli.md 3.5).

/// Success.
pub const OK: u8 = 0;
/// The server refused or failed the request, or a 3xx was not followed.
pub const FAILED: u8 = 1;
/// Usage or local configuration error.
pub const USAGE: u8 = 2;
/// The server does not support what was asked: a feature not advertised, or a 501.
pub const UNSUPPORTED: u8 = 3;
/// Authentication or authorization: 401 or 403.
pub const AUTH: u8 = 4;
/// Transport: connect, TLS, timeout, body over the cap, unreadable response.
pub const TRANSPORT: u8 = 5;
/// Interrupted (SIGINT).
pub const INTERRUPTED: u8 = 130;

/// The exit code for an HTTP status the server answered with.
pub fn for_http_status(status: u16) -> u8 {
    match status {
        401 | 403 => AUTH,
        501 => UNSUPPORTED,
        _ => FAILED,
    }
}
