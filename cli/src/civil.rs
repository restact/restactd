//! Gregorian dates in UTC, by day count (Howard Hinnant's algorithms), so that neither crate needs a date crate.
//!
//! `host/src/civil.rs` and `cli/src/civil.rs` are the same file: edit both (`make check-civil-copy`).

/// The (year, month, day) that is `days` days after 1970-01-01.
pub(crate) fn date_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11], from March
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// The days from 1970-01-01 to a date, the inverse of [`date_from_days`].
#[allow(dead_code)] // only the host's OpenBao backend parses dates
pub(crate) fn days_from_date(y: i64, m: i64, d: i64) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400); // [0, 399]
    let mp = (m + 9) % 12; // [0, 11], from March
    let doy = (153 * mp + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every day from 1600 to 2500 against a naive calendar: month lengths and the leap rule, counted up.
    #[test]
    fn every_day_from_1600_to_2500_matches_a_naive_calendar() {
        const LEN: [i64; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
        let leap = |y: i64| y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
        let mut day = -(1600..1970).map(|y| if leap(y) { 366 } else { 365 }).sum::<i64>();
        for y in 1600..=2500 {
            for (m, len) in (1u32..).zip(LEN) {
                for d in 1..=len + i64::from(m == 2 && leap(y)) {
                    assert_eq!(date_from_days(day), (y, m, d as u32), "day {day}");
                    assert_eq!(days_from_date(y, i64::from(m), d), day, "{y}-{m:02}-{d:02}");
                    day += 1;
                }
            }
        }
    }

    #[test]
    fn day_zero_is_the_unix_epoch() {
        assert_eq!(date_from_days(0), (1970, 1, 1));
        assert_eq!(days_from_date(1970, 1, 1), 0);
    }
}
