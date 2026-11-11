//! The UTC cron parser and next-fire evaluator (`cron.rs`): grammar, refusals (exact variant),
//! `next_after` at fixed instants and against a naive Gregorian calendar, `min_gap_secs`, the
//! `is_due` rule (one catch-up, no burst) and a deterministic fuzz.

use crate::cron::{is_due, parse, CronError, CronExpr, CronField};

fn ok(src: &str) -> CronExpr {
    parse(src).unwrap_or_else(|e| panic!("{src:?} should parse, got {e:?}"))
}

fn err(src: &str) -> CronError {
    match parse(src) {
        Ok(_) => panic!("{src:?} should be refused"),
        Err(e) => e,
    }
}

fn next(src: &str, after: i64) -> Option<i64> {
    ok(src).next_after(after)
}

// ---- accepts ----

#[test]
fn accepts_the_grammar() {
    for src in [
        "* * * * *",
        "0 9 * * 1-5",
        "*/15 * * * *",
        "0 0 1 * *",
        "0 0 29 2 *",
        "5,10-20/5 0-23/6 * 1,6,12 *",
        "0   9  *    *  1-5",
        "0 0 * * 0",
        "59 23 31 12 *",
        "*/1 * * * *",
        "0-59/99 * * * *", // a step larger than the range yields the range start
    ] {
        assert!(parse(src).is_ok(), "{src:?} should parse");
    }
}

#[test]
fn oversize_step_yields_range_start() {
    // 2026-11-06 10:00:00 UTC (Friday)
    let from = 1_793_959_200;
    // "0-59/99" is minute 0 only: next fire is the top of the next hour, 11:00.
    assert_eq!(next("0-59/99 * * * *", from), Some(from + 3600));
}

// ---- refusals ----

#[test]
fn refuses_too_long() {
    let s = format!("{}* * * * *", " ".repeat(124));
    assert!(s.len() > 128);
    assert_eq!(err(&s), CronError::TooLong);
    let s = "1,".repeat(70) + "1 * * * *";
    assert_eq!(err(&s), CronError::TooLong);
}

#[test]
fn accepts_exactly_128_bytes() {
    // "10" then 59 x ",1" = 120 bytes of minute list, plus " * * * *" (8) = 128.
    let src = format!("10{} * * * *", ",1".repeat(59));
    assert_eq!(src.len(), 128);
    assert!(parse(&src).is_ok());
    let over = format!("10{} * * * *", ",1".repeat(60));
    assert_eq!(over.len(), 130);
    assert_eq!(err(&over), CronError::TooLong);
}

#[test]
fn refuses_invalid_characters() {
    for src in [
        "0 9 * * MON",
        "0 9 * JAN *",
        "@daily",
        "@hourly",
        "0 9 ? * *",
        "0 9 L * *",
        "0 9 15W * *",
        "0 9 * * 1#2",
        "0\t9 * * *",
        "0 9 * * *\n",
        "0 9 * * *\t",
        "0 9 * * é",
    ] {
        assert_eq!(err(src), CronError::InvalidChar, "{src:?}");
    }
}

#[test]
fn refuses_leading_and_trailing_spaces() {
    for src in [" 0 9 * * *", "  * * * * *"] {
        assert_eq!(err(src), CronError::Syntax { field: CronField::Minute }, "{src:?}");
    }
    for src in ["0 9 * * * ", "* * * * *  "] {
        assert_eq!(err(src), CronError::Syntax { field: CronField::DayOfWeek }, "{src:?}");
    }
}

#[test]
fn refuses_wrong_field_counts() {
    assert_eq!(err("* * * *"), CronError::FieldCount(4));
    assert_eq!(err("* * * * * *"), CronError::FieldCount(6));
    assert_eq!(err("*"), CronError::FieldCount(1));
    assert_eq!(err("0 0 9 * * *"), CronError::FieldCount(6)); // a seconds field
}

#[test]
fn refuses_out_of_range_values() {
    use CronField::*;
    let cases: [(&str, CronField, u32); 7] = [
        ("60 * * * *", Minute, 60),
        ("* 24 * * *", Hour, 24),
        ("* * 0 * *", DayOfMonth, 0),
        ("* * 32 * *", DayOfMonth, 32),
        ("* * * 13 *", Month, 13),
        ("* * * 0 *", Month, 0),
        ("* * * * 7", DayOfWeek, 7),
    ];
    for (src, field, value) in cases {
        assert_eq!(err(src), CronError::OutOfRange { field, value }, "{src:?}");
    }
    // out of range inside a range or list
    assert_eq!(err("0-60 * * * *"), CronError::OutOfRange { field: Minute, value: 60 });
    assert_eq!(err("1,2,99 * * * *"), CronError::OutOfRange { field: Minute, value: 99 });
}

#[test]
fn refuses_zero_step() {
    assert_eq!(err("*/0 * * * *"), CronError::ZeroStep { field: CronField::Minute });
    assert_eq!(err("* 1-5/0 * * *"), CronError::ZeroStep { field: CronField::Hour });
}

#[test]
fn refuses_reversed_range() {
    assert_eq!(err("5-3 * * * *"), CronError::ReversedRange { field: CronField::Minute });
    assert_eq!(err("* * * * 5-1"), CronError::ReversedRange { field: CronField::DayOfWeek });
}

#[test]
fn refuses_malformed_items() {
    use CronField::*;
    assert_eq!(err("1,,2 * * * *"), CronError::Syntax { field: Minute });
    assert_eq!(err(",1 * * * *"), CronError::Syntax { field: Minute });
    assert_eq!(err("1, * * * *"), CronError::Syntax { field: Minute });
    assert_eq!(err("5/10 * * * *"), CronError::Syntax { field: Minute });
    assert_eq!(err("-5 * * * *"), CronError::Syntax { field: Minute });
    assert_eq!(err("5- * * * *"), CronError::Syntax { field: Minute });
    assert_eq!(err("*/ * * * *"), CronError::Syntax { field: Minute });
    assert_eq!(err("1--5 * * * *"), CronError::Syntax { field: Minute });
    assert_eq!(err("* 5/2 * * *"), CronError::Syntax { field: Hour });
    assert_eq!(err("* * * * */"), CronError::Syntax { field: DayOfWeek });
}

#[test]
fn refuses_three_digit_numbers() {
    // Every number, value or step, is 1-2 digits: a third digit is malformed.
    use CronField::*;
    assert_eq!(err("001 * * * *"), CronError::Syntax { field: Minute });
    assert_eq!(err("* 100 * * *"), CronError::Syntax { field: Hour });
    assert_eq!(err("* * 1-010 * *"), CronError::Syntax { field: DayOfMonth });
    assert_eq!(err("*/100 * * * *"), CronError::Syntax { field: Minute });
    assert_eq!(err("* * * 1-12/100 *"), CronError::Syntax { field: Month });
}

#[test]
fn refuses_dom_and_dow_both_restricted() {
    assert_eq!(err("0 0 1 * 1"), CronError::DomAndDow);
    assert_eq!(err("0 0 15 * 1-5"), CronError::DomAndDow);
    // `*/1` is restricted text even though it matches every value.
    assert_eq!(err("0 0 */1 * 1"), CronError::DomAndDow);
    assert_eq!(err("0 0 1 * */1"), CronError::DomAndDow);
    assert_eq!(err("0 0 */1 * */1"), CronError::DomAndDow);
}

#[test]
fn refuses_dates_that_never_exist() {
    assert_eq!(err("0 0 30 2 *"), CronError::NeverFires);
    assert_eq!(err("0 0 31 4,6,9,11 *"), CronError::NeverFires);
    assert_eq!(err("0 0 31 2 *"), CronError::NeverFires);
    assert_eq!(err("0 0 30-31 2 *"), CronError::NeverFires);
    assert_eq!(err("0 0 31 2,4,6,9,11 *"), CronError::NeverFires);
}

#[test]
fn does_not_refuse_dates_that_exist_in_some_allowed_month() {
    assert!(parse("0 0 29 2 *").is_ok()); // leap years
    assert!(parse("0 0 31 1,2 *").is_ok()); // January has 31
    assert!(parse("0 0 30 2,4 *").is_ok()); // April has 30
    assert!(parse("0 0 1-31/30 2 *").is_ok()); // days 1 and 31: February has the 1st
}

// ---- next_after at fixed instants ----

#[test]
fn weekday_nine_from_friday_lands_on_monday() {
    // from 2026-11-06 10:00:00 UTC (Friday) to 2026-11-09 09:00:00 UTC (Monday)
    assert_eq!(next("0 9 * * 1-5", 1_793_959_200), Some(1_794_214_800));
}

#[test]
fn step_from_minute_seven_lands_on_quarter() {
    // from 2026-11-06 10:07:00 UTC to 2026-11-06 10:15:00 UTC
    assert_eq!(next("*/15 * * * *", 1_793_959_620), Some(1_793_960_100));
}

#[test]
fn result_is_strictly_after_the_instant() {
    // 2026-11-10 09:00:00 UTC (Tuesday) is itself a match: the next one is
    // 2026-11-11 09:00:00 UTC (Wednesday).
    assert_eq!(next("0 9 * * 1-5", 1_794_301_200), Some(1_794_387_600));
    // 09:00:30 is past the 09:00 minute: same answer.
    assert_eq!(next("0 9 * * 1-5", 1_794_301_230), Some(1_794_387_600));
    // one second before 09:00 still lands on 09:00.
    assert_eq!(next("0 9 * * 1-5", 1_794_301_199), Some(1_794_301_200));
}

#[test]
fn every_minute_advances_one_minute() {
    let t = 1_794_301_230; // 2026-11-10 09:00:30 UTC
    assert_eq!(next("* * * * *", t), Some(1_794_301_260)); // 09:01:00
    assert_eq!(next("* * * * *", 1_794_301_200), Some(1_794_301_260)); // from 09:00:00 -> 09:01:00
}

#[test]
fn month_rollover() {
    // from 2026-01-31 12:00:00 UTC to 2026-02-01 00:00:00 UTC
    assert_eq!(next("0 0 1 * *", 1_769_860_800), Some(1_769_904_000));
}

#[test]
fn year_rollover() {
    // from 2026-12-15 12:00:00 UTC to 2027-01-01 00:00:00 UTC
    assert_eq!(next("0 0 1 * *", 1_797_336_000), Some(1_798_761_600));
}

#[test]
fn leap_day_inside_the_horizon() {
    // from 2024-03-01 00:00:00 UTC to 2028-02-29 00:00:00 UTC
    assert_eq!(next("0 0 29 2 *", 1_709_251_200), Some(1_835_395_200));
    // from 2097-03-01 00:00:00 UTC across the non-leap 2100 to 2104-02-29 00:00:00 UTC
    assert_eq!(next("0 0 29 2 *", 4_012_934_400), Some(4_233_686_400));
}

#[test]
fn day_of_week_only() {
    // "30 6 * * 0": Sundays 06:30. From 2026-11-04 12:00:00 UTC (Wednesday)
    // to 2026-11-08 06:30:00 UTC (Sunday).
    assert_eq!(next("30 6 * * 0", 1_793_793_600), Some(1_794_119_400));
    // "0 0 * * 6": Saturdays. From the same instant to 2026-11-07 00:00:00 UTC (Saturday).
    assert_eq!(next("0 0 * * 6", 1_793_793_600), Some(1_794_009_600));
    // 1600-01-01 was a Saturday: from 1599-12-31 23:59:00 UTC to 1600-01-01 00:00:00 UTC.
    assert_eq!(next("0 0 * * 6", -11_676_096_060), Some(-11_676_096_000));
}

#[test]
fn day_of_month_only_skips_non_matching_days() {
    // "0 0 15 * *" from 2026-11-04 12:00 UTC lands on 2026-11-15 00:00 UTC.
    // python: calendar.timegm((2026,11,15,0,0)) = 1794700800
    assert_eq!(next("0 0 15 * *", 1_793_793_600), Some(1_794_700_800));
    // "0 0 31 * *" skips 30-day months: from 2026-04-15 00:00 UTC to 2026-05-31 00:00 UTC,
    assert_eq!(next("0 0 31 * *", 1_776_211_200), Some(1_780_185_600));
    // and skips February: from 2026-01-31 00:00 UTC (itself a match) to 2026-03-31 00:00 UTC.
    assert_eq!(next("0 0 31 * *", 1_769_817_600), Some(1_774_915_200));
}

#[test]
fn range_step_includes_the_end_only_when_the_step_lands_on_it() {
    // from 2026-11-10 09:15:00 UTC: "10-20/5" is 10,15,20, so 09:20:00 UTC the same day;
    assert_eq!(next("10-20/5 9 * * *", 1_794_302_100), Some(1_794_302_400));
    // "10-19/5" is 10,15 only, so 2026-11-11 09:10:00 UTC.
    assert_eq!(next("10-19/5 9 * * *", 1_794_302_100), Some(1_794_388_200));
}

#[test]
fn negative_after_works() {
    // before 1970: every minute strictly after -1 is 0.
    assert_eq!(next("* * * * *", -1), Some(0));
    // 1969-12-31 23:30:00 UTC; "0 0 * * *" next fires 1970-01-01 00:00:00 UTC.
    assert_eq!(next("0 0 * * *", -1800), Some(0));
    // a minute boundary exactly at a negative instant is excluded.
    assert_eq!(next("* * * * *", -60), Some(0)); // 1969-12-31 23:59:00 is excluded; next is 00:00
    // 1969-12-31 is a Wednesday: "0 12 * * 3" fires 1969-12-31 12:00 = -43200.
    assert_eq!(next("0 12 * * 3", -86_400), Some(-43_200));
}

#[test]
fn near_i64_max_is_none_without_panic() {
    let e = ok("* * * * *");
    // The last minute boundary an i64 holds is i64::MAX - 7 (9_223_372_036_854_775_800 = 60 x
    // 153_722_867_280_912_930). From i64::MAX - 10 it still fits; from it, the next would overflow.
    assert_eq!(e.next_after(i64::MAX - 10), Some(i64::MAX - 7));
    assert_eq!(e.next_after(i64::MAX - 7), None);
    assert_eq!(e.next_after(i64::MAX), None);
    assert_eq!(ok("0 0 29 2 *").next_after(i64::MAX - 10), None);
    // and the far negative end must not panic either (any result is acceptable).
    let _ = e.next_after(i64::MIN);
    let _ = e.next_after(i64::MIN + 10);
}

fn is_leap(y: i64) -> bool {
    y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)
}

/// Unix seconds at 00:00 UTC on the first of every month from 1600-01 to 2500-12, from a naive
/// Gregorian calendar: year lengths summed back from 1970, then month lengths with the leap rule.
fn naive_month_starts() -> Vec<(i64, u32, i64)> {
    const LEN: [i64; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let mut day = -(1600..1970).map(|y| if is_leap(y) { 366 } else { 365 }).sum::<i64>();
    let mut out = Vec::new();
    for y in 1600..=2500 {
        for m in 1..=12u32 {
            out.push((y, m, day * 86_400));
            day += LEN[m as usize - 1] + i64::from(m == 2 && is_leap(y));
        }
    }
    out
}

#[test]
fn month_starts_match_a_naive_calendar_from_1600_to_2500() {
    // Days before the epoch, and the non-leap centuries 1700, 1800, 1900, 2100, 2200 and 2300.
    let e = ok("0 0 1 * *");
    let starts = naive_month_starts();
    assert_eq!(starts[0].2, -11_676_096_000); // 1600-01-01 00:00:00 UTC
    let mut t = starts[0].2 - 1;
    for &(y, m, want) in &starts {
        t = e.next_after(t).unwrap_or_else(|| panic!("no fire for {y}-{m:02}-01"));
        assert_eq!(t, want, "{y}-{m:02}-01");
    }
}

#[test]
fn leap_days_match_the_gregorian_rule_from_1600_to_2500() {
    // Each step is 4 years, or 8 across a non-leap century, which the horizon must reach.
    let e = ok("0 0 29 2 *");
    let starts = naive_month_starts();
    let mut t = starts[0].2;
    for &(y, _, feb1) in starts.iter().filter(|&&(y, m, _)| m == 2 && is_leap(y)) {
        t = e.next_after(t).unwrap_or_else(|| panic!("no fire for {y}-02-29"));
        assert_eq!(t, feb1 + 28 * 86_400, "{y}-02-29");
    }
}

// ---- min_gap_secs ----

#[test]
fn min_gap_every_minute_is_60() {
    assert_eq!(ok("* * * * *").min_gap_secs(), 60);
}

#[test]
fn min_gap_single_time_of_day_is_a_day() {
    // one time of day: wrap = 1440 - t + t = 1440 min = 86400 s.
    assert_eq!(ok("0 9 * * *").min_gap_secs(), 86_400);
    assert_eq!(ok("0 9 * * 1-5").min_gap_secs(), 86_400); // day restrictions are ignored
    assert_eq!(ok("0 9 1 * *").min_gap_secs(), 86_400);
}

#[test]
fn min_gap_half_hourly() {
    // times of day: every hour at :00 and :30 -> consecutive differences are all 30 min.
    assert_eq!(ok("0,30 * * * *").min_gap_secs(), 1800);
}

#[test]
fn min_gap_wraps_midnight() {
    // times of day (min since 00:00): 0 and 23*60 = 1380. Difference 1380; wrap 1440 - 1380 + 0 = 60 min.
    // min = 60 min = 3600 s.
    assert_eq!(ok("0 0,23 * * *").min_gap_secs(), 3600);
    // times: 0, 59, 1380, 1439. Differences: 59, 1321, 59; wrap 1440 - 1439 + 0 = 1 min. min = 60 s.
    assert_eq!(ok("0,59 0,23 * * *").min_gap_secs(), 60);
}

#[test]
fn min_gap_seven_minute_step() {
    // */7 in the minute field -> minutes 0,7,14,...,56 (9 values, every hour).
    // Within an hour the differences are 7. Across each hour (h:56 to h+1:00) they are 4, and so
    // is the wrap: 1440 - (23*60 + 56) + 0 = 4 min. min = 4 min = 240 s.
    assert_eq!(ok("*/7 * * * *").min_gap_secs(), 240);
}

#[test]
fn min_gap_hour_step() {
    // 0 */6 -> hours 0,6,12,18 at minute 0. Differences 360 min; wrap 1440 - 1080 + 0 = 360. min = 21600 s.
    assert_eq!(ok("0 */6 * * *").min_gap_secs(), 21_600);
    // 15,45 at hour 9 only: times 555 and 585; difference 30; wrap 1440 - 585 + 555 = 1410. min = 30 min = 1800 s.
    assert_eq!(ok("15,45 9 * * *").min_gap_secs(), 1800);
}

// ---- is_due ----

// 2026-11-04 08:00 UTC
const CREATED: i64 = 1_793_779_200;
// 2026-11-04 09:00 UTC (first match of "0 9 * * *")
const FIRST: i64 = 1_793_782_800;
// 2026-11-05 09:00 UTC
const SECOND: i64 = 1_793_869_200;

#[test]
fn due_when_never_fired_and_past_the_first_match() {
    let e = ok("0 9 * * *");
    assert!(is_due(&e, CREATED, None, FIRST + 1));
    assert!(is_due(&e, CREATED, None, FIRST)); // `<=`: exactly on the match is due
}

#[test]
fn not_due_before_the_first_match() {
    let e = ok("0 9 * * *");
    assert!(!is_due(&e, CREATED, None, FIRST - 1));
    assert!(!is_due(&e, CREATED, None, CREATED));
}

#[test]
fn last_fired_after_created_is_the_base() {
    let e = ok("0 9 * * *");
    // fired at the first match: the next is SECOND, so noon of day one is not due.
    assert!(!is_due(&e, CREATED, Some(FIRST), FIRST + 3 * 3600));
    assert!(is_due(&e, CREATED, Some(FIRST), SECOND));
}

#[test]
fn last_fired_before_created_is_ignored() {
    let e = ok("0 9 * * *");
    // a stale last_fired from before created must not pull the base back: created wins.
    let stale = CREATED - 10 * 86_400;
    assert!(!is_due(&e, CREATED, Some(stale), FIRST - 1));
    assert!(is_due(&e, CREATED, Some(stale), FIRST));
}

#[test]
fn long_downtime_is_due_once_then_waits_for_the_next_match() {
    let e = ok("0 9 * * *");
    // 2026-11-10 12:00 UTC: seven matches (09:00 on Nov 4 through Nov 10) were missed.
    let now = 1_794_312_000;
    assert!(is_due(&e, CREATED, None, now));
    // the host fires once and records `now`: no burst of catch-ups afterwards.
    assert!(!is_due(&e, CREATED, Some(now), now));
    assert!(!is_due(&e, CREATED, Some(now), now + 3600));
    // 2026-11-11 09:00 UTC is the next real match.
    assert!(!is_due(&e, CREATED, Some(now), 1_794_387_600 - 1));
    assert!(is_due(&e, CREATED, Some(now), 1_794_387_600));
}

// ---- deterministic fuzz ----

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

// 2090-06-01 00:00:00 UTC
const T2090: i64 = 3_799_958_400;

fn check_invariants(src: &str) -> Result<(), CronError> {
    let e = parse(src)?;
    for after in [0, T2090] {
        let t = e.next_after(after).unwrap_or_else(|| panic!("{src:?}: no fire after {after}"));
        assert!(t > after && t % 60 == 0, "{src:?}: {t} is not a minute boundary after {after}");
    }
    assert!(e.min_gap_secs() >= 60, "{src:?}: gap below a minute");
    Ok(())
}

#[test]
fn fuzz_random_strings_never_panic_and_ok_results_hold_invariants() {
    let alphabet: &[u8] = b"0123456789**,,//-- ";
    let stray: &[&str] = &["a", "L", "?", "#", "\t", "\n", "é", "\0", "@", "MON", "7", "99"];
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for _ in 0..20_000 {
        let len = 1 + rng.below(40);
        let mut s = String::new();
        for _ in 0..len {
            if rng.below(40) == 0 {
                s.push_str(stray[rng.below(stray.len())]);
            } else {
                s.push(alphabet[rng.below(alphabet.len())] as char);
            }
        }
        // Random text almost never forms a valid expression, so this run only proves that `parse`
        // never panics; the structured and mutation runs below cover the accepted side.
        let _ = check_invariants(&s);
    }
}

fn item(rng: &mut Rng, lo: u32, hi: u32) -> String {
    let span = hi - lo + 1;
    let a = lo + rng.below(span as usize) as u32;
    let b = a + rng.below((hi - a + 1) as usize) as u32;
    match rng.below(5) {
        0 => "*".to_string(),
        1 => format!("*/{}", 1 + rng.below(span as usize + 3)),
        2 => format!("{a}"),
        3 => format!("{a}-{b}"),
        _ => format!("{a}-{b}/{}", 1 + rng.below(span as usize + 3)),
    }
}

fn field(rng: &mut Rng, lo: u32, hi: u32) -> String {
    let n = 1 + rng.below(3);
    (0..n).map(|_| item(rng, lo, hi)).collect::<Vec<_>>().join(",")
}

fn structured(rng: &mut Rng) -> String {
    let min = field(rng, 0, 59);
    let hour = field(rng, 0, 23);
    let month = field(rng, 1, 12);
    // at most one of DOM / DOW is restricted, so most generations are valid.
    let (dom, dow) = match rng.below(3) {
        0 => (field(rng, 1, 31), "*".to_string()),
        1 => ("*".to_string(), field(rng, 0, 6)),
        _ => ("*".to_string(), "*".to_string()),
    };
    format!("{min} {hour} {dom} {month} {dow}")
}

#[test]
fn fuzz_structured_expressions_hold_invariants() {
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    let mut oks = 0usize;
    for _ in 0..20_000 {
        if check_invariants(&structured(&mut rng)).is_ok() {
            oks += 1;
        }
    }
    assert!(oks > 10_000, "only {oks} of 20000 structured expressions parsed");
}

#[test]
fn fuzz_mutated_expressions_reach_every_refusal() {
    // One to three edits (delete, replace, insert, or splice in a stray token) of a structured
    // expression land on both sides of the grammar, reaching the item parser that random text
    // rarely gets to. Every outcome below must occur at least once.
    let pool: &[u8] = b"0123456789*,/- ";
    let stray: &[&str] = &["a", "L", "?", "#", "\t", "é", "@", "MON"];
    let names = ["Ok", "Syntax", "OutOfRange", "ZeroStep", "ReversedRange", "FieldCount", "InvalidChar", "DomAndDow"];
    let mut seen = [0usize; 8];
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    for _ in 0..20_000 {
        let mut b = structured(&mut rng).into_bytes();
        for _ in 0..1 + rng.below(3) {
            let i = rng.below(b.len() + 1);
            match rng.below(4) {
                0 if i < b.len() => {
                    b.remove(i);
                }
                1 if i < b.len() => b[i] = pool[rng.below(pool.len())],
                2 => {
                    let tail = b.split_off(i);
                    b.extend_from_slice(stray[rng.below(stray.len())].as_bytes());
                    b.extend(tail);
                }
                _ => b.insert(i, pool[rng.below(pool.len())]),
            }
        }
        // A delete can split a multi-byte stray; the replacement character is then an InvalidChar.
        let src = String::from_utf8_lossy(&b).into_owned();
        let k = match check_invariants(&src) {
            Ok(()) => 0,
            Err(CronError::Syntax { .. }) => 1,
            Err(CronError::OutOfRange { .. }) => 2,
            Err(CronError::ZeroStep { .. }) => 3,
            Err(CronError::ReversedRange { .. }) => 4,
            Err(CronError::FieldCount(_)) => 5,
            Err(CronError::InvalidChar) => 6,
            Err(CronError::DomAndDow) => 7,
            Err(CronError::TooLong | CronError::NeverFires) => continue,
        };
        seen[k] += 1;
    }
    for (name, n) in names.iter().zip(seen) {
        assert!(n > 0, "the mutation run never produced {name}: {seen:?}");
    }
}
