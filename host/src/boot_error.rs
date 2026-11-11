//! The error [`run`](crate::run) returns when the host cannot start or stops with a failure.

use std::fmt;
use std::process::ExitCode;

/// Why [`run`](crate::run) or [`run_default`](crate::run_default) did not serve.
///
/// A refusal at boot (a bad setting, an unusable store, an interlock) has already been logged
/// through `tracing` when this is returned; its `Display` is that reason without the log prefix.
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
    /// A failure after the checks (runtime start, listener, worker I/O); not logged here.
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

    /// Whether the host already logged this error, so a caller prints nothing more for it.
    pub(crate) fn is_logged(&self) -> bool {
        matches!(self.kind, Kind::Refused(_))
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
            Kind::Runtime(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for BootError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            Kind::Refused(_) => None,
            Kind::Runtime(e) => Some(e.as_ref()),
        }
    }
}

impl From<anyhow::Error> for BootError {
    fn from(e: anyhow::Error) -> Self {
        // A refusal that travelled through an `anyhow` chain keeps its logged status.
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
