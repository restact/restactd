//! Worker confinement (ADR-0177): the pure ruleset plan for each store, the `RESTACT_WORKER_CONFINEMENT`
//! parse, and a probe child confined by the real plan under the kernel's Landlock domain.
//!
//! API under test (`crate::confine`, implemented by the module's author):
//!
//! ```text
//! pub enum ConfinementMode { Off, BestEffort, Required }
//! impl ConfinementMode { pub fn parse(raw: Option<&str>, process_isolation: bool) -> Result<Self, String> }
//! pub struct PlanInputs { pub abi: u32, pub store: StoreInputs, pub compile_cache_root: Option<PathBuf>,
//!                         pub withheld: Vec<PathBuf> }
//! pub enum StoreInputs { Fs { root: PathBuf }, Pg { port: u16, extra_read: Vec<PathBuf> }, Mem }
//! pub struct FsGrant { pub path: PathBuf, pub read: bool, pub write: bool, pub exec: bool, pub optional: bool,
//!                      pub unix_connect: bool, pub why: &'static str }
//! pub struct ConfinePlan { pub abi: u32, pub fs: Vec<FsGrant>, pub handles_tcp: bool,
//!                          pub tcp_connect_ports: Vec<u16>, pub scope_signal: bool, pub scope_abstract_unix: bool }
//! impl ConfinePlan { pub fn for_worker(&PlanInputs) -> Result<ConfinePlan, PlanError>;
//!                    pub fn apply(&self) -> Result<(), String>;   // restricts the calling thread
//!                    pub fn describe(&self) -> String; }          // the rights the boot line lists
//! pub enum PlanError { SecretUnderGrant { secret: PathBuf, grant: PathBuf }, .. }
//! pub fn kernel_abi() -> Option<u32>;  // landlock_create_ruleset(VERSION); None when Landlock is absent
//! ```
//!
//! `withheld` holds every secret-bearing path (the `RESTACT_SECRETS_*` files, the key directory) so the Fs store
//! layout is an input: today's root is the data dir, after the layout move it is `<data-dir>/store`.
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::confine::{kernel_abi, ConfinePlan, ConfinementMode, PlanError, PlanInputs, StoreInputs};
use std::path::{Path, PathBuf};

fn inputs(abi: u32, store: StoreInputs, withheld: Vec<PathBuf>) -> PlanInputs {
    PlanInputs { abi, store, compile_cache_root: None, withheld }
}

fn covers(grant: &Path, p: &Path) -> bool {
    p.starts_with(grant)
}

fn any_grant_covers(plan: &ConfinePlan, p: &Path) -> bool {
    plan.fs.iter().any(|g| covers(&g.path, p))
}

// ---- the variable ----

fn mode_parses_the_three_values_and_defaults_by_isolation() {
    assert_eq!(ConfinementMode::parse(Some("off"), true), Ok(ConfinementMode::Off));
    assert_eq!(ConfinementMode::parse(Some("best-effort"), true), Ok(ConfinementMode::BestEffort));
    assert_eq!(ConfinementMode::parse(Some("required"), false), Ok(ConfinementMode::Required));
    // D1: under process isolation the default fails closed.
    assert_eq!(ConfinementMode::parse(None, true), Ok(ConfinementMode::Required));
}

fn mode_refuses_junk_naming_the_variable() {
    for junk in ["banana", "", "REQUIRED", "1", "on"] {
        let e = ConfinementMode::parse(Some(junk), true).expect_err(junk);
        assert!(e.contains("RESTACT_WORKER_CONFINEMENT"), "{junk:?}: {e}");
    }
}

// ---- Fs ----

fn fs_worker_gets_the_store_root_and_no_tcp() {
    let root = PathBuf::from("/srv/data/store");
    let plan = ConfinePlan::for_worker(&inputs(10, StoreInputs::Fs { root: root.clone() }, vec![])).unwrap();
    let g = plan.fs.iter().find(|g| g.path == root).expect("a grant on the store root");
    assert!(g.read && g.write, "the store root is read-write (atomic replace needs create, remove and write)");
    // D8: connect() is handled (so denied) with no port allowed.
    assert!(plan.handles_tcp, "ABI 10 handles TCP");
    assert!(plan.tcp_connect_ports.is_empty(), "an Fs worker may connect to no port");
}

#[test]
fn fs_plan_never_grants_the_filesystem_root_proc_or_home() {
    let plan =
        ConfinePlan::for_worker(&inputs(10, StoreInputs::Fs { root: "/srv/data/store".into() }, vec![])).unwrap();
    for g in &plan.fs {
        assert_ne!(g.path, Path::new("/"), "a grant on / confines nothing");
        // A worker reads only its own procfs: `/proc/self` resolves to the applying process, so no grant
        // lets it read another process's `/proc/<pid>`.
        if covers(Path::new("/proc"), &g.path) {
            assert!(
                g.path == Path::new("/proc/self") && g.read && !g.write && !g.exec,
                "procfs is read-only and only as /proc/self: {g:?}"
            );
        } else {
            assert!(
                !covers(&g.path, Path::new("/proc/1/environ")),
                "no grant covers another process's procfs: {:?}",
                g.path
            );
        }
        assert!(
            !covers(&g.path, Path::new("/root")) && !covers(&g.path, Path::new("/home")),
            "no home grant: {:?}",
            g.path
        );
    }
}

fn fs_root_identity_key_files_are_not_under_any_grant() {
    // The store lives in <data-dir>/store and the identity key files sit beside it, outside every grant.
    let key_files = [PathBuf::from("/srv/data/identity.key"), PathBuf::from("/srv/data/identity.key-id")];
    let plan =
        ConfinePlan::for_worker(&inputs(10, StoreInputs::Fs { root: "/srv/data/store".into() }, key_files.to_vec()))
            .unwrap();
    for k in &key_files {
        assert!(!any_grant_covers(&plan, k), "a worker cannot read {} from disk", k.display());
    }
}

fn fs_parent_only_data_dir_entries_are_not_under_any_grant() {
    // The data-dir entries a worker must never reach once the store root is `<data-dir>/store`.
    let d = Path::new("/srv/data");
    let parent_only: Vec<PathBuf> =
        ["identity.key", "identity.key-id", "snapshots", "locks/data-dir.lock", "RESTORE-IN-PROGRESS.json"]
            .iter()
            .map(|n| d.join(n))
            .collect();
    let plan =
        ConfinePlan::for_worker(&inputs(10, StoreInputs::Fs { root: d.join("store") }, parent_only.clone())).unwrap();
    for p in &parent_only {
        assert!(!any_grant_covers(&plan, p), "{} must not be granted to a worker", p.display());
    }
}

#[test]
fn mode_parses_three_junk_gets_store_root_cases() {
    crate::tests::test_support::run_cases!(
        mode_parses_the_three_values_and_defaults_by_isolation,
        mode_refuses_junk_naming_the_variable,
        fs_worker_gets_the_store_root_and_no_tcp,
        fs_root_identity_key_files_are_not_under_any_grant,
        fs_parent_only_data_dir_entries_are_not_under_any_grant,
    );
}

fn d5_refuses_a_secret_beneath_the_fs_root() {
    let secret = PathBuf::from("/srv/data/secrets/token");
    let e = ConfinePlan::for_worker(&inputs(10, StoreInputs::Fs { root: "/srv/data".into() }, vec![secret.clone()]))
        .expect_err("must refuse");
    match e {
        PlanError::SecretUnderGrant { secret: s, grant } => {
            assert_eq!(s, secret);
            assert_eq!(grant, Path::new("/srv/data"));
        }
        other => panic!("wrong error: {other:?}"),
    }
}

fn d5_refuses_the_old_layout_with_the_identity_key_under_the_root() {
    // A store root that is the data directory itself puts the identity key files under the grant, so boot must refuse.
    for name in ["identity.key", "identity.key-id"] {
        let r = ConfinePlan::for_worker(&inputs(
            10,
            StoreInputs::Fs { root: "/srv/data".into() },
            vec![Path::new("/srv/data").join(name)],
        ));
        assert!(matches!(r, Err(PlanError::SecretUnderGrant { .. })), "{name}: {r:?}");
    }
}

fn the_plan_inputs_withhold_the_identity_key_files_on_fs_and_not_on_postgres() {
    let fs = crate::boot::worker_plan_inputs(Some(6), Some("/srv/data"), None, None).unwrap();
    assert!(
        matches!(&fs.store, StoreInputs::Fs { root } if root == Path::new("/srv/data/store")),
        "the worker's grant is the store subdirectory"
    );
    for name in ["identity.key", "identity.key-id"] {
        assert!(
            fs.withheld.contains(&Path::new("/srv/data").join(name)),
            "{name} is always withheld on Fs, whether or not it exists yet: {:?}",
            fs.withheld
        );
    }
    #[cfg(feature = "postgres")]
    {
        let pg =
            crate::boot::worker_plan_inputs(Some(6), Some("/srv/data"), Some("postgres://u@127.0.0.1:5432/d"), None)
                .unwrap();
        assert!(
            pg.withheld.iter().all(|p| !p.ends_with("identity.key") && !p.ends_with("identity.key-id")),
            "the PostgreSQL key is a row, not a file: {:?}",
            pg.withheld
        );
    }
}

fn d5_refuses_a_secret_that_is_the_grant_itself() {
    let r = ConfinePlan::for_worker(&inputs(
        10,
        StoreInputs::Fs { root: "/srv/data/store".into() },
        vec!["/srv/data/store".into()],
    ));
    assert!(matches!(r, Err(PlanError::SecretUnderGrant { .. })));
}

fn d5_resolves_symlinks_before_comparing() {
    let td = tempfile::tempdir().unwrap();
    let root = td.path().join("store");
    std::fs::create_dir_all(&root).unwrap();
    let real = root.join("token");
    std::fs::write(&real, b"s").unwrap();
    let elsewhere = td.path().join("link");
    std::os::unix::fs::symlink(&real, &elsewhere).unwrap();
    // The operator names the secret by a path outside the root that resolves into it.
    let r = ConfinePlan::for_worker(&inputs(10, StoreInputs::Fs { root: root.clone() }, vec![elsewhere]));
    assert!(matches!(r, Err(PlanError::SecretUnderGrant { .. })), "{r:?}");
    // A root that is itself a symlink to the real directory is compared by what it resolves to.
    let rootlink = td.path().join("rootlink");
    std::os::unix::fs::symlink(&root, &rootlink).unwrap();
    let r = ConfinePlan::for_worker(&inputs(10, StoreInputs::Fs { root: rootlink }, vec![real]));
    assert!(matches!(r, Err(PlanError::SecretUnderGrant { .. })), "{r:?}");
}

#[test]
fn d5_refuses_secret_layout_inputs_grant_cases() {
    crate::tests::test_support::run_cases!(
        d5_refuses_a_secret_beneath_the_fs_root,
        d5_refuses_the_old_layout_with_the_identity_key_under_the_root,
        the_plan_inputs_withhold_the_identity_key_files_on_fs_and_not_on_postgres,
        d5_refuses_a_secret_that_is_the_grant_itself,
        d5_resolves_symlinks_before_comparing,
    );
}

fn d5_is_a_path_prefix_check_not_a_string_prefix_check() {
    let r = ConfinePlan::for_worker(&inputs(
        10,
        StoreInputs::Fs { root: "/srv/data/store".into() },
        vec!["/srv/data/store-keys/k".into()],
    ));
    assert!(r.is_ok(), "a sibling whose name merely starts with the root's is not beneath it: {r:?}");
}

#[test]
fn the_worker_plan_grants_nothing_under_the_compile_cache_root() {
    // A worker never reads or writes the compile cache (the parent answers its component queries), so neither the
    // entries nor the key file beside them are reachable from a worker.
    let mut i = inputs(10, StoreInputs::Mem, vec![]);
    i.compile_cache_root = Some("/var/cache/restactd".into());
    let plan = ConfinePlan::for_worker(&i).expect("a root away from every grant is a valid plan");
    assert!(
        !any_grant_covers(&plan, Path::new("/var/cache/restactd")),
        "no grant at or beneath the cache root: {:?}",
        plan.fs
    );
    assert!(!any_grant_covers(&plan, Path::new("/var/cache/restactd/key")), "the key file is unreachable");
}

fn a_compile_cache_root_beneath_a_worker_grant_refuses_the_plan() {
    // The root is withheld: one inside the store grant would hand the key and the entries to every worker.
    let mut i = inputs(10, StoreInputs::Fs { root: "/srv/data/store".into() }, vec![]);
    i.compile_cache_root = Some("/srv/data/store/cc".into());
    let r = ConfinePlan::for_worker(&i);
    assert!(matches!(r, Err(PlanError::SecretUnderGrant { .. })), "{r:?}");
}

fn a_worker_grant_inside_the_compile_cache_root_refuses_the_plan() {
    // The root is a tree of secrets: a PostgreSQL TLS path placed inside it would expose the entries beneath that grant.
    let mut i =
        inputs(10, StoreInputs::Pg { port: 5432, extra_read: vec!["/var/cache/restactd/tls/ca.pem".into()] }, vec![]);
    i.compile_cache_root = Some("/var/cache/restactd".into());
    let r = ConfinePlan::for_worker(&i);
    assert!(
        matches!(&r, Err(PlanError::SecretUnderGrant { secret, grant }) if secret == Path::new("/var/cache/restactd") && grant == Path::new("/var/cache/restactd/tls/ca.pem")),
        "{r:?}"
    );
    let msg = r.unwrap_err().to_string();
    assert!(msg.contains("RESTACT_COMPILE_CACHE_DIR"), "the refusal names the variable: {msg}");
}

fn a_grant_that_resolves_through_a_symlink_into_the_compile_cache_root_refuses_the_plan() {
    let td = tempfile::tempdir().unwrap();
    let root = td.path().join("cache");
    std::fs::create_dir_all(root.join("tls")).unwrap();
    let real = root.join("tls").join("ca.pem");
    std::fs::write(&real, b"x").unwrap();
    let link = td.path().join("ca-link.pem");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let mut i = inputs(10, StoreInputs::Pg { port: 5432, extra_read: vec![link] }, vec![]);
    i.compile_cache_root = Some(root);
    let r = ConfinePlan::for_worker(&i);
    assert!(
        matches!(r, Err(PlanError::SecretUnderGrant { .. })),
        "a grant that lands inside the root by its target is refused: {r:?}"
    );
}

#[test]
fn d5_is_path_plan_cache_grant_cases() {
    crate::tests::test_support::run_cases!(
        d5_is_a_path_prefix_check_not_a_string_prefix_check,
        a_compile_cache_root_beneath_a_worker_grant_refuses_the_plan,
        a_worker_grant_inside_the_compile_cache_root_refuses_the_plan,
        a_grant_that_resolves_through_a_symlink_into_the_compile_cache_root_refuses_the_plan,
    );
}

fn a_relative_compile_cache_dir_reaches_the_plan_absolute() {
    let i = crate::boot::worker_plan_inputs(Some(6), None, None, Some("relative/cache".into())).unwrap();
    let root = i.compile_cache_root.clone().expect("the root is carried");
    assert!(root.is_absolute() && root.ends_with("relative/cache"), "{root:?}");
    assert!(ConfinePlan::for_worker(&i).is_ok(), "a relative root no longer fails the plan as `not an absolute path`");
}

fn a_secret_file_above_a_grant_is_not_refused() {
    // Only the cache root is a tree: a secret file that merely sits above a grant's path stays valid.
    let r = ConfinePlan::for_worker(&inputs(
        10,
        StoreInputs::Pg { port: 5432, extra_read: vec!["/srv/pg/ca.pem".into()] },
        vec!["/srv".into()],
    ));
    assert!(r.is_ok(), "an ancestor of a grant is refused for the cache root only: {r:?}");
}

#[test]
fn the_worker_plan_grants_no_execute_right() {
    // A worker spawns nothing (the parent compiles), so no grant carries execute and the binary is not granted.
    let plan = ConfinePlan::for_worker(&inputs(10, StoreInputs::Mem, vec![])).unwrap();
    assert!(
        plan.fs.iter().all(|g| !g.exec),
        "no execute right: {:?}",
        plan.fs.iter().filter(|g| g.exec).map(|g| &g.path).collect::<Vec<_>>()
    );
    assert!(!any_grant_covers(&plan, Path::new("/usr/bin/restactd")), "the worker binary is not granted at all");
}

// ---- PG ----

fn pg_worker_connects_only_to_the_url_port_and_reads_etc() {
    let plan =
        ConfinePlan::for_worker(&inputs(10, StoreInputs::Pg { port: 6543, extra_read: vec![] }, vec![])).unwrap();
    assert!(plan.handles_tcp);
    assert_eq!(plan.tcp_connect_ports, vec![6543], "D8: only the URL's port");
    let etc = plan.fs.iter().find(|g| covers(&g.path, Path::new("/etc/resolv.conf"))).expect("resolver files readable");
    assert!(etc.read && !etc.write);
}

fn pg_worker_has_no_write_grant_and_reads_the_tls_paths() {
    let tls = PathBuf::from("/run/secrets/pg-ca.pem");
    let plan =
        ConfinePlan::for_worker(&inputs(10, StoreInputs::Pg { port: 5432, extra_read: vec![tls.clone()] }, vec![]))
            .unwrap();
    assert!(plan.fs.iter().all(|g| !g.write), "no data dir under PG: {:?}", plan.fs);
    let g = plan.fs.iter().find(|g| covers(&g.path, &tls)).expect("sslrootcert readable");
    assert!(g.read && !g.write);
}

#[test]
fn a_relative_compile_file_plan_connects_cases() {
    crate::tests::test_support::run_cases!(
        a_relative_compile_cache_dir_reaches_the_plan_absolute,
        a_secret_file_above_a_grant_is_not_refused,
        pg_worker_connects_only_to_the_url_port_and_reads_etc,
        pg_worker_has_no_write_grant_and_reads_the_tls_paths,
    );
}

fn pg_extra_read_path_over_a_secret_is_refused() {
    let r = ConfinePlan::for_worker(&inputs(
        10,
        StoreInputs::Pg { port: 5432, extra_read: vec!["/run/secrets".into()] },
        vec!["/run/secrets/token".into()],
    ));
    assert!(
        matches!(r, Err(PlanError::SecretUnderGrant { .. })),
        "a TLS read grant over a secrets file is the same exposure: {r:?}"
    );
}

fn a_pg_plan_below_abi_4_has_no_tcp_rules() {
    // The kernel cannot confine TCP before ABI 4; a port rule would make the ruleset refuse to build.
    for abi in [1, 2, 3] {
        let plan =
            ConfinePlan::for_worker(&inputs(abi, StoreInputs::Pg { port: 5432, extra_read: vec![] }, vec![])).unwrap();
        assert!(!plan.handles_tcp && plan.tcp_connect_ports.is_empty(), "abi {abi}: {plan:?}");
        assert!(!plan.describe().split_once(';').unwrap().0.contains("tcp"), "abi {abi}: {}", plan.describe());
    }
    let plan = ConfinePlan::for_worker(&inputs(4, StoreInputs::Pg { port: 5432, extra_read: vec![] }, vec![])).unwrap();
    assert_eq!(plan.tcp_connect_ports, vec![5432]);
}

#[test]
fn a_pg_plan_grants_no_trust_store() {
    // TLS verifies against bundled roots, so a worker reads no system CA directory.
    let plan =
        ConfinePlan::for_worker(&inputs(10, StoreInputs::Pg { port: 5432, extra_read: vec![] }, vec![])).unwrap();
    for g in &plan.fs {
        for dir in ["/etc/ssl", "/etc/pki", "/etc/ca-certificates", "/usr/share/ca-certificates", "/usr/share/pki"] {
            assert!(!covers(&g.path, Path::new(dir)), "{dir} is under {:?}", g.path);
            assert!(!covers(Path::new(dir), &g.path), "{:?} is inside {dir}", g.path);
        }
    }
}

fn pg_inputs_read_the_default_pgpass_only_without_pgpassfile() {
    let env = |vars: &'static [(&'static str, &'static str)]| {
        move |k: &str| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
    };
    let home = || Some(PathBuf::from("/home/svc"));
    let url = "postgres://u@db:5432/d?sslrootcert=/run/secrets/ca.pem";
    let with_home = crate::boot::pg_extra_read(url, None, env(&[]), home);
    assert!(
        with_home.contains(&PathBuf::from("/home/svc/.pgpass"))
            && with_home.contains(&PathBuf::from("/run/secrets/ca.pem")),
        "{with_home:?}"
    );
    let with_file = crate::boot::pg_extra_read(url, None, env(&[("PGPASSFILE", "/run/secrets/pgpass")]), home);
    assert!(
        with_file.contains(&PathBuf::from("/run/secrets/pgpass"))
            && !with_file.contains(&PathBuf::from("/home/svc/.pgpass")),
        "{with_file:?}"
    );
    let empty_file = crate::boot::pg_extra_read(url, None, env(&[("PGPASSFILE", "")]), home);
    assert!(
        empty_file.contains(&PathBuf::from("/home/svc/.pgpass")),
        "sqlx skips an empty PGPASSFILE and reads the default file: {empty_file:?}"
    );
    assert!(
        empty_file.iter().all(|p| !p.as_os_str().is_empty()),
        "an empty PGPASSFILE names no path to grant: {empty_file:?}"
    );
    let relative = crate::boot::pg_extra_read(
        url,
        None,
        env(&[("PGPASSFILE", "rel/pgpass"), ("PGSSLROOTCERT", "ca.pem")]),
        || Some(PathBuf::from("home")),
    );
    assert!(relative.iter().all(|p| p.is_absolute()), "every granted path is absolute: {relative:?}");
    let trust = crate::boot::pg_extra_read(
        url,
        None,
        env(&[("SSL_CERT_FILE", "/etc/ssl/x.pem"), ("SSL_CERT_DIR", "/etc/ssl/certs")]),
        home,
    );
    assert!(
        trust.iter().all(|p| !p.starts_with("/etc/ssl")),
        "the bundled roots need no trust-store variable: {trust:?}"
    );
}

fn pg_inputs_grant_no_default_pgpass_when_a_password_is_already_known() {
    let env = |vars: &'static [(&'static str, &'static str)]| {
        move |k: &str| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
    };
    let pgpass = PathBuf::from("/home/svc/.pgpass");
    let granted = |url: &str, vars: &'static [(&'static str, &'static str)]| {
        crate::boot::pg_extra_read(url, None, env(vars), || Some(PathBuf::from("/home/svc"))).contains(&pgpass)
    };
    assert!(granted("postgres://u@db/d", &[]), "control: no password anywhere, so sqlx reads the default file");
    assert!(!granted("postgres://u:pw@db/d", &[]), "a password in the URL is never looked up");
    assert!(!granted("postgres://u@db/d?password=pw", &[]));
    assert!(!granted("postgres://u@db/d?password=", &[]), "sqlx counts an empty password parameter as set");
    assert!(!granted("postgres://u@db/d", &[("PGPASSWORD", "pw")]));
    assert!(!granted("postgres://u@db/d", &[("PGPASSWORD", "")]), "sqlx counts an empty PGPASSWORD as set");
}

#[test]
fn pg_extra_read_plan_default_cases() {
    crate::tests::test_support::run_cases!(
        pg_extra_read_path_over_a_secret_is_refused,
        a_pg_plan_below_abi_4_has_no_tcp_rules,
        pg_inputs_read_the_default_pgpass_only_without_pgpassfile,
        pg_inputs_grant_no_default_pgpass_when_a_password_is_already_known,
    );
}

fn pg_inputs_take_the_home_directory_sqlx_finds_not_the_home_variable() {
    let env = |vars: &'static [(&'static str, &'static str)]| {
        move |k: &str| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
    };
    for (why, vars) in [("an empty HOME", &[("HOME", "")][..]), ("no HOME", &[][..])] {
        let read = crate::boot::pg_extra_read("postgres://u@db/d", None, env(vars), || Some(PathBuf::from("/pw")));
        assert!(read.contains(&PathBuf::from("/pw/.pgpass")), "{why}: sqlx falls back to the passwd home: {read:?}");
    }
    let read = crate::boot::pg_extra_read("postgres://u@db/d", None, env(&[("HOME", "/x")]), || None);
    assert!(read.iter().all(|p| !p.ends_with(".pgpass")), "no home directory means no file to grant: {read:?}");
    let rel = crate::boot::pg_extra_read("postgres://u@db/d", None, env(&[]), || Some(PathBuf::from("relhome")));
    assert!(rel.iter().all(|p| p.is_absolute()), "a relative home is granted as an absolute path: {rel:?}");
}

// ---- the boot wiring ----

fn boot_hands_the_workers_a_plan_with_no_execute_right() {
    if kernel_abi().is_none() {
        eprintln!("SKIP: Landlock is not available on this kernel");
        return;
    }
    let data = tempfile::tempdir().unwrap();
    let exe = std::env::current_exe().unwrap();
    let plan = crate::boot::plan_worker_confinement(ConfinementMode::Required, data.path().to_str(), None, None)
        .expect("plan")
        .expect("required with Landlock present returns the plan the workers apply");
    assert!(plan.fs.iter().all(|g| !g.exec), "no execute right in the boot's plan");
    assert!(!any_grant_covers(&plan, &exe), "the running binary is not granted: {}", exe.display());
}

// ---- Mem ----

fn mem_worker_has_no_data_grant_and_no_tcp() {
    let plan = ConfinePlan::for_worker(&inputs(10, StoreInputs::Mem, vec![])).unwrap();
    assert!(plan.fs.iter().all(|g| !g.write), "{:?}", plan.fs);
    assert!(plan.handles_tcp && plan.tcp_connect_ports.is_empty());
}

// ---- ABI gating ----

fn rights_turn_on_with_the_abi() {
    let fs = |abi| {
        ConfinePlan::for_worker(&inputs(abi, StoreInputs::Fs { root: "/srv/data/store".into() }, vec![])).unwrap()
    };
    let p1 = fs(1);
    assert!(!p1.handles_tcp && !p1.scope_signal && !p1.scope_abstract_unix, "ABI 1 has FS rules only");
    assert!(p1.fs.iter().any(|g| g.write), "the FS rules still apply on ABI 1 (D3 floor)");
    let p3 = fs(3);
    assert!(!p3.handles_tcp);
    let p4 = fs(4);
    assert!(p4.handles_tcp && !p4.scope_signal);
    let p5 = fs(5);
    assert!(p5.handles_tcp && !p5.scope_signal);
    let p6 = fs(6);
    assert!(p6.handles_tcp && p6.scope_signal && p6.scope_abstract_unix);
    assert_eq!(fs(10).abi, 10);
}

fn describe_names_the_enabled_rights_and_only_those() {
    let d10 = ConfinePlan::for_worker(&inputs(10, StoreInputs::Mem, vec![])).unwrap().describe();
    let d1 = ConfinePlan::for_worker(&inputs(1, StoreInputs::Mem, vec![])).unwrap().describe();
    let rights = |d: &str| d.split_once(';').map_or(d.to_string(), |(r, _)| r.to_string());
    assert!(rights(&d10).contains("tcp") && rights(&d10).contains("signal"), "{d10}");
    assert!(
        !rights(&d1).contains("tcp") && !rights(&d1).contains("signal"),
        "ABI 1 must not claim rights it lacks: {d1}"
    );
}

#[test]
fn pg_inputs_take_workers_data_abi_cases() {
    crate::tests::test_support::run_cases!(
        pg_inputs_take_the_home_directory_sqlx_finds_not_the_home_variable,
        boot_hands_the_workers_a_plan_with_no_execute_right,
        mem_worker_has_no_data_grant_and_no_tcp,
        rights_turn_on_with_the_abi,
        describe_names_the_enabled_rights_and_only_those,
    );
}

fn describe_names_what_stays_open() {
    let plan = |abi, store| ConfinePlan::for_worker(&inputs(abi, store, vec![])).unwrap();
    // Without the socket filter the network residuals are Landlock's alone.
    let d1 = plan(1, StoreInputs::Mem).without_socket_filter().describe();
    assert!(d1.contains("udp open") && d1.contains("tcp open"), "below ABI 4 TCP is open: {d1}");
    let fs6 = plan(6, StoreInputs::Mem).without_socket_filter().describe();
    assert!(
        fs6.contains("udp open") && !fs6.contains("tcp open") && !fs6.contains("per-port"),
        "an Fs/Mem worker has no TCP at ABI 6: {fs6}"
    );
    let pg6 = plan(6, StoreInputs::Pg { port: 5432, extra_read: vec![] }).describe();
    assert!(
        pg6.contains("tcp per-port, any address") && pg6.contains("udp open"),
        "a PG worker's port is not bound to an address: {pg6}"
    );
    assert!(d1.contains("unscoped") && !fs6.contains("unscoped"), "ABI below 6 does not scope signals: {d1} / {fs6}");
}

fn a_filtered_fs_or_mem_line_claims_no_network_reach_and_never_ends_in_an_empty_list() {
    for abi in [1, 6, 9] {
        for store in [StoreInputs::Mem, StoreInputs::Fs { root: "/srv/data/store".into() }] {
            let l = ConfinePlan::for_worker(&inputs(abi, store, vec![])).unwrap().describe();
            assert!(l.contains("no sockets"), "abi {abi}: {l}");
            assert!(
                !l.contains("udp open") && !l.contains("tcp open") && !l.contains("per-port"),
                "the filter refuses every socket, so the line names no network reach (abi {abi}): {l}"
            );
            assert!(
                !l.contains("; )") && !l.contains("()"),
                "an empty residual list leaves no empty half (abi {abi}): {l}"
            );
        }
    }
    let l9 = ConfinePlan::for_worker(&inputs(9, StoreInputs::Mem, vec![])).unwrap().describe();
    let landlock = l9.split("; seccomp").next().unwrap();
    assert!(
        landlock.starts_with("landlock abi 9 or newer (fs") && landlock.ends_with(')') && !landlock.contains(';'),
        "ABI 9 leaves nothing open for a socketless worker: {l9}"
    );
}

fn describe_says_or_newer_at_the_crates_cap() {
    let d = |abi| ConfinePlan::for_worker(&inputs(abi, StoreInputs::Mem, vec![])).unwrap().describe();
    for abi in [9, 10] {
        let capped = d(abi);
        assert!(capped.starts_with("landlock abi 9 or newer (fs"), "{capped}");
        assert!(
            !capped.contains("kernel abi"),
            "the crate cannot tell newer kernels apart, so no kernel number is claimed: {capped}"
        );
    }
    let exact = d(6);
    assert!(exact.starts_with("landlock abi 6 (fs") && !exact.contains("or newer"), "{exact}");
}

fn describe_names_pathname_unix_sockets_as_open_below_abi_9() {
    let d = |abi| ConfinePlan::for_worker(&inputs(abi, StoreInputs::Mem, vec![])).unwrap().describe();
    assert!(d(8).contains("pathname unix sockets open"), "{}", d(8));
    assert!(!d(9).contains("pathname unix sockets"), "ABI 9 handles them: {}", d(9));
}

// ---- the spawner check ----

#[cfg(target_os = "linux")]
#[test]
fn spawner_alive_accepts_only_the_exact_parent() {
    let parent = crate::confine::parent_pid().expect("a parent");
    assert!(crate::confine::spawner_alive(parent), "the recorded spawner is the parent");
    // A live process that is not the parent, such as this one, does not count: only the parent proves the server lives.
    assert!(!crate::confine::spawner_alive(std::process::id()), "a live pid that is not the parent is refused");
    assert!(!crate::confine::spawner_alive(parent.wrapping_add(1_000_003)), "a pid that is not the parent is refused");
}

// ---- the wire and the boot probe's decision ----

fn the_wire_decision_round_trips_and_a_missing_one_is_undecided() {
    use crate::confine::WireConfinement;
    let plan = ConfinePlan::for_worker(&inputs(6, StoreInputs::Fs { root: "/srv/data".into() }, vec![])).unwrap();
    let json = serde_json::to_string(&WireConfinement::Apply(plan.clone())).unwrap();
    let WireConfinement::Apply(back) = serde_json::from_str(&json).unwrap() else { panic!("not an Apply: {json}") };
    assert_eq!((back.abi, back.fs.len(), &back.tcp_connect_ports), (plan.abi, plan.fs.len(), &plan.tcp_connect_ports));
    assert_eq!(
        back.fs.iter().map(|g| (&g.path, g.read, g.write, g.exec)).collect::<Vec<_>>(),
        plan.fs.iter().map(|g| (&g.path, g.read, g.write, g.exec)).collect::<Vec<_>>()
    );
    assert_eq!(serde_json::from_str::<WireConfinement>("\"skip\"").unwrap(), WireConfinement::Skip);
    assert_eq!(
        WireConfinement::default(),
        WireConfinement::Undecided,
        "a request without a decision must not read as `skip`"
    );
}

#[test]
fn describe_names_what_line_newer_pathname_cases() {
    crate::tests::test_support::run_cases!(
        describe_names_what_stays_open,
        a_filtered_fs_or_mem_line_claims_no_network_reach_and_never_ends_in_an_empty_list,
        describe_says_or_newer_at_the_crates_cap,
        describe_names_pathname_unix_sockets_as_open_below_abi_9,
        the_wire_decision_round_trips_and_a_missing_one_is_undecided,
    );
}

fn a_plan_that_does_not_apply_is_decided_by_the_mode() {
    use crate::boot::{decide_after_probe, ConfinementDecision};
    let bad = || Err("the kernel enforced only part of the plan".to_string());
    assert!(
        matches!(decide_after_probe(ConfinementMode::Required, 6, bad()), ConfinementDecision::Refuse { text } if text.contains("RESTACT_WORKER_CONFINEMENT"))
    );
    assert!(
        matches!(decide_after_probe(ConfinementMode::BestEffort, 6, bad()), ConfinementDecision::Unconfined { warning } if warning.contains("unconfined") && warning.starts_with("warning"))
    );
    assert_eq!(decide_after_probe(ConfinementMode::Required, 6, Ok(())), ConfinementDecision::Enforce { abi: 6 });
    assert_eq!(decide_after_probe(ConfinementMode::BestEffort, 6, Ok(())), ConfinementDecision::Enforce { abi: 6 });
    assert_eq!(
        decide_after_probe(ConfinementMode::Off, 6, bad()),
        ConfinementDecision::Off,
        "off never probes, and never refuses"
    );
}

// ---- the real kernel domain ----

const PROBE_ENV: &str = "RESTACT_CONFINE_PROBE";

/// Child half: runs only when the parent test re-execs this binary with the probe environment. It checks that
/// every probe is open before the domain (so a denial is the domain's, not the sandbox's), applies the real plan,
/// then prints `name=allowed|denied` lines the parent asserts on.
#[test]
fn probe_child() {
    let Ok(spec) = std::env::var(PROBE_ENV) else { return };
    let mut f = spec.split('|');
    let (data, canary, db_port, other_port, store) = (
        f.next().unwrap(),
        f.next().unwrap(),
        f.next().unwrap().parse::<u16>().unwrap(),
        f.next().unwrap().parse::<u16>().unwrap(),
        f.next().unwrap(),
    );
    // An optional sixth field clamps the ABI, so a kernel with every right can still run the older-ABI plan shape.
    let clamp = f.next().map_or(u32::MAX, |c| c.parse::<u32>().unwrap());
    let abi = kernel_abi().expect("the parent only spawns a probe when Landlock is present").min(clamp);
    let ppid = rustix::process::getppid().expect("ppid").as_raw_nonzero().get() as u32;
    let probes = |tag: &str| {
        let environ = std::fs::read(format!("/proc/{ppid}/environ")).is_ok();
        let maps = std::fs::read(format!("/proc/{ppid}/maps")).is_ok();
        // `mem` needs ptrace attach, which Yama may refuse even before the domain; the parent test says so.
        let mem = std::fs::File::open(format!("/proc/{ppid}/mem")).is_ok();
        let fd = (0..3).any(|n| std::fs::read_link(format!("/proc/{ppid}/fd/{n}")).is_ok());
        let can = std::fs::read(canary).is_ok();
        let cmdline = std::fs::read(format!("/proc/{ppid}/cmdline")).is_ok();
        let status = std::fs::read(format!("/proc/{ppid}/status")).is_ok();
        let self_status = std::fs::read("/proc/self/status").is_ok();
        // Under the full plan the filter refuses the new process first; `landlock_alone_still_refuses_a_program_file`
        // covers the execute right on its own.
        let exec = match ["/bin/true", "/usr/bin/true"].iter().find(|p| Path::new(p).exists()) {
            None => "missing",
            Some(p) => match std::process::Command::new(p).status() {
                Ok(_) => "allowed",
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => "denied",
                Err(_) => "failed",
            },
        };
        let kill = rustix::process::test_kill_process(rustix::process::getppid().unwrap()).is_ok();
        let tcp = |p: u16| std::net::TcpStream::connect(("127.0.0.1", p)).is_ok();
        let (db, other) = (tcp(db_port), tcp(other_port));
        let w = std::fs::write(Path::new(data).join("w.tmp"), b"x")
            .and_then(|_| std::fs::rename(Path::new(data).join("w.tmp"), Path::new(data).join("w")))
            .is_ok();
        let r = std::fs::read(Path::new(data).join("w")).is_ok();
        println!("{tag}:exec={exec}");
        for (n, v) in [
            ("environ", environ),
            ("maps", maps),
            ("mem", mem),
            ("fd", fd),
            ("cmdline", cmdline),
            ("status", status),
            ("self_status", self_status),
            ("canary", can),
            ("kill", kill),
            ("tcp_db", db),
            ("tcp_other", other),
            ("data_write", w),
            ("data_read", r),
        ] {
            println!("{tag}:{n}={}", if v { "allowed" } else { "denied" });
        }
    };
    probes("before");
    let plan = ConfinePlan::for_worker(&PlanInputs {
        abi,
        store: if store == "fs" {
            StoreInputs::Fs { root: PathBuf::from(data) }
        } else {
            StoreInputs::Pg { port: db_port, extra_read: vec![] }
        },
        compile_cache_root: None,
        withheld: vec![],
    })
    .expect("plan");
    plan.apply().expect("apply the real domain");
    probes("after");
    println!("PROBE-DONE abi={abi}");
}

/// Kills and reaps its child on drop, so a failed assertion or a hang leaves no process behind.
struct Reaped(std::process::Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Runs `cmd` to completion within 30 s, killing and reaping it past that; returns its stdout and stderr.
fn output_within_deadline(mut cmd: std::process::Command) -> (String, String) {
    use std::io::Read;
    let mut child = Reaped(
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn the probe child"),
    );
    let (out, err) = (child.0.stdout.take().unwrap(), child.0.stderr.take().unwrap());
    let (otx, orx) = std::sync::mpsc::channel::<String>();
    let (etx, erx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = std::io::BufReader::new(out).read_to_string(&mut s);
        let _ = otx.send(s);
    });
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = std::io::BufReader::new(err).read_to_string(&mut s);
        let _ = etx.send(s);
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while child.0.try_wait().unwrap().is_none() {
        assert!(std::time::Instant::now() < deadline, "the probe child did not finish within 30 s");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let recv =
        |rx: std::sync::mpsc::Receiver<String>| rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap_or_default();
    (recv(orx), recv(erx))
}

fn run_probe(spec: &str) -> std::collections::BTreeMap<String, String> {
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "tests::confine_tests::probe_child", "--nocapture", "--test-threads=1"]).env(PROBE_ENV, spec);
    let (text, err) = output_within_deadline(cmd);
    assert!(text.contains("PROBE-DONE"), "the probe child did not finish; stdout: {text}\nstderr: {err}");
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| {
            (k.rsplit(' ').next().unwrap_or(k).to_string(), v.split_whitespace().next().unwrap_or("").to_string())
        })
        .collect()
}

/// One probe run per store kind: an Fs worker keeps its data dir and no TCP; a PG worker keeps only the URL's
/// port (and has no data dir to write).
fn confined_probe(store: &str) {
    let Some(abi) = kernel_abi() else {
        eprintln!("SKIP: Landlock is not available on this kernel (landlock_create_ruleset VERSION failed)");
        return;
    };
    let data = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let canary = outside.path().join("canary");
    std::fs::write(&canary, b"secret").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&canary, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let db = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (db_port, other_port) = (db.local_addr().unwrap().port(), other.local_addr().unwrap().port());
    let r = run_probe(&format!("{}|{}|{db_port}|{other_port}|{store}", data.path().display(), canary.display()));
    // Every probe must be open beforehand, else a denial proves nothing.
    for k in [
        "environ",
        "maps",
        "fd",
        "cmdline",
        "status",
        "self_status",
        "canary",
        "kill",
        "tcp_db",
        "tcp_other",
        "data_write",
        "data_read",
    ] {
        assert_eq!(r[&format!("before:{k}")], "allowed", "baseline {k} must be open before the domain");
    }
    // `mem` needs ptrace attach, which Yama refuses outside a descendant when ptrace_scope >= 1, before any domain:
    // its baseline is only meaningful at 0, and the after-check below stays either way.
    if std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope").map_or(true, |v| v.trim() == "0") {
        assert_eq!(r["before:mem"], "allowed", "baseline mem must be open before the domain");
    } else {
        eprintln!("note: Yama ptrace_scope >= 1, so the `mem` cell is weak here (denied before the domain too)");
    }
    for k in ["environ", "maps", "mem", "fd", "cmdline", "status"] {
        assert_eq!(r[&format!("after:{k}")], "denied", "a confined child must not reach the parent's /proc/<ppid>/{k}");
    }
    assert_eq!(r["after:self_status"], "allowed", "the child's own /proc/self stays readable");
    // The probe needs a `true` binary to prove the exec baseline; a host without one proves nothing about the denial.
    if r["before:exec"] == "missing" {
        eprintln!("note: no /bin/true on this host, so the exec cell is skipped");
    } else {
        assert_eq!(r["before:exec"], "allowed", "baseline: the child can run a program before the domain");
        assert_eq!(r["after:exec"], "denied", "a confined child can start no program");
    }
    assert_eq!(r["after:canary"], "denied", "a 0600 file outside the grants is unreadable");
    if abi >= 6 {
        assert_eq!(r["after:kill"], "denied", "ABI 6 scope: no signalling the parent");
    }
    if store == "fs" {
        assert_eq!(r["after:data_write"], "allowed", "the data dir stays writable (create, write, rename)");
        assert_eq!(r["after:data_read"], "allowed", "the data dir stays readable");
        if abi >= 4 {
            assert_eq!(r["after:tcp_db"], "denied", "D8: an Fs worker has no TCP at all");
            assert_eq!(r["after:tcp_other"], "denied");
        }
    } else {
        assert_eq!(r["after:data_write"], "denied", "a PG worker has no data dir to write");
        if abi >= 4 {
            assert_eq!(r["after:tcp_other"], "denied", "TCP to a port other than the database's is refused");
            assert_eq!(r["after:tcp_db"], "allowed", "the database port stays reachable");
        }
    }
}

fn a_confined_fs_child_loses_the_parents_secrets_and_keeps_its_data_dir() {
    confined_probe("fs");
}

fn a_confined_pg_child_loses_the_parents_secrets_and_reaches_only_the_db_port() {
    confined_probe("pg");
}

/// A PG-shaped plan clamped to ABI 3 has no TCP rules and so applies; a port rule without the right handled
/// would be refused by the kernel crate when the ruleset is built.
fn a_pg_plan_clamped_to_abi_3_applies() {
    let Some(abi) = kernel_abi() else {
        eprintln!("SKIP: Landlock is not available on this kernel");
        return;
    };
    if abi < 3 {
        eprintln!("SKIP: the kernel's Landlock ABI is {abi}, below 3");
        return;
    }
    let data = tempfile::tempdir().unwrap();
    let canary = data.path().join("canary");
    std::fs::write(&canary, b"x").unwrap();
    let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let other_port = other.local_addr().unwrap().port();
    let r = run_probe(&format!("{}|{}|5432|{other_port}|pg|3", data.path().display(), canary.display()));
    assert_eq!(r["after:tcp_other"], "allowed", "ABI 3 cannot confine TCP, so a connect still works");
    assert_eq!(r["after:data_write"], "denied", "the filesystem rules still apply at ABI 3");
}

#[test]
fn a_plan_apply_child_loses_clamped_cases() {
    crate::tests::test_support::run_cases!(
        a_plan_that_does_not_apply_is_decided_by_the_mode,
        a_confined_fs_child_loses_the_parents_secrets_and_keeps_its_data_dir,
        a_confined_pg_child_loses_the_parents_secrets_and_reaches_only_the_db_port,
        a_pg_plan_clamped_to_abi_3_applies,
    );
}

const HOLD_ENV: &str = "RESTACT_CONFINE_HOLD";
const PEER_ENV: &str = "RESTACT_CONFINE_PEER";

fn confine_self_with_a_mem_plan() {
    let abi = kernel_abi().expect("the parent only spawns a child when Landlock is present");
    ConfinePlan::for_worker(&PlanInputs { abi, store: StoreInputs::Mem, compile_cache_root: None, withheld: vec![] })
        .expect("plan")
        .apply()
        .expect("apply the real domain");
}

/// Holder half: confines itself, announces its pid and waits for stdin to close.
#[test]
fn holder_child() {
    if std::env::var(HOLD_ENV).is_err() {
        return;
    }
    confine_self_with_a_mem_plan();
    println!("HOLD-READY {}", std::process::id());
    let mut sink = Vec::new();
    let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut sink);
}

/// Peer half: reads the holder's environ before and after confining itself.
#[test]
fn peer_child() {
    let Ok(pid) = std::env::var(PEER_ENV) else { return };
    let read = || std::fs::read(format!("/proc/{pid}/environ")).is_ok();
    println!("peer:before={}", if read() { "allowed" } else { "denied" });
    confine_self_with_a_mem_plan();
    println!("peer:after={}", if read() { "allowed" } else { "denied" });
    println!("PROBE-DONE");
}

/// Two workers, each in its own domain: neither can read the other's `environ`, so one escaped worker does not
/// reach a sibling's secrets (the parent's key arrives by environment).
fn a_confined_worker_cannot_read_a_sibling_workers_environ() {
    use std::io::BufRead;
    if kernel_abi().is_none() {
        eprintln!("SKIP: Landlock is not available on this kernel");
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let mut holder = Reaped(
        std::process::Command::new(&exe)
            .args(["--exact", "tests::confine_tests::holder_child", "--nocapture", "--test-threads=1"])
            .env(HOLD_ENV, "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn the holder"),
    );
    // The holder's stdout is read on a thread so a holder that never announces itself times out instead of hanging.
    let out = holder.0.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
            // libtest prints "test <name> ... " before the test's own output, so the marker is not at the line start.
            if let Some((_, p)) = line.trim().split_once("HOLD-READY ") {
                let _ = tx.send(p.to_string());
                return;
            }
        }
    });
    let pid = rx.recv_timeout(std::time::Duration::from_secs(15)).expect("the holder announced its pid within 15 s");
    let mut peer = Reaped(
        std::process::Command::new(&exe)
            .args(["--exact", "tests::confine_tests::peer_child", "--nocapture", "--test-threads=1"])
            .env(PEER_ENV, &pid)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("run the peer"),
    );
    let peer_out = peer.0.stdout.take().unwrap();
    let peer_err = peer.0.stderr.take().unwrap();
    let (otx, orx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = std::io::Read::read_to_string(&mut std::io::BufReader::new(peer_out), &mut s);
        let _ = otx.send(s);
    });
    let (etx, erx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = std::io::Read::read_to_string(&mut std::io::BufReader::new(peer_err), &mut s);
        let _ = etx.send(s);
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while peer.0.try_wait().unwrap().is_none() {
        assert!(std::time::Instant::now() < deadline, "the peer did not finish within 30 s");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let text = orx.recv_timeout(std::time::Duration::from_secs(5)).unwrap_or_default();
    let err = erx.recv_timeout(std::time::Duration::from_secs(5)).unwrap_or_default();
    assert!(text.contains("PROBE-DONE"), "the peer did not finish; stdout: {text}\nstderr: {err}");
    assert!(text.contains("peer:before=allowed"), "baseline: an unconfined process reads the holder's environ; {text}");
    assert!(
        text.contains("peer:after=denied"),
        "a process in its own domain must not read a sibling domain's environ; {text}"
    );
}

// ---- the socket filter (seccomp) ----
//
// `ConfinePlan::apply` installs the filter after the Landlock domain, its rules chosen by the plan's store kind: an
// Fs (or Mem) worker may create no AF_INET/AF_INET6 socket; a PG worker may create TCP and UDP sockets, AF_UNIX
// sockets and whatever name resolution needs, and nothing else. A refusal is EACCES or EPERM, never a kill.
//
// `io_uring_setup` is not probed here: rustix declares it `unsafe` and the workspace forbids `unsafe`, so the
// refusal of the three io_uring calls is left to the implementer's own rule-table test.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod socket_filter {
    use super::*;
    use rustix::net::{AddressFamily, Protocol, SocketFlags, SocketType};
    use std::collections::BTreeMap;

    const SOCK_ENV: &str = "RESTACT_CONFINE_SOCK_PROBE";
    const EPERM: i32 = 1;
    const EACCES: i32 = 13;

    /// `(name, family, type, protocol, flags)`; protocol 0 is the family's default.
    type Cell = (&'static str, u16, u32, u32, bool);

    const CELLS: &[Cell] = &[
        ("inet_tcp", 2, 1, 0, false),
        ("inet_tcp_ipproto_tcp", 2, 1, 6, false),
        ("inet6_tcp", 10, 1, 0, false),
        ("inet_udp", 2, 2, 0, false),
        ("inet_udp_ipproto_udp", 2, 2, 17, false),
        ("inet6_udp", 10, 2, 0, false),
        ("unix_stream", 1, 1, 0, false),
        ("unix_dgram", 1, 2, 0, false),
        ("inet_tcp_nonblock_cloexec", 2, 1, 0, true),
        ("inet_mptcp", 2, 1, 262, false),
        ("inet6_mptcp", 10, 1, 262, false),
        ("inet_mptcp_nonblock_cloexec", 2, 1, 262, true),
        ("inet_sctp", 2, 1, 132, false),
        ("inet_sctp_seqpacket", 2, 5, 132, false),
        ("inet_stream_with_udp_protocol", 2, 1, 17, false),
        ("inet_dgram_with_tcp_protocol", 2, 2, 6, false),
        ("inet_raw", 2, 3, 1, false),
        ("packet", 17, 3, 768, false),
        ("netlink_audit", 16, 3, 9, false),
        ("vsock", 40, 1, 0, false),
        ("alg", 38, 5, 0, false),
    ];

    fn try_socket(c: &Cell) -> String {
        let proto = std::num::NonZeroU32::new(c.3).map(Protocol::from_raw);
        let flags = if c.4 { SocketFlags::NONBLOCK | SocketFlags::CLOEXEC } else { SocketFlags::empty() };
        match rustix::net::socket_with(AddressFamily::from_raw(c.1), SocketType::from_raw(c.2), flags, proto) {
            Ok(_) => "ok".into(),
            Err(e) if e.raw_os_error() == EACCES || e.raw_os_error() == EPERM => "denied".into(),
            Err(e) => format!("errno{}", e.raw_os_error()),
        }
    }

    fn status_field(name: &str) -> String {
        let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        s.lines().find_map(|l| l.strip_prefix(name)).map(|v| v.trim().to_string()).unwrap_or_else(|| "?".into())
    }

    /// Child half: the same cells before and after the real plan is applied, one `tag:name=class` line each.
    #[test]
    fn socket_probe_child() {
        let Ok(store) = std::env::var(SOCK_ENV) else { return };
        let abi = kernel_abi().expect("the parent only spawns a probe when Landlock is present");
        let data = tempfile::tempdir().unwrap();
        let report = |tag: &str| {
            for c in CELLS {
                println!("{tag}:{}={}", c.0, try_socket(c));
            }
            println!("{tag}:seccomp={}", status_field("Seccomp:"));
            println!("{tag}:no_new_privs={}", status_field("NoNewPrivs:"));
            let resolved = std::net::ToSocketAddrs::to_socket_addrs(&("localhost", 80))
                .map(|mut a| a.next().is_some())
                .unwrap_or(false);
            println!("{tag}:resolve_localhost={}", if resolved { "ok" } else { "failed" });
        };
        report("before");
        let store = if store == "fs" {
            StoreInputs::Fs { root: data.path().to_path_buf() }
        } else {
            StoreInputs::Pg { port: 5432, extra_read: vec![] }
        };
        ConfinePlan::for_worker(&PlanInputs { abi, store, compile_cache_root: None, withheld: vec![] })
            .expect("plan")
            .apply()
            .expect("apply the real plan and its socket filter");
        report("after");
        println!("PROBE-DONE");
    }

    fn run_socket_probe(store: &str) -> Option<BTreeMap<String, String>> {
        if kernel_abi().is_none() {
            eprintln!("SKIP: Landlock is not available on this kernel");
            return None;
        }
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "tests::confine_tests::socket_filter::socket_probe_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(SOCK_ENV, store);
        let (text, err) = super::output_within_deadline(cmd);
        assert!(text.contains("PROBE-DONE"), "the socket probe child did not finish; stdout: {text}\nstderr: {err}");
        Some(
            text.lines()
                .filter_map(|l| l.split_once('='))
                .map(|(k, v)| (k.rsplit(' ').next().unwrap_or(k).to_string(), v.trim().to_string()))
                .collect(),
        )
    }

    fn assert_denied(r: &BTreeMap<String, String>, names: &[&str], why: &str) {
        for n in names {
            assert_eq!(
                r[&format!("after:{n}")],
                "denied",
                "{why}: socket cell `{n}` must be refused with EACCES or EPERM (before: {})",
                r[&format!("before:{n}")]
            );
        }
    }

    /// An allowed cell is checked only where the sandbox itself offers it (IPv6 may be off), so a refusal is the
    /// filter's.
    fn assert_allowed(r: &BTreeMap<String, String>, names: &[&str], why: &str) {
        for n in names {
            if r[&format!("before:{n}")] != "ok" {
                eprintln!(
                    "note: `{n}` is not creatable even before the filter here ({}); not asserted",
                    r[&format!("before:{n}")]
                );
                continue;
            }
            assert_eq!(r[&format!("after:{n}")], "ok", "{why}: socket cell `{n}` must stay creatable");
        }
    }

    fn the_filter_is_installed_after_the_plan_applies() {
        for store in ["fs", "pg"] {
            let Some(r) = run_socket_probe(store) else { return };
            assert_eq!(r["before:seccomp"], "0", "baseline: no filter before the plan ({store})");
            assert_eq!(
                r["after:seccomp"], "2",
                "{store}: a seccomp filter is installed (mode 2) once the plan is applied"
            );
            assert_eq!(r["after:no_new_privs"], "1", "{store}: the filter needs no_new_privs");
        }
    }

    fn an_fs_worker_may_create_no_inet_socket_of_any_kind() {
        let Some(r) = run_socket_probe("fs") else { return };
        // The denials below prove the filter only where the sandbox itself still offers the sockets.
        for n in ["inet_tcp", "inet_udp"] {
            if r[&format!("before:{n}")] != "ok" {
                eprintln!(
                    "SKIP: `{n}` is not creatable even before the filter here ({}), so a refusal would prove nothing",
                    r[&format!("before:{n}")]
                );
                return;
            }
        }
        assert_denied(
            &r,
            &[
                "inet_tcp",
                "inet_tcp_ipproto_tcp",
                "inet6_tcp",
                "inet_udp",
                "inet_udp_ipproto_udp",
                "inet6_udp",
                "inet_tcp_nonblock_cloexec",
            ],
            "an Fs worker has no network, UDP included",
        );
        assert_denied(
            &r,
            &["inet_mptcp", "inet6_mptcp", "inet_mptcp_nonblock_cloexec", "inet_sctp", "inet_sctp_seqpacket"],
            "MPTCP and SCTP are not covered by Landlock's TCP rules",
        );
    }

    #[test]
    fn the_filter_installed_worker_cases() {
        crate::tests::test_support::run_cases!(
            the_filter_is_installed_after_the_plan_applies,
            an_fs_worker_may_create_no_inet_socket_of_any_kind,
        );
    }

    fn a_pg_worker_keeps_tcp_udp_and_unix_sockets() {
        let Some(r) = run_socket_probe("pg") else { return };
        assert_allowed(
            &r,
            &[
                "inet_tcp",
                "inet_tcp_ipproto_tcp",
                "inet6_tcp",
                "inet_udp",
                "inet_udp_ipproto_udp",
                "inet6_udp",
                "unix_stream",
                "unix_dgram",
                "inet_tcp_nonblock_cloexec",
            ],
            "a PG worker reaches the database and DNS",
        );
    }

    fn a_pg_worker_is_refused_every_other_protocol_and_family() {
        let Some(r) = run_socket_probe("pg") else { return };
        assert_denied(
            &r,
            &["inet_mptcp", "inet6_mptcp", "inet_mptcp_nonblock_cloexec", "inet_sctp", "inet_sctp_seqpacket"],
            "MPTCP and SCTP slip past Landlock",
        );
        assert_denied(
            &r,
            &["inet_stream_with_udp_protocol", "inet_dgram_with_tcp_protocol"],
            "a protocol that does not match the socket type is not TCP or UDP",
        );
        // Raw and packet sockets are also refused by the kernel to an unprivileged process, so these two only
        // pin that the filter does not turn the refusal into something else.
        assert_denied(&r, &["inet_raw", "packet", "netlink_audit", "vsock", "alg"], "other families and raw sockets");
    }

    /// Whether glibc's `getaddrinfo` needs a netlink socket is measured here: a PG worker must still resolve
    /// `localhost`, so if it does the filter admits `AF_NETLINK`/`NETLINK_ROUTE` (and only that).
    fn a_pg_worker_still_resolves_localhost() {
        let Some(r) = run_socket_probe("pg") else { return };
        assert_eq!(r["before:resolve_localhost"], "ok", "baseline: this sandbox resolves localhost");
        assert_eq!(r["after:resolve_localhost"], "ok", "the filter must leave name resolution working");
    }

    #[test]
    fn a_pg_worker_keeps_refused_still_cases() {
        crate::tests::test_support::run_cases!(
            a_pg_worker_keeps_tcp_udp_and_unix_sockets,
            a_pg_worker_is_refused_every_other_protocol_and_family,
            a_pg_worker_still_resolves_localhost,
        );
    }

    // ---- processes: the same filter refuses exec, new processes and ptrace ----
    //
    // Without `unsafe` a test can reach `execve` (`CommandExt::exec`) and process creation (`Command`), and no more:
    // `execveat`, `fork`, `clone3` and `ptrace` are left to the rule-table tests in `confine/socket_filter.rs`.

    const PROC_ENV: &str = "RESTACT_CONFINE_PROC_PROBE";
    /// The exit code of the program the memfd cell runs, so its run is not mistaken for the probe's own exit.
    const RAN: i32 = 42;

    /// A static program that only exits with [`RAN`]. It names no loader, whose own exec Landlock would refuse, so
    /// what stops it is the filter.
    fn exit_program() -> Vec<u8> {
        #[cfg(target_arch = "x86_64")]
        let (machine, code): (u16, &[u8]) = (62, &[0xbf, RAN as u8, 0, 0, 0, 0xb8, 60, 0, 0, 0, 0x0f, 0x05]);
        // mov x0, #42; mov x8, #93; svc #0
        #[cfg(target_arch = "aarch64")]
        let (machine, code): (u16, &[u8]) =
            (183, &[0x40, 0x05, 0x80, 0xd2, 0xa8, 0x0b, 0x80, 0xd2, 0x01, 0x00, 0x00, 0xd4]);
        let (base, headers) = (0x40_0000u64, 64 + 56u64);
        let len = headers + code.len() as u64;
        let mut elf = b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0".to_vec();
        for half in [2, machine] {
            elf.extend(half.to_le_bytes());
        }
        elf.extend(1u32.to_le_bytes());
        for word in [base + headers, 64, 0] {
            elf.extend(word.to_le_bytes());
        }
        elf.extend(0u32.to_le_bytes());
        for half in [64u16, 56, 1, 0, 0, 0] {
            elf.extend(half.to_le_bytes());
        }
        // One segment: the whole file, readable and executable.
        for word in [1u32, 5] {
            elf.extend(word.to_le_bytes());
        }
        for word in [0, base, base, len, len, 0x1_0000] {
            elf.extend(word.to_le_bytes());
        }
        elf.extend(code);
        elf
    }

    fn io_class(e: &std::io::Error) -> String {
        match e.raw_os_error() {
            Some(EACCES) => "denied".into(),
            Some(n) => format!("errno{n}"),
            None => format!("{:?}", e.kind()),
        }
    }

    /// Child half: `<plan>|<cell>`, where the plan is `full` or `landlock` (the same plan without the filter).
    #[test]
    fn process_probe_child() {
        use std::os::{fd::AsRawFd, unix::process::CommandExt};
        let Ok(spec) = std::env::var(PROC_ENV) else { return };
        let (which, cell) = spec.split_once('|').unwrap();
        // Asked for by name, so `vm.memfd_noexec=1` does not make it non-executable; a kernel before 6.3 has no such flag.
        let memfd = [rustix::fs::MemfdFlags::EXEC, rustix::fs::MemfdFlags::empty()]
            .into_iter()
            .find_map(|flags| rustix::fs::memfd_create("restact-probe", flags).ok());
        if let Some(memfd) = &memfd {
            rustix::io::write(memfd, &exit_program()).expect("write the program");
        }
        let plan = ConfinePlan::for_worker(&PlanInputs {
            abi: kernel_abi().expect("the parent only spawns a probe when Landlock is present"),
            store: StoreInputs::Mem,
            compile_cache_root: None,
            withheld: vec![],
        })
        .expect("plan");
        let plan = if which == "full" { plan } else { plan.without_socket_filter() };
        plan.apply().expect("apply the plan");
        let got = match cell {
            // Returns only when the kernel refused it; otherwise this process becomes the program.
            "exec_memfd" => match &memfd {
                None => "no-memfd".into(),
                Some(m) => io_class(&std::process::Command::new(format!("/proc/self/fd/{}", m.as_raw_fd())).exec()),
            },
            "exec_path" => io_class(&std::process::Command::new("/bin/true").exec()),
            // The new process fails at its working directory, before its exec: ENOENT shows that it was made, and the
            // refusal of its exec cannot stand in for a refusal to make it.
            "new_process" => match std::process::Command::new("/bin/true").current_dir("/nonexistent").status() {
                Ok(_) => "ran".into(),
                Err(e) => io_class(&e),
            },
            "threads" => {
                let plain = std::thread::spawn(|| 1).join().unwrap();
                let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
                let pooled = rt.block_on(async { tokio::task::spawn_blocking(|| 2).await.unwrap() });
                format!("{}", plain + pooled)
            }
            other => panic!("no cell {other}"),
        };
        println!("PROC-PROBE:{got}:");
    }

    /// What the cell printed, or `exit<code>` when the probe became another program; `None` skips.
    fn process_cell(plan: &str, cell: &str) -> Option<String> {
        if kernel_abi().is_none() {
            eprintln!("SKIP: Landlock is not available on this kernel");
            return None;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::confine_tests::socket_filter::process_probe_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(PROC_ENV, format!("{plan}|{cell}"))
            .output()
            .expect("run the process probe");
        let text = String::from_utf8_lossy(&out.stdout);
        Some(match text.split_once("PROC-PROBE:").and_then(|(_, r)| r.split_once(':')) {
            Some((got, _)) => got.to_string(),
            None => format!("exit{:?} {}", out.status.code(), String::from_utf8_lossy(&out.stderr)),
        })
    }

    fn a_confined_worker_cannot_run_a_program_from_a_memfd() {
        let Some(landlock_only) = process_cell("landlock", "exec_memfd") else { return };
        // With vm.memfd_noexec=2 the host refuses it for everyone, so a refusal under the filter would prove nothing.
        if landlock_only == "denied" || landlock_only == "no-memfd" {
            eprintln!("SKIP: this host runs no memfd even without the filter ({landlock_only})");
            return;
        }
        assert!(
            landlock_only.starts_with(&format!("exit{:?}", Some(RAN))),
            "baseline: Landlock alone lets the memfd program run: {landlock_only}"
        );
        assert_eq!(process_cell("full", "exec_memfd").unwrap(), "denied");
    }

    fn landlock_alone_still_refuses_a_program_file() {
        let Some(got) = process_cell("landlock", "exec_path") else { return };
        if got == "errno2" {
            eprintln!("SKIP: no /bin/true on this host");
            return;
        }
        assert_eq!(got, "denied", "the plan carries no execute right, whatever the filter does");
        assert_eq!(process_cell("full", "exec_path").unwrap(), "denied");
    }

    fn a_confined_worker_cannot_start_a_process() {
        let Some(landlock_only) = process_cell("landlock", "new_process") else { return };
        assert_eq!(landlock_only, "errno2", "baseline: without the filter the process is made and finds no directory");
        assert_eq!(process_cell("full", "new_process").unwrap(), "denied");
    }

    fn a_confined_worker_still_starts_threads() {
        let Some(got) = process_cell("full", "threads") else { return };
        assert_eq!(got, "3", "a plain thread and tokio's worker and blocking threads all start");
    }

    #[test]
    fn a_confined_worker_runs_no_other_program_cases() {
        crate::tests::test_support::run_cases!(
            a_confined_worker_cannot_run_a_program_from_a_memfd,
            landlock_alone_still_refuses_a_program_file,
            a_confined_worker_cannot_start_a_process,
            a_confined_worker_still_starts_threads,
        );
    }
}

fn the_worker_plan_reads_only_its_own_procfs() {
    // The workers share one plan, and `/proc/self` resolves to whichever worker applies it.
    let plan = ConfinePlan::for_worker(&inputs(10, StoreInputs::Mem, vec![])).unwrap();
    assert!(
        !plan.fs.iter().any(|g| g.path == Path::new("/proc") || Path::new("/proc").starts_with(&g.path)),
        "no grant is or covers /proc: {:?}",
        plan.fs
    );
    for g in plan.fs.iter().filter(|g| g.path.starts_with("/proc")) {
        assert!(
            g.path == Path::new("/proc/self") && g.read && !g.write && !g.exec,
            "only /proc/self, read-only: {g:?}"
        );
    }
}

/// A rig that points a `ProcessExecutor` at the real binary spawns real workers, and a worker refuses a request with
/// no confinement decision. So every source that calls `set_exe` also calls `set_confinement`; this names the one
/// that forgot, where the refusal alone would only fail its cells.
fn every_rig_that_spawns_the_real_worker_decides_its_confinement() {
    // Built at run time so this file is not itself a match.
    let (exe, conf) = (format!(".set_{}(", "exe"), format!(".set_{}(", "confinement"));
    let mut missing = Vec::new();
    let mut dirs = vec![std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src")];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let src = std::fs::read_to_string(&path).unwrap();
                if src.contains(&exe) && !src.contains(&conf) {
                    missing.push(path.display().to_string());
                }
            }
        }
    }
    missing.sort();
    assert!(missing.is_empty(), "these call set_exe but never set_confinement, so their workers refuse to serve; add `pe.set_confinement(None)` (or a plan) next to set_exe: {missing:?}");
}

#[test]
fn a_confined_worker_plan_spawns_cases() {
    crate::tests::test_support::run_cases!(
        a_confined_worker_cannot_read_a_sibling_workers_environ,
        the_worker_plan_reads_only_its_own_procfs,
        every_rig_that_spawns_the_real_worker_decides_its_confinement,
    );
}
