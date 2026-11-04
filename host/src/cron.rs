//! restact#1005 slice 1: a standalone UTC cron parser and next-fire evaluator.
//!
//! STUB: the API only, so the tests in `cron_tests.rs` compile and fail. The implementation
//! replaces every `todo!()`.

#[derive(Debug, Clone)]
pub(crate) struct CronExpr {
    _stub: (),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CronError {
    TooLong,
    InvalidChar,
    FieldCount(usize),
    Syntax { field: CronField },
    OutOfRange { field: CronField, value: u32 },
    ZeroStep { field: CronField },
    ReversedRange { field: CronField },
    DomAndDow,
    NeverFires,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CronField {
    Minute,
    Hour,
    DayOfMonth,
    Month,
    DayOfWeek,
}

pub(crate) fn parse(_src: &str) -> Result<CronExpr, CronError> {
    todo!("cron::parse")
}

impl CronExpr {
    pub(crate) fn next_after(&self, _after: i64) -> Option<i64> {
        todo!("CronExpr::next_after")
    }

    pub(crate) fn min_gap_secs(&self) -> u64 {
        todo!("CronExpr::min_gap_secs")
    }
}

pub(crate) fn is_due(_expr: &CronExpr, _created: i64, _last_fired: Option<i64>, _now: i64) -> bool {
    todo!("cron::is_due")
}
