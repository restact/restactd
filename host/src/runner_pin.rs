//! The runner tiers and the runner hashes a release build bakes in (design release.md 5.2, restact#485).
//!
//! `host/build.rs` is the single writer: it always emits `RESTACT_BAKED_{JS,PY}_RUNNER_SHA` (empty when the
//! build is not stamped) and builds the `js-runner=` / `py-runner=` tokens of the `--version` line from the
//! same values, so the pin the lookup reads and the hash the version line prints cannot differ.

/// A script tier (ADR-0024, ADR-0025).
#[allow(dead_code)] // consumed by the install layout
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tier {
    Js,
    Py,
}

/// The runner hash baked into this build by `RESTACT_BUILD_{JS,PY}_RUNNER_SHA` (host/build.rs), if any.
/// An empty value is "not stamped"; both tiers are stamped together or not at all.
#[allow(dead_code)] // read by the install layout's pin rule
pub(crate) fn baked_runner_sha(tier: Tier) -> Option<&'static str> {
    let v = match tier {
        Tier::Js => option_env!("RESTACT_BAKED_JS_RUNNER_SHA"),
        Tier::Py => option_env!("RESTACT_BAKED_PY_RUNNER_SHA"),
    };
    v.filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `js-runner=` / `py-runner=` token of the build-info string `--version` prints.
    fn build_info_token(prefix: &str) -> Option<&'static str> {
        env!("RESTACTD_BUILD_INFO").split_whitespace().find_map(|t| t.strip_prefix(prefix))
    }

    #[test]
    fn t3_the_baked_pin_the_lookup_reads_is_the_hash_the_version_line_prints() {
        // `--version` and the pin rule must read one channel: a build whose environment carries a baked
        // hash that the version line does not show would pin runners invisibly.
        for (tier, token) in [(Tier::Js, "js-runner="), (Tier::Py, "py-runner=")] {
            assert_eq!(
                baked_runner_sha(tier),
                build_info_token(token),
                "{token} in RESTACTD_BUILD_INFO ({}) must equal the baked pin for {tier:?}",
                env!("RESTACTD_BUILD_INFO")
            );
        }
    }
}
