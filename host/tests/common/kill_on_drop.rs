//! The one owner of a spawned test process: dropping it kills and reaps the process, so a test that panics
//! before its own teardown leaves no process running. The host's unit tests and `cli/tests` include this file by
//! path. `static_guards` refuses a bare `.spawn()` in `host/tests`, `host/src`, `cli/tests` and `cli/src`, outside
//! its short allowlist.

#![allow(dead_code)]

use std::io;
use std::ops::{Deref, DerefMut};
use std::process::{Child, Command, Output};

/// A [`Child`] that is killed and reaped on drop; it derefs to the child.
#[derive(Debug)]
pub struct KillOnDrop(Option<Child>);

/// `cmd.spawn_owned()`: `spawn()`, owned from the moment the process exists.
pub trait SpawnOwned {
    fn spawn_owned(&mut self) -> io::Result<KillOnDrop>;
}

impl SpawnOwned for Command {
    fn spawn_owned(&mut self) -> io::Result<KillOnDrop> {
        self.spawn().map(|child| KillOnDrop(Some(child)))
    }
}

impl KillOnDrop {
    /// [`Child::wait_with_output`], which takes the child by value.
    pub fn wait_with_output(mut self) -> io::Result<Output> {
        self.0.take().expect("the child is present until consumed").wait_with_output()
    }
}

impl Deref for KillOnDrop {
    type Target = Child;

    fn deref(&self) -> &Child {
        self.0.as_ref().expect("the child is present until consumed")
    }
}

impl DerefMut for KillOnDrop {
    fn deref_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("the child is present until consumed")
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        // Both are no-ops on a child the test already reaped: std never signals a reaped pid.
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
