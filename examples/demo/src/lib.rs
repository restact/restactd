//! `demo` — a multi-mode REST:ACT verb used by the Phase 1 spike.
//!
//! The same component is deployed under several routes so a small number of
//! components can exercise the whole security spine. It branches on a command
//! word at the start of the (UTF-8) input payload:
//!
//!   count <text>        -> word count of <text>            (pure compute)
//!   echo  <text>        -> <text>                          (pure compute)
//!   log   <text>        -> logs then echoes                (host.log capability)
//!   loop                -> busy-loop forever               (epoch deadline test)
//!   burn  <n>           -> bounded busy-loop n iterations  (shared-budget test)
//!   burncall <n> <v> .. -> burn n, then compose.invoke(v)  (shared-budget test)
//!   callburn <n> <v> .. -> compose.invoke(v), then burn n  (compose-before-burn)
//!   grow  <MiB>         -> allocate <MiB> MiB              (memory-limiter test)
//!   call  <verb> <text> -> compose.invoke(verb, text)      (composition test)
//!   fanout <verb> <n>   -> compose.invoke(verb) n times    (fan-out bound test)
//!
//! `call`-ing your own route exercises cycle detection; `call`-ing a partner
//! route exercises depth / shared-budget propagation; `fanout` exceeds the
//! per-invocation fan-out bound.
#[rustfmt::skip]
#[allow(warnings)]
mod bindings;

use bindings::rest_act::plugin::compose;
use bindings::rest_act::plugin::host::{log, LogLevel};
use bindings::{Guest, InvocationError, Payload};

struct Component;

fn err(code: &str, message: impl Into<String>) -> InvocationError {
    InvocationError { code: code.to_string(), message: message.into() }
}

impl Guest for Component {
    fn invoke(input: Payload) -> Result<Payload, InvocationError> {
        let text = String::from_utf8_lossy(&input).into_owned();
        let (cmd, rest) = match text.split_once(char::is_whitespace) {
            Some((c, r)) => (c, r),
            None => (text.as_str(), ""),
        };

        match cmd {
            "count" => {
                log(LogLevel::Info, "demo: count");
                Ok(rest.split_whitespace().count().to_string().into_bytes())
            }
            "echo" => Ok(rest.as_bytes().to_vec()),
            "log" => {
                log(LogLevel::Info, rest);
                Ok(rest.as_bytes().to_vec())
            }
            "loop" => {
                // Busy-loop forever. The host's epoch deadline MUST trap this;
                // black_box prevents the optimizer from removing the loop.
                loop {
                    core::hint::black_box(0u64);
                }
            }
            "burn" => {
                // Burn a BOUNDED amount of fuel: loop `n` times with black_box so
                // the optimizer can't elide it. Unlike `loop` (infinite) it returns,
                // so a test can measure one frame's consumption and build a chain
                // whose SUM exceeds the shared budget (C3).
                let n: u64 = rest.trim().parse().unwrap_or(0);
                for i in 0..n {
                    core::hint::black_box(i);
                }
                Ok(format!("burned {n}").into_bytes())
            }
            "burncall" => {
                // `burncall <n> <verb> [rest]`: burn `n` iterations, THEN compose
                // `verb` with `rest`. Lets a test build a frame that consumes a
                // measurable chunk of the shared budget BEFORE it delegates, so the
                // composed child sees the reduced remaining (C3 boundary-debit).
                let mut it = rest.splitn(3, char::is_whitespace);
                let n: u64 = it.next().unwrap_or("").trim().parse().unwrap_or(0);
                let verb = it.next().unwrap_or("");
                let payload = it.next().unwrap_or("");
                if verb.is_empty() {
                    return Err(err("invalid-input", "burncall requires <n> <verb> [rest]"));
                }
                for i in 0..n {
                    core::hint::black_box(i);
                }
                compose::invoke(verb, payload.as_bytes())
            }
            "callburn" => {
                // `callburn <n> <verb> [rest]`: compose `verb` FIRST, THEN burn `n`
                // iterations. The adversarial mirror of `burncall` — the frame
                // delegates BEFORE consuming its budget, so a boundary-only debit
                // would let the child see the full budget while this frame still
                // holds (and then burns) its own slice (C3 compose-before-burn).
                let mut it = rest.splitn(3, char::is_whitespace);
                let n: u64 = it.next().unwrap_or("").trim().parse().unwrap_or(0);
                let verb = it.next().unwrap_or("");
                let payload = it.next().unwrap_or("");
                if verb.is_empty() {
                    return Err(err("invalid-input", "callburn requires <n> <verb> [rest]"));
                }
                let out = compose::invoke(verb, payload.as_bytes())?;
                for i in 0..n {
                    core::hint::black_box(i);
                }
                Ok(out)
            }
            "grow" => {
                let mb: usize = rest.trim().parse().unwrap_or(1).max(1);
                // Allocate `mb` MiB. The host's ResourceLimiter MUST deny growth
                // past the cap; the failed allocation then traps the guest.
                let n = mb * 1024 * 1024;
                let mut buf = vec![0u8; n];
                buf[n - 1] = 1; // touch the last page to defeat lazy allocation
                                // black_box: nothing else reads buf, and an allocation the optimizer deletes proves no limit.
                let buf = core::hint::black_box(buf);
                Ok(buf.len().to_string().into_bytes())
            }
            "call" => {
                let (verb, payload) = match rest.split_once(char::is_whitespace) {
                    Some((v, p)) => (v, p),
                    None => (rest, ""),
                };
                if verb.is_empty() {
                    return Err(err("invalid-input", "call requires a verb id"));
                }
                log(LogLevel::Info, &format!("demo: call -> {verb}"));
                let out = compose::invoke(verb, payload.as_bytes())?;
                let mut prefixed = format!("via {verb}: ").into_bytes();
                prefixed.extend_from_slice(&out);
                Ok(prefixed)
            }
            "fanout" => {
                let (verb, n) = match rest.split_once(char::is_whitespace) {
                    Some((v, n)) => (v, n.trim().parse::<u32>().unwrap_or(1)),
                    None => (rest, 1),
                };
                if verb.is_empty() {
                    return Err(err("invalid-input", "fanout requires a verb id"));
                }
                // The host bounds per-invocation fan-out; the call past the cap
                // returns an error, which `?` propagates to the caller.
                for _ in 0..n {
                    compose::invoke(verb, b"echo x")?;
                }
                Ok(format!("fanned out {n}").into_bytes())
            }
            "" => Err(err("invalid-input", "empty input; expected a command word")),
            other => Err(err("unknown-command", format!("unknown command: {other}"))),
        }
    }
}

bindings::export!(Component with_types_in bindings);
