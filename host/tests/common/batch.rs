//! A consolidated test runs its cases through `batch!`, which runs every case and then fails once
//! naming each case that panicked, so one early failure does not hide the results of the rest.
//!
//! Declare it first in a test crate's `main.rs`, with `#[macro_use]`, so the macro is in scope for
//! every module below it. A case that panics while holding a shared lock can fail the cases after it
//! too; those are collateral of the first failure listed.
#![allow(dead_code)]

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

const SLOW_CASE: Duration = Duration::from_secs(30);

fn why(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_string()))
        .unwrap_or_else(|| "(non-string panic payload)".into())
}

/// Runs each `(label, case)`, then panics with every failing label and its panic message.
pub fn run(cases: &[(&str, fn())]) {
    let mut failed: Vec<String> = Vec::new();
    for (label, case) in cases {
        let started = Instant::now();
        if let Err(payload) = catch_unwind(AssertUnwindSafe(case)) {
            failed.push(format!("  {label}: {}", why(&*payload)));
        }
        // A batch shares one test timeout, so a case that eats a large part of it is named while it is cheap to fix.
        if started.elapsed() > SLOW_CASE {
            eprintln!("batch: {label} took {:?}", started.elapsed());
        }
    }
    assert!(failed.is_empty(), "{} of {} cases failed:\n{}", failed.len(), cases.len(), failed.join("\n"));
}

/// Runs `case` once per variant (for example each backend), then panics naming every variant that
/// failed, so an in-process failure does not hide the isolation result.
pub fn each<T: Copy + std::fmt::Debug>(variants: &[T], case: impl Fn(T)) {
    let mut failed: Vec<String> = Vec::new();
    for v in variants {
        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| case(*v))) {
            failed.push(format!("  {v:?}: {}", why(&*payload)));
        }
    }
    assert!(failed.is_empty(), "{} of {} variants failed:\n{}", failed.len(), variants.len(), failed.join("\n"));
}

/// `batch!(case_a, case_b)` runs the plain `fn()` cases in order and reports every failure.
macro_rules! batch {
    ($($case:path),+ $(,)?) => {
        $crate::batch::run(&[$((stringify!($case), $case as fn())),+])
    };
}
