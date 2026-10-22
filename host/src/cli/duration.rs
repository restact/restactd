//! The duration grammar the subcommands share: a whole number and one unit, `s`, `m`, `h` or
//! `d` (`90s`, `5m`, `12h`, `7d`). No bare numbers, no sign, no fractions.

use std::time::Duration;

/// Parse `<n><unit>`. Zero, overflow and more than u32::MAX seconds are errors; the caller applies its own upper bound.
pub(super) fn parse(flag: &str, raw: &str) -> Result<Duration, String> {
    let bad = || format!("{flag} must be a whole number and a unit, one of s, m, h, d (for example 90s or 12h), got {raw:?}");
    let (digits, mult): (&str, u64) = if let Some(d) = raw.strip_suffix('s') {
        (d, 1)
    } else if let Some(d) = raw.strip_suffix('m') {
        (d, 60)
    } else if let Some(d) = raw.strip_suffix('h') {
        (d, 3600)
    } else if let Some(d) = raw.strip_suffix('d') {
        (d, 86_400)
    } else {
        return Err(bad());
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let too_large = || format!("{flag} is too large, got {raw:?}");
    let n: u64 = digits.parse().map_err(|_| too_large())?;
    let secs = n.checked_mul(mult).ok_or_else(too_large)?;
    // Far past any real use, and short of what `Instant` arithmetic can overflow on.
    if secs > u64::from(u32::MAX) {
        return Err(too_large());
    }
    if secs == 0 {
        return Err(format!("{flag} must be greater than zero"));
    }
    Ok(Duration::from_secs(secs))
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn accepts_the_four_units_and_refuses_the_rest() {
        assert_eq!(parse("--ttl", "90s").unwrap().as_secs(), 90);
        assert_eq!(parse("--ttl", "5m").unwrap().as_secs(), 300);
        assert_eq!(parse("--ttl", "2h").unwrap().as_secs(), 7200);
        assert_eq!(parse("--ttl", "30d").unwrap().as_secs(), 2_592_000);
        for bad in [
            "",
            "0",
            "0s",
            "5",
            "s",
            "-5m",
            "+5m",
            "1.5h",
            "5 m",
            "forever",
            "5\u{e9}",
            "\u{e9}",
            "5m\u{e9}",
        ] {
            assert!(parse("--ttl", bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_value_past_the_bound_is_too_large_not_a_grammar_error() {
        // One input per path: the digits overflow u64, the multiplication overflows, the bound.
        for big in ["99999999999999999999d", "213503982334602d", "18446744073709551615s", "4294967296s", "49711d"] {
            let e = parse("--ttl", big).unwrap_err();
            assert!(e.contains("too large"), "{big:?}: {e}");
        }
        assert!(parse("--ttl", "forever").unwrap_err().contains("whole number"));
    }
}
