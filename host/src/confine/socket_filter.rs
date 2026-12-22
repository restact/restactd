//! The worker's `socket()` filter (ADR-0177): the part of the network Landlock's TCP rules do not reach.
//!
//! Landlock handles TCP `connect` only, so a confined worker could still open UDP, MPTCP, SCTP, raw and packet
//! sockets. This seccomp filter refuses those at creation, and refuses `socketpair` for every family but
//! `AF_UNIX`. It is built as data (a rule table), compiled by `seccompiler` to a classic BPF program and installed
//! after the Landlock domain, in the same single-threaded window. A refusal returns `EACCES`; nothing is killed.
//! Every syscall the table does not name is allowed.
//!
//! `io_uring` is refused outright: `IORING_OP_SOCKET` creates a socket without a `socket()` call, so leaving it
//! open would bypass the rules below.

use super::SocketFilter;
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter, SeccompRule, TargetArch,
};
use std::collections::BTreeMap;

const ERRNO: u32 = libc::EACCES as u32;
/// The kernel keeps the socket type in the low four bits of `type`; `SOCK_NONBLOCK` and `SOCK_CLOEXEC` sit above them.
const TYPE_BITS: u64 = 0xf;
/// On x86_64 the x32 ABI reports the same architecture with this bit set on every syscall number, so a filter that
/// names only the plain numbers would let an x32 `socket` through on a kernel that has the ABI.
#[cfg(target_arch = "x86_64")]
const X32_BIT: i64 = 0x4000_0000;

type Rules = BTreeMap<i64, Vec<SeccompRule>>;

fn cond(arg: u8, op: SeccompCmpOp, value: u64) -> Result<SeccompCondition, String> {
    SeccompCondition::new(arg, SeccompCmpArgLen::Dword, op, value)
        .map_err(|e| format!("building a socket filter condition: {e}"))
}

fn rule(conds: Vec<SeccompCondition>) -> Result<SeccompRule, String> {
    SeccompRule::new(conds).map_err(|e| format!("building a socket filter rule: {e}"))
}

/// The `socket(domain, type, protocol)` calls a database worker may NOT make, as an OR of ANDed conditions. The
/// permitted set is: any `AF_UNIX`; `AF_INET`/`AF_INET6` stream sockets with protocol 0 or TCP; and datagram sockets
/// with protocol 0 or UDP.
fn database_socket_denials() -> Result<Vec<SeccompRule>, String> {
    let (unix, inet, inet6) = (libc::AF_UNIX as u64, libc::AF_INET as u64, libc::AF_INET6 as u64);
    let (stream, dgram) = (libc::SOCK_STREAM as u64, libc::SOCK_DGRAM as u64);
    let mut out = vec![rule(vec![
        cond(0, SeccompCmpOp::Ne, unix)?,
        cond(0, SeccompCmpOp::Ne, inet)?,
        cond(0, SeccompCmpOp::Ne, inet6)?,
    ])?];
    for family in [inet, inet6] {
        // Types other than stream (1) and datagram (2): 0, 3, 4..=7 and 8..=15, by the bits that tell them apart.
        for (mask, value) in [(TYPE_BITS, 0), (TYPE_BITS, 3), (0xc, 4), (0x8, 8)] {
            out.push(rule(vec![cond(0, SeccompCmpOp::Eq, family)?, cond(1, SeccompCmpOp::MaskedEq(mask), value)?])?);
        }
        for (kind, proto) in [(stream, libc::IPPROTO_TCP as u64), (dgram, libc::IPPROTO_UDP as u64)] {
            out.push(rule(vec![
                cond(0, SeccompCmpOp::Eq, family)?,
                cond(1, SeccompCmpOp::MaskedEq(TYPE_BITS), kind)?,
                cond(2, SeccompCmpOp::Ne, 0)?,
                cond(2, SeccompCmpOp::Ne, proto)?,
            ])?);
        }
    }
    Ok(out)
}

/// The rule table: syscall number to the rules that refuse it (an empty list refuses every call).
pub(super) fn rule_table(kind: SocketFilter) -> Result<Rules, String> {
    let mut table = Rules::new();
    let denials = match kind {
        SocketFilter::NoSockets => Vec::new(),
        SocketFilter::Database => database_socket_denials()?,
    };
    table.insert(libc::SYS_socket, denials);
    // `socketpair` reaches the same family `create()` paths (and module autoload) as `socket`; std, tokio and mio only
    // ever pair `AF_UNIX`, so any other family is refused for both kinds.
    table.insert(libc::SYS_socketpair, vec![rule(vec![cond(0, SeccompCmpOp::Ne, libc::AF_UNIX as u64)?])?]);
    for nr in [libc::SYS_io_uring_setup, libc::SYS_io_uring_enter, libc::SYS_io_uring_register] {
        table.insert(nr, Vec::new());
    }
    #[cfg(target_arch = "x86_64")]
    {
        let plain = table.clone();
        table.extend(plain.into_iter().map(|(nr, rules)| (nr | X32_BIT, rules)));
    }
    Ok(table)
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn target_arch() -> Result<TargetArch, String> {
    if cfg!(target_arch = "x86_64") {
        Ok(TargetArch::x86_64)
    } else {
        Ok(TargetArch::aarch64)
    }
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn target_arch() -> Result<TargetArch, String> {
    Err(format!("there is no socket filter for the {} architecture", std::env::consts::ARCH))
}

/// The compiled program for `kind`: allow everything except what the table names, which fails with `EACCES`.
pub(super) fn program(kind: SocketFilter) -> Result<BpfProgram, String> {
    let filter =
        SeccompFilter::new(rule_table(kind)?, SeccompAction::Allow, SeccompAction::Errno(ERRNO), target_arch()?)
            .map_err(|e| format!("building the socket filter: {e}"))?;
    BpfProgram::try_from(filter).map_err(|e| format!("compiling the socket filter: {e}"))
}

/// Install the filter on every thread of the process and on every child it creates (TSYNC, so a sibling thread
/// cannot keep its own socket rights), setting `no_new_privs` as the kernel requires of an unprivileged filter.
pub(super) fn install(kind: SocketFilter) -> Result<(), String> {
    if super::test_seam() == Some(super::TestSeam::Seccomp) {
        return Err("the seccomp socket filter was made unavailable (test seam)".to_string());
    }
    seccompiler::apply_filter_all_threads(&program(kind)?)
        .map_err(|e| format!("installing the seccomp socket filter: {e}"))
}

/// The filter is evaluated here by a small classic-BPF interpreter, so the rule table is pinned on any host and
/// without a kernel that enforces it; the `socket_filter` cells in `tests/confine_tests.rs` pin the real syscalls.
#[cfg(test)]
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod tests {
    use super::*;
    use seccompiler::sock_filter;

    #[cfg(target_arch = "x86_64")]
    const ARCH: u32 = 62 | 0x8000_0000 | 0x4000_0000;
    #[cfg(target_arch = "aarch64")]
    const ARCH: u32 = 183 | 0x8000_0000 | 0x4000_0000;

    const ALLOW: u32 = libc::SECCOMP_RET_ALLOW;
    const REFUSED: u32 = libc::SECCOMP_RET_ERRNO | libc::EACCES as u32;
    const NONBLOCK: u64 = 0o4000;
    const CLOEXEC: u64 = 0o2000000;

    /// Run the program over a `seccomp_data` made of `arch`, `nr` and `args`, and return its verdict.
    fn eval(prog: &[sock_filter], arch: u32, nr: i64, args: [u64; 3]) -> u32 {
        let load = |off: u32| -> u32 {
            match off {
                0 => nr as u32,
                4 => arch,
                16..=39 => {
                    let word = args[((off - 16) / 8) as usize];
                    if off.is_multiple_of(8) {
                        word as u32
                    } else {
                        (word >> 32) as u32
                    }
                }
                _ => 0,
            }
        };
        let (mut acc, mut pc) = (0u32, 0usize);
        loop {
            let i = &prog[pc];
            pc += 1;
            match i.code {
                0x20 => acc = load(i.k),
                0x54 => acc &= i.k,
                0x05 => pc += i.k as usize,
                0x15 => pc += usize::from(if acc == i.k { i.jt } else { i.jf }),
                0x25 => pc += usize::from(if acc > i.k { i.jt } else { i.jf }),
                0x35 => pc += usize::from(if acc >= i.k { i.jt } else { i.jf }),
                0x06 => return i.k,
                other => panic!("the interpreter does not know BPF code {other:#x}"),
            }
        }
    }

    fn socket(kind: SocketFilter, domain: i32, ty: u64, proto: i32) -> u32 {
        // The kernel reads each as an `int`; a negative one arrives sign-extended in the 64-bit register.
        eval(&program(kind).unwrap(), ARCH, libc::SYS_socket, [domain as i64 as u64, ty, proto as i64 as u64])
    }

    #[test]
    fn io_uring_is_refused_for_both_kinds_and_in_the_x32_numbering() {
        for kind in [SocketFilter::NoSockets, SocketFilter::Database] {
            let table = rule_table(kind).unwrap();
            let prog = program(kind).unwrap();
            let mut numbers = vec![libc::SYS_io_uring_setup, libc::SYS_io_uring_enter, libc::SYS_io_uring_register];
            #[cfg(target_arch = "x86_64")]
            numbers.extend(numbers.clone().into_iter().map(|n| n | X32_BIT));
            for nr in numbers {
                assert!(
                    table.get(&nr).is_some_and(Vec::is_empty),
                    "{kind:?}: syscall {nr} is refused whatever its arguments"
                );
                assert_eq!(eval(&prog, ARCH, nr, [0; 3]), REFUSED, "{kind:?}: syscall {nr}");
            }
        }
    }

    #[test]
    fn a_syscall_the_table_does_not_name_is_allowed_and_a_foreign_arch_is_killed() {
        for kind in [SocketFilter::NoSockets, SocketFilter::Database] {
            let prog = program(kind).unwrap();
            for nr in [libc::SYS_read, libc::SYS_write, libc::SYS_openat, libc::SYS_connect] {
                assert_eq!(eval(&prog, ARCH, nr, [0; 3]), ALLOW, "{kind:?}: syscall {nr}");
            }
            assert_eq!(
                eval(&prog, 3, libc::SYS_read, [0; 3]),
                libc::SECCOMP_RET_KILL_PROCESS,
                "{kind:?}: another ABI is not trusted"
            );
        }
    }

    fn socketpair(kind: SocketFilter, domain: i32, ty: u64, proto: i32) -> u32 {
        eval(&program(kind).unwrap(), ARCH, libc::SYS_socketpair, [domain as i64 as u64, ty, proto as i64 as u64])
    }

    #[test]
    fn socketpair_is_allowed_for_unix_only_and_for_both_kinds() {
        for kind in [SocketFilter::NoSockets, SocketFilter::Database] {
            for flags in [0, NONBLOCK | CLOEXEC] {
                for ty in [libc::SOCK_STREAM as u64, libc::SOCK_DGRAM as u64, libc::SOCK_SEQPACKET as u64] {
                    assert_eq!(
                        socketpair(kind, libc::AF_UNIX, ty | flags, 0),
                        ALLOW,
                        "{kind:?}: a unix pair of type {ty}|{flags:#o}"
                    );
                }
            }
            for domain in [
                libc::AF_UNSPEC,
                libc::AF_INET,
                libc::AF_INET6,
                libc::AF_TIPC,
                libc::AF_RDS,
                libc::AF_NETLINK,
                libc::AF_VSOCK,
                libc::AF_PACKET,
            ] {
                assert_eq!(
                    socketpair(kind, domain, libc::SOCK_STREAM as u64, 0),
                    REFUSED,
                    "{kind:?}: family {domain} is refused"
                );
            }
            assert_eq!(socketpair(kind, libc::AF_INET, 6, libc::IPPROTO_SCTP), REFUSED, "{kind:?}: an SCTP pair");
        }
    }

    #[test]
    fn a_filesystem_worker_may_create_no_socket() {
        for (domain, ty, proto) in [
            (libc::AF_INET, 1, 0),
            (libc::AF_INET6, 2, 0),
            (libc::AF_UNIX, 1, 0),
            (libc::AF_NETLINK, 3, 0),
            (libc::AF_INET, 1, 262),
        ] {
            assert_eq!(
                socket(SocketFilter::NoSockets, domain, ty, proto),
                REFUSED,
                "domain {domain} type {ty} protocol {proto}"
            );
        }
    }

    #[test]
    fn a_database_worker_keeps_tcp_udp_and_unix_and_nothing_else() {
        let (stream, dgram) = (libc::SOCK_STREAM as u64, libc::SOCK_DGRAM as u64);
        let allowed = [
            (libc::AF_UNIX, stream, 0),
            (libc::AF_UNIX, dgram, 0),
            (libc::AF_UNIX, libc::SOCK_SEQPACKET as u64, 0),
            (libc::AF_INET, stream, 0),
            (libc::AF_INET, stream, libc::IPPROTO_TCP),
            (libc::AF_INET6, stream, 0),
            (libc::AF_INET, dgram, 0),
            (libc::AF_INET, dgram, libc::IPPROTO_UDP),
            (libc::AF_INET6, dgram, libc::IPPROTO_UDP),
        ];
        for (domain, ty, proto) in allowed {
            for flags in [0, NONBLOCK, CLOEXEC, NONBLOCK | CLOEXEC] {
                assert_eq!(
                    socket(SocketFilter::Database, domain, ty | flags, proto),
                    ALLOW,
                    "domain {domain} type {ty:#o}|{flags:#o} protocol {proto}"
                );
            }
        }
        let mptcp = 262;
        let denied = [
            (libc::AF_INET, stream, mptcp),
            (libc::AF_INET6, stream, mptcp),
            (libc::AF_INET, stream, libc::IPPROTO_SCTP),
            (libc::AF_INET, libc::SOCK_SEQPACKET as u64, libc::IPPROTO_SCTP),
            (libc::AF_INET, stream, libc::IPPROTO_UDP),
            (libc::AF_INET, dgram, libc::IPPROTO_TCP),
            (libc::AF_INET, libc::SOCK_RAW as u64, 1),
            (libc::AF_INET6, libc::SOCK_RAW as u64, 58),
            (libc::AF_INET, libc::SOCK_RDM as u64, 0),
            (libc::AF_INET, 0, 0),
            (libc::AF_INET, 15, 0),
            (libc::AF_PACKET, libc::SOCK_RAW as u64, 768),
            (libc::AF_NETLINK, libc::SOCK_RAW as u64, 0),
            (libc::AF_VSOCK, stream, 0),
            (libc::AF_ALG, libc::SOCK_SEQPACKET as u64, 0),
            (libc::AF_UNSPEC, stream, 0),
        ];
        for (domain, ty, proto) in denied {
            for flags in [0, NONBLOCK | CLOEXEC] {
                assert_eq!(
                    socket(SocketFilter::Database, domain, ty | flags, proto),
                    REFUSED,
                    "domain {domain} type {ty:#o}|{flags:#o} protocol {proto}"
                );
            }
        }
    }

    #[test]
    fn only_stream_and_datagram_inet_sockets_with_their_own_protocols_pass_for_every_type_and_flag_set() {
        let protos = [0, libc::IPPROTO_TCP, libc::IPPROTO_UDP, libc::IPPROTO_SCTP, 262, 255];
        for domain in [libc::AF_INET, libc::AF_INET6] {
            for ty in 0..=15u64 {
                for flags in [0, NONBLOCK, CLOEXEC, NONBLOCK | CLOEXEC] {
                    for proto in protos {
                        let want_allowed = match ty {
                            1 => proto == 0 || proto == libc::IPPROTO_TCP,
                            2 => proto == 0 || proto == libc::IPPROTO_UDP,
                            _ => false,
                        };
                        let want = if want_allowed { ALLOW } else { REFUSED };
                        let what = format!("domain {domain} type {ty}|{flags:#o} protocol {proto}");
                        assert_eq!(socket(SocketFilter::Database, domain, ty | flags, proto), want, "database: {what}");
                        assert_eq!(
                            socket(SocketFilter::NoSockets, domain, ty | flags, proto),
                            REFUSED,
                            "no sockets: {what}"
                        );
                    }
                }
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn the_x32_numbering_of_socket_follows_the_same_rules() {
        let prog = program(SocketFilter::Database).unwrap();
        let socket32 = |domain: i32, ty: u64, proto: i32| {
            eval(&prog, ARCH, libc::SYS_socket | X32_BIT, [domain as u64, ty, proto as u64])
        };
        assert_eq!(socket32(libc::AF_INET, 1, 262), REFUSED);
        assert_eq!(socket32(libc::AF_INET, 1, 0), ALLOW);
        let pair32 = |domain: i32| eval(&prog, ARCH, libc::SYS_socketpair | X32_BIT, [domain as u64, 1, 0]);
        assert_eq!(pair32(libc::AF_UNIX), ALLOW);
        assert_eq!(pair32(libc::AF_TIPC), REFUSED);
        let none = program(SocketFilter::NoSockets).unwrap();
        assert_eq!(eval(&none, ARCH, libc::SYS_socket | X32_BIT, [libc::AF_INET as u64, 1, 0]), REFUSED);
    }
}
