//! The error [`run`](crate::run) returns when the host cannot start or stops with a failure.

use std::fmt;
use std::process::ExitCode;

/// Why [`run`](crate::run) or [`run_default`](crate::run_default) did not serve.
///
/// Every failure has already been logged once through `tracing` when this is returned, so the caller
/// prints nothing more; its `Display` is the reason without the log prefix. `run` may be called
/// once per process: telemetry and the isolation label are process-global, so a second call after
/// a failure does not re-initialise them.
/// An embedder maps it to an exit status with `fn main() -> ExitCode`:
///
/// ```no_run
/// use std::process::ExitCode;
///
/// fn main() -> ExitCode {
///     match restactd::run_default() {
///         Ok(()) => ExitCode::SUCCESS,
///         Err(e) => e.into(),
///     }
/// }
/// ```
///
/// Returning `Result<(), BootError>` from `main` instead prints a second `Error: ...` line, since
/// Rust reports a `main` error itself; the host has already logged the refusal.
#[derive(Debug)]
#[non_exhaustive]
pub struct BootError {
    kind: Kind,
}

#[derive(Debug)]
enum Kind {
    /// A refusal the host logged before returning.
    Refused(String),
    /// A failure after the checks (runtime start, listener, worker I/O); `run` logs it once.
    Runtime(anyhow::Error),
}

impl BootError {
    /// A refusal whose line the caller has already logged; a `fatal:` or `error:` prefix is dropped.
    pub(crate) fn refused(reason: impl fmt::Display) -> Self {
        let text = reason.to_string();
        let text = text
            .strip_prefix("fatal: ")
            .or_else(|| text.strip_prefix("error: "))
            .map(str::to_owned)
            .unwrap_or(text);
        Self { kind: Kind::Refused(text) }
    }

    /// Logs a failure that was not a refusal; a refusal was logged where it was raised.
    pub(crate) fn log_if_runtime(&self) {
        if let Kind::Runtime(e) = &self.kind {
            tracing::error!(target: crate::telemetry::facade::TARGET_BOOT, "fatal: {e:#}");
        }
    }

    /// The process exit status for this error: 1 for every refusal and failure.
    pub fn exit_code(&self) -> ExitCode {
        ExitCode::from(1)
    }
}

impl fmt::Display for BootError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            Kind::Refused(reason) => f.write_str(reason),
            Kind::Runtime(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for BootError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            Kind::Refused(_) => None,
            Kind::Runtime(e) => e.source(),
        }
    }
}

impl From<anyhow::Error> for BootError {
    fn from(e: anyhow::Error) -> Self {
        // A refusal that travelled through an `anyhow` chain stays a refusal.
        match e.downcast::<BootError>() {
            Ok(b) => b,
            Err(e) => Self { kind: Kind::Runtime(e) },
        }
    }
}

impl From<std::io::Error> for BootError {
    fn from(e: std::io::Error) -> Self {
        Self::from(anyhow::Error::from(e))
    }
}

impl From<BootError> for ExitCode {
    fn from(e: BootError) -> Self {
        e.exit_code()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_runtime_error_shows_its_top_message_once_down_the_chain() {
        let e = BootError::from(anyhow::anyhow!("inner cause").context("top message"));
        let mut chain = vec![e.to_string()];
        let mut src = std::error::Error::source(&e);
        while let Some(s) = src {
            chain.push(s.to_string());
            src = s.source();
        }
        assert_eq!(chain, ["top message", "inner cause"]);
    }
}
