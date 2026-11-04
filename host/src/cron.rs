//! restact#1005 slice 1: a standalone UTC cron parser and next-fire evaluator.
//!
//! Five fields (minute hour day-of-month month day-of-week), each a comma list of `*`, `*/n`, `a`,
//! `a-b` or `a-b/n`; at most 128 ASCII bytes; no names, aliases, `?`/`L`/`W`/`#` or seconds. All
//! times are UTC Unix seconds with no time zone and no leap seconds. The day-of-month and
//! day-of-week fields may not both be restricted (no POSIX OR rule), so a day matches on whichever
//! one is restricted. Civil-date arithmetic is in-tree (Howard Hinnant's algorithms): no new crate.

/// The longest accepted expression, in bytes.
const MAX_LEN: usize = 128;
/// How far `next_after` looks: 8 x 366 days covers 29 February across the non-leap year 2100.
const HORIZON_DAYS: i64 = 8 * 366;
/// The longest each month can be (February counts 29), for the static `NeverFires` check.
const MONTH_MAX_DAYS: [u32; 12] = [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];

/// A parsed expression: one bitset per field plus whether the two day fields are restricted.
#[derive(Debug, Clone)]
pub(crate) struct CronExpr {
    minutes: u64,
    hours: u32,
    /// Bit `d` for day of month `d` (1-31).
    dom: u32,
    /// Bit `m` for month `m` (1-12).
    months: u16,
    /// Bit `d` for weekday `d` (0 = Sunday).
    dow: u8,
    dom_restricted: bool,
    dow_restricted: bool,
}

/// Why an expression was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CronError {
    /// More than 128 bytes.
    TooLong,
    /// A byte outside `[0-9*,/-]` and the ASCII space separator.
    InvalidChar,
    /// Not exactly five fields.
    FieldCount(usize),
    /// A malformed item: empty, `a/n` without a range, `--`, a trailing `/`, a 3-digit number, ...
    Syntax { field: CronField },
    /// A value outside the field's range.
    OutOfRange { field: CronField, value: u32 },
    /// A step of 0.
    ZeroStep { field: CronField },
    /// A range such as `5-3`.
    ReversedRange { field: CronField },
    /// Both day-of-month and day-of-week are restricted.
    DomAndDow,
    /// A statically impossible date, such as `0 0 30 2 *`.
    NeverFires,
}

/// The five fields, in expression order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CronField {
    Minute,
    Hour,
    DayOfMonth,
    Month,
    DayOfWeek,
}

/// Parses a field's text into a bitset over `lo..=hi` (bit `v` set for each allowed value `v`).
fn parse_field(text: &str, field: CronField, lo: u32, hi: u32) -> Result<u64, CronError> {
    let syntax = CronError::Syntax { field };
    // A decimal number of at most `max_digits` digits (values 1-2 digits, a step up to 3).
    let number = |s: &str, max_digits: usize| -> Result<u32, CronError> {
        if s.is_empty() || s.len() > max_digits || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(syntax.clone());
        }
        Ok(s.bytes().fold(0, |n, b| n * 10 + u32::from(b - b'0')))
    };
    let bounded = |v: u32| {
        if (lo..=hi).contains(&v) {
            Ok(v)
        } else {
            Err(CronError::OutOfRange { field, value: v })
        }
    };
    let mut set = 0u64;
    for item in text.split(',') {
        let (base, step) = match item.split_once('/') {
            Some((b, s)) => (b, Some(s)),
            None => (item, None),
        };
        let (start, end) = if base == "*" {
            (lo, hi)
        } else if let Some((a, b)) = base.split_once('-') {
            let (a, b) = (bounded(number(a, 2)?)?, bounded(number(b, 2)?)?);
            if a > b {
                return Err(CronError::ReversedRange { field });
            }
            (a, b)
        } else {
            let v = bounded(number(base, 2)?)?;
            if step.is_some() {
                return Err(syntax); // `a/n` needs a range or `*`
            }
            (v, v)
        };
        let step = match step {
            Some(s) => match number(s, 3)? {
                0 => return Err(CronError::ZeroStep { field }),
                n => n,
            },
            None => 1,
        };
        let mut v = start;
        while v <= end {
            set |= 1 << v;
            v += step;
        }
    }
    Ok(set)
}

/// Parses a five-field UTC cron expression.
pub(crate) fn parse(src: &str) -> Result<CronExpr, CronError> {
    if src.len() > MAX_LEN {
        return Err(CronError::TooLong);
    }
    if !src.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'*' | b',' | b'/' | b'-' | b' ')) {
        return Err(CronError::InvalidChar);
    }
    if src.starts_with(' ') {
        return Err(CronError::Syntax { field: CronField::Minute });
    }
    if src.ends_with(' ') {
        return Err(CronError::Syntax { field: CronField::DayOfWeek });
    }
    let fields: Vec<&str> = src.split(' ').filter(|f| !f.is_empty()).collect();
    let [min, hour, dom, month, dow] = fields[..] else {
        return Err(CronError::FieldCount(fields.len()));
    };
    let expr = CronExpr {
        minutes: parse_field(min, CronField::Minute, 0, 59)?,
        hours: parse_field(hour, CronField::Hour, 0, 23)? as u32,
        dom: parse_field(dom, CronField::DayOfMonth, 1, 31)? as u32,
        months: parse_field(month, CronField::Month, 1, 12)? as u16,
        dow: parse_field(dow, CronField::DayOfWeek, 0, 6)? as u8,
        dom_restricted: dom != "*",
        dow_restricted: dow != "*",
    };
    if expr.dom_restricted && expr.dow_restricted {
        return Err(CronError::DomAndDow);
    }
    if expr.dom_restricted {
        let fits = MONTH_MAX_DAYS.iter().zip(1u32..).any(|(&max, m)| {
            expr.months >> m & 1 == 1 && (expr.dom & (u32::MAX >> (31 - max)) & !1) != 0
        });
        if !fits {
            return Err(CronError::NeverFires);
        }
    }
    Ok(expr)
}

/// Days since 1970-01-01 for a civil date (month 1-12, day 1-31).
#[cfg(test)]
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The (month, day of month) of a day count since 1970-01-01.
fn month_day_from_days(z: i64) -> (u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (m, d)
}

impl CronExpr {
    /// Whether the day (days since the epoch) matches the month and day fields.
    fn day_matches(&self, day: i64) -> bool {
        let (month, dom) = month_day_from_days(day);
        if self.months >> month & 1 == 0 {
            return false;
        }
        if self.dom_restricted {
            self.dom >> dom & 1 == 1
        } else if self.dow_restricted {
            // 1970-01-01 was a Thursday (4).
            self.dow >> (day + 4).rem_euclid(7) & 1 == 1
        } else {
            true
        }
    }

    /// The first allowed minute of the day at or after `from` (minutes since midnight).
    fn first_time_from(&self, from: u32) -> Option<u32> {
        let (from_h, from_m) = (from / 60, from % 60);
        for h in from_h..24 {
            if self.hours >> h & 1 == 0 {
                continue;
            }
            let lo = if h == from_h { from_m } else { 0 };
            let bits = self.minutes >> lo;
            if bits != 0 {
                return Some(h * 60 + lo + bits.trailing_zeros());
            }
        }
        None
    }

    /// The first matching minute strictly after `after` (Unix seconds, UTC), as Unix seconds on a
    /// minute boundary. `None` when nothing matches within the 8-year horizon or the result would
    /// overflow `i64`.
    pub(crate) fn next_after(&self, after: i64) -> Option<i64> {
        let start = after.div_euclid(60).checked_add(1)?; // minutes since the epoch
        let first_day = start.div_euclid(1440);
        let mut from = start.rem_euclid(1440) as u32;
        for i in 0..HORIZON_DAYS {
            let day = first_day.checked_add(i)?;
            // The whole day must be representable, which keeps the end of the i64 range a clean `None`.
            day.checked_add(1)?.checked_mul(86_400)?;
            if self.day_matches(day) {
                if let Some(t) = self.first_time_from(from) {
                    return day.checked_mul(1440)?.checked_add(i64::from(t))?.checked_mul(60);
                }
            }
            from = 0;
        }
        None
    }

    /// The conservative minimum gap between two fires, in seconds: the smallest difference between
    /// consecutive times of day (wrapping past midnight), ignoring day restrictions, which only
    /// widen gaps. A single time of day gives 86400.
    pub(crate) fn min_gap_secs(&self) -> u64 {
        let times = (0..24u32)
            .filter(|h| self.hours >> h & 1 == 1)
            .flat_map(|h| (0..60u32).filter(move |m| self.minutes >> m & 1 == 1).map(move |m| h * 60 + m));
        let (mut first, mut prev, mut gap) = (None, 0, 1440);
        for t in times {
            match first {
                None => first = Some(t),
                Some(_) => gap = gap.min(t - prev),
            }
            prev = t;
        }
        if let Some(first) = first {
            gap = gap.min(1440 - prev + first);
        }
        u64::from(gap) * 60
    }
}

/// The due rule: `next_after(max(last_fired.unwrap_or(created), created)) <= now`. It gives one
/// catch-up after downtime and no burst.
pub(crate) fn is_due(expr: &CronExpr, created: i64, last_fired: Option<i64>, now: i64) -> bool {
    let base = last_fired.unwrap_or(created).max(created);
    expr.next_after(base).is_some_and(|t| t <= now)
}
