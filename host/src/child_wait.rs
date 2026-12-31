//! Waits for a child process to exit, up to a deadline the caller holds.
//!
//! On Linux the kernel says when the child is gone (`pidfd_open` and `poll`), so the wait ends as the child does. Where
//! that is missing (another system, a kernel before 5.3, a seccomp filter that refuses the call, no free descriptor),
//! the child is asked again after a pause that starts at [`FIRST_PAUSE`] and doubles up to [`LONGEST_PAUSE`].

use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

const FIRST_PAUSE: Duration = Duration::from_micros(100);
/// What a wait that outlasts the first pauses costs: one wake-up in this long.
const LONGEST_PAUSE: Duration = Duration::from_millis(5);

/// The child's status once it has exited, and reaped with it; `None` when it still runs at the deadline, which is read
/// again after every wake-up. A child that has already exited is reported whatever the deadline. Never kills.
pub(crate) fn wait_until(child: &mut Child, deadline: impl Fn() -> Instant) -> std::io::Result<Option<ExitStatus>> {
    wait_with(child, deadline, Watch::open, std::thread::sleep)
}

/// [`wait_until`], with what opens the kernel's notice and what pauses given, so a test can take the notice away and
/// count the pauses.
fn wait_with(
    child: &mut Child,
    deadline: impl Fn() -> Instant,
    open: impl FnOnce(&Child) -> std::io::Result<Watch>,
    mut pause: impl FnMut(Duration),
) -> std::io::Result<Option<ExitStatus>> {
    let mut open = Some(open);
    let mut watch = None;
    let mut next = FIRST_PAUSE;
    // Read before every step that can block, since the one before it may have used up the time.
    let left = || deadline().saturating_duration_since(Instant::now());
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if left().is_zero() {
            return Ok(None);
        }
        // Opened while the child is not reaped, so its pid cannot name another process.
        if let Some(open) = open.take() {
            watch = open(child).ok();
        }
        match watch.as_ref().map(|w| w.ended_within(left())) {
            Some(Ok(false)) => continue,
            Some(Ok(true)) => {
                if let Some(status) = child.try_wait()? {
                    return Ok(Some(status));
                }
            }
            Some(Err(_)) | None => {}
        }
        // A notice that failed, or that came for a child with no status yet, would answer at once each time.
        watch = None;
        pause(next.min(left()));
        next = (next * 2).min(LONGEST_PAUSE);
    }
}

/// The kernel's notice that one child has exited.
#[cfg(target_os = "linux")]
struct Watch(std::os::fd::OwnedFd);

#[cfg(target_os = "linux")]
impl Watch {
    fn open(child: &Child) -> std::io::Result<Self> {
        use rustix::process::{pidfd_open, Pid, PidfdFlags};
        Ok(Self(pidfd_open(Pid::from_child(child), PidfdFlags::empty())?))
    }

    /// Whether the child ended within `wait`. A signal that cuts the wait short is a "no".
    fn ended_within(&self, wait: Duration) -> std::io::Result<bool> {
        use rustix::event::{poll, PollFd, PollFlags, Timespec};
        let limit = Timespec { tv_sec: wait.as_secs() as _, tv_nsec: wait.subsec_nanos() as _ };
        match poll(&mut [PollFd::new(&self.0, PollFlags::IN)], Some(&limit)) {
            Ok(n) => Ok(n > 0),
            Err(rustix::io::Errno::INTR) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

/// No such notice on this system.
#[cfg(not(target_os = "linux"))]
enum Watch {}

#[cfg(not(target_os = "linux"))]
impl Watch {
    fn open(_: &Child) -> std::io::Result<Self> {
        Err(std::io::ErrorKind::Unsupported.into())
    }

    fn ended_within(&self, _: Duration) -> std::io::Result<bool> {
        match *self {}
    }
}

#[cfg(test)]
#[cfg(unix)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::tests::kill_on_drop::{KillOnDrop, SpawnOwned as _};
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::{Command, Stdio};

    /// A shell that runs `script`, with a pipe on stdin so `read` holds it until the test lets go.
    fn sh(script: &str) -> KillOnDrop {
        Command::new("/bin/sh").args(["-c", script]).stdin(Stdio::piped()).spawn_owned().unwrap()
    }

    fn far() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    fn refused(_: &Child) -> std::io::Result<Watch> {
        Err(std::io::ErrorKind::PermissionDenied.into())
    }

    /// Lets the child's `read` return shortly after the wait began.
    fn release_soon(child: &mut Child) -> std::thread::JoinHandle<()> {
        let stdin = child.stdin.take();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(stdin);
        })
    }

    /// How the child ended is reported as it was, with the kernel's notice and without it.
    #[test]
    fn a_child_that_ends_during_the_wait_is_reported_with_its_own_status() {
        for (script, code, signal) in [
            ("read x; exit 0", Some(0), None),
            ("read x; exit 3", Some(3), None),
            ("read x; kill -9 $$", None, Some(9)),
        ] {
            for notice in [true, false] {
                let mut child = sh(script);
                let go = release_soon(&mut child);
                let open = if notice { Watch::open } else { refused };
                let got = wait_with(&mut child, far, open, std::thread::sleep).unwrap().expect(script);
                go.join().unwrap();
                assert_eq!((got.code(), got.signal()), (code, signal), "{script}, notice: {notice}");
                assert_eq!(got.success(), code == Some(0), "{script}");
            }
        }
    }

    /// Whether this system gives the notice; a kernel or a sandbox may refuse it, which the other tests cover.
    #[cfg(target_os = "linux")]
    fn no_notice(child: &Child) -> bool {
        let refused = Watch::open(child).and_then(|w| w.ended_within(Duration::ZERO)).err();
        if let Some(e) = &refused {
            eprintln!("  (skip) pidfd_open or poll: {e}");
        }
        refused.is_some()
    }

    /// The point of the notice: the wait ends with the child, not at the next look.
    #[cfg(target_os = "linux")]
    #[test]
    fn with_the_kernels_notice_the_wait_never_pauses() {
        let mut child = sh("read x; exit 0");
        if no_notice(&child) {
            return;
        }
        let go = release_soon(&mut child);
        let mut pauses = 0;
        let got = wait_with(&mut child, far, Watch::open, |_| pauses += 1).unwrap();
        go.join().unwrap();
        assert!(got.is_some_and(|s| s.success()));
        assert_eq!(pauses, 0);
    }

    #[test]
    fn without_the_notice_the_pauses_start_short_and_stop_growing() {
        let mut child = sh("read x; exit 0");
        let mut pauses = Vec::new();
        let stdin = std::cell::RefCell::new(child.stdin.take());
        let got = wait_with(&mut child, far, refused, |p| {
            pauses.push(p);
            if pauses.len() == 9 {
                stdin.borrow_mut().take();
            }
            std::thread::sleep(p);
        })
        .unwrap();
        assert!(got.is_some_and(|s| s.success()));
        let us: Vec<u128> = pauses.iter().take(9).map(Duration::as_micros).collect();
        assert_eq!(us, [100, 200, 400, 800, 1600, 3200, 5000, 5000, 5000]);
    }

    /// A notice that comes for a child that still has no status must not turn the wait into a busy loop.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_notice_that_is_wrong_is_used_once() {
        let mut child = sh("read x");
        let other = sh("exit 0");
        if no_notice(&other) {
            return;
        }
        // The other child is left unreaped, so its notice stays ready.
        let wrong = |_: &Child| Watch::open(&other);
        let mut pauses = 0;
        let end = Instant::now() + Duration::from_millis(500);
        let got = wait_with(
            &mut child,
            || end,
            wrong,
            |p| {
                pauses += 1;
                std::thread::sleep(p);
            },
        );
        assert!(got.unwrap().is_none());
        assert!(pauses > 0, "it went on with pauses");
    }

    /// The deadline ends the wait, and the child is left for the caller to kill.
    #[test]
    fn a_child_still_running_at_the_deadline_is_left_running() {
        for open in [Watch::open, refused] {
            let mut child = sh("read x");
            let start = Instant::now();
            let end = start + Duration::from_millis(100);
            assert!(wait_with(&mut child, || end, open, std::thread::sleep).unwrap().is_none());
            assert!(start.elapsed() >= Duration::from_millis(100), "it gave up early");
            assert!(child.try_wait().unwrap().is_none(), "it is still running");
            child.kill().unwrap();
            assert_eq!(child.wait().unwrap().signal(), Some(9));
        }
    }

    /// A deadline that moves later while the wait is on holds, as a commit grant moves it.
    #[test]
    fn a_deadline_that_moves_is_read_again() {
        let mut child = sh("read x");
        let go = release_soon(&mut child);
        let first = std::cell::Cell::new(true);
        let deadline = || if first.replace(false) { Instant::now() + Duration::from_millis(1) } else { far() };
        assert!(wait_until(&mut child, deadline).unwrap().is_some());
        go.join().unwrap();
    }

    /// Time that runs out while the notice is opened is not waited for again.
    #[test]
    fn a_deadline_that_passes_during_the_open_ends_the_wait() {
        for open in [Watch::open, refused] {
            let mut child = sh("read x");
            let opened = std::cell::Cell::new(false);
            let deadline = || if opened.get() { Instant::now() } else { far() };
            let slow = |c: &Child| {
                opened.set(true);
                open(c)
            };
            let start = Instant::now();
            assert!(wait_with(&mut child, deadline, slow, std::thread::sleep).unwrap().is_none());
            assert!(start.elapsed() < Duration::from_secs(30), "it waited the time read before the open");
        }
    }

    // rustix has no `waitid` on some other unix systems.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_child_that_already_ended_is_reported_past_the_deadline() {
        let mut child = sh("exit 3");
        // Seen as a zombie without reaping it: the wait below must be what collects the status.
        let ended = || {
            rustix::process::waitid(
                rustix::process::WaitId::Pid(rustix::process::Pid::from_child(&child)),
                rustix::process::WaitIdOptions::EXITED | rustix::process::WaitIdOptions::NOWAIT,
            )
        };
        assert!(ended().unwrap().is_some());
        let past = Instant::now();
        assert_eq!(wait_until(&mut child, || past).unwrap().and_then(|s| s.code()), Some(3));
    }
}
