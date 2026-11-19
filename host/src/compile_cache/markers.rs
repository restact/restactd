//! ADR-0164 D4: the lazy negative cache an isolation host's workers share, as one small file per tuple under the
//! instance's `refused/` directory. The file name is the tuple's hex, so no caller text reaches the path. A marker
//! can only cause a refusal: anything unreadable, oversized or out of range is ignored.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use super::sched::Remembered;
use crate::compile_child::Class;

/// How long a refused or memory refusal, and an unfinished cpu streak, are remembered.
const TTL: u64 = 600;
/// How long two cpu refusals in a row are remembered.
const CPU_TTL: u64 = 60;
/// A marker is a line of a few bytes; more than this is damage.
const MAX_MARKER_BYTES: u64 = 128;

static TMP: AtomicU64 = AtomicU64::new(0);

/// The marker directory of one instance.
#[derive(Debug, Clone)]
pub struct Markers {
    dir: PathBuf,
}

/// Seconds since the epoch; a time before it reads as zero.
fn secs(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH).unwrap_or(Duration::ZERO).as_secs()
}

fn name(tuple: &[u8; 32]) -> String {
    tuple.iter().map(|b| format!("{b:02x}")).collect()
}

/// A parsed marker: the class, the cpu streak so far and the expiry.
struct Marker {
    class: Class,
    streak: u32,
    expiry: u64,
}

impl Marker {
    fn parse(raw: &[u8], now: u64) -> Option<Marker> {
        let s = std::str::from_utf8(raw).ok()?;
        let mut it = s.split_whitespace();
        let class = match it.next()? {
            "refused" => Class::Refused,
            "memory" => Class::Memory,
            "cpu" => Class::Cpu,
            _ => return None,
        };
        let streak: u32 = it.next()?.parse().ok()?;
        let expiry: u64 = it.next()?.parse().ok()?;
        if it.next().is_some() || expiry > now.saturating_add(TTL) {
            return None;
        }
        Some(Marker { class, streak, expiry })
    }

    /// A refusal that answers callers, as opposed to a cpu streak still counting.
    fn stored(&self) -> bool {
        self.class != Class::Cpu || self.streak >= 2
    }

    fn render(&self) -> String {
        let c = match self.class {
            Class::Memory => "memory",
            Class::Cpu => "cpu",
            _ => "refused",
        };
        format!("{c} {} {}\n", self.streak, self.expiry)
    }
}

impl Markers {
    #[cfg(test)]
    pub fn open(dir: PathBuf) -> Self {
        Markers { dir }
    }

    fn read(&self, tuple: &[u8; 32], now: u64) -> Option<Marker> {
        let mut raw = Vec::new();
        OpenOptions::new().read(true).open(self.dir.join(name(tuple))).ok()?.take(MAX_MARKER_BYTES + 1).read_to_end(&mut raw).ok()?;
        if raw.len() as u64 > MAX_MARKER_BYTES {
            return None;
        }
        Marker::parse(&raw, now)
    }

    fn write(&self, tuple: &[u8; 32], m: &Marker) {
        let tmp = self.dir.join(format!(".tmp-{}-{}", std::process::id(), TMP.fetch_add(1, Ordering::Relaxed)));
        let done = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .and_then(|mut f| f.write_all(m.render().as_bytes()))
            .and_then(|()| std::fs::rename(&tmp, self.dir.join(name(tuple))));
        if done.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    /// Note a refusal. Refused and memory refusals are kept ten minutes; a cpu refusal only counts until a second
    /// one in a row, then is kept a minute. Busy, deadline, oom-kill and crash say nothing about the bytes.
    pub fn record(&self, tuple: [u8; 32], class: Class, now: SystemTime) {
        let t = secs(now);
        let marker = match class {
            Class::Refused | Class::Memory => Marker { class, streak: 0, expiry: t + TTL },
            Class::Cpu => {
                // A live refused or memory marker outranks a cpu refusal, as in the in-memory cache.
                let live = self.read(&tuple, t).filter(|m| m.expiry > t);
                if live.as_ref().is_some_and(|m| m.class != Class::Cpu) {
                    return;
                }
                let prior = live.filter(|m| !m.stored());
                let streak = prior.map_or(1, |m| m.streak + 1);
                Marker { class, streak, expiry: t + if streak >= 2 { CPU_TTL } else { TTL } }
            }
            _ => return,
        };
        self.write(&tuple, &marker);
    }

    /// A compile succeeded: nothing is remembered against the tuple.
    pub fn record_ok(&self, tuple: [u8; 32]) {
        let _ = std::fs::remove_file(self.dir.join(name(&tuple)));
    }

    /// The live refusal for `tuple`; an expired marker is removed.
    pub fn get(&self, tuple: [u8; 32], now: SystemTime) -> Option<Remembered> {
        let t = secs(now);
        let m = self.read(&tuple, t)?;
        if m.expiry <= t {
            let _ = std::fs::remove_file(self.dir.join(name(&tuple)));
            return None;
        }
        m.stored().then(|| Remembered { class: m.class, retry_after: (m.expiry - t).max(1) })
    }
}
