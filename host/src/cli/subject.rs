//! `restactd subject refuse | allow | list` (ADR-0225 D1): the operator's list of refused subjects. It needs the
//! store and no server, bearer or authentication setting.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use super::checkpoint::{check_offline_root, data_dir, fail, shown};
use super::healthcheck::Failure;
use super::reown::out_line;
use super::SubjectCmd;
use crate::datadir_lock::{one_line, FlockProbe};
use crate::refused_subjects::{check_name, check_note, file, Full, List, MAX_NAMES};
use crate::store::{FsStore, Store};

/// Every `restactd subject: ` line on stderr: a note, a refusal or a failure.
fn note(msg: &str) {
    eprintln!("restactd subject: {msg}");
}

fn out(line: &str) -> Result<(), Failure> {
    out_line(line).map_err(|m| fail(1, m))
}

/// A line about a change that is already stored, so that a failed print is not read as a change that failed.
fn out_stored(change: &str, line: &str) -> Result<(), Failure> {
    out_line(line).map_err(|m| fail(1, format!("{change} is stored, but {m}")))
}

/// Where the list is.
enum Target {
    Fs(PathBuf),
    #[cfg(feature = "postgres")]
    Pg(crate::pg::refused::Table),
}

pub(super) fn run(command: SubjectCmd) -> ExitCode {
    match execute(command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(f) => {
            note(&one_line(&f.msg));
            ExitCode::from(f.code)
        }
    }
}

fn execute(command: SubjectCmd) -> Result<(), Failure> {
    // The values first, so that a bad one opens nothing.
    let bad = |why: &str| fail(2, why);
    match &command {
        SubjectCmd::Refuse { name, note } => {
            check_name(name).map_err(bad)?;
            if let Some(text) = note {
                check_note(text).map_err(bad)?;
            }
        }
        SubjectCmd::Allow { name } => check_name(name).map_err(bad)?,
        SubjectCmd::List => {}
    }
    let target = open()?;
    match command {
        SubjectCmd::Refuse { name, note } => refuse(&target, &name, note.as_deref()),
        SubjectCmd::Allow { name } => allow(&target, &name),
        SubjectCmd::List => list(&target),
    }
}

fn open() -> Result<Target, Failure> {
    if crate::env_opt("RESTACT_DATABASE_URL").is_some() {
        return open_pg();
    }
    let dir = data_dir("keep the list in", false)?;
    check_offline_root(&dir, "running subject", "subject")?;
    check_user(&dir)?;
    Ok(Target::Fs(dir))
}

/// A file written by another user can be one the server cannot read, so this is checked before anything is made.
fn check_user(dir: &Path) -> Result<(), Failure> {
    let root = crate::store::fs_store_root(dir);
    let owner =
        std::fs::metadata(&root).map_err(|e| fail(1, format!("cannot read the store at {}: {e}", shown(dir))))?.uid();
    let effective = rustix::process::geteuid().as_raw();
    if same_user(effective, owner) {
        return Ok(());
    }
    Err(fail(
        2,
        format!(
            "the store at {} belongs to user {owner} and this command runs as user {effective}; run it as the user \
             the server runs as (in a container, `docker exec -u {owner}`)",
            shown(dir)
        ),
    ))
}

fn same_user(effective: u32, owner: u32) -> bool {
    effective == owner
}

#[cfg(feature = "postgres")]
fn open_pg() -> Result<Target, Failure> {
    let url = crate::env_opt("RESTACT_DATABASE_URL").unwrap_or_default();
    crate::pg::refused::open(&url).map(Target::Pg).map_err(database)
}

#[cfg(not(feature = "postgres"))]
fn open_pg() -> Result<Target, Failure> {
    Err(fail(2, crate::NO_POSTGRES_MESSAGE))
}

#[cfg(feature = "postgres")]
fn database(e: crate::pg::refused::CommandError) -> Failure {
    use crate::pg::refused::CommandError as E;
    match e {
        E::Config(m) => fail(2, m),
        E::Busy => busy(),
        E::Full => full(),
        E::Failed(m) => fail(1, format!("cannot use the database: {m}")),
    }
}

fn busy() -> Failure {
    fail(6, "another `restactd subject` command kept the list; try again")
}

fn full() -> Failure {
    fail(2, format!("the list holds {MAX_NAMES} names already; allow one first"))
}

/// Change the file; `Ok(false)` when `edit` found nothing to change.
fn change(
    dir: &Path,
    edit: impl FnOnce(&mut List) -> Result<bool, Full>,
    took: impl Fn(&List) -> bool,
) -> Result<bool, Failure> {
    file::change(dir, &FlockProbe, file::LOCK_WAIT, &note, edit, took).map_err(|e| match e {
        file::ChangeError::Busy => busy(),
        file::ChangeError::Full => full(),
        file::ChangeError::Failed(m) => fail(1, m),
    })
}

fn refuse(target: &Target, name: &str, text: Option<&str>) -> Result<(), Failure> {
    let now = crate::store::now_unix();
    match target {
        Target::Fs(dir) => {
            change(dir, |list| list.refuse(name, text, now).map(|()| true), |list| list.get(name).is_some())?;
        }
        #[cfg(feature = "postgres")]
        Target::Pg(table) => table.refuse(name, text, now).map_err(database)?,
    }
    let line = format!("{} is refused. Each server applies this when it next reads the list.", visible(name));
    out_stored("the refusal", &line)?;
    let owned = owned(target, name)
        .map_err(|e| fail(1, format!("the refusal is stored, but what the name owns could not be counted: {e}")))?;
    let line = format!(
        "Work it owns that stops: {}, {}, {}, {}.",
        counted(owned.schedules, "schedule"),
        counted(owned.subscriptions, "subscription"),
        counted(owned.hooks, "lifecycle hook"),
        counted(owned.verbs, "runs_as=owner verb"),
    );
    out_stored("the refusal", &line)
}

fn counted(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

#[derive(Default)]
struct Owned {
    schedules: usize,
    subscriptions: usize,
    hooks: usize,
    verbs: usize,
}

/// What `name` owns that runs without its token, read without a lock.
fn owned(target: &Target, name: &str) -> Result<Owned, String> {
    let store: Arc<dyn Store> = match target {
        Target::Fs(dir) => {
            let root = crate::store::fs_store_root(dir);
            Arc::new(FsStore::open_for_inspection(root).map_err(|e| e.to_string())?)
        }
        #[cfg(feature = "postgres")]
        Target::Pg(table) => table.store(),
    };
    let mut owned = Owned::default();
    for r in store.registrations().map_err(|e| e.to_string())? {
        if r.owner != name {
            continue;
        }
        match r.kind.as_str() {
            "schedule" => owned.schedules += 1,
            "subscription" => owned.subscriptions += 1,
            _ => {}
        }
    }
    for d in store.deployments().map_err(|e| e.to_string())? {
        if d.owner != name {
            continue;
        }
        if d.route.rsplit_once(':').is_some_and(|(_, verb)| crate::wasm_exec::is_lifecycle_hook(verb)) {
            owned.hooks += 1;
        }
        if d.runs_as_owner {
            owned.verbs += 1;
        }
    }
    Ok(owned)
}

fn allow(target: &Target, name: &str) -> Result<(), Failure> {
    let removed = match target {
        Target::Fs(dir) => change(dir, |list| Ok(list.allow(name)), |list| list.get(name).is_none())?,
        #[cfg(feature = "postgres")]
        Target::Pg(table) => table.allow(name).map_err(database)?,
    };
    if !removed {
        note(&format!("{} is not on the list; nothing changed", visible(name)));
        return Ok(());
    }
    let line = format!("{} is no longer refused. Each server applies this when it next reads the list.", visible(name));
    out_stored("the change", &line)
}

fn list(target: &Target) -> Result<(), Failure> {
    let list = match target {
        Target::Fs(dir) => file::read(&file::path(dir)).map_err(|m| fail(1, m))?.unwrap_or_default(),
        #[cfg(feature = "postgres")]
        Target::Pg(table) => table.list().map_err(database)?,
    };
    for entry in list.entries() {
        let mut line = format!("{}\t{}", visible(&entry.name), crate::secrets::rfc3339_utc(entry.since));
        if let Some(text) = &entry.note {
            line.push('\t');
            line.push_str(&visible(text));
        }
        out(&line)?;
    }
    Ok(())
}

/// `text` as one field of one terminal line: control, unseen and line-separator characters are escaped.
fn visible(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    for (c, unseen) in crate::invisible::with_unseen(text) {
        if unseen || c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
            shown.extend(c.escape_unicode());
        } else {
            shown.push(c);
        }
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_stores_own_user_may_run_the_command() {
        assert!(same_user(1000, 1000));
        assert!(same_user(0, 0));
        assert!(!same_user(0, 1000), "root too");
        assert!(!same_user(1000, 0));
    }

    #[test]
    fn a_field_holds_no_tab_line_break_or_direction_control() {
        assert_eq!(visible("a\tb\u{202e}c d"), "a\\u{9}b\\u{202e}c d");
        assert!(!visible("x\u{2028}y\nz").contains(['\n', '\u{2028}']));
        assert_eq!(visible("al\u{3164}ice\u{fe0f} \u{2764}\u{fe0f}"), "al\\u{3164}ice\\u{fe0f} \u{2764}\u{fe0f}");
    }

    #[test]
    fn each_count_names_its_noun() {
        assert_eq!(counted(1, "schedule"), "1 schedule");
        assert_eq!(counted(0, "lifecycle hook"), "0 lifecycle hooks");
    }
}
