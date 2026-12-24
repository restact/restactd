#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]
#![allow(clippy::disallowed_methods)] // test code compiles the runner directly (ADR-0119 D1 pins production code)

#[macro_use]
#[path = "../common/batch.rs"]
pub(crate) mod batch;
#[path = "../js_runner_support/mod.rs"]
mod js_runner_support;

mod js_runner_absorber_guard;
mod js_runner_atomics;
mod js_runner_builtin_deadline;
mod js_runner_clock_poll;
mod js_runner_clock_trap;
mod js_runner_data_reach;
mod js_runner_gen_prologue_gc;
mod js_runner_keyed_hash;
mod js_runner_oom_shape;
mod js_runner_parser_fixes;
mod js_runner_promise_jobs;
mod js_runner_refusal_backstop;
mod js_runner_rope_compare;
mod js_runner_stack_interrupt;
mod js_runner_stopped_value;
