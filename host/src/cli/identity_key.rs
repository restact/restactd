//! `restactd identity-key create [--replace]` (ADR-0173 D3): the offline act that gives a store its identity
//! key. It never prints the key. Exit codes: 0 created or replaced, 1 a key id is recorded but the key is
//! gone, 2 usage or no store, 3 a key is already present, 6 busy (see `acquire_offline`).

use super::checkpoint::{data_dir, fail};
use super::healthcheck::Failure;
use crate::datadir_lock::{acquire_offline, FlockProbe};
use crate::store::{fs_store_root, FsStore, Store};

/// What the command did, for its one stderr line.
pub(super) enum Done {
    Created,
    Replaced,
    Present,
}

pub(super) fn run(replace: bool) -> Result<Done, Failure> {
    if crate::env_opt("RESTACT_DATABASE_URL").is_some() {
        return open_pg(replace);
    }
    let dir = data_dir("create a key in", false)?;
    // A missing or empty directory is fine (the key is made before the first boot), and so is a fresh volume
    // holding only `lost+found`; anything else must be a complete store, so a mistyped RESTACT_DATA_DIR is
    // refused instead of gaining a store layout and a key.
    let fresh = std::fs::read_dir(&dir).map(|d| d.flatten().all(|e| e.file_name() == "lost+found")).unwrap_or(true);
    if !fresh {
        super::checkpoint::check_offline_root(&dir, "creating a key", "identity-key create")?;
    }
    let _lock = acquire_offline(&dir, "identity-key", &FlockProbe).map_err(|e| {
        // `Unsupported` is 3 on the lock, which here means "key already present".
        fail(if e.exit_code() == 6 { 6 } else { 1 }, e.to_string())
    })?;
    let store = FsStore::open(fs_store_root(&dir))
        .map(|s| s.with_identity_key_dir(dir.clone()))
        .map_err(|e| fail(1, format!("cannot open the store: {e}")))?;
    apply(&store, replace)
}

#[cfg(feature = "postgres")]
fn open_pg(replace: bool) -> Result<Done, Failure> {
    use std::io::ErrorKind::{InvalidData, InvalidInput};
    let url = crate::env_opt("RESTACT_DATABASE_URL").unwrap_or_default();
    // Connects as `restactd audit` does and migrates nothing, so it works on a database an upgrade has not
    // migrated yet; the docs say to stop every node first.
    match crate::pg::connect_audit(&url) {
        Ok(b) => apply(b.store.as_ref(), replace),
        Err(e) => {
            let msg = crate::datadir_lock::one_line(&e.to_string());
            Err(if matches!(e.kind(), InvalidInput | InvalidData) { fail(2, msg) } else { fail(1, format!("cannot use the database: {msg}")) })
        }
    }
}

#[cfg(not(feature = "postgres"))]
fn open_pg(_replace: bool) -> Result<Done, Failure> {
    Err(fail(2, crate::NO_POSTGRES_MESSAGE))
}

fn apply(store: &dyn Store, replace: bool) -> Result<Done, Failure> {
    let io = |e: std::io::Error| fail(1, format!("identity key: {e}"));
    let present = store.load_identity_key().map_err(io)?.is_some();
    if present && !replace {
        return Ok(Done::Present);
    }
    let id_recorded = store.identity_key_id().map_err(io)?.is_some();
    if !present && !replace && id_recorded {
        return Err(fail(
            1,
            "a key id is recorded but the identity key is missing, so a key existed and was lost: put it back from a backup, \
             or pass --replace to make a new key (which changes every identifier verbs have stored)",
        ));
    }
    let mut fresh = zeroize::Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut fresh[..]).map_err(|e| fail(1, format!("identity key: no randomness: {e}")))?;
    let key = store.put_identity_key(&fresh, replace).map_err(io)?;
    store.put_identity_key_id(&crate::identity::key_id(&key)).map_err(io)?;
    Ok(if present || id_recorded { Done::Replaced } else { Done::Created })
}
