//! The duration grammar the subcommands share: a whole number and one unit, `s`, `m`, `h` or
//! `d` (`90s`, `5m`, `12h`, `7d`). No bare numbers, no sign, no fractions.

use std::time::Duration;

/// Parse `<n><unit>`. Zero and overflow are errors; the caller applies its own upper bound.
pub(super) fn parse(flag: &str, raw: &str) -> Result<Duration, String> {
    let bad = || format!("{flag} must be a whole number and a unit, one of s, m, h, d (for example 90s or 12h), got {raw:?}");
    let (digits, unit) = raw.split_at(raw.len().saturating_sub(1));
    let mult: u64 = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return Err(bad()),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let n: u64 = digits.parse().map_err(|_| bad())?;
    let secs = n.checked_mul(mult).ok_or_else(bad)?;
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
            "99999999999999999999d",
            "5\u{e9}",
            "\u{e9}",
            "5m\u{e9}",
            "18446744073709551615s",
        ] {
            assert!(parse("--ttl", bad).is_err(), "{bad:?}");
        }
    }
}
