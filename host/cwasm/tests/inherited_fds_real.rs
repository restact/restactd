//! restactd#1638: the production entry point on the running kernel (its own test binary, because it marks every
//! descriptor from 3 up in the process). See `inherited_fds.rs` for the API.
//! Run with `cargo test -p restact-cwasm --test inherited_fds_real`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact_cwasm::inherited_fds::mark_inherited_fds_cloexec;
use rustix::fs::{open, Mode, OFlags};
use rustix::io::{fcntl_getfd, FdFlags};
use rustix::stdio::{stderr, stdin, stdout};

#[test]
fn every_inherited_descriptor_from_three_up_becomes_close_on_exec_and_stays_open() {
    let a = open("/dev/null", OFlags::RDONLY, Mode::empty()).unwrap();
    let b = open("/dev/null", OFlags::WRONLY, Mode::empty()).unwrap();
    for fd in [&a, &b] {
        assert!(!fcntl_getfd(fd).unwrap().contains(FdFlags::CLOEXEC), "the fixture must start inheritable");
    }
    let std_before = [fcntl_getfd(stdin()).unwrap(), fcntl_getfd(stdout()).unwrap(), fcntl_getfd(stderr()).unwrap()];
    mark_inherited_fds_cloexec().unwrap();
    for fd in [&a, &b] {
        assert!(fcntl_getfd(fd).unwrap().contains(FdFlags::CLOEXEC), "an inherited descriptor stayed inheritable");
    }
    assert_eq!(std_before, [fcntl_getfd(stdin()).unwrap(), fcntl_getfd(stdout()).unwrap(), fcntl_getfd(stderr()).unwrap()]);
    mark_inherited_fds_cloexec().expect("idempotent: a second call (the embedder's run) succeeds");
}
