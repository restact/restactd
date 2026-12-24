//! Landlock confinement of the isolation worker (ADR-0177).
//!
//! A worker runs verb code and the Wasmtime/Cranelift stack, so an escape lands in a process with the
//! server's uid. [`ConfinePlan`] is the pure description of what that process may still touch, per store
//! kind; [`ConfinePlan::apply`] turns it into a kernel domain on the calling thread. A Landlock domain
//! also cuts procfs and ptrace access to every process outside it, which closes the parent's
//! `/proc/<ppid>/environ` without making the parent non-dumpable.
//!
//! A seccomp filter ([`socket_filter`]) covers what Landlock's TCP rules do not: UDP, MPTCP, SCTP, raw and packet
//! sockets, and `io_uring`, which could create a socket without the call. It also refuses exec, new processes and
//! `ptrace`: Landlock does not path-check a memfd, so it alone would let a worker run a second program.
//!
//! The plan only ever lists rights the probed kernel ABI has, so `required` is "the whole plan is
//! enforced" and the boot line can name exactly what is on.

use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

/// The variable that selects the mode.
pub(crate) const VARIABLE: &str = "RESTACT_WORKER_CONFINEMENT";

/// The newest ABI the landlock crate can express; a newer kernel is treated as this one.
const CRATE_MAX_ABI: u32 = 9;

/// What boot does about confining the workers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfinementMode {
    /// Workers run unconfined.
    Off,
    /// Confine when the kernel can; warn and run unconfined when it cannot.
    BestEffort,
    /// Confine, and refuse to start when the kernel cannot.
    Required,
}

impl ConfinementMode {
    /// Parse the variable. Unset is `required` under process isolation (the operator chose isolation for its
    /// boundary, so an unavailable kernel fails closed) and `off` in-process, where no worker exists.
    pub fn parse(raw: Option<&str>, process_isolation: bool) -> Result<Self, String> {
        match raw {
            None => Ok(if process_isolation { Self::Required } else { Self::Off }),
            Some("off") => Ok(Self::Off),
            Some("best-effort") => Ok(Self::BestEffort),
            Some("required") => Ok(Self::Required),
            Some(other) => {
                Err(format!("{VARIABLE}={other:?} is not a known value; set it to `off`, `best-effort` or `required`"))
            }
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::BestEffort => "best-effort",
            Self::Required => "required",
        }
    }
}

/// Which store the worker opens, and so what filesystem and network it keeps.
#[derive(Debug, Clone)]
pub enum StoreInputs {
    /// A filesystem store: read-write on `root`, no TCP.
    Fs { root: PathBuf },
    /// PostgreSQL: TCP to `port` only, plus read on the TLS and socket paths the URL names.
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    Pg { port: u16, extra_read: Vec<PathBuf> },
    /// No durable store (nothing to open under isolation, kept for the plan's completeness).
    Mem,
}

/// Everything [`ConfinePlan::for_worker`] reads. Paths are absolute.
#[derive(Debug, Clone)]
pub struct PlanInputs {
    /// The kernel's Landlock ABI, from [`kernel_abi`].
    pub abi: u32,
    pub store: StoreInputs,
    /// The compile-cache root, when the cache is on. A worker never touches the cache, so the root is withheld:
    /// one at or beneath a grant refuses the plan, and nothing under it is ever granted (ADR-0180 D5).
    pub compile_cache_root: Option<PathBuf>,
    /// Secret-bearing paths no grant may cover (D5): the secrets files, the identity key files, an explicit cache key file.
    pub withheld: Vec<PathBuf>,
}

/// Which `socket()` calls the worker's seccomp filter leaves open (ADR-0177).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SocketFilter {
    /// A filesystem or in-memory worker has no network and no use for any socket: every `socket()` is refused.
    NoSockets,
    /// A PostgreSQL worker keeps `AF_UNIX`, and `AF_INET`/`AF_INET6` stream sockets over TCP and datagram sockets
    /// over UDP (name resolution); every other family, type and protocol is refused.
    Database,
}

impl SocketFilter {
    fn summary(self) -> &'static str {
        match self {
            Self::NoSockets => "no sockets",
            Self::Database => "unix, tcp and udp sockets only",
        }
    }
}

/// One filesystem grant. A grant on a directory covers everything beneath it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsGrant {
    pub path: PathBuf,
    pub read: bool,
    pub write: bool,
    pub exec: bool,
    /// A system path that may be absent on this host: skipped when missing rather than refusing.
    pub optional: bool,
    /// Connecting to a pathname UNIX socket beneath the path (a PostgreSQL socket directory), ABI 9+.
    pub unix_connect: bool,
    /// Why the worker needs it. Not sent to the worker, which never prints it.
    #[serde(skip)]
    pub why: &'static str,
}

/// The ruleset the worker applies to itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfinePlan {
    pub abi: u32,
    pub fs: Vec<FsGrant>,
    /// TCP `bind`/`connect` are handled (so denied unless a port is listed).
    pub handles_tcp: bool,
    pub tcp_connect_ports: Vec<u16>,
    pub scope_signal: bool,
    pub scope_abstract_unix: bool,
    /// The seccomp filter installed after the domain, or `None` for none (`best-effort` on a kernel or architecture
    /// that cannot install it). The value picks its socket rules; the exec, process and `ptrace` rules are always in it.
    pub socket_filter: Option<SocketFilter>,
}

/// Why no plan could be made.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PlanError {
    /// A secret-bearing path resolves at or beneath a grant, so an escaped worker could read it (D5).
    SecretUnderGrant { secret: PathBuf, grant: PathBuf },
    /// A path was relative; a grant is an inode, so it must name one unambiguously.
    NotAbsolute(PathBuf),
    /// The kernel offers no Landlock.
    NoLandlock,
}

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SecretUnderGrant { secret, grant } => write!(
                f,
                "{} and the worker grant {} overlap (one lies beneath the other), so a confined worker could still read it; keep secrets, and the compile cache (RESTACT_COMPILE_CACHE_DIR), outside the data directory and any TLS read path",
                secret.display(),
                grant.display()
            ),
            Self::NotAbsolute(p) => write!(f, "{} is not an absolute path", p.display()),
            Self::NoLandlock => f.write_str("the kernel offers no Landlock"),
        }
    }
}

impl std::error::Error for PlanError {}

fn grant(path: impl Into<PathBuf>, read: bool, write: bool, exec: bool, optional: bool, why: &'static str) -> FsGrant {
    FsGrant { path: path.into(), read, write, exec, optional, unix_connect: false, why }
}

/// Paths a PostgreSQL worker reads lazily: name resolution (`libnss_*` are `dlopen`ed on first lookup, which
/// happens after the domain is applied). Each is a file, never all of `/etc`, so an operator's secrets under
/// `/etc/<app>/` stay outside the plan. No trust-store path: the PostgreSQL build verifies against bundled roots
/// (webpki-roots), and a private CA is the explicit `sslrootcert`, which `StoreInputs::Pg::extra_read` carries.
const PG_SYSTEM_READ: &[(&str, &str)] = &[
    ("/etc/resolv.conf", "DNS: the resolver's nameservers"),
    ("/etc/hosts", "name resolution: static hosts"),
    ("/etc/nsswitch.conf", "name resolution: the lookup order"),
    ("/etc/host.conf", "name resolution: resolver options"),
    ("/etc/gai.conf", "name resolution: address ordering"),
    ("/etc/services", "name resolution: service names"),
    ("/etc/protocols", "name resolution: protocol names"),
];

impl ConfinePlan {
    /// The plan for one worker, or the first reason there is none. Pure apart from resolving symlinks in the
    /// D5 check; nothing here touches the kernel.
    pub fn for_worker(i: &PlanInputs) -> Result<ConfinePlan, PlanError> {
        if i.abi == 0 {
            return Err(PlanError::NoLandlock);
        }
        let mut fs: Vec<FsGrant> = Vec::new();

        // Read only: `dlopen` (NSS, name resolution) needs `open` and `mmap`, and Landlock does not mediate `mmap`.
        // No rule carries execute, so no program file can be executed by path; a memfd escapes that rule, and the
        // seccomp filter refuses the exec itself (ADR-0180 D7).
        // `/lib` and `/lib64` are symlinks on merged-usr hosts.
        for lib in ["/usr/lib", "/lib", "/usr/lib64", "/lib64"] {
            fs.push(grant(lib, true, false, false, true, "libraries a lazy `dlopen` loads"));
        }
        fs.push(grant("/etc/ld.so.cache", true, false, false, true, "the loader's library cache for a lazy `dlopen`"));
        fs.push(grant("/dev/urandom", true, false, false, true, "the random source when getrandom is unavailable"));
        // `/proc/self` resolves to the applying worker's own entry, so the one shared plan never shows another
        // process's `cmdline` or `status`. Only the debug-build probe and a worker with `RESTACT_WORKER_PHASE_TIMING` on
        // (its peak RSS) read it after the domain is applied; release keeps the grant so the plan that ships is the plan
        // the tests pin.
        fs.push(grant(
            "/proc/self",
            true,
            false,
            false,
            true,
            "the worker's own procfs (the debug probe and the phase-timing peak RSS)",
        ));

        let mut tcp_connect_ports = Vec::new();
        match &i.store {
            StoreInputs::Fs { root } => {
                fs.push(grant(
                    root,
                    true,
                    true,
                    false,
                    false,
                    "the filesystem store: objects, blobs, manifests and their atomic replace",
                ));
            }
            StoreInputs::Pg { port, extra_read } => {
                // Below ABI 4 the kernel cannot confine TCP, so a port rule would be refused when the ruleset is built.
                if i.abi >= 4 {
                    tcp_connect_ports.push(*port);
                }
                for (p, why) in PG_SYSTEM_READ {
                    fs.push(grant(*p, true, false, false, true, why));
                }
                for p in extra_read {
                    let mut g = grant(p, true, false, false, true, "a TLS or socket path the database URL names");
                    // The URL's `host=` names a UNIX-socket directory (or the socket itself); a certificate is a plain file.
                    g.unix_connect = is_dir_or_socket(p);
                    fs.push(g);
                }
            }
            StoreInputs::Mem => {}
        }
        let withheld: Vec<&PathBuf> = i.withheld.iter().chain(&i.compile_cache_root).collect();
        for p in fs.iter().map(|g| &g.path).chain(withheld.iter().copied()) {
            if !p.is_absolute() {
                return Err(PlanError::NotAbsolute(p.clone()));
            }
        }
        // D5: every secret must lie outside every grant, so a grant can never be the way an escaped worker
        // reads a key. Compared on resolved paths, by component, never by string prefix.
        for secret in withheld {
            let resolved = resolve(secret);
            // The cache root is a whole tree of secrets, so a grant inside it is refused too (a TLS path under it).
            let is_cache_root = i.compile_cache_root.as_ref() == Some(secret);
            for g in &fs {
                let granted = resolve(&g.path);
                if resolved.starts_with(&granted) || (is_cache_root && granted.starts_with(&resolved)) {
                    return Err(PlanError::SecretUnderGrant { secret: secret.clone(), grant: g.path.clone() });
                }
            }
        }

        Ok(ConfinePlan {
            abi: i.abi,
            fs,
            handles_tcp: i.abi >= 4,
            tcp_connect_ports,
            scope_signal: i.abi >= 6,
            scope_abstract_unix: i.abi >= 6,
            socket_filter: Some(match &i.store {
                StoreInputs::Pg { .. } => SocketFilter::Database,
                StoreInputs::Fs { .. } | StoreInputs::Mem => SocketFilter::NoSockets,
            }),
        })
    }

    /// The same plan without the socket filter, for `best-effort` when the filter cannot install.
    pub fn without_socket_filter(&self) -> ConfinePlan {
        ConfinePlan { socket_filter: None, ..self.clone() }
    }

    /// The rights that are on and what stays open, for the boot line. Names only rights this ABI has.
    pub fn describe(&self) -> String {
        let mut rights = vec!["fs"];
        let a = self.abi.min(CRATE_MAX_ABI);
        for (min, name) in [(2, "refer"), (3, "truncate"), (5, "ioctl-dev")] {
            if a >= min {
                rights.push(name);
            }
        }
        if self.handles_tcp {
            rights.push("tcp");
        }
        if self.scope_signal {
            rights.push("signal");
        }
        if self.scope_abstract_unix {
            rights.push("abstract-unix");
        }
        if a >= 9 {
            rights.push("resolve-unix");
        }
        // What the domain does not cover, so the boot line is not read as more than it is.
        // The socket filter refuses every `socket()` of a `NoSockets` plan, so UDP and TCP reach are named only
        // where the filter does not cover them: a database worker, or a plan whose filter could not install.
        let mut open = Vec::new();
        if self.socket_filter != Some(SocketFilter::NoSockets) {
            open.push("udp open");
            if !self.handles_tcp {
                open.push("tcp open");
            } else if !self.tcp_connect_ports.is_empty() {
                open.push("tcp per-port, any address");
            }
        }
        if !self.scope_signal {
            open.push("signals and abstract unix sockets unscoped");
        }
        if a < 9 {
            open.push("pathname unix sockets open");
        }
        // The crate cannot tell a newer kernel apart, so the cap reads as "or newer" and no kernel number is shown.
        let abi = if a >= CRATE_MAX_ABI { format!("{a} or newer") } else { a.to_string() };
        let landlock = if open.is_empty() {
            format!("landlock abi {abi} ({})", rights.join(", "))
        } else {
            format!("landlock abi {abi} ({}; {})", rights.join(", "), open.join(", "))
        };
        match self.socket_filter {
            Some(f) => format!(
                "{landlock}; seccomp socket filter ({}, no MPTCP, SCTP or io_uring; no exec, new process or ptrace)",
                f.summary()
            ),
            None => landlock,
        }
    }

    /// One line per grant with its reason, for a debug log.
    pub fn explain(&self) -> Vec<String> {
        self.fs
            .iter()
            .map(|g| {
                let rights = format!(
                    "{}{}{}",
                    if g.read { "r" } else { "-" },
                    if g.write { "w" } else { "-" },
                    if g.exec { "x" } else { "-" }
                );
                format!("{rights} {}: {}", g.path.display(), g.why)
            })
            .collect()
    }
}

#[cfg(unix)]
fn is_dir_or_socket(p: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_dir() || m.file_type().is_socket())
}

#[cfg(not(unix))]
fn is_dir_or_socket(p: &Path) -> bool {
    p.is_dir()
}

/// Resolve what exists (symlinks included) and keep the rest lexically, so a path that does not exist yet
/// compares by where it will be. `..` in the missing part is collapsed.
fn resolve(p: &Path) -> PathBuf {
    if let Ok(c) = p.canonicalize() {
        return c;
    }
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = p;
    loop {
        match cur.canonicalize() {
            Ok(mut base) => {
                for part in missing.iter().rev() {
                    if part == ".." {
                        base.pop();
                    } else if part != "." {
                        base.push(part);
                    }
                }
                return base;
            }
            Err(_) => match (cur.parent(), cur.components().next_back()) {
                (Some(parent), Some(Component::Normal(name))) => {
                    missing.push(name.to_owned());
                    cur = parent;
                }
                (Some(parent), Some(Component::ParentDir)) => {
                    missing.push("..".into());
                    cur = parent;
                }
                (Some(parent), Some(Component::CurDir)) => cur = parent,
                _ => return p.to_path_buf(),
            },
        }
    }
}

#[cfg(target_os = "linux")]
mod socket_filter;

#[cfg(target_os = "linux")]
mod imp {
    use super::{ApplyStatus, ConfinePlan, FsGrant, CRATE_MAX_ABI};
    use landlock::{
        make_bitflags, Access, AccessFs, AccessNet, BitFlags, CompatLevel, Compatible, NetPort, PathBeneath, PathFd,
        RestrictionStatus, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetError, RulesetStatus, Scope, ABI,
    };

    fn crate_abi(n: u32) -> ABI {
        ABI::from(n.min(CRATE_MAX_ABI) as i32)
    }

    /// The highest Landlock ABI the kernel offers that this build can tell apart, `None` when Landlock is
    /// absent, disabled or blocked by a seccomp profile. The crate keeps its own version query private, so each
    /// level is asked whether its newest right can be handled under a hard requirement; no ruleset is created
    /// and nothing is restricted. Levels 7 and 8 add nothing this host uses and read as 6.
    pub fn kernel_abi() -> Option<u32> {
        let strict = || Ruleset::default().set_compatibility(CompatLevel::HardRequirement);
        type Probe = Box<dyn Fn() -> Result<(), RulesetError>>;
        let probes: [(u32, Probe); 7] = [
            (1, Box::new(move || strict().handle_access(AccessFs::from_all(ABI::V1)).map(drop))),
            (2, Box::new(move || strict().handle_access(AccessFs::from_all(ABI::V2)).map(drop))),
            (3, Box::new(move || strict().handle_access(AccessFs::from_all(ABI::V3)).map(drop))),
            (4, Box::new(move || strict().handle_access(AccessNet::from_all(ABI::V4)).map(drop))),
            (5, Box::new(move || strict().handle_access(AccessFs::from_all(ABI::V5)).map(drop))),
            (6, Box::new(move || strict().scope(Scope::from_all(ABI::V6)).map(drop))),
            (9, Box::new(move || strict().handle_access(AccessFs::from_all(ABI::V9)).map(drop))),
        ];
        probes.iter().take_while(|(_, ok)| ok().is_ok()).last().map(|(n, _)| *n)
    }

    fn access_for(g: &FsGrant, abi: ABI, is_dir: bool) -> BitFlags<AccessFs> {
        let mut a = BitFlags::empty();
        if g.read {
            a |= make_bitflags!(AccessFs::{ReadFile | ReadDir});
        }
        if g.exec {
            a |= AccessFs::Execute;
        }
        if g.write {
            a |= make_bitflags!(AccessFs::{WriteFile | RemoveDir | RemoveFile | MakeDir | MakeReg});
            // A cross-directory rename needs Refer.
            if abi >= ABI::V2 {
                a |= AccessFs::Refer;
            }
            if abi >= ABI::V3 {
                a |= AccessFs::Truncate;
            }
        }
        if g.unix_connect && abi >= ABI::V9 {
            a |= AccessFs::ResolveUnix;
        }
        if is_dir {
            a
        } else {
            a & AccessFs::from_file(abi)
        }
    }

    impl ConfinePlan {
        /// Restrict the calling thread, and every thread and child it creates afterwards, to this plan. The
        /// caller must be single-threaded (a sibling thread keeps no domain). Everything in the plan is
        /// required: a right the kernel lacks, or a rule that cannot be added, is an error and nothing is
        /// half-applied beyond the ruleset the kernel already holds.
        pub fn apply(&self) -> Result<(), String> {
            let status = self.apply_reporting()?;
            if !status.fully_enforced || !status.no_new_privs {
                return Err(format!(
                    "worker confinement: the kernel enforced only part of the plan (fully enforced: {}, no_new_privs: {})",
                    status.fully_enforced, status.no_new_privs
                ));
            }
            Ok(())
        }

        /// [`Self::apply`] without the verdict: restricts the calling thread and says what the kernel enforced,
        /// so the boot probe can report both facts it is asked for.
        pub fn apply_reporting(&self) -> Result<ApplyStatus, String> {
            let abi = crate_abi(self.abi);
            let err = |what: &str, e: &dyn std::fmt::Display| format!("worker confinement: {what}: {e}");
            let mut rs = Ruleset::default().set_compatibility(CompatLevel::HardRequirement);
            rs = rs.handle_access(AccessFs::from_all(abi)).map_err(|e| err("handling the filesystem rights", &e))?;
            if self.handles_tcp {
                rs = rs.handle_access(AccessNet::from_all(abi)).map_err(|e| err("handling TCP", &e))?;
            }
            let mut scopes = BitFlags::<Scope>::empty();
            if self.scope_signal {
                scopes |= Scope::Signal;
            }
            if self.scope_abstract_unix {
                scopes |= Scope::AbstractUnixSocket;
            }
            if !scopes.is_empty() {
                rs = rs.scope(scopes).map_err(|e| err("scoping signals and abstract sockets", &e))?;
            }
            let mut created = rs.create().map_err(|e| err("creating the ruleset", &e))?;
            for g in &self.fs {
                let fd = match PathFd::new(&g.path) {
                    Ok(fd) => fd,
                    Err(_) if g.optional => continue,
                    Err(e) => return Err(err(&format!("granting {}", g.path.display()), &e)),
                };
                // The file-or-directory choice is read off the opened descriptor, so it describes the inode the rule lands on.
                let is_dir = rustix::fs::fstat(&fd)
                    .map(|st| rustix::fs::FileType::from_raw_mode(st.st_mode).is_dir())
                    .map_err(|e| err(&format!("inspecting {}", g.path.display()), &e))?;
                created = created
                    .add_rule(PathBeneath::new(fd, access_for(g, abi, is_dir)))
                    .map_err(|e| err(&format!("granting {}", g.path.display()), &e))?;
            }
            if self.handles_tcp {
                for port in &self.tcp_connect_ports {
                    created = created
                        .add_rule(NetPort::new(*port, AccessNet::ConnectTcp))
                        .map_err(|e| err(&format!("allowing TCP port {port}"), &e))?;
                }
            }
            let status = created.restrict_self().map_err(|e| err("restricting this thread", &e))?;
            if let Some(kind) = self.socket_filter {
                super::socket_filter::install(kind).map_err(|e| format!("worker confinement: {e}"))?;
            }
            Ok(ApplyStatus {
                fully_enforced: status.ruleset == RulesetStatus::FullyEnforced,
                no_new_privs: status.no_new_privs,
            })
        }
    }

    /// A restriction that is only partly in force would read as protection it is not, so the child insists on all of it.
    fn fully_enforced(status: &RestrictionStatus, what: &str) -> Result<(), String> {
        if status.ruleset != RulesetStatus::FullyEnforced || !status.no_new_privs {
            return Err(format!(
                "confinement: the kernel enforced only part of {what} ({:?}, no_new_privs={})",
                status.ruleset, status.no_new_privs
            ));
        }
        Ok(())
    }

    /// Restrict the calling thread, and every thread and child it creates afterwards, to the descriptors it already
    /// holds: every filesystem right is handled and none is granted, so no further `open` succeeds. Signals and
    /// abstract UNIX sockets are scoped where the kernel can (ABI 6), and TCP `bind` and `connect` are refused
    /// (ABI 4; Landlock covers TCP only, not MPTCP, UDP or SCTP). The caller must be single-threaded: a sibling
    /// thread keeps no domain. The compile child uses it once its request and its memory map are open (ADR-0177).
    pub fn restrict_to_open_files() -> Result<(), String> {
        let err = |what: &str, e: &dyn std::fmt::Display| format!("compile child confinement: {what}: {e}");
        let kernel =
            kernel_abi().ok_or_else(|| "compile child confinement: the kernel offers no Landlock".to_string())?;
        let abi = crate_abi(kernel);
        let mut rs = Ruleset::default().set_compatibility(CompatLevel::HardRequirement);
        rs = rs.handle_access(AccessFs::from_all(abi)).map_err(|e| err("handling the filesystem rights", &e))?;
        // No port rule is added, so every TCP bind and connect is refused (below ABI 4 the kernel cannot confine it).
        if kernel >= 4 {
            rs = rs.handle_access(AccessNet::from_all(abi)).map_err(|e| err("handling TCP", &e))?;
        }
        if kernel >= 6 {
            rs = rs
                .scope(Scope::Signal | Scope::AbstractUnixSocket)
                .map_err(|e| err("scoping signals and abstract sockets", &e))?;
        }
        let status = rs
            .create()
            .map_err(|e| err("creating the ruleset", &e))?
            .restrict_self()
            .map_err(|e| err("restricting this thread", &e))?;
        fully_enforced(&status, "the child's domain")
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::{ApplyStatus, ConfinePlan};

    /// Landlock is Linux-only.
    pub fn kernel_abi() -> Option<u32> {
        None
    }

    impl ConfinePlan {
        pub fn apply(&self) -> Result<(), String> {
            self.apply_reporting().map(drop)
        }

        pub fn apply_reporting(&self) -> Result<ApplyStatus, String> {
            Err("worker confinement: Landlock is available on Linux only".to_string())
        }
    }

    pub fn restrict_to_open_files() -> Result<(), String> {
        Err("compile child confinement: Landlock is available on Linux only".to_string())
    }
}

pub use imp::{kernel_abi, restrict_to_open_files};

/// What the kernel enforced after [`ConfinePlan::apply_reporting`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApplyStatus {
    /// Every right in the plan is enforced (nothing was dropped for want of kernel support).
    pub fully_enforced: bool,
    /// `no_new_privs` is set, which the domain needs to hold.
    pub no_new_privs: bool,
}

/// What the parent tells a worker to do with the plan: the boot decision, resolved once.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WireConfinement {
    /// A request that carries no decision. A worker refuses it, so a missing field never means "unconfined".
    #[default]
    Undecided,
    /// Confinement is off, or boot found it unavailable under `best-effort`.
    Skip,
    /// Restrict yourself to this plan before doing anything else.
    Apply(ConfinePlan),
}

// ---- debug-only test seams ----

/// The one variable the debug seam reads (a value of it, never a new variable).
#[cfg(debug_assertions)]
pub(crate) const TEST_SEAM_VAR: &str = "RESTACT_TEST_CONFINEMENT_UNAVAILABLE";

/// Which part of the confinement a debug build makes unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(debug_assertions), allow(dead_code))]
pub(crate) enum TestSeam {
    /// The kernel reports no Landlock at all.
    KernelAbsent,
    /// The boot probe child cannot apply the plan.
    ProbeApply,
    /// A worker cannot apply its plan.
    WorkerApply,
    /// The socket filter cannot install (read by the filter's own wiring).
    Seccomp,
}

/// The seam's value, in debug builds only: a release build never reads the variable, since an environment
/// variable must not be able to switch a safety control off.
#[cfg(debug_assertions)]
pub(crate) fn test_seam() -> Option<TestSeam> {
    match std::env::var(TEST_SEAM_VAR).ok()?.as_str() {
        "1" => Some(TestSeam::KernelAbsent),
        "probe-apply" => Some(TestSeam::ProbeApply),
        "worker-apply" => Some(TestSeam::WorkerApply),
        "seccomp" => Some(TestSeam::Seccomp),
        _ => None,
    }
}

#[cfg(not(debug_assertions))]
pub(crate) fn test_seam() -> Option<TestSeam> {
    None
}

// ---- dying with the parent ----

/// Ask the kernel to `SIGKILL` this process when its parent dies (Linux; a no-op elsewhere). The signal follows
/// the parent's *spawning thread*, so a caller that needs it to hold keeps that thread alive for the child's life.
pub(crate) fn die_with_parent() {
    #[cfg(target_os = "linux")]
    {
        let _ = rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL));
    }
}

/// This process's parent, `None` where the platform gives none (non-Linux) or it cannot be read. Off Linux only the
/// debug build's test probe asks.
#[cfg(any(target_os = "linux", debug_assertions))]
pub(crate) fn parent_pid() -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        rustix::process::getppid().map(|p| p.as_raw_nonzero().get() as u32)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Whether `pid`, the server that wrote the request, is still this worker's parent. Once the server dies the worker
/// is reparented, so only an exact match proves the server is alive: a liveness probe of the recorded pid would
/// accept a zombie or a reused pid, and the worker would outlive the server it must not outlive.
#[cfg(target_os = "linux")]
pub(crate) fn spawner_alive(pid: u32) -> bool {
    parent_pid() == Some(pid)
}

// ---- the boot probe ----

/// Set on the boot probe child: this binary re-executed to apply the real plan and report, so a kernel that
/// reports Landlock but refuses the ruleset (a seccomp profile that admits one syscall and not the next) is
/// caught at boot and not on the first request.
pub(crate) const PROBE_MARKER: &str = "RESTACT_CONFINE_PROBE_CHILD";

/// How long the boot probe may take before it is killed and counted as a failure.
const PROBE_WALL: std::time::Duration = std::time::Duration::from_secs(15);

/// The probe child's entry. It never returns; stdout carries the one report line and nothing else.
pub(crate) fn probe_child_main() -> ! {
    use std::io::{Read, Write};
    #[cfg(debug_assertions)]
    crate::worker::print_fds_probe("boot probe child");
    // The parent kills the child at its deadline; this covers a parent that dies first.
    die_with_parent();
    let outcome = (|| -> Result<ApplyStatus, String> {
        let mut raw = Vec::new();
        std::io::stdin().read_to_end(&mut raw).map_err(|e| format!("reading the plan: {e}"))?;
        let plan: ConfinePlan = serde_json::from_slice(&raw).map_err(|e| format!("the plan is not valid: {e}"))?;
        if test_seam() == Some(TestSeam::ProbeApply) {
            return Err("worker confinement: the boot probe's apply was made to fail (test seam)".to_string());
        }
        plan.apply_reporting()
    })();
    match outcome {
        Ok(st) => {
            let mut out = std::io::stdout();
            let _ = writeln!(
                out,
                "confinement-probe: fully_enforced={} no_new_privs={}",
                st.fully_enforced, st.no_new_privs
            );
            let _ = out.flush();
            std::process::exit(0)
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1)
        }
    }
}

/// Apply the real plan in a child of `exe` and require the kernel to report it fully enforced with
/// `no_new_privs`. The text of an `Err` is for the boot line.
pub(crate) fn probe_apply(exe: &Path, plan: &ConfinePlan) -> Result<(), String> {
    use std::io::{Read, Write};
    use std::process::Stdio;
    let json = serde_json::to_vec(plan).map_err(|e| format!("cannot encode the plan for the boot probe: {e}"))?;
    let mut cmd = std::process::Command::new(exe);
    // Nothing of the host's environment reaches the probe (it parses a plan, not a request).
    cmd.env_clear().env(PROBE_MARKER, "1").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(debug_assertions)]
    if let Some(v) = std::env::var_os(TEST_SEAM_VAR) {
        cmd.env(TEST_SEAM_VAR, v);
    }
    #[cfg(debug_assertions)]
    if let Some(v) = std::env::var_os(crate::worker::TEST_PROBE_VAR) {
        cmd.env(crate::worker::TEST_PROBE_VAR, v);
    }
    let mut child = cmd.spawn().map_err(|e| format!("cannot start the boot probe ({}): {e}", exe.display()))?;
    if let Some(mut stdin) = child.stdin.take() {
        // A write error means the child already exited; its status below says why.
        let _ = stdin.write_all(&json);
    }
    // Bounded reads on threads so a full pipe cannot stall the deadline loop.
    let drain = |s: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(s) = s {
                let _ = s.take(8192).read_to_end(&mut buf);
            }
            String::from_utf8_lossy(&buf).into_owned()
        })
    };
    let out = drain(child.stdout.take().map(|s| Box::new(s) as Box<dyn Read + Send>));
    let err = drain(child.stderr.take().map(|s| Box::new(s) as Box<dyn Read + Send>));
    let end = std::time::Instant::now() + PROBE_WALL;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Ok(st),
            Ok(None) if std::time::Instant::now() >= end => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(format!("the boot probe did not finish in {} s", PROBE_WALL.as_secs()));
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(format!("waiting for the boot probe: {e}"));
            }
        }
    };
    let out = out.join().unwrap_or_default();
    let err = err.join().unwrap_or_default();
    // The child's stderr is drained here, so a test probe's line is passed on to the server's own.
    #[cfg(debug_assertions)]
    if std::env::var_os(crate::worker::TEST_PROBE_VAR).is_some() {
        err.lines().filter(|l| l.starts_with("boot probe child confinement probe:")).for_each(|l| eprintln!("{l}"));
    }
    let status = status?;
    let why = err.trim();
    if !status.success() {
        return Err(if why.is_empty() { format!("the boot probe failed ({status})") } else { why.to_string() });
    }
    let line = out
        .lines()
        .find_map(|l| l.strip_prefix("confinement-probe: "))
        .ok_or_else(|| "the boot probe gave no report".to_string())?;
    if line.contains("fully_enforced=true") && line.contains("no_new_privs=true") {
        Ok(())
    } else {
        Err(format!("the kernel enforced only part of the plan ({line})"))
    }
}
