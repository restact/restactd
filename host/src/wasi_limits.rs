//! The guest-driven allocation caps (WASI random, live handles, poll lists, stream writes) and the
//! table-element cap, as operator settings. Parsed once at boot, handed to every executor, and to an
//! isolation worker explicitly by its parent. The defaults are generous for legitimate verbs.
use std::ffi::OsString;

pub(crate) const RANDOM_VAR: &str = "RESTACT_WASI_MAX_RANDOM_BYTES";
pub(crate) const HANDLES_VAR: &str = "RESTACT_WASI_MAX_HANDLES";
pub(crate) const POLL_VAR: &str = "RESTACT_WASI_MAX_POLL_LIST";
pub(crate) const STREAM_VAR: &str = "RESTACT_WASI_MAX_STREAM_WRITE_BYTES";
pub(crate) const BLOCKING_VAR: &str = "RESTACT_WASI_MAX_BLOCKING_WRITE_BYTES";
pub(crate) const TABLE_VAR: &str = "RESTACT_WASM_MAX_TABLE_ELEMENTS";

/// The permit `check-write` advertises for a verb's discarding stdio sink; a larger write is refused.
const STREAM_CEILING: usize = 64 * 1024;
/// The WASI-specified limit of `blocking-write-and-flush`.
const BLOCKING_CEILING: usize = 4096;
/// Smallest `get-random-bytes` cap. The JS runner draws 56 bytes per runtime and 8 per context for its keyed hash and
/// Math.random, and a cap below that traps every JS call; 256 is getentropy's chunk size, kept as margin.
const RANDOM_FLOOR: u64 = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WasiLimits {
    /// Most bytes one `get-random-bytes` / `get-insecure-random-bytes` call returns.
    pub random_bytes: u64,
    /// Most live component handles one verb store holds (also the `ResourceTable` capacity).
    pub handles: usize,
    /// Longest `list<pollable>` one `poll` call accepts.
    pub poll_list: usize,
    /// Most bytes one `output-stream.write` carries.
    pub stream_write_bytes: usize,
    /// Most bytes one `blocking-write-and-flush` carries.
    pub blocking_write_bytes: usize,
    /// Table elements one store's guest tables may hold in total; also sizes the pooling allocator.
    pub table_elements: usize,
}

impl Default for WasiLimits {
    fn default() -> Self {
        Self {
            random_bytes: 64 * 1024,
            handles: 10_000,
            poll_list: 10_000,
            stream_write_bytes: STREAM_CEILING,
            blocking_write_bytes: BLOCKING_CEILING,
            table_elements: 100_000,
        }
    }
}

/// `var` unset = `default`; else a plain decimal integer within `min..=max`.
fn parse_one(
    get: &impl Fn(&str) -> Option<OsString>,
    var: &str,
    default: u64,
    min: u64,
    max: Option<u64>,
) -> Result<u64, String> {
    let Some(v) = get(var) else { return Ok(default) };
    let range = match max {
        Some(m) => format!("an integer from {min} to {m}"),
        None => format!("an integer of at least {min}"),
    };
    let bad = |why: &str| format!("{var}{why}; set it to {range}, or unset it for {default}");
    let s = v.to_str().ok_or_else(|| bad(" is not valid UTF-8"))?;
    match s.parse::<u64>() {
        Ok(n) if s.bytes().all(|b| b.is_ascii_digit()) && n >= min && max.is_none_or(|m| n <= m) => Ok(n),
        _ => Err(bad(&format!("={s} is not {range}"))),
    }
}

fn to_usize(var: &str, n: u64) -> Result<usize, String> {
    usize::try_from(n).map_err(|_| format!("{var}={n} does not fit this platform's address size"))
}

impl WasiLimits {
    /// `get` stands in for `std::env::var_os`, so tests never touch the process environment.
    pub(crate) fn from_lookup(get: impl Fn(&str) -> Option<OsString>) -> Result<Self, String> {
        let d = Self::default();
        let usz = |var: &str, default: usize, min: u64, max: Option<u64>| -> Result<usize, String> {
            to_usize(var, parse_one(&get, var, default as u64, min, max)?)
        };
        Ok(Self {
            random_bytes: parse_one(&get, RANDOM_VAR, d.random_bytes, RANDOM_FLOOR, None)?,
            handles: usz(HANDLES_VAR, d.handles, 2, None)?,
            poll_list: usz(POLL_VAR, d.poll_list, 1, None)?,
            stream_write_bytes: usz(STREAM_VAR, d.stream_write_bytes, 1, Some(STREAM_CEILING as u64))?,
            blocking_write_bytes: usz(BLOCKING_VAR, d.blocking_write_bytes, 1, Some(BLOCKING_CEILING as u64))?,
            table_elements: usz(TABLE_VAR, d.table_elements, 1, None)?,
        })
    }

    pub(crate) fn from_env() -> Result<Self, String> {
        Self::from_lookup(|k| std::env::var_os(k))
    }

    /// The worker's view: the parent always hands over all six, so one missing is a broken spawn, not a
    /// reason to fall back to a default the operator may have lowered.
    pub(crate) fn for_worker_lookup(get: impl Fn(&str) -> Option<OsString>) -> Result<Self, String> {
        for (var, _) in Self::default().as_env() {
            if get(var).is_none() {
                return Err(format!(
                    "{var} is not set; a worker takes it from its parent and refuses to start without it"
                ));
            }
        }
        Self::from_lookup(get)
    }

    pub(crate) fn for_worker() -> Result<Self, String> {
        Self::for_worker_lookup(|k| std::env::var_os(k))
    }

    /// The `(variable, value)` pairs a parent hands an isolation worker, which parses them with
    /// [`for_worker`](Self::for_worker).
    pub(crate) fn as_env(&self) -> [(&'static str, String); 6] {
        [
            (RANDOM_VAR, self.random_bytes.to_string()),
            (HANDLES_VAR, self.handles.to_string()),
            (POLL_VAR, self.poll_list.to_string()),
            (STREAM_VAR, self.stream_write_bytes.to_string()),
            (BLOCKING_VAR, self.blocking_write_bytes.to_string()),
            (TABLE_VAR, self.table_elements.to_string()),
        ]
    }
}
