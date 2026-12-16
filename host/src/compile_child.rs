//! ADR-0164: compile untrusted component bytes in a re-executed copy of this binary under an OS
//! memory ceiling and a CPU limit, so a hostile component cannot take the server down while it is
//! compiled.
//!
//! The parent side is [`drive`] (spawn, feed, read, kill, reap, [`classify`]) and the
//! [`CompileMode`] seam `compile_cache::load_component_under` takes. The child side is [`child_main`],
//! entered first thing in `run()` when `RESTACT_COMPILE_CHILD` is set. The child sets its own limits
//! before it reads a byte of the module, compiles through `compile_cache`'s one compile function, and
//! writes one frame: the artifact sealed under a key made for this compile, a refusal, or a probe
//! answer. The parent re-tags that frame in place (`restact_cwasm::reseal`) and opens it.
//!
//! The kill-and-reap guard signals only through the `Child` handle: a raw pid signalled after the
//! reap can hit an unrelated process that was handed the pid.

use std::any::Any;
use std::io::{Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use restact_cwasm::{CacheKey, Fingerprint};
use sha2::{Digest, Sha256};
use wasmtime::Engine;
use zeroize::Zeroizing;

/// The environment marker that makes `run()` enter [`child_main`].
pub(crate) const CHILD_MARKER: &str = "RESTACT_COMPILE_CHILD";
/// Rayon threads of a parallel compile. Fixed so the counted memory is the same on every node.
pub(crate) const PARALLEL_THREADS: &str = "4";
/// A sealed entry is `header (8) + tag (32) + census length (2) + census (at most 1,024) + artifact`; every check of
/// a sealed entry's length compares with the artifact cap plus this (ADR-0168).
pub(crate) const ENTRY_OVERHEAD: u64 = 8 + 32 + 2 + 1024;
const REQUEST_MAGIC: &[u8; 6] = b"RACC2\n";
const RESPONSE_MAGIC: &[u8; 6] = b"RACR1\n";
const MIB: u64 = 1 << 20;
/// The child's main-thread stack, and the compile thread's.
const STACK_BYTES: u64 = 8 * MIB;
/// Most bytes of a refusal message a frame carries.
const MESSAGE_CAP: usize = 1024;
/// The probe's answer is not held to the compile's budget.
const PROBE_WALL: Duration = Duration::from_secs(10);
const PROBE_LOOSE_MARGIN: u64 = 512 * MIB;
const PROBE_TIGHT_MARGIN: u64 = 64 * MIB;
const PROBE_ALLOC: usize = 128 << 20;
const PROBE_CHUNK: usize = 64 << 10;
/// VmData growth (KiB) that proves one probe allocation was really made: three quarters of what was asked.
/// A success below it means the optimizer removed the allocation, which the ceiling check cannot see through.
pub(crate) const PROBE_PROVEN_KIB: u64 = (PROBE_ALLOC as u64 >> 10) * 3 / 4;

const EXIT_WATCHDOG: i32 = 3;
const EXIT_PARENT_GONE: i32 = 4;
const EXIT_LIMIT: i32 = 5;
const EXIT_PANIC: i32 = 6;
pub(crate) const EXIT_MAPPING: i32 = 7;
/// The domain is `required` and the child could not apply it (ADR-0177).
pub(crate) const EXIT_CONFINEMENT: i32 = 8;
/// The child could not read its own memory map, so the uncounted-mapping check could not run.
pub(crate) const EXIT_MAPS_UNREADABLE: i32 = 9;
const EXIT_BAD_REQUEST: i32 = 1;

const KIND_OK: u8 = 1;
const KIND_REFUSED: u8 = 2;
const KIND_PROBE: u8 = 3;
const PROBE_LEN: usize = 3 + 1 + 4 + 8 + 8 + 1 + 32 + 3 * 8 + 1 + 1 + 4;

// ------------------------------------------------------------------ classes

/// What a compile child's run means for the request (ADR-0164 D2's table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Class {
    Ok,
    Refused,
    Memory,
    Cpu,
    Deadline,
    Busy,
    OomKilled,
    Crash,
}

impl Class {
    /// The status a deploy answers with.
    pub(crate) fn deploy_status(self) -> u16 {
        match self {
            Class::Ok => 200,
            Class::Refused | Class::Memory | Class::Cpu => 400,
            Class::Deadline => 504,
            Class::Busy | Class::OomKilled => 503,
            Class::Crash => 500,
        }
    }

    /// The status a lazy compile of a stored module answers with.
    pub(crate) fn lazy_status(self) -> u16 {
        match self {
            Class::Ok => 200,
            Class::Refused | Class::Memory | Class::Crash => 500,
            Class::Cpu | Class::Busy | Class::OomKilled => 503,
            Class::Deadline => 504,
        }
    }
}

/// The compile limit that ended a compile, with its value in seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompileLimit {
    /// The child's CPU limit (`RESTACT_COMPILE_CPU_SECONDS`).
    Cpu { seconds: u32 },
    /// The host's wall-clock stop on the child, derived from the CPU limit.
    WallClock { seconds: u32 },
}

/// Why the child refused to produce an artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    Count,
    Construct,
    Engine,
    Artifact,
    Memory,
    /// The component's census charge is over the ceiling, or its census could not be read (ADR-0168).
    Charge,
}

impl Refusal {
    fn byte(self) -> u8 {
        match self {
            Refusal::Count => 1,
            Refusal::Construct => 2,
            Refusal::Engine => 3,
            Refusal::Artifact => 4,
            Refusal::Memory => 5,
            Refusal::Charge => 6,
        }
    }

    fn from_byte(b: u8) -> Option<Self> {
        Some(match b {
            1 => Refusal::Count,
            2 => Refusal::Construct,
            3 => Refusal::Engine,
            4 => Refusal::Artifact,
            5 => Refusal::Memory,
            6 => Refusal::Charge,
            _ => return None,
        })
    }
}

/// Why the driver sent the SIGKILL itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KillReason {
    Deadline,
    WallBackstop,
    Cancelled,
}

/// What the driver's reader found on the child's stdout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FrameState {
    /// Nothing was written.
    None,
    /// A frame that breaks the protocol: bad magic, an unknown kind, a length past the cap, a short body.
    Malformed,
    /// A frame that could not be held: the host could not reserve its length.
    NoMemory,
    /// An ok frame: the sealed entry.
    Ok(Vec<u8>),
    Refused(Refusal, String),
    /// A probe answer, undecoded.
    Probe(Vec<u8>),
}

/// The table in ADR-0164 D2. A kill the driver sent decides first; a malformed frame is a crash whatever
/// the status says; an ok frame never rescues a bad exit.
pub(crate) fn classify(status: ExitStatus, kill: Option<KillReason>, frame: &FrameState) -> Class {
    if let Some(k) = kill {
        return match k {
            KillReason::Deadline | KillReason::Cancelled => Class::Deadline,
            KillReason::WallBackstop => Class::Busy,
        };
    }
    match frame {
        FrameState::Malformed => return Class::Crash,
        FrameState::NoMemory => return Class::Busy,
        _ => {}
    }
    if let Some(sig) = status.signal() {
        return match sig {
            6 => Class::Memory,
            24 => Class::Cpu,
            9 => Class::OomKilled,
            _ => Class::Crash,
        };
    }
    match status.code() {
        Some(0) => match frame {
            FrameState::Ok(_) | FrameState::Probe(_) => Class::Ok,
            FrameState::Refused(Refusal::Memory, _) => Class::Memory,
            FrameState::Refused(..) => Class::Refused,
            _ => Class::Crash,
        },
        Some(EXIT_WATCHDOG) => Class::Busy,
        _ => Class::Crash,
    }
}

// ------------------------------------------------------------------- framing

/// The header of an ok frame; the sealed entry of `declared_len` bytes follows it.
pub(crate) fn write_ok_header(w: &mut impl Write, declared_len: u64) -> std::io::Result<()> {
    w.write_all(RESPONSE_MAGIC)?;
    w.write_all(&[KIND_OK])?;
    w.write_all(&declared_len.to_le_bytes())
}

fn write_refused(w: &mut impl Write, reason: Refusal, message: &str) -> std::io::Result<()> {
    let mut end = message.len().min(MESSAGE_CAP);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    let m = &message.as_bytes()[..end];
    w.write_all(RESPONSE_MAGIC)?;
    w.write_all(&[KIND_REFUSED, reason.byte()])?;
    w.write_all(&(m.len() as u16).to_le_bytes())?;
    w.write_all(m)
}

/// Fill `buf`; the count read is short only at end of input.
fn read_up_to(r: &mut impl Read, buf: &mut [u8]) -> usize {
    let mut got = 0;
    while got < buf.len() {
        match r.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    got
}

fn read_frame(mut r: impl Read, artifact_cap: u64) -> FrameState {
    let mut head = [0u8; 7];
    match read_up_to(&mut r, &mut head) {
        0 => return FrameState::None,
        7 => {}
        _ => return FrameState::Malformed,
    }
    if &head[..6] != RESPONSE_MAGIC {
        return FrameState::Malformed;
    }
    match head[6] {
        KIND_OK => {
            let mut len = [0u8; 8];
            if read_up_to(&mut r, &mut len) != 8 {
                return FrameState::Malformed;
            }
            let len = u64::from_le_bytes(len);
            // Never allocate what the child merely declares.
            if len > artifact_cap.saturating_add(ENTRY_OVERHEAD) {
                return FrameState::Malformed;
            }
            let Ok(len) = usize::try_from(len) else { return FrameState::Malformed };
            let mut buf: Vec<u8> = Vec::new();
            if buf.try_reserve_exact(len).is_err() {
                return FrameState::NoMemory;
            }
            buf.resize(len, 0);
            if read_up_to(&mut r, &mut buf) != len {
                return FrameState::Malformed;
            }
            FrameState::Ok(buf)
        }
        KIND_REFUSED => {
            let mut h = [0u8; 3];
            if read_up_to(&mut r, &mut h) != 3 {
                return FrameState::Malformed;
            }
            let n = usize::from(u16::from_le_bytes([h[1], h[2]]));
            let Some(reason) = Refusal::from_byte(h[0]) else { return FrameState::Malformed };
            if n > MESSAGE_CAP {
                return FrameState::Malformed;
            }
            let mut m = vec![0u8; n];
            if read_up_to(&mut r, &mut m) != n {
                return FrameState::Malformed;
            }
            FrameState::Refused(reason, String::from_utf8_lossy(&m).into_owned())
        }
        KIND_PROBE => {
            let mut p = vec![0u8; PROBE_LEN];
            if read_up_to(&mut r, &mut p) != PROBE_LEN {
                return FrameState::Malformed;
            }
            FrameState::Probe(p)
        }
        _ => FrameState::Malformed,
    }
}

// -------------------------------------------------------------------- driver

/// What one drive may do and until when.
pub(crate) struct DriveOptions {
    /// The request's deadline, from now.
    pub deadline: Duration,
    /// The child's CPU limit; the wall backstop is twice this plus a second ([`wall_backstop`]).
    pub cpu_seconds: u32,
    /// The largest artifact a frame may carry.
    pub artifact_cap: u64,
    /// Set by the request when it is gone; the driver kills and reaps the child.
    pub cancel: Arc<AtomicBool>,
    /// A slot lease, dropped only after the reap and the hand-off.
    pub lease: Option<Box<dyn Any + Send>>,
    /// Receives the child's pid right after the spawn.
    pub pid_sink: Option<Arc<AtomicU32>>,
    /// Called right after a successful spawn: the point a compile starts to cost the host.
    pub on_spawn: Option<Box<dyn Fn() + Send>>,
    /// Panic once this check, given the child's pid, says the child has started, to prove the guard reaps before the
    /// lease is released. A check still false after `PANIC_START_BOUND` panics anyway, naming the unmet condition.
    #[cfg(test)]
    pub panic_after_spawn: Option<StartCheck>,
    /// A wall backstop other than the derived one, so a CPU-limit test is not raced by the wall stop on a loaded box;
    /// `ChildConfig::backstop` sets it, and the child's own watchdog follows the same value.
    #[cfg(test)]
    pub wall_backstop: Option<Duration>,
    /// Parking points and an injected spawn error for the deploy tests.
    #[cfg(test)]
    pub seams: Option<Arc<crate::compile_cache::TestSeams>>,
}

impl DriveOptions {
    pub(crate) fn new(deadline: Duration, cpu_seconds: u32, artifact_cap: u64) -> Self {
        DriveOptions {
            deadline,
            cpu_seconds,
            artifact_cap,
            cancel: Arc::new(AtomicBool::new(false)),
            lease: None,
            pid_sink: None,
            on_spawn: None,
            #[cfg(test)]
            panic_after_spawn: None,
            #[cfg(test)]
            wall_backstop: None,
            #[cfg(test)]
            seams: None,
        }
    }

    /// How long the child may run before the host kills it: twice the CPU limit plus a second.
    fn backstop(&self) -> Duration {
        #[cfg(test)]
        if let Some(d) = self.wall_backstop {
            return d;
        }
        wall_backstop(self.cpu_seconds)
    }
}

/// The wall-clock stop for a child whose CPU limit is `cpu_seconds`.
pub(crate) fn wall_backstop(cpu_seconds: u32) -> Duration {
    Duration::from_secs(u64::from(cpu_seconds) * 2 + 1)
}

/// The outcome of one run of the child.
#[derive(Debug)]
pub(crate) struct Driven {
    pub status: Option<ExitStatus>,
    pub kill: Option<KillReason>,
    pub frame: FrameState,
    pub pid: Option<u32>,
    /// The wall backstop that ended the child, when the timer (not a host fault) ended it.
    pub wall_stop: Option<Duration>,
    /// The spawn failed: `Busy` for EAGAIN or ENOMEM, `Crash` otherwise.
    spawn_failed: Option<Class>,
}

impl Driven {
    pub(crate) fn class(&self) -> Class {
        if let Some(c) = self.spawn_failed {
            return c;
        }
        match self.status {
            Some(s) => classify(s, self.kill, &self.frame),
            None => match self.kill {
                Some(KillReason::WallBackstop) => Class::Busy,
                Some(_) => Class::Deadline,
                None => Class::Crash,
            },
        }
    }
}

/// Holds the child so that any exit from the driver, an unwind included, kills and reaps it.
/// `Child`'s own drop does neither.
struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A test's own observation that the child has started, so no fixed delay decides it on a loaded box.
#[cfg(test)]
pub(crate) type StartCheck = Arc<dyn Fn(u32) -> bool + Send + Sync>;

/// The longest the driver waits for a `StartCheck` before it fails the test instead of spinning; under the deploy
/// rig's 5 s wall backstop, so a start that never comes is reported as this bound and not as the wall stop.
#[cfg(test)]
const PANIC_START_BOUND: Duration = Duration::from_secs(3);

#[cfg(test)]
fn inject_panic() {
    panic!("injected panic after the spawn");
}

#[cfg(test)]
fn inject_unmet_start_panic() {
    panic!("the start condition was not met within {PANIC_START_BOUND:?}: the child never showed it had started");
}

pub(crate) fn drive(cmd: Command, input: &[u8], opts: DriveOptions) -> Driven {
    drive_then(cmd, input, opts, |d| d)
}

/// Run the child to its end, then `then` with its outcome. The lease is dropped after `then`, and the
/// child is killed and reaped before either, on every path.
pub(crate) fn drive_then<R>(mut cmd: Command, input: &[u8], opts: DriveOptions, then: impl FnOnce(Driven) -> R) -> R {
    let backstop = opts.backstop();
    // Declared before the guard, so on an unwind the child is gone before the slot frees.
    let _lease = opts.lease;
    let mut driven =
        Driven { status: None, kill: None, frame: FrameState::None, pid: None, wall_stop: None, spawn_failed: None };
    #[cfg(test)]
    if let Some(s) = &opts.seams {
        s.pass(crate::compile_cache::GateStage::AfterGrant);
    }
    if opts.cancel.load(Ordering::SeqCst) {
        driven.kill = Some(KillReason::Cancelled);
        return then(driven);
    }
    // A test probe (debug builds only) reads the child's own stderr line, so the child writes to the server's.
    #[cfg(debug_assertions)]
    let child_stderr =
        if std::env::var_os(crate::worker::TEST_PROBE_VAR).is_some() { Stdio::inherit() } else { Stdio::null() };
    #[cfg(not(debug_assertions))]
    let child_stderr = Stdio::null();
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(child_stderr);
    #[cfg(test)]
    let injected = opts.seams.as_ref().and_then(|s| s.spawn_errno()).map(std::io::Error::from_raw_os_error);
    #[cfg(not(test))]
    let injected: Option<std::io::Error> = None;
    let spawned_child = match injected {
        Some(e) => Err(e),
        None => cmd.spawn(),
    };
    let mut child = match spawned_child {
        Ok(c) => c,
        Err(e) => {
            let busy = matches!(e.raw_os_error(), Some(code) if code == rustix::io::Errno::AGAIN.raw_os_error() || code == rustix::io::Errno::NOMEM.raw_os_error());
            driven.spawn_failed = Some(if busy { Class::Busy } else { Class::Crash });
            return then(driven);
        }
    };
    let spawned = Instant::now();
    if let Some(f) = &opts.on_spawn {
        f();
    }
    driven.pid = Some(child.id());
    if let Some(sink) = &opts.pid_sink {
        sink.store(child.id(), Ordering::SeqCst);
    }
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let guard = ChildGuard(child);
    // Detached threads: they end by themselves (EPIPE, EOF) once the child is gone, so a panic here
    // cannot leave the driver waiting on them.
    // A thread that cannot be spawned (EAGAIN) ends the child as busy, like a process that cannot.
    let mut no_thread = false;
    if let Some(mut stdin) = stdin {
        let bytes = Zeroizing::new(input.to_vec());
        no_thread |= std::thread::Builder::new()
            .spawn(move || {
                let _ = stdin.write_all(&bytes);
            })
            .is_err();
    }
    let (tx, rx) = mpsc::channel::<FrameState>();
    let cap = opts.artifact_cap;
    if let Some(stdout) = stdout {
        no_thread |= std::thread::Builder::new()
            .spawn(move || {
                let _ = tx.send(read_frame(stdout, cap));
            })
            .is_err();
    }

    let (kill_after, kill_reason) = if opts.deadline <= backstop {
        (opts.deadline, KillReason::Deadline)
    } else {
        (backstop, KillReason::WallBackstop)
    };
    let mut guard = guard;
    let mut frame: Option<FrameState> = None;
    let mut kill = None;
    let mut status = None;
    let mut timer_stop = false;
    loop {
        if no_thread {
            kill = Some(KillReason::WallBackstop);
            break;
        }
        match guard.0.try_wait() {
            Ok(Some(s)) => {
                status = Some(s);
                break;
            }
            Ok(None) => {}
            Err(_) => {
                kill = Some(KillReason::WallBackstop);
                break;
            }
        }
        if frame.is_none() {
            if let Ok(f) = rx.try_recv() {
                // A frame the host cannot use ends the child now, not at the backstop.
                if matches!(f, FrameState::Malformed | FrameState::NoMemory) {
                    let _ = guard.0.kill();
                }
                frame = Some(f);
            }
        }
        if opts.cancel.load(Ordering::SeqCst) {
            kill = Some(KillReason::Cancelled);
            break;
        }
        if spawned.elapsed() >= kill_after {
            kill = Some(kill_reason);
            timer_stop = kill_reason == KillReason::WallBackstop;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
        // Only once the test has seen the child start, so the unwind never kills it uncounted.
        #[cfg(test)]
        if let Some(started) = &opts.panic_after_spawn {
            if started(guard.0.id()) {
                inject_panic();
            }
            if spawned.elapsed() >= PANIC_START_BOUND {
                inject_unmet_start_panic();
            }
        }
    }
    if kill.is_some() {
        let _ = guard.0.kill();
        status = guard.0.wait().ok();
        // Exited by itself before the signal landed: the kill reason does not apply.
        if status.is_some_and(|s| s.signal() != Some(9)) {
            kill = None;
        }
    }
    let frame = match frame {
        Some(f) => f,
        None => rx.recv_timeout(Duration::from_secs(5)).unwrap_or(FrameState::None),
    };
    driven.status = status;
    driven.kill = kill;
    driven.wall_stop = (timer_stop && kill == Some(KillReason::WallBackstop)).then_some(backstop);
    driven.frame = frame;
    #[cfg(test)]
    if let (Some(s), FrameState::Ok(_)) = (&opts.seams, &driven.frame) {
        s.pass(crate::compile_cache::GateStage::BeforeHandoff);
    }
    let out = then(driven);
    drop(guard);
    out
}

// ------------------------------------------------------------ the real child

/// Whether a compile runs here or in a child.
#[derive(Debug, Clone)]
pub(crate) enum CompileMode {
    InProcess,
    Child(ChildConfig),
}

thread_local! {
    static RESEED_THREADS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The reseed's compiles run at the parallel thread count (ADR-0164 D3). The setting belongs to the reseed's own
/// thread, so a request's compile during a reset keeps the default one thread.
pub(crate) struct ReseedThreads(());

impl ReseedThreads {
    pub(crate) fn set() -> Self {
        RESEED_THREADS.with(|c| c.set(true));
        ReseedThreads(())
    }
}

impl Drop for ReseedThreads {
    fn drop(&mut self) {
        RESEED_THREADS.with(|c| c.set(false));
    }
}

/// Whether the calling thread is the reseed's.
pub(crate) fn reseed_threads_active() -> bool {
    RESEED_THREADS.with(std::cell::Cell::get)
}

impl CompileMode {
    /// The same mode with the child's compile threads set (a boot compile may use them).
    pub(crate) fn with_parallel(&self, parallel: bool) -> CompileMode {
        match self {
            CompileMode::InProcess => CompileMode::InProcess,
            CompileMode::Child(c) => CompileMode::Child(c.clone().parallel(parallel)),
        }
    }

    /// The same mode with the function-count limit set, for the compile that counts.
    pub(crate) fn with_count_limit(&self, limit: Option<usize>) -> CompileMode {
        match self {
            CompileMode::InProcess => CompileMode::InProcess,
            CompileMode::Child(c) => CompileMode::Child(c.clone().count_limit(limit)),
        }
    }
}

/// How to run one compile child.
#[derive(Debug, Clone)]
pub(crate) struct ChildConfig {
    exe: PathBuf,
    memory_mb: u64,
    cpu_seconds: u32,
    artifact_cap: u64,
    parallel: bool,
    count_limit: Option<usize>,
    deadline: Duration,
    #[cfg(debug_assertions)]
    test_seam: Option<String>,
    #[cfg(test)]
    wall_backstop: Option<Duration>,
    domain: ChildDomain,
}

impl ChildConfig {
    pub(crate) fn new(exe: PathBuf) -> Self {
        ChildConfig {
            exe,
            memory_mb: 1024,
            cpu_seconds: 30,
            artifact_cap: crate::compile_cache::MAX_ENTRY_BYTES,
            parallel: false,
            count_limit: None,
            deadline: Duration::from_secs(3600),
            #[cfg(debug_assertions)]
            test_seam: None,
            #[cfg(test)]
            wall_backstop: None,
            domain: ChildDomain::BestEffort,
        }
    }

    /// How the child confines itself (ADR-0177).
    pub(crate) fn domain(mut self, d: ChildDomain) -> Self {
        self.domain = d;
        self
    }

    /// Debug builds only: hands the child `RESTACT_TEST_COMPILE_CHILD=<v>`, so a test can reach a child failure a
    /// healthy kernel never produces. A release build never reads the variable, since an environment variable must
    /// not be able to switch a safety control off.
    #[cfg(all(test, debug_assertions))]
    pub(crate) fn test_seam(mut self, v: &str) -> Self {
        self.test_seam = Some(v.to_string());
        self
    }

    /// The running binary: on Linux the running inode, which still execs after an upgrade replaced the file.
    pub(crate) fn current_exe() -> PathBuf {
        if cfg!(target_os = "linux") {
            PathBuf::from("/proc/self/exe")
        } else {
            std::env::current_exe().unwrap_or_else(|_| PathBuf::from("restactd"))
        }
    }

    pub(crate) fn memory_mb(mut self, v: u64) -> Self {
        self.memory_mb = v;
        self
    }

    pub(crate) fn cpu_seconds(mut self, v: u32) -> Self {
        self.cpu_seconds = v;
        self
    }

    pub(crate) fn artifact_cap(mut self, v: u64) -> Self {
        self.artifact_cap = v;
        self
    }

    pub(crate) fn parallel(mut self, v: bool) -> Self {
        self.parallel = v;
        self
    }

    pub(crate) fn count_limit(mut self, v: Option<usize>) -> Self {
        self.count_limit = v;
        self
    }

    pub(crate) fn deadline(mut self, v: Duration) -> Self {
        self.deadline = v;
        self
    }

    /// A wall backstop other than twice the CPU limit plus a second (tests only).
    #[cfg(test)]
    pub(crate) fn wall_backstop(mut self, v: Duration) -> Self {
        self.wall_backstop = Some(v);
        self
    }

    pub(crate) fn count_limit_or_zero(&self) -> u64 {
        self.count_limit.map_or(0, |n| n as u64)
    }

    pub(crate) fn domain_mode(&self) -> ChildDomain {
        self.domain
    }

    pub(crate) fn limits(&self) -> (u64, u32, u64) {
        (self.memory_mb, self.cpu_seconds, self.artifact_cap)
    }

    /// How long the child may run before the host kills it; the child's own watchdog sits five seconds after it.
    pub(crate) fn backstop(&self) -> Duration {
        #[cfg(test)]
        if let Some(d) = self.wall_backstop {
            return d;
        }
        wall_backstop(self.cpu_seconds)
    }

    pub(crate) fn drive_options(&self) -> DriveOptions {
        #[allow(unused_mut)]
        let mut opts = DriveOptions::new(self.deadline, self.cpu_seconds, self.artifact_cap);
        #[cfg(test)]
        {
            opts.wall_backstop = Some(self.backstop());
        }
        opts
    }

    /// An empty environment plus the marker, so nothing of the host's reaches a process that parses
    /// attacker bytes.
    fn command(&self) -> Command {
        #[allow(unused_mut)]
        let mut c = child_command(&self.exe, self.parallel);
        #[cfg(debug_assertions)]
        if let Some(v) = &self.test_seam {
            c.env("RESTACT_TEST_COMPILE_CHILD", v);
        }
        c
    }
}

/// The compile child's own Landlock domain (ADR-0177): no path at all, only the descriptors it already holds, so even
/// in-process, where no worker domain exists, an escaped compile cannot read the server's `/proc/<ppid>/environ`.
/// Carried in the request header, never the environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChildDomain {
    /// No domain.
    Off,
    /// Apply it when the kernel can; compile unconfined when it cannot.
    BestEffort,
    /// Apply it; a failure is fatal to the child.
    Required,
}

impl ChildDomain {
    pub(crate) fn byte(self) -> u8 {
        match self {
            ChildDomain::Off => 0,
            ChildDomain::BestEffort => 1,
            ChildDomain::Required => 2,
        }
    }

    pub(crate) fn from_byte(b: u8) -> Option<Self> {
        Some(match b {
            0 => ChildDomain::Off,
            1 => ChildDomain::BestEffort,
            2 => ChildDomain::Required,
            _ => return None,
        })
    }
}

/// The child's domain for the boot line, so an operator sees when an in-process child runs unconfined: its mode and
/// whether this kernel can apply it.
pub(crate) fn describe_domain(d: ChildDomain, abi: Option<u32>) -> String {
    let name = match d {
        ChildDomain::Off => return "off".to_string(),
        ChildDomain::BestEffort => "best-effort",
        ChildDomain::Required => "required",
    };
    match abi {
        Some(n) => format!("{name} (landlock abi {n})"),
        None => format!("{name} (unavailable on this kernel)"),
    }
}

/// `RESTACT_WORKER_CONFINEMENT` to the child's mode. Under isolation the child follows the variable, and an
/// unset or unrecognised one is `required` (a junk value is refused at boot, a little after the host builds its own
/// child config). In-process there is no worker to refuse on, so the child is best-effort and only an explicit
/// `off` turns it off.
pub(crate) fn child_domain(process_isolation: bool, variable: Option<&str>) -> ChildDomain {
    match (process_isolation, variable) {
        (_, Some("off")) => ChildDomain::Off,
        (true, Some("best-effort")) => ChildDomain::BestEffort,
        (true, _) => ChildDomain::Required,
        (false, _) => ChildDomain::BestEffort,
    }
}

/// The request `compile_in_child` sends for `module`.
pub(crate) fn compile_request(cfg: &ChildConfig, key: &[u8; 32], module: &[u8]) -> Zeroizing<Vec<u8>> {
    encode_request(&Request {
        mode: Mode::Compile,
        mem_bytes: cfg.memory_mb << 20,
        cpu_seconds: cfg.cpu_seconds,
        wall_ms: u32::try_from((cfg.backstop() + Duration::from_secs(5)).as_millis()).unwrap_or(u32::MAX),
        count_limit: cfg.count_limit.map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX)),
        parallel: cfg.parallel,
        artifact_cap: cfg.artifact_cap,
        key,
        ppid: std::process::id(),
        domain: cfg.domain,
        module,
    })
}

fn child_command(exe: &Path, parallel: bool) -> Command {
    let mut c = Command::new(exe);
    c.env_clear().env(CHILD_MARKER, "1");
    #[cfg(debug_assertions)]
    if let Some(v) = std::env::var_os(crate::worker::TEST_PROBE_VAR) {
        c.env(crate::worker::TEST_PROBE_VAR, v);
    }
    if parallel {
        c.env("RAYON_NUM_THREADS", PARALLEL_THREADS);
    }
    c
}

/// A compile that did not produce a component.
#[derive(Debug, Clone)]
pub(crate) struct CompileFailure {
    pub class: Class,
    pub reason: Option<Refusal>,
    pub detail: String,
    /// How the child ended, for the log: `sig:N`, `exit:N`, or none when it was never reaped.
    pub status: Option<String>,
    /// The measured charge of a [`Refusal::Charge`], when the refusal text carried it.
    pub charge: Option<u64>,
    /// The compile limit that ended the child, when one did.
    pub limit: Option<CompileLimit>,
}

impl CompileFailure {
    pub(crate) fn in_process(e: &dyn std::fmt::Display) -> Self {
        CompileFailure {
            class: Class::Refused,
            reason: Some(Refusal::Engine),
            detail: format!("{e:#}"),
            status: None,
            charge: None,
            limit: None,
        }
    }
}

#[derive(Clone, Copy)]
enum Mode {
    Compile,
    ProbeLoose,
    ProbeTight,
}

struct Request<'a> {
    mode: Mode,
    mem_bytes: u64,
    cpu_seconds: u32,
    wall_ms: u32,
    count_limit: u32,
    parallel: bool,
    artifact_cap: u64,
    key: &'a [u8; 32],
    ppid: u32,
    domain: ChildDomain,
    module: &'a [u8],
}

fn encode_request(r: &Request<'_>) -> Zeroizing<Vec<u8>> {
    let mut v = Vec::with_capacity(96 + r.module.len());
    v.extend_from_slice(REQUEST_MAGIC);
    v.push(match r.mode {
        Mode::Compile => 0,
        Mode::ProbeLoose => 1,
        Mode::ProbeTight => 2,
    });
    v.extend_from_slice(&r.mem_bytes.to_le_bytes());
    v.extend_from_slice(&r.cpu_seconds.to_le_bytes());
    v.extend_from_slice(&r.wall_ms.to_le_bytes());
    v.extend_from_slice(&r.count_limit.to_le_bytes());
    v.push(u8::from(r.parallel));
    v.extend_from_slice(&r.artifact_cap.to_le_bytes());
    v.extend_from_slice(r.key);
    v.extend_from_slice(&r.ppid.to_le_bytes());
    v.push(r.domain.byte());
    if matches!(r.mode, Mode::Compile) {
        v.extend_from_slice(&(r.module.len() as u32).to_le_bytes());
        v.extend_from_slice(r.module);
    }
    Zeroizing::new(v)
}

/// A compile of `bytes` in a child: the child's verdict, or its sealed entry under `key`, for the
/// caller's hand-off. The sealed entry is the first component of the pair.
pub(crate) fn compile_in_child(
    cfg: &ChildConfig,
    key: &[u8; 32],
    bytes: &[u8],
    opts: DriveOptions,
    handoff: impl FnOnce(Result<Vec<u8>, CompileFailure>) -> Result<wasmtime::component::Component, CompileFailure>,
) -> Result<wasmtime::component::Component, CompileFailure> {
    let input = compile_request(cfg, key, bytes);
    let (mem_mb, cpu_s, cap) = cfg.limits();
    drive_then(cfg.command(), &input, opts, |d| {
        let class = d.class();
        let status = d.status.map(|s| match (s.signal(), s.code()) {
            (Some(n), _) => format!("sig:{n}"),
            (None, Some(c)) => format!("exit:{c}"),
            _ => "unknown".to_string(),
        });
        let limit = match (class, d.wall_stop) {
            (Class::Cpu, _) => Some(CompileLimit::Cpu { seconds: cpu_s }),
            (Class::Busy, Some(stop)) => Some(CompileLimit::WallClock { seconds: stop.as_secs() as u32 }),
            _ => None,
        };
        let outcome = match (class, d.frame) {
            (Class::Ok, FrameState::Ok(buf)) => Ok(buf),
            (Class::Ok, _) => Err(failure(Class::Crash, None, String::new(), mem_mb, cpu_s, cap, status)),
            (c, FrameState::Refused(reason, msg)) => Err(failure(c, Some(reason), msg, mem_mb, cpu_s, cap, status)),
            (c, _) => Err(failure(c, None, String::new(), mem_mb, cpu_s, cap, status)),
        };
        let outcome = outcome.map_err(|f| CompileFailure { limit, ..f });
        handoff(outcome)
    })
}

/// The caller-facing failure for `class`: the child's own message for a refusal, a fixed sentence that
/// names the limit for a breach.
pub(crate) fn failure(
    class: Class,
    reason: Option<Refusal>,
    msg: String,
    mem_mb: u64,
    cpu_s: u32,
    cap: u64,
    status: Option<String>,
) -> CompileFailure {
    let charge =
        (reason == Some(Refusal::Charge)).then(|| crate::wasm_exec::component_charge::charged_bytes(&msg)).flatten();
    let detail = match (class, reason) {
        (Class::Memory, _) => {
            format!("compiling the component needs more memory than this host allows (RESTACT_COMPILE_MAX_MEMORY_MB = {mem_mb})")
        }
        (Class::Cpu, _) => {
            format!("compiling the component needs more CPU time than this host allows (RESTACT_COMPILE_CPU_SECONDS = {cpu_s})")
        }
        (Class::Refused, Some(Refusal::Artifact)) => {
            format!("the compiled component is larger than this host allows ({cap} bytes)")
        }
        (Class::Refused, Some(Refusal::Charge)) => {
            crate::wasm_exec::component_charge::ceiling_detail(crate::wasm_exec::component_charge::CEILING)
        }
        (Class::Refused, _) => msg,
        (Class::Deadline | Class::Busy | Class::OomKilled, _) => "the host is busy compiling; retry later".to_string(),
        _ => "the host could not compile the component".to_string(),
    };
    CompileFailure { class, reason, detail, status, charge, limit: None }
}

// --------------------------------------------------------------------- probe

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeMode {
    Loose,
    Tight,
}

/// What a probe child reports (ADR-0164 D2).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ProbeReport {
    pub reserve_ok: bool,
    pub main_thread_ok: bool,
    pub second_thread_ok: bool,
    pub dumpable: u8,
    pub oom_score_adj: i32,
    pub rlimit_core: u64,
    pub baseline_kib: u64,
    pub fingerprint: Option<Fingerprint>,
    /// VmData growth in KiB measured while each allocation was held (the reserve before its drop, each thread's
    /// pieces before they drop): the proof that a success allocated.
    pub reserve_growth_kib: u64,
    pub main_thread_growth_kib: u64,
    pub second_thread_growth_kib: u64,
    /// The second thread never ran, so its `false` says nothing about the ceiling.
    pub second_thread_spawn_failed: bool,
    /// The errno of the refused spawn; 0 when there is none (a thread that panicked has no errno either).
    pub second_thread_spawn_errno: i32,
    /// The child could not read its own VmData, so no growth figure above was measured.
    pub measurement_unavailable: bool,
    /// The parent's wall time for the whole probe round trip, spawn included; not on the wire.
    pub round_trip_ms: u64,
}

impl ProbeReport {
    /// The figures the broken-probe refusal prints, so an operator's report carries them.
    pub(crate) fn growth_summary(&self) -> String {
        format!(
            "reserve ok={} grew {} KiB, main thread ok={} grew {} KiB, second thread ok={} grew {} KiB, spawn failed={}, VmData unreadable={}",
            self.reserve_ok,
            self.reserve_growth_kib,
            self.main_thread_ok,
            self.main_thread_growth_kib,
            self.second_thread_ok,
            self.second_thread_growth_kib,
            self.second_thread_spawn_failed,
            self.measurement_unavailable
        )
    }

    /// Why this report proves nothing about the ceiling, or `None` when every success grew VmData by at least
    /// `PROBE_PROVEN_KIB`: the probe's own allocation did not happen, a thread never started, or nothing could be
    /// measured. A platform fault is named as one so the operator is not sent after the build.
    pub(crate) fn unproven_cause(&self) -> Option<String> {
        if self.measurement_unavailable {
            return Some("the child could not read VmData from /proc/self/status, so it measured nothing".to_string());
        }
        if self.second_thread_spawn_failed {
            let why = match self.second_thread_spawn_errno {
                0 => "no OS error".to_string(),
                n => std::io::Error::from_raw_os_error(n).to_string(),
            };
            return Some(format!("the second thread never started ({why})"));
        }
        let short = (self.reserve_ok && self.reserve_growth_kib < PROBE_PROVEN_KIB)
            || (self.main_thread_ok && self.main_thread_growth_kib < PROBE_PROVEN_KIB)
            || (self.second_thread_ok && self.second_thread_growth_kib < PROBE_PROVEN_KIB);
        short.then(|| "a probe allocation did not grow the child's data segment".to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProbeError {
    /// No usable answer: the binary could not be spawned or re-executed as the child, or gave no frame.
    NoAnswer(String),
}

fn decode_probe(p: &[u8]) -> Option<ProbeReport> {
    if p.len() != PROBE_LEN {
        return None;
    }
    let fingerprint = (p[24] == 1).then(|| {
        let mut f = [0u8; 32];
        f.copy_from_slice(&p[25..57]);
        Fingerprint::from_bytes(f)
    });
    Some(ProbeReport {
        reserve_ok: p[0] == 1,
        main_thread_ok: p[1] == 1,
        second_thread_ok: p[2] == 1,
        dumpable: p[3],
        oom_score_adj: i32::from_le_bytes(p[4..8].try_into().ok()?),
        rlimit_core: u64::from_le_bytes(p[8..16].try_into().ok()?),
        baseline_kib: u64::from_le_bytes(p[16..24].try_into().ok()?),
        fingerprint,
        reserve_growth_kib: u64::from_le_bytes(p[57..65].try_into().ok()?),
        main_thread_growth_kib: u64::from_le_bytes(p[65..73].try_into().ok()?),
        second_thread_growth_kib: u64::from_le_bytes(p[73..81].try_into().ok()?),
        second_thread_spawn_failed: p[81] == 1,
        measurement_unavailable: p[82] == 1,
        second_thread_spawn_errno: i32::from_le_bytes(p[83..87].try_into().ok()?),
        round_trip_ms: 0,
    })
}

/// Run the exe as a probe child. A binary that cannot be re-executed as the child fails here.
pub(crate) fn probe(exe: &Path, mode: ProbeMode) -> Result<ProbeReport, ProbeError> {
    let key = [0u8; 32];
    let req = Request {
        mode: match mode {
            ProbeMode::Loose => Mode::ProbeLoose,
            ProbeMode::Tight => Mode::ProbeTight,
        },
        mem_bytes: match mode {
            ProbeMode::Loose => PROBE_LOOSE_MARGIN,
            ProbeMode::Tight => PROBE_TIGHT_MARGIN,
        },
        cpu_seconds: 30,
        wall_ms: 20_000,
        count_limit: 0,
        parallel: false,
        artifact_cap: 0,
        key: &key,
        ppid: std::process::id(),
        domain: ChildDomain::Off,
        module: &[],
    };
    let input = encode_request(&req);
    // `Duration` here is the answer deadline; the CPU limit only sets the backstop, which is later.
    let started = std::time::Instant::now();
    let d = drive(child_command(exe, false), &input, DriveOptions::new(PROBE_WALL, 30, 0));
    let round_trip_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match (&d.frame, d.class()) {
        (FrameState::Probe(p), Class::Ok) => decode_probe(p)
            .map(|r| ProbeReport { round_trip_ms, ..r })
            .ok_or_else(|| ProbeError::NoAnswer("malformed probe answer".to_string())),
        (_, c) => Err(ProbeError::NoAnswer(format!("no probe answer ({c:?}, status {:?})", d.status))),
    }
}

// -------------------------------------------------------------- child engine

/// The child's engine: the host's one `Config`, with OnDemand allocation (a pool would reserve its
/// address space in a process that never instantiates) and one compile thread unless `parallel`.
/// Neither setting is in the compatibility hash or the fingerprint.
pub(crate) fn child_engine(parallel: bool) -> anyhow::Result<Engine> {
    let mut config = crate::wasm_exec::engine_config();
    config.allocation_strategy(wasmtime::InstanceAllocationStrategy::OnDemand);
    config.parallel_compilation(parallel);
    Ok(Engine::new(&config)?)
}

/// A line of `/proc/self/maps` the memory ceiling does not count: a shared writable mapping, or any
/// memfd mapping. The child exits 7 on one rather than ship an artifact whose compile escaped the bound.
pub(crate) fn uncounted_mapping(maps: &str) -> Option<String> {
    maps.lines()
        .find(|l| {
            let mut f = l.split_whitespace();
            let perms = f.nth(1).unwrap_or("");
            (perms.len() == 4 && perms.as_bytes()[1] == b'w' && perms.as_bytes()[3] == b's') || l.contains("/memfd:")
        })
        .map(str::to_string)
}

// ------------------------------------------------------------- the child side

struct Header {
    mode: Mode,
    mem_bytes: u64,
    cpu_seconds: u32,
    wall_ms: u32,
    count_limit: u32,
    parallel: bool,
    artifact_cap: u64,
    key: Zeroizing<[u8; 32]>,
    ppid: u32,
    domain: ChildDomain,
}

fn read_header(stdin: &mut impl Read) -> Option<Header> {
    let mut b = [0u8; 6 + 1 + 8 + 4 + 4 + 4 + 1 + 8 + 32 + 4 + 1];
    stdin.read_exact(&mut b).ok()?;
    if &b[..6] != REQUEST_MAGIC {
        return None;
    }
    let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    let u64_at = |i: usize| {
        let mut x = [0u8; 8];
        x.copy_from_slice(&b[i..i + 8]);
        u64::from_le_bytes(x)
    };
    let mode = match b[6] {
        0 => Mode::Compile,
        1 => Mode::ProbeLoose,
        2 => Mode::ProbeTight,
        _ => return None,
    };
    let domain = ChildDomain::from_byte(b[72])?;
    let mut key = Zeroizing::new([0u8; 32]);
    key.copy_from_slice(&b[36..68]);
    Some(Header {
        mode,
        mem_bytes: u64_at(7),
        cpu_seconds: u32_at(15),
        wall_ms: u32_at(19),
        count_limit: u32_at(23),
        parallel: b[27] == 1,
        artifact_cap: u64_at(28),
        key,
        ppid: u32_at(68),
        domain,
    })
}

/// The panic text that marks an allocation failure; the wasm-runner's host looks for it too (`wasm-runner.json`).
pub(crate) const PANIC_OOM_MARKER: &str = "out of memory";

/// The compile child's entry. It never returns: it exits with the frame written, or with a code the
/// parent classifies (D1). stdout carries the frame and nothing else; every diagnostic is stderr.
pub(crate) fn child_main() -> ! {
    #[cfg(debug_assertions)]
    crate::worker::print_fds_probe("compile child");
    std::panic::set_hook(Box::new(|info| {
        eprintln!("compile child panicked: {info}");
        // Cranelift's allocation failures surface as panics; they are the memory ceiling, not a crash.
        if info.to_string().contains(PANIC_OOM_MARKER) {
            let mut out = std::io::stdout().lock();
            if write_refused(&mut out, Refusal::Memory, "").and_then(|()| out.flush()).is_ok() {
                std::process::exit(0)
            }
        }
        std::process::exit(EXIT_PANIC)
    }));
    let code = match run_child() {
        Ok(()) => 0,
        Err(code) => code,
    };
    std::process::exit(code)
}

/// The child's VmData in KiB, or `None` when it cannot be read. One read into a stack buffer: it allocates
/// nothing, so it works under a data limit that has just refused an allocation.
#[cfg(target_os = "linux")]
fn vm_data_kib() -> Option<u64> {
    let mut buf = [0u8; 8192];
    let n = std::fs::File::open("/proc/self/status").and_then(|mut f| f.read(&mut buf)).ok()?;
    parse_vm_data_kib(&buf[..n])
}

/// The `VmData` figure of a `/proc/self/status` read, in KiB. It works on bytes because the `Name:` line can hold
/// any byte, and it ignores an unterminated last line, which a short or full buffer may have cut mid-number.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_vm_data_kib(status: &[u8]) -> Option<u64> {
    let complete = &status[..status.iter().rposition(|&b| b == b'\n')?];
    complete.split(|&b| b == b'\n').find_map(|line| {
        let rest = line.strip_prefix(b"VmData:")?;
        let digits = rest.trim_ascii_start();
        let end = digits.iter().position(|b| !b.is_ascii_digit()).unwrap_or(digits.len());
        if end == 0 || digits.get(end).is_some_and(|b| !b.is_ascii_whitespace()) {
            return None;
        }
        digits[..end].iter().try_fold(0u64, |n, d| n.checked_mul(10)?.checked_add(u64::from(d - b'0')))
    })
}

#[cfg(not(target_os = "linux"))]
fn vm_data_kib() -> Option<u64> {
    None
}

/// The probe's VmData reading; the `probe-no-measure` seam makes it unreadable.
fn probe_vm_data_kib() -> Option<u64> {
    if seam("probe-no-measure") {
        return None;
    }
    vm_data_kib()
}

/// VmData growth between two readings; `None` when either was unreadable.
fn growth_kib(before: Option<u64>, after: Option<u64>) -> Option<u64> {
    Some(after?.saturating_sub(before?))
}

/// Set the limits the order in D1 requires and return the probe's baseline and `oom_score_adj` read-back.
/// `oom_score_adj` is written before dumpable drops to 0: after that the kernel makes the files under `/proc/self` (`environ` among them) root-owned.
#[allow(unused_assignments)] // the Linux-only reads below set the placeholders
#[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
fn set_limits(h: &Header) -> Result<(u64, i32), i32> {
    use rustix::process::{setrlimit, Resource, Rlimit};
    let probe = !matches!(h.mode, Mode::Compile);
    let mut oom = 0;
    let mut baseline = 0u64;
    #[cfg(target_os = "linux")]
    {
        use rustix::process::{getppid, set_parent_process_death_signal, Signal};
        let _ = set_parent_process_death_signal(Some(Signal::KILL));
        if getppid().map(|p| p.as_raw_nonzero().get() as u32) != Some(h.ppid) {
            return Err(EXIT_PARENT_GONE);
        }
        let _ = std::fs::write("/proc/self/oom_score_adj", b"1000");
        if probe {
            oom = std::fs::read_to_string("/proc/self/oom_score_adj")
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0);
        }
        baseline = vm_data_kib().unwrap_or(0);
    }
    let data = if probe { baseline.saturating_mul(1024).saturating_add(h.mem_bytes) } else { h.mem_bytes };
    let set = |res, soft: u64, hard: u64| setrlimit(res, Rlimit { current: Some(soft), maximum: Some(hard) });
    // 1 where it can be set; an inherited hard limit of 0 (docker --ulimit core=0) stays 0.
    let core = rustix::process::getrlimit(Resource::Core).maximum.map_or(1, |m| m.min(1));
    set(Resource::Core, core, core).map_err(|_| EXIT_LIMIT)?;
    let data_set = set(Resource::Data, data, data);
    if cfg!(target_os = "linux") {
        data_set.map_err(|_| EXIT_LIMIT)?;
    }
    let cpu = u64::from(h.cpu_seconds);
    set(Resource::Cpu, cpu, cpu + 5).map_err(|_| EXIT_LIMIT)?;
    // The main thread's stack is not counted by the data limit, so it gets its own backstop.
    let stack = rustix::process::getrlimit(Resource::Stack);
    if stack.current.is_none_or(|c| c > STACK_BYTES) {
        let hard = stack.maximum.map_or(STACK_BYTES, |m| m.max(STACK_BYTES));
        let _ = setrlimit(Resource::Stack, Rlimit { current: Some(STACK_BYTES), maximum: Some(hard) });
    }
    #[cfg(target_os = "linux")]
    rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable).map_err(|_| EXIT_LIMIT)?;
    Ok((baseline, oom))
}

/// The debug-only test seam `RESTACT_TEST_COMPILE_CHILD`. A release build is never steered by the environment.
#[cfg(debug_assertions)]
fn seam_value() -> Option<String> {
    std::env::var("RESTACT_TEST_COMPILE_CHILD").ok()
}

#[cfg(not(debug_assertions))]
fn seam_value() -> Option<String> {
    None
}

fn seam(value: &str) -> bool {
    seam_value().is_some_and(|v| v == value)
}

/// The child's own memory map, opened before the domain so the uncounted-mapping check can re-read it afterwards:
/// Landlock mediates an `open`, not a `read`, and a descriptor names `/proc/self` as it is now (no pid to get wrong
/// in a pid namespace, no inode to evict). A failure is kept and surfaces as a refusal when the check runs.
#[cfg(target_os = "linux")]
fn open_maps() -> std::io::Result<std::fs::File> {
    std::fs::File::open("/proc/self/maps")
}

#[cfg(not(target_os = "linux"))]
fn open_maps() -> std::io::Result<std::fs::File> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Restrict this process to the descriptors it already holds (ADR-0177): after the request is read the compile
/// needs no path. stdio and the maps descriptor are open, `vm_data_kib` ran in `set_limits`, and threads, memory
/// and `getrandom` need no file. Whatever else the compile probes for (`available_parallelism`'s cgroup files)
/// degrades to a default. `Required` makes a failure fatal; `BestEffort` compiles unconfined, as a kernel without
/// Landlock must still serve a development host.
fn apply_domain(h: &Header) -> Result<(), i32> {
    if h.domain == ChildDomain::Off {
        return Ok(());
    }
    let applied = if seam("apply-fail") {
        Err("compile child confinement: forced to fail by the test seam".to_string())
    } else {
        crate::confine::restrict_to_open_files()
    };
    match applied {
        Err(e) if h.domain == ChildDomain::Required => {
            eprintln!("{e}");
            Err(EXIT_CONFINEMENT)
        }
        _ => Ok(()),
    }
}

fn run_child() -> Result<(), i32> {
    let mut stdin = std::io::stdin().lock();
    let h = read_header(&mut stdin).ok_or(EXIT_BAD_REQUEST)?;
    let (baseline, oom) = set_limits(&h)?;
    // The map is opened first: once the domain is on, no path opens, and the maps check re-reads this descriptor.
    let maps = open_maps();
    // Still single-threaded: a domain covers only the calling thread and the threads it creates afterwards.
    apply_domain(&h)?;
    let wall = u64::from(h.wall_ms);
    std::thread::Builder::new()
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(wall));
            std::process::exit(EXIT_WATCHDOG)
        })
        .map_err(|_| EXIT_BAD_REQUEST)?;
    if !matches!(h.mode, Mode::Compile) {
        return run_probe(&h, baseline, oom);
    }
    let mut len = [0u8; 4];
    stdin.read_exact(&mut len).map_err(|_| EXIT_BAD_REQUEST)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > crate::MAX_MODULE_BYTES {
        return Err(EXIT_BAD_REQUEST);
    }
    let mut bytes: Vec<u8> = Vec::new();
    bytes.try_reserve_exact(len).map_err(|_| EXIT_BAD_REQUEST)?;
    bytes.resize(len, 0);
    stdin.read_exact(&mut bytes).map_err(|_| EXIT_BAD_REQUEST)?;
    drop(stdin);
    // A spawned thread with an explicit stack: its stack is counted, the main thread's is not.
    let worker = std::thread::Builder::new()
        .stack_size(STACK_BYTES as usize)
        .spawn(move || compile_and_reply(&h, &bytes, maps))
        .map_err(|_| EXIT_BAD_REQUEST)?;
    worker.join().unwrap_or(Err(EXIT_PANIC))
}

fn compile_and_reply(h: &Header, bytes: &[u8], maps: std::io::Result<std::fs::File>) -> Result<(), i32> {
    // Not locked across the compile: the panic hook writes to stdout from whichever thread panics.
    let mut out = std::io::stdout();
    let io = |_: std::io::Error| EXIT_BAD_REQUEST;
    // `report-proc` or `report-proc:<port>` (which also tries a loopback TCP connect to that port).
    if let Some(rest) = seam_value().as_deref().and_then(|v| v.strip_prefix("report-proc")) {
        let port = rest.strip_prefix(':').and_then(|p| p.parse::<u16>().ok());
        write_refused(&mut out, Refusal::Engine, &proc_report(h.ppid, port, maps)).map_err(io)?;
        return out.flush().map_err(io);
    }
    if h.count_limit != 0 {
        if let Err((construct, msg)) = crate::wasm_exec::check_component_count(bytes, h.count_limit as usize) {
            let reason = if construct { Refusal::Construct } else { Refusal::Count };
            write_refused(&mut out, reason, &msg).map_err(io)?;
            return out.flush().map_err(io);
        }
    }
    let engine = child_engine(h.parallel).map_err(|_| EXIT_BAD_REQUEST)?;
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    let component = match crate::compile_cache::compile(&engine, bytes) {
        Ok(c) => c,
        Err(e) => {
            let (reason, msg) = if e.downcast_ref::<wasmtime::OutOfMemory>().is_some() {
                (Refusal::Memory, String::new())
            } else {
                (Refusal::Engine, format!("{e:#}"))
            };
            write_refused(&mut out, reason, &msg).map_err(io)?;
            return out.flush().map_err(io);
        }
    };
    let image = component.image_range();
    let image_len = (image.end as usize).saturating_sub(image.start as usize) as u64;
    if image_len > h.artifact_cap {
        write_refused(&mut out, Refusal::Artifact, "").map_err(io)?;
        return out.flush().map_err(io);
    }
    let key = CacheKey::from_bytes(&h.key[..]).map_err(|_| EXIT_BAD_REQUEST)?;
    // The same census-and-charge function the in-process compile runs.
    let policy = crate::wasm_exec::component_charge::CensusPolicy::default();
    let sealed = match restact_cwasm::seal(&key, &Fingerprint::of(&engine), &digest, &component, |artifact| {
        policy.check_artifact(artifact).map(|c| c.encode())
    }) {
        Ok(s) => s,
        Err(restact_cwasm::Error::Refused(msg)) => {
            write_refused(&mut out, Refusal::Charge, &msg).map_err(io)?;
            return out.flush().map_err(io);
        }
        Err(_) => return Err(EXIT_BAD_REQUEST),
    };
    if sealed.len() as u64 > h.artifact_cap.saturating_add(ENTRY_OVERHEAD) {
        write_refused(&mut out, Refusal::Artifact, "").map_err(io)?;
        return out.flush().map_err(io);
    }
    // A map the child cannot read is a refusal, never a pass: an artifact whose memory could not be checked must not
    // ship, and a confined child that lost the file would otherwise skip the check silently.
    #[cfg(target_os = "linux")]
    {
        let read =
            if seam("maps-unreadable") { Err(std::io::ErrorKind::PermissionDenied.into()) } else { read_maps(maps) };
        let mut text = match read {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(e) => {
                eprintln!("compile child could not read its memory map: {e}");
                return Err(EXIT_MAPS_UNREADABLE);
            }
        };
        if seam("maps-uncounted") {
            text.push_str("\n7f0000000000-7f0000001000 rw-s 00000000 00:00 0\n");
        }
        if let Some(line) = uncounted_mapping(&text) {
            eprintln!("compile used an uncounted mapping: {line}");
            return Err(EXIT_MAPPING);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = maps;
    write_ok_header(&mut out, sealed.len() as u64).map_err(io)?;
    out.write_all(&sealed).map_err(io)?;
    out.flush().map_err(io)
}

/// The map's bytes, re-read from the start of the held descriptor. The kernel prints file paths raw, so the text is
/// not necessarily UTF-8; the caller decodes lossily.
fn read_maps(maps: std::io::Result<std::fs::File>) -> std::io::Result<Vec<u8>> {
    use std::io::{Seek, SeekFrom};
    let mut f = maps?;
    f.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// What the child can still read and reach, for the debug-only `report-proc` seam. The map is read through the held
/// descriptor, as the check does; the other two are path reads, which the domain closes.
fn proc_report(ppid: u32, tcp_port: Option<u16>, maps: std::io::Result<std::fs::File>) -> String {
    if !cfg!(debug_assertions) {
        return String::new();
    }
    let state = |ok: bool| if ok { "allowed" } else { "denied" };
    // `tcp=denied` only when the kernel refused with EACCES; a closed port is ECONNREFUSED, which still means the
    // domain let the attempt through.
    let tcp = tcp_port
        .map(|port| match std::net::TcpStream::connect(("127.0.0.1", port)) {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => " tcp=denied",
            _ => " tcp=allowed",
        })
        .unwrap_or("");
    format!(
        "environ={} maps={} status={}{tcp}",
        state(std::fs::read(format!("/proc/{ppid}/environ")).is_ok()),
        state(read_maps(maps).is_ok_and(|b| !b.is_empty())),
        state(std::fs::read("/proc/self/status").is_ok()),
    )
}

/// Try `PROBE_ALLOC` bytes in 64 KiB pieces, kept until the total is reached: brk on the main thread,
/// a thread arena grown by `mprotect` on another. Returns whether they fit and the VmData growth while they
/// are held (`None`: unreadable); `black_box` keeps the optimizer from deleting an allocation nothing reads.
fn chunks_fit() -> (bool, Option<u64>) {
    let before = probe_vm_data_kib();
    let mut held: Vec<Vec<u8>> = Vec::new();
    for _ in 0..PROBE_ALLOC / PROBE_CHUNK {
        let mut v: Vec<u8> = Vec::new();
        if v.try_reserve(PROBE_CHUNK).is_err() {
            return (false, growth_kib(before, probe_vm_data_kib()));
        }
        held.push(std::hint::black_box(v));
    }
    let grew = growth_kib(before, probe_vm_data_kib());
    std::hint::black_box(&held);
    (true, grew)
}

fn run_probe(h: &Header, baseline: u64, oom: i32) -> Result<(), i32> {
    // The second thread goes first: the other two probes leave a tight child no room for its stack, and a spawn
    // refused for that reason would read as a broken probe.
    let spawned = if seam("probe-spawn-fail") {
        Err(std::io::Error::from_raw_os_error(11))
    } else {
        std::thread::Builder::new().spawn(chunks_fit)
    };
    let (second, second_thread_spawn_errno) = match spawned {
        Ok(t) => (t.join().ok(), 0),
        Err(e) => (None, e.raw_os_error().unwrap_or(0)),
    };
    let second_thread_spawn_failed = second.is_none();
    let (second_thread_ok, second_growth) = second.unwrap_or((false, Some(0)));
    // Measured before the drop: glibc unmaps a block this size on free.
    let before = probe_vm_data_kib();
    let mut big: Vec<u8> = Vec::new();
    let reserve_ok = big.try_reserve_exact(PROBE_ALLOC).is_ok();
    std::hint::black_box(&mut big);
    let reserve_growth = growth_kib(before, probe_vm_data_kib());
    drop(big);
    let (main_thread_ok, main_growth) = chunks_fit();
    let measurement_unavailable = [reserve_growth, main_growth, second_growth].iter().any(Option::is_none);
    let [reserve_growth, main_growth, second_growth] =
        [reserve_growth, main_growth, second_growth].map(|g| g.unwrap_or(0));
    let fingerprint =
        matches!(h.mode, Mode::ProbeLoose).then(|| child_engine(false).ok().map(|e| Fingerprint::of(&e))).flatten();
    // 9 = unknown: the dumpable flag is Linux-only (#1463).
    #[cfg(target_os = "linux")]
    let dumpable = rustix::process::dumpable_behavior().map_or(9, |d| d as u8);
    #[cfg(not(target_os = "linux"))]
    let dumpable = 9u8;
    let core = rustix::process::getrlimit(rustix::process::Resource::Core).current.unwrap_or(u64::MAX);
    let mut p = Vec::with_capacity(PROBE_LEN);
    p.extend_from_slice(&[u8::from(reserve_ok), u8::from(main_thread_ok), u8::from(second_thread_ok), dumpable]);
    p.extend_from_slice(&oom.to_le_bytes());
    p.extend_from_slice(&core.to_le_bytes());
    p.extend_from_slice(&baseline.to_le_bytes());
    p.push(u8::from(fingerprint.is_some()));
    p.extend_from_slice(fingerprint.as_ref().map_or(&[0u8; 32], |f| f.as_bytes()));
    for g in [reserve_growth, main_growth, second_growth] {
        p.extend_from_slice(&g.to_le_bytes());
    }
    p.push(u8::from(second_thread_spawn_failed));
    p.push(u8::from(measurement_unavailable));
    p.extend_from_slice(&second_thread_spawn_errno.to_le_bytes());
    let io = |_: std::io::Error| EXIT_BAD_REQUEST;
    let mut reply = std::io::stdout().lock();
    reply.write_all(RESPONSE_MAGIC).map_err(io)?;
    reply.write_all(&[KIND_PROBE]).map_err(io)?;
    reply.write_all(&p).map_err(io)?;
    reply.flush().map_err(io)
}
