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
fn parse_accepts_grammar_boundaries_and_valid_dates() {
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
        "0 0 31 1,2 *",    // January has 31
        "0 0 30 2,4 *",    // April has 30
        "0 0 1-31/30 2 *", // days 1 and 31: February has the 1st
    ] {
        assert!(parse(src).is_ok(), "{src:?} should parse");
    }

    // 2026-11-06 10:00:00 UTC (Friday): "0-59/99" is minute 0 only -> 11:00.
    // 2026-11-06 10:00:00 UTC (Friday)
    let from = 1_793_959_200;
    // "0-59/99" is minute 0 only: next fire is the top of the next hour, 11:00.
    assert_eq!(next("0-59/99 * * * *", from), Some(from + 3600));

    // Exactly 128 bytes is accepted; 130 bytes is TooLong.
    // "10" then 59 x ",1" = 120 bytes of minute list, plus " * * * *" (8) = 128.
    let src = format!("10{} * * * *", ",1".repeat(59));
    assert_eq!(src.len(), 128);
    assert!(parse(&src).is_ok());
    let over = format!("10{} * * * *", ",1".repeat(60));
    assert_eq!(over.len(), 130);
    assert_eq!(err(&over), CronError::TooLong);
}

// ---- refusals ----

/// `refuses_dom_and_dow_both_restricted`: `*/1` is restricted text even though it matches every value.
#[test]
fn parse_refusals_exact_variants() {
    // Every number, value or step, is 1-2 digits: a third digit is malformed.
    use CronField::*;

    // TooLong
    let s = format!("{}* * * * *", " ".repeat(124));
    assert!(s.len() > 128);
    assert_eq!(err(&s), CronError::TooLong);
    let s = "1,".repeat(70) + "1 * * * *";
    assert_eq!(err(&s), CronError::TooLong);

    // InvalidChar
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

    // Leading and trailing spaces
    for src in [" 0 9 * * *", "  * * * * *"] {
        assert_eq!(err(src), CronError::Syntax { field: Minute }, "{src:?}");
    }
    for src in ["0 9 * * * ", "* * * * *  "] {
        assert_eq!(err(src), CronError::Syntax { field: DayOfWeek }, "{src:?}");
    }

    // Wrong field counts
    for (src, n) in [("* * * *", 4), ("* * * * * *", 6), ("*", 1), ("0 0 9 * * *", 6)] {
        assert_eq!(err(src), CronError::FieldCount(n), "{src:?}");
    }

    // OutOfRange
    for (src, field, value) in [
        ("60 * * * *", Minute, 60),
        ("* 24 * * *", Hour, 24),
        ("* * 0 * *", DayOfMonth, 0),
        ("* * 32 * *", DayOfMonth, 32),
        ("* * * 13 *", Month, 13),
        ("* * * 0 *", Month, 0),
        ("* * * * 7", DayOfWeek, 7),
        ("0-60 * * * *", Minute, 60),
        ("1,2,99 * * * *", Minute, 99),
    ] {
        assert_eq!(err(src), CronError::OutOfRange { field, value }, "{src:?}");
    }
    // out of range inside a range or list

    // ZeroStep and ReversedRange
    assert_eq!(err("*/0 * * * *"), CronError::ZeroStep { field: Minute });
    assert_eq!(err("* 1-5/0 * * *"), CronError::ZeroStep { field: Hour });
    assert_eq!(err("5-3 * * * *"), CronError::ReversedRange { field: Minute });
    assert_eq!(err("* * * * 5-1"), CronError::ReversedRange { field: DayOfWeek });

    // Malformed items and three-digit numbers
    for (src, field) in [
        ("1,,2 * * * *", Minute),
        (",1 * * * *", Minute),
        ("1, * * * *", Minute),
        ("5/10 * * * *", Minute),
        ("-5 * * * *", Minute),
        ("5- * * * *", Minute),
        ("*/ * * * *", Minute),
        ("1--5 * * * *", Minute),
        ("* 5/2 * * *", Hour),
        ("* * * * */", DayOfWeek),
        ("001 * * * *", Minute),
        ("* 100 * * *", Hour),
        ("* * 1-010 * *", DayOfMonth),
        ("*/100 * * * *", Minute),
        ("* * * 1-12/100 *", Month),
    ] {
        assert_eq!(err(src), CronError::Syntax { field }, "{src:?}");
    }

    // Both DOM and DOW restricted
    for src in ["0 0 1 * 1", "0 0 15 * 1-5", "0 0 */1 * 1", "0 0 1 * */1", "0 0 */1 * */1"] {
        assert_eq!(err(src), CronError::DomAndDow, "{src:?}");
    }

    // Dates that never exist
    for src in ["0 0 30 2 *", "0 0 31 4,6,9,11 *", "0 0 31 2 *", "0 0 30-31 2 *", "0 0 31 2,4,6,9,11 *"] {
        assert_eq!(err(src), CronError::NeverFires, "{src:?}");
    }
}

// ---- next_after at fixed instants ----

/// `weekday_nine_from_friday_lands_on_monday`: from 2026-11-06 10:00:00 UTC (Friday) to 2026-11-09 09:00:00 UTC (Monday)
///
/// `step_from_minute_seven_lands_on_quarter`: from 2026-11-06 10:07:00 UTC to 2026-11-06 10:15:00 UTC
///
/// `result_is_strictly_after_the_instant`: 2026-11-10 09:00:00 UTC (Tuesday) is itself a match: the next one is
/// 2026-11-11 09:00:00 UTC (Wednesday).
///
/// `result_is_strictly_after_the_instant`: 09:00:30 is past the 09:00 minute: same answer.
///
/// `result_is_strictly_after_the_instant`: one second before 09:00 still lands on 09:00.
///
/// `month_rollover`: from 2026-01-31 12:00:00 UTC to 2026-02-01 00:00:00 UTC
///
/// `year_rollover`: from 2026-12-15 12:00:00 UTC to 2027-01-01 00:00:00 UTC
///
/// `leap_day_inside_the_horizon`: from 2024-03-01 00:00:00 UTC to 2028-02-29 00:00:00 UTC
///
/// `leap_day_inside_the_horizon`: from 2097-03-01 00:00:00 UTC across the non-leap 2100 to 2104-02-29 00:00:00 UTC
///
/// `day_of_week_only`: "30 6 * * 0": Sundays 06:30. From 2026-11-04 12:00:00 UTC (Wednesday)
/// to 2026-11-08 06:30:00 UTC (Sunday).
///
/// `day_of_week_only`: "0 0 * * 6": Saturdays. From the same instant to 2026-11-07 00:00:00 UTC (Saturday).
///
/// `day_of_week_only`: 1600-01-01 was a Saturday: from 1599-12-31 23:59:00 UTC to 1600-01-01 00:00:00 UTC.
///
/// `day_of_month_only_skips_non_matching_days`: "0 0 15 * *" from 2026-11-04 12:00 UTC lands on 2026-11-15 00:00 UTC.
/// python: calendar.timegm((2026,11,15,0,0)) = 1794700800
///
/// `day_of_month_only_skips_non_matching_days`: "0 0 31 * *" skips 30-day months: from 2026-04-15 00:00 UTC to 2026-05-31 00:00 UTC,
///
/// `day_of_month_only_skips_non_matching_days`: and skips February: from 2026-01-31 00:00 UTC (itself a match) to 2026-03-31 00:00 UTC.
///
/// `range_step_includes_the_end_only_when_the_step_lands_on_it`: from 2026-11-10 09:15:00 UTC: "10-20/5" is 10,15,20, so 09:20:00 UTC the same day;
///
/// `range_step_includes_the_end_only_when_the_step_lands_on_it`: "10-19/5" is 10,15 only, so 2026-11-11 09:10:00 UTC.
///
/// `negative_after_works`: before 1970: every minute strictly after -1 is 0.
#[test]
fn next_after_fixed_instants_and_i64_bounds() {
    let cases: [(&str, &str, i64, Option<i64>); 22] = [
        ("weekday fri->mon", "0 9 * * 1-5", 1_793_959_200, Some(1_794_214_800)),
        ("step 7->15", "*/15 * * * *", 1_793_959_620, Some(1_793_960_100)),
        ("exact match excluded", "0 9 * * 1-5", 1_794_301_200, Some(1_794_387_600)),
        ("mid-minute past match", "0 9 * * 1-5", 1_794_301_230, Some(1_794_387_600)),
        ("one sec before match", "0 9 * * 1-5", 1_794_301_199, Some(1_794_301_200)),
        ("every min from :30", "* * * * *", 1_794_301_230, Some(1_794_301_260)),
        ("every min from :00", "* * * * *", 1_794_301_200, Some(1_794_301_260)),
        ("month rollover", "0 0 1 * *", 1_769_860_800, Some(1_769_904_000)),
        ("year rollover", "0 0 1 * *", 1_797_336_000, Some(1_798_761_600)),
        ("leap day 2028", "0 0 29 2 *", 1_709_251_200, Some(1_835_395_200)),
        ("leap day across 2100", "0 0 29 2 *", 4_012_934_400, Some(4_233_686_400)),
        ("dow sunday", "30 6 * * 0", 1_793_793_600, Some(1_794_119_400)),
        ("dow saturday", "0 0 * * 6", 1_793_793_600, Some(1_794_009_600)),
        ("dow 1600-01-01 sat", "0 0 * * 6", -11_676_096_060, Some(-11_676_096_000)),
        ("dom 15th", "0 0 15 * *", 1_793_793_600, Some(1_794_700_800)),
        ("dom 31 skips apr", "0 0 31 * *", 1_776_211_200, Some(1_780_185_600)),
        ("dom 31 skips feb", "0 0 31 * *", 1_769_817_600, Some(1_774_915_200)),
        ("range step hits end", "10-20/5 9 * * *", 1_794_302_100, Some(1_794_302_400)),
        ("range step misses end", "10-19/5 9 * * *", 1_794_302_100, Some(1_794_388_200)),
        ("neg -1 -> 0", "* * * * *", -1, Some(0)),
        ("neg -1800 -> 0", "0 0 * * *", -1800, Some(0)),
        ("neg -60 -> 0", "* * * * *", -60, Some(0)),
    ];
    for (label, expr, after, want) in cases {
        // 1969-12-31 23:30:00 UTC; "0 0 * * *" next fires 1970-01-01 00:00:00 UTC.
        assert_eq!(next(expr, after), want, "{label}: {expr:?} after {after}");
    // a minute boundary exactly at a negative instant is excluded.
    }
    // 1969-12-31 is a Wednesday: "0 12 * * 3" fires 1969-12-31 12:00 = -43200.
    assert_eq!(next("0 12 * * 3", -86_400), Some(-43_200));

    // Near i64::MAX / i64::MIN without panic.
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
// Each step is 4 years, or 8 across a non-leap century, which the horizon must reach.
fn gregorian_calendar_month_starts_and_leap_days_1600_to_2500() {
    let starts = naive_month_starts();
    assert_eq!(starts[0].2, -11_676_096_000); // 1600-01-01 00:00:00 UTC
    // Days before the epoch, and the non-leap centuries 1700, 1800, 1900, 2100, 2200 and 2300.
    let e = ok("0 0 1 * *");
    let mut t = starts[0].2 - 1;
    for &(y, m, want) in &starts {
        t = e.next_after(t).unwrap_or_else(|| panic!("no fire for {y}-{m:02}-01"));
        assert_eq!(t, want, "{y}-{m:02}-01");
    }

    let leap = ok("0 0 29 2 *");
    let mut t = starts[0].2;
    for &(y, _, feb1) in starts.iter().filter(|&&(y, m, _)| m == 2 && is_leap(y)) {
        t = leap.next_after(t).unwrap_or_else(|| panic!("no fire for {y}-02-29"));
        assert_eq!(t, feb1 + 28 * 86_400, "{y}-02-29");
    }
}

// ---- min_gap_secs ----

/// `min_gap_single_time_of_day_is_a_day`: one time of day: wrap = 1440 - t + t = 1440 min = 86400 s.
///
/// `min_gap_half_hourly`: times of day: every hour at :00 and :30 -> consecutive differences are all 30 min.
///
/// `min_gap_wraps_midnight`: times of day (min since 00:00): 0 and 23*60 = 1380. Difference 1380; wrap 1440 - 1380 + 0 = 60 min.
/// min = 60 min = 3600 s.
///
/// `min_gap_wraps_midnight`: times: 0, 59, 1380, 1439. Differences: 59, 1321, 59; wrap 1440 - 1439 + 0 = 1 min. min = 60 s.
///
/// `min_gap_seven_minute_step`: */7 in the minute field -> minutes 0,7,14,...,56 (9 values, every hour).
/// Within an hour the differences are 7. Across each hour (h:56 to h+1:00) they are 4, and so
/// is the wrap: 1440 - (23*60 + 56) + 0 = 4 min. min = 4 min = 240 s.
///
/// `min_gap_hour_step`: 0 */6 -> hours 0,6,12,18 at minute 0. Differences 360 min; wrap 1440 - 1080 + 0 = 360. min = 21600 s.
#[test]
fn min_gap_secs_table() {
    for (expr, want) in [
        ("* * * * *", 60),
        ("0 9 * * *", 86_400),
        ("0 9 * * 1-5", 86_400),
        ("0 9 1 * *", 86_400),
        ("0,30 * * * *", 1800),
        ("0 0,23 * * *", 3600),
        ("0,59 0,23 * * *", 60),
        ("*/7 * * * *", 240),
        ("0 */6 * * *", 21_600),
        ("15,45 9 * * *", 1800),
    ] {
        assert_eq!(ok(expr).min_gap_secs(), want, "{expr:?}");
    // 15,45 at hour 9 only: times 555 and 585; difference 30; wrap 1440 - 585 + 555 = 1410. min = 30 min = 1800 s.
    }
}

// ---- is_due ----

// 2026-11-04 08:00 UTC
const CREATED: i64 = 1_793_779_200;
// 2026-11-04 09:00 UTC (first match of "0 9 * * *")
const FIRST: i64 = 1_793_782_800;
// 2026-11-05 09:00 UTC
const SECOND: i64 = 1_793_869_200;

#[test]
fn is_due_rules_and_catchup_without_burst() {
    let e = ok("0 9 * * *");
    // Never fired: due at/past first match, not before.
    assert!(is_due(&e, CREATED, None, FIRST + 1));
    assert!(is_due(&e, CREATED, None, FIRST));
    assert!(!is_due(&e, CREATED, None, FIRST - 1));
    assert!(!is_due(&e, CREATED, None, CREATED));
    // last_fired after created is the base.
    // fired at the first match: the next is SECOND, so noon of day one is not due.
    assert!(!is_due(&e, CREATED, Some(FIRST), FIRST + 3 * 3600));
    assert!(is_due(&e, CREATED, Some(FIRST), SECOND));
    // last_fired before created is ignored.
    // a stale last_fired from before created must not pull the base back: created wins.
    let stale = CREATED - 10 * 86_400;
    assert!(!is_due(&e, CREATED, Some(stale), FIRST - 1));
    assert!(is_due(&e, CREATED, Some(stale), FIRST));
    // Long downtime is due once then waits for the next match.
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

#[test]
fn deterministic_fuzz_random_structured_and_mutated() {
    fuzz_random_strings_never_panic_and_ok_results_hold_invariants();
    fuzz_structured_expressions_hold_invariants();
    fuzz_mutated_expressions_reach_every_refusal();
}
