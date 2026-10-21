//! Command line for the stock `restactd` binary (restact#478).
//!
//! Server settings come only from `RESTACT_*` environment variables, never argv, so the
//! process-isolation worker (re-exec'd with no arguments) sees the same configuration as its
//! parent. argv carries one-shot flags only. clap never prints or exits by itself: the
//! rendering is explicit here so the ADR-0100 print allowlist can see every site.

use clap::Parser;

/// The build line printed by `--version` and as the first stdout line of a serving host.
pub const VERSION_LINE: &str = concat!("restactd ", env!("RESTACTD_BUILD_INFO"));

/// restactd serves the REST:ACT API.
#[derive(Parser)]
#[command(
    name = "restactd",
    bin_name = "restactd",
    version = env!("RESTACTD_BUILD_INFO"),
    about = "restactd serves the REST:ACT API.",
    override_usage = "restactd [OPTIONS]",
    help_template = "{about}\n\n{usage-heading} {usage}\n\nWith no arguments, restactd starts the server. Server settings come only\nfrom RESTACT_* environment variables; see docs/configuration.md.\n\n{all-args}"
)]
#[command(disable_version_flag = true)]
struct Cli {
    /// Print the version and build information
    #[arg(short = 'V', long, action = clap::ArgAction::Version)]
    version: (),
}

/// Parse argv, then serve with the stock extension set. Help and version print on stdout and
/// exit 0; a usage error prints on stderr and exits 2. Nothing is read or started before the
/// parse succeeds. clap stops at the first help or version flag, so `--version extra` prints the
/// version and exits 0 rather than reporting `extra` as a usage error.
pub fn main() -> anyhow::Result<std::process::ExitCode> {
    match Cli::try_parse_from(std::env::args_os()) {
        Ok(Cli { .. }) => crate::run_default().map(|()| std::process::ExitCode::SUCCESS),
        Err(e) => {
            if e.use_stderr() {
                eprint!("{}", e.render());
            } else {
                print!("{}", e.render());
            }
            Ok(std::process::ExitCode::from(u8::try_from(e.exit_code()).unwrap_or(2)))
        }
    }
}
