//! ADR-0173 D2, D3, D5: the pairwise derivation against the shared fixture, the boot resolution of the
//! identity key as a function of (store, setting), and the two environment settings.
//!

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;

use crate::identity::IdentityMode::{self, Pairwise, Real};
use crate::identity::{claims_from, disclose_real_from, key_id, pairwise, resolve_boot_key};
use crate::store::*;

const FIXTURE: &str = include_str!("../../tests/fixtures/pairwise-subject-vectors.json");

fn fixture_key() -> [u8; 32] {
    core::array::from_fn(|i| i as u8)
}

// ---- D2: the derivation and the key id -----------------------------------------------------------

fn pairwise_matches_the_shared_vectors() {
    let doc: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
    let rows = doc["vectors"].as_array().unwrap();
    assert_eq!(rows.len(), 9, "the fixture holds the nine ADR rows");
    let k = fixture_key();
    for (i, r) in rows.iter().enumerate() {
        // The anonymous identity is the stored owner string `anonymous`, whatever the row's `owner` text.
        let owner = if r["owner_is_anonymous"].as_bool().unwrap() { "anonymous" } else { r["owner"].as_str().unwrap() };
        let got = pairwise(&k, owner, r["subject"].as_str().unwrap());
        assert_eq!(got, r["pairwise"].as_str().unwrap(), "row {}", i + 1);
        assert_eq!(got.len(), 43, "row {}: 32 octets in unpadded base64url", i + 1);
    }
}

/// The four values the draft's "Pairwise Subject Test Values" appendix publishes, under its key (00..1f).
fn pairwise_matches_the_drafts_published_values() {
    let k = fixture_key();
    for (owner, caller, want) in [
        ("alice", "bob", "mN5gVFaiHAz05FHnLW0oCRxgV1d1tFrTibRU-qTTVSo"),
        ("anonymous", "bob", "wDoOvxNbfo7EtGppVy8m3acZp33uwI7AowxkEgcEwAI"),
        ("alic", "ebob", "pTiGXPodnrjVEPH8hzB_7DNWIMS58_L9CGCR4vl0bDY"),
        ("\u{e9}", "bob", "stg_dLgmRKdFb9ALJOAynB8y5YKlpLChAfmCPXXvTV8"),
    ] {
        assert_eq!(pairwise(&k, owner, caller), want, "owner {owner:?}, caller {caller:?}");
    }
}

fn pairwise_separates_owner_from_subject_and_keys_from_each_other() {
    let k = fixture_key();
    assert_ne!(
        pairwise(&k, "ali", "cebob@example.com"),
        pairwise(&k, "alice", "bob@example.com"),
        "the length prefix separates them"
    );
    assert_ne!(pairwise(&k, "alice", "bob"), pairwise(&k, "carol", "bob"), "two owners see one caller under two names");
    assert_ne!(pairwise(&k, "alice", "bob"), pairwise(&[9u8; 32], "alice", "bob"), "another key, another name");
    assert_eq!(pairwise(&k, "alice", "bob"), pairwise(&k, "alice", "bob"), "deterministic");
}

fn key_id_matches_the_fixture_and_never_equals_a_pairwise_message_output() {
    let doc: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
    let id = key_id(&fixture_key());
    assert_eq!(URL_SAFE_NO_PAD.encode(id), doc["key_id"].as_str().unwrap());
    assert_eq!(id.iter().map(|b| format!("{b:02x}")).collect::<String>(), doc["key_id_hex"].as_str().unwrap());
    assert_ne!(key_id(&[1u8; 32]), key_id(&[2u8; 32]));
}

#[test]
fn pairwise_derivation_and_key_id_vectors() {
    crate::tests::test_support::run_cases!(
        pairwise_matches_the_shared_vectors,
        pairwise_matches_the_drafts_published_values,
        pairwise_separates_owner_from_subject_and_keys_from_each_other,
        key_id_matches_the_fixture_and_never_equals_a_pairwise_message_output,
    );
}

// ---- D5: the settings ----------------------------------------------------------------------------

fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
    move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
}

fn disclose_real_parses_one_true_zero_false_and_unset_is_off() {
    for (v, want) in [
        ("1", true),
        ("true", true),
        ("yes", true),
        ("on", true),
        ("0", false),
        ("false", false),
        ("no", false),
        ("off", false),
    ] {
        assert_eq!(disclose_real_from(&env(&[("RESTACT_IDENTITY_DISCLOSE_REAL", v)])).unwrap(), want, "{v}");
    }
    assert!(!disclose_real_from(&env(&[])).unwrap(), "unset is off");
}

fn disclose_real_refuses_junk() {
    for v in ["2", "", "maybe"] {
        let e = disclose_real_from(&env(&[("RESTACT_IDENTITY_DISCLOSE_REAL", v)])).expect_err(v);
        assert!(e.contains("RESTACT_IDENTITY_DISCLOSE_REAL"), "{v}: the refusal names the variable: {e}");
    }
}

fn claims_list_parses_names_and_empty_or_unset_is_none() {
    assert_eq!(claims_from(&env(&[])).unwrap(), Vec::<String>::new());
    assert_eq!(claims_from(&env(&[("RESTACT_IDENTITY_CLAIMS", "")])).unwrap(), Vec::<String>::new());
    assert_eq!(
        claims_from(&env(&[("RESTACT_IDENTITY_CLAIMS", "tenant,tier")])).unwrap(),
        vec!["tenant".to_string(), "tier".to_string()]
    );
}

fn claims_list_refuses_the_names_that_would_link_a_caller_and_malformed_entries() {
    for bad in ["sub", "tenant,sub", "act", "grant", "tenant,,tier", ",", "tenant,"] {
        let e = claims_from(&env(&[("RESTACT_IDENTITY_CLAIMS", bad)])).expect_err(bad);
        assert!(e.contains("RESTACT_IDENTITY_CLAIMS"), "{bad}: the refusal names the variable: {e}");
    }
    // The configured OIDC subject claim is refused too, whatever it is called.
    let e = claims_from(&env(&[("RESTACT_IDENTITY_CLAIMS", "email"), ("RESTACT_OIDC_SUBJECT_CLAIM", "email")]))
        .expect_err("oidc subject claim");
    assert!(e.contains("RESTACT_IDENTITY_CLAIMS"), "{e}");
    assert!(
        claims_from(&env(&[("RESTACT_IDENTITY_CLAIMS", "email"), ("RESTACT_OIDC_SUBJECT_CLAIM", "oid")])).is_ok(),
        "control: another claim passes"
    );
}

#[test]
fn identity_env_settings_parsing_and_refusals() {
    crate::tests::test_support::run_cases!(
        disclose_real_parses_one_true_zero_false_and_unset_is_off,
        disclose_real_refuses_junk,
        claims_list_parses_names_and_empty_or_unset_is_none,
        claims_list_refuses_the_names_that_would_link_a_caller_and_malformed_entries,
    );
}

// ---- D3: the boot matrix -------------------------------------------------------------------------

const K: [u8; 32] = [0xA1; 32];
const OTHER: [u8; 32] = [0xB2; 32];
const FRESH: [u8; 32] = [0xC3; 32];

struct Setup {
    data: bool,
    key: Option<[u8; 32]>,
    id: Option<[u8; 32]>,
}

fn attrs() -> Attrs {
    let mut a = Attrs::new();
    a.insert("k".to_string(), serde_json::Value::from("v".to_string()));
    a
}

fn mem(s: &Setup) -> MemStore {
    let store = MemStore::new();
    if s.data {
        store.put_attrs("things/1", &attrs()).unwrap();
    }
    if let Some(k) = s.key {
        store.put_identity_key(&k, false).unwrap();
    }
    if let Some(id) = s.id {
        store.put_identity_key_id(&id).unwrap();
    }
    store
}

fn no_key_bytes(text: &str) {
    for k in [K, OTHER, FRESH] {
        let hex: String = k.iter().map(|b| format!("{b:02x}")).collect();
        for enc in [hex, STANDARD.encode(k), URL_SAFE_NO_PAD.encode(k)] {
            assert!(!text.contains(&enc), "a refusal must not carry key bytes: {text}");
        }
    }
}

fn boot_with_no_data_creates_the_key_and_its_id_whatever_the_rest_and_whatever_the_setting() {
    let cases = [
        ("nothing", None, None),
        ("an id but no key", None, Some(key_id(&K))),
        ("a key and no id", Some(K), None),
        ("a key and its id", Some(K), Some(key_id(&K))),
        ("a key and another key's id", Some(K), Some(key_id(&OTHER))),
    ];
    for disclose in [false, true] {
        for (what, key, id) in cases {
            let store = mem(&Setup { data: false, key, id });
            let got = resolve_boot_key(&store, disclose, &FRESH)
                .unwrap_or_else(|e| panic!("{what} (disclose={disclose}): {e}"));
            let want = key.unwrap_or(FRESH);
            assert_eq!(
                *got.key.as_ref().unwrap_or_else(|| panic!("{what}: a key is held")).as_ref(),
                want,
                "{what}: the stored key wins"
            );
            assert_eq!(got.created, key.is_none(), "{what}: created only when the fresh key was adopted");
            assert_eq!(*store.load_identity_key().unwrap().unwrap(), want, "{what}: the key is stored");
            assert_eq!(store.identity_key_id().unwrap(), Some(key_id(&want)), "{what}: the id records the key in use");
        }
    }
}

fn boot_with_data_and_the_matching_key_runs_and_changes_nothing() {
    for disclose in [false, true] {
        let store = mem(&Setup { data: true, key: Some(K), id: Some(key_id(&K)) });
        let got = resolve_boot_key(&store, disclose, &FRESH).unwrap();
        assert_eq!(*got.key.unwrap(), K);
        assert!(!got.created);
        assert_eq!(*store.load_identity_key().unwrap().unwrap(), K);
        assert_eq!(store.identity_key_id().unwrap(), Some(key_id(&K)));
    }
}

fn boot_with_data_a_key_and_no_id_writes_the_id_and_runs() {
    for disclose in [false, true] {
        let store = mem(&Setup { data: true, key: Some(K), id: None });
        let got = resolve_boot_key(&store, disclose, &FRESH).unwrap();
        assert_eq!(*got.key.unwrap(), K);
        assert_eq!(store.identity_key_id().unwrap(), Some(key_id(&K)), "a store from before key ids learns its id");
    }
}

fn boot_with_data_and_a_different_key_refuses_even_when_disclosing_and_names_the_remedy() {
    for disclose in [false, true] {
        let store = mem(&Setup { data: true, key: Some(K), id: Some(key_id(&OTHER)) });
        let e = resolve_boot_key(&store, disclose, &FRESH)
            .err()
            .unwrap_or_else(|| panic!("disclose={disclose}: must refuse"));
        assert!(e.contains("identity key"), "{e}");
        assert!(e.contains("different identity key"), "names its case: {e}");
        assert!(e.contains("identity-key create --replace"), "names the remedy: {e}");
        no_key_bytes(&e);
        assert_eq!(*store.load_identity_key().unwrap().unwrap(), K, "a refusal changes nothing");
        assert_eq!(store.identity_key_id().unwrap(), Some(key_id(&OTHER)));
    }
}

fn boot_with_data_and_a_lost_key_refuses_but_a_disclosing_host_runs_keyless() {
    let store = mem(&Setup { data: true, key: None, id: Some(key_id(&K)) });
    let e = resolve_boot_key(&store, false, &FRESH).err().expect("must refuse");
    assert!(e.contains("missing"), "names its case: {e}");
    assert!(e.contains("backup"), "says to put the key back: {e}");
    assert!(e.contains("identity-key create --replace"), "names the other remedy: {e}");
    no_key_bytes(&e);
    assert!(store.load_identity_key().unwrap().is_none(), "a refusal creates no key");

    let store = mem(&Setup { data: true, key: None, id: Some(key_id(&K)) });
    let got = resolve_boot_key(&store, true, &FRESH).unwrap();
    assert!(got.key.is_none(), "disclosing: run keyless");
    assert!(store.load_identity_key().unwrap().is_none(), "keyless creates no key");
    assert_eq!(store.identity_key_id().unwrap(), Some(key_id(&K)), "and leaves the recorded id alone");
}

fn boot_with_data_and_never_a_key_refuses_but_a_disclosing_host_runs_keyless() {
    let store = mem(&Setup { data: true, key: None, id: None });
    let e = resolve_boot_key(&store, false, &FRESH).err().expect("must refuse");
    assert!(e.contains("never had an identity key"), "names its case: {e}");
    assert!(e.contains("identity-key create"), "names the command: {e}");
    assert!(e.contains("RESTACT_IDENTITY_DISCLOSE_REAL=1"), "names the opt-out: {e}");
    no_key_bytes(&e);
    assert!(store.load_identity_key().unwrap().is_none());
    assert!(store.identity_key_id().unwrap().is_none());

    let store = mem(&Setup { data: true, key: None, id: None });
    let got = resolve_boot_key(&store, true, &FRESH).unwrap();
    assert!(got.key.is_none(), "disclosing: run keyless");
    assert!(store.load_identity_key().unwrap().is_none(), "keyless creates no key");
    assert!(store.identity_key_id().unwrap().is_none());
}

fn boot_with_data_and_the_key_present_while_disclosing_loads_it() {
    let store = mem(&Setup { data: true, key: Some(K), id: Some(key_id(&K)) });
    let got = resolve_boot_key(&store, true, &FRESH).unwrap();
    assert_eq!(*got.key.expect("loaded, not dropped"), K);
}

fn a_bad_key_file_refuses_boot_even_when_disclosing_and_with_no_data() {
    use std::os::unix::fs::PermissionsExt;
    for disclose in [false, true] {
        for data in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = FsStore::open(dir.path()).unwrap();
            if data {
                store.put_attrs("things/1", &attrs()).unwrap();
            }
            let p = dir.path().join("identity.key");
            std::fs::write(&p, [0x5Au8; 32]).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
            let e = resolve_boot_key(&store, disclose, &FRESH)
                .err()
                .unwrap_or_else(|| panic!("disclose={disclose} data={data}: must refuse"));
            assert!(e.contains("identity key"), "{e}");
            assert_eq!(std::fs::read(&p).unwrap(), vec![0x5Au8; 32], "the bad file is left as found");
        }
    }
}

#[test]
fn boot_key_resolution_matrix() {
    crate::tests::test_support::run_cases!(
        boot_with_no_data_creates_the_key_and_its_id_whatever_the_rest_and_whatever_the_setting,
        boot_with_data_and_the_matching_key_runs_and_changes_nothing,
        boot_with_data_a_key_and_no_id_writes_the_id_and_runs,
        boot_with_data_and_a_different_key_refuses_even_when_disclosing_and_names_the_remedy,
        boot_with_data_and_a_lost_key_refuses_but_a_disclosing_host_runs_keyless,
        boot_with_data_and_never_a_key_refuses_but_a_disclosing_host_runs_keyless,
        boot_with_data_and_the_key_present_while_disclosing_loads_it,
        a_bad_key_file_refuses_boot_even_when_disclosing_and_with_no_data,
    );
}

// ---- D3: the recorded identity mode ---------------------------------------------------------------

fn mode_of(disclose: bool) -> IdentityMode {
    if disclose {
        Real
    } else {
        Pairwise
    }
}

/// A store with the data, the matching key and id, and the recorded mode a cell names. Mem and Fs both run
/// every cell; the tempdir is returned so the Fs root outlives the store.
fn mode_stores(
    data: bool,
    recorded: Option<IdentityMode>,
) -> Vec<(&'static str, Box<dyn Store>, Option<tempfile::TempDir>)> {
    let fs_dir = tempfile::tempdir().unwrap();
    let stores: Vec<(&'static str, Box<dyn Store>, Option<tempfile::TempDir>)> = vec![
        ("mem", Box::new(MemStore::new()), None),
        ("fs", Box::new(FsStore::open(fs_dir.path()).unwrap()), Some(fs_dir)),
    ];
    for (_, s, _) in &stores {
        if data {
            s.put_attrs("things/1", &attrs()).unwrap();
            s.put_identity_key(&K, false).unwrap();
            s.put_identity_key_id(&key_id(&K)).unwrap();
        }
        if let Some(m) = recorded {
            s.put_identity_mode(m).unwrap();
        }
    }
    stores
}

fn boot_with_no_data_writes_the_configured_mode_whatever_was_recorded() {
    for recorded in [None, Some(Pairwise), Some(Real)] {
        for disclose in [false, true] {
            for (what, store, _keep) in mode_stores(false, recorded) {
                let cell = format!("{what}, recorded {recorded:?}, disclose={disclose}");
                resolve_boot_key(store.as_ref(), disclose, &FRESH)
                    .unwrap_or_else(|e| panic!("{cell}: an empty store flips freely: {e}"));
                assert_eq!(
                    store.identity_mode().unwrap(),
                    Some(mode_of(disclose)),
                    "{cell}: the configured mode is recorded"
                );
            }
        }
    }
}

fn boot_with_data_and_no_recorded_mode_writes_the_configured_mode_and_runs() {
    for disclose in [false, true] {
        for (what, store, _keep) in mode_stores(true, None) {
            let cell = format!("{what}, disclose={disclose}");
            let got = resolve_boot_key(store.as_ref(), disclose, &FRESH)
                .unwrap_or_else(|e| panic!("{cell}: a store from before the mode runs: {e}"));
            assert_eq!(*got.key.expect("the key is held"), K, "{cell}");
            assert_eq!(store.identity_mode().unwrap(), Some(mode_of(disclose)), "{cell}: the mode is learned");
        }
    }
}

fn boot_with_data_and_no_key_or_mode_while_disclosing_runs_keyless_and_writes_real() {
    // A store from before pairwise identity: data, no key, no id, no mode.
    let dir = tempfile::tempdir().unwrap();
    let stores: Vec<(&str, Box<dyn Store>)> =
        vec![("mem", Box::new(MemStore::new())), ("fs", Box::new(FsStore::open(dir.path()).unwrap()))];
    for (what, store) in stores {
        store.put_attrs("things/1", &attrs()).unwrap();
        let got = resolve_boot_key(store.as_ref(), true, &FRESH).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert!(got.key.is_none(), "{what}: disclosing runs keyless");
        assert_eq!(store.identity_mode().unwrap(), Some(Real), "{what}: the disclosing mode is recorded");
    }
}

fn boot_with_data_and_the_matching_recorded_mode_runs_and_changes_nothing() {
    for disclose in [false, true] {
        for (what, store, _keep) in mode_stores(true, Some(mode_of(disclose))) {
            let cell = format!("{what}, disclose={disclose}");
            let got = resolve_boot_key(store.as_ref(), disclose, &FRESH).unwrap_or_else(|e| panic!("{cell}: {e}"));
            assert_eq!(*got.key.expect("the key is held"), K, "{cell}");
            assert!(!got.created, "{cell}");
            assert_eq!(store.identity_mode().unwrap(), Some(mode_of(disclose)), "{cell}");
        }
    }
}

fn boot_with_data_and_a_different_recorded_mode_refuses_naming_both_modes_the_variable_and_the_command() {
    for disclose in [false, true] {
        for (what, store, _keep) in mode_stores(true, Some(mode_of(!disclose))) {
            let cell = format!("{what}, disclose={disclose}");
            let e = resolve_boot_key(store.as_ref(), disclose, &FRESH)
                .err()
                .unwrap_or_else(|| panic!("{cell}: a mode flip over data must refuse"));
            assert!(e.contains("pairwise") && e.contains("real"), "{cell}: names both modes: {e}");
            assert!(e.contains("RESTACT_IDENTITY_DISCLOSE_REAL"), "{cell}: names the variable: {e}");
            assert!(e.contains("identity-key mode"), "{cell}: names the command: {e}");
            assert!(
                e.contains("every") || e.contains("changes"),
                "{cell}: says the switch changes what verbs read: {e}"
            );
            no_key_bytes(&e);
            assert_eq!(
                store.identity_mode().unwrap(),
                Some(mode_of(!disclose)),
                "{cell}: a refusal leaves the recorded mode"
            );
        }
    }
}

fn the_mode_check_comes_before_the_key_rows() {
    // A disclosing boot over a pairwise store whose key is gone refuses on the mode, not by running keyless.
    let mut dirs = Vec::new();
    for (what, store, _keep) in mode_stores(true, Some(Pairwise)) {
        let lost: Box<dyn Store> = if what == "mem" {
            let m = MemStore::new();
            m.put_attrs("things/1", &attrs()).unwrap();
            m.put_identity_key_id(&key_id(&K)).unwrap();
            m.put_identity_mode(Pairwise).unwrap();
            Box::new(m)
        } else {
            let d = tempfile::tempdir().unwrap();
            let f = FsStore::open(d.path()).unwrap();
            f.put_attrs("things/1", &attrs()).unwrap();
            f.put_identity_key_id(&key_id(&K)).unwrap();
            f.put_identity_mode(Pairwise).unwrap();
            dirs.push(d);
            Box::new(f)
        };
        let e = resolve_boot_key(lost.as_ref(), true, &FRESH)
            .err()
            .unwrap_or_else(|| panic!("{what}: a disclosing boot over a pairwise store must refuse"));
        assert!(e.contains("identity-key mode"), "{what}: refuses on the mode: {e}");
        assert!(!e.contains("missing"), "{what}: not on \"key lost\": {e}");

        // A different key's id on record would refuse on the key rows; the mode comes first.
        store.put_identity_key(&OTHER, true).unwrap();
        let e = resolve_boot_key(store.as_ref(), true, &FRESH).err().unwrap_or_else(|| panic!("{what}: must refuse"));
        assert!(e.contains("identity-key mode"), "{what}: refuses on the mode: {e}");
        assert!(!e.contains("different identity key"), "{what}: not on the key rows: {e}");
    }
}

fn a_node_that_loses_the_first_boot_race_over_the_mode_refuses_and_leaves_the_winners_record() {
    for disclose in [false, true] {
        let store = RacedStore::new();
        // Another node records the other mode after this boot read "no record" and before it records its own.
        *store.racing_mode.lock().unwrap() = Some(mode_of(!disclose));
        let e = resolve_boot_key(&store, disclose, &FRESH)
            .err()
            .unwrap_or_else(|| panic!("disclose={disclose}: the loser must refuse"));
        assert!(
            e.contains("pairwise") && e.contains("real") && e.contains("identity-key mode"),
            "disclose={disclose}: {e}"
        );
        assert!(
            e.contains("another node recorded")
                && !e.contains("written under")
                && !e.contains("changes every identifier"),
            "disclose={disclose}: the store may be empty: {e}"
        );
        assert_eq!(
            store.inner.identity_mode().unwrap(),
            Some(mode_of(!disclose)),
            "disclose={disclose}: the winner's record stands"
        );
    }
}

fn a_boot_that_races_a_node_of_the_same_mode_runs() {
    let store = RacedStore::new();
    *store.racing_mode.lock().unwrap() = Some(Pairwise);
    resolve_boot_key(&store, false, &FRESH).unwrap_or_else(|e| panic!("the same mode is no conflict: {e}"));
    assert_eq!(store.inner.identity_mode().unwrap(), Some(Pairwise));
}

fn a_malformed_mode_file_refuses_boot_with_and_without_data() {
    for data in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let store = FsStore::open(dir.path()).unwrap();
        if data {
            store.put_attrs("things/1", &attrs()).unwrap();
            store.put_identity_key(&K, false).unwrap();
            store.put_identity_key_id(&key_id(&K)).unwrap();
        }
        std::fs::write(dir.path().join("identity.mode"), b"real").unwrap();
        resolve_boot_key(&store, true, &FRESH)
            .unwrap_or_else(|e| panic!("data={data}: control, a good mode file boots: {e}"));
        std::fs::write(dir.path().join("identity.mode"), b"sideways").unwrap();
        let e = resolve_boot_key(&store, true, &FRESH)
            .err()
            .unwrap_or_else(|| panic!("data={data}: a malformed mode file must refuse"));
        assert!(e.contains("identity"), "data={data}: {e}");
        assert!(e.contains("identity-key mode"), "data={data}: the refusal names the repair command: {e}");
        assert!(e.contains("pairwise") && e.contains("real"), "data={data}: and the two modes it takes: {e}");
        assert_eq!(
            std::fs::read(dir.path().join("identity.mode")).unwrap(),
            b"sideways",
            "the bad file is left as found"
        );
    }
}

// ---- D3: holds_data is read before the key --------------------------------------------------------

/// A store that, after its first read of data, key or key id, lets another node finish its own boot:
/// it writes the key, then a row. Every other call delegates.
struct RacedStore {
    inner: Arc<MemStore>,
    armed: AtomicBool,
    fired: AtomicBool,
    /// A mode another node records right after this store's first read of the mode.
    racing_mode: std::sync::Mutex<Option<IdentityMode>>,
}

impl RacedStore {
    fn new() -> Self {
        Self {
            inner: Arc::new(MemStore::new()),
            armed: AtomicBool::new(true),
            fired: AtomicBool::new(false),
            racing_mode: std::sync::Mutex::new(None),
        }
    }
    fn tick(&self) {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.inner.put_identity_key(&K, false).unwrap();
            self.inner.put_attrs("things/1", &attrs()).unwrap();
            self.fired.store(true, Ordering::SeqCst);
        }
    }
}

impl Store for RacedStore {
    fn deployments(&self) -> io::Result<Vec<DeploymentRecord>> {
        let r = self.inner.deployments();
        self.tick();
        r
    }
    fn ordered_query_scans_prefix(&self) -> bool {
        self.inner.ordered_query_scans_prefix()
    }
    fn query(&self, q: &Query) -> io::Result<(Vec<QueryRow>, Option<Cursor>)> {
        let r = self.inner.query(q);
        self.tick();
        r
    }
    fn load_identity_key(&self) -> io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        let r = self.inner.load_identity_key();
        self.tick();
        r
    }
    fn identity_key_id(&self) -> io::Result<Option<[u8; 32]>> {
        let r = self.inner.identity_key_id();
        self.tick();
        r
    }
    fn put_identity_key(&self, key: &[u8; 32], replace: bool) -> io::Result<zeroize::Zeroizing<[u8; 32]>> {
        self.inner.put_identity_key(key, replace)
    }
    fn put_identity_key_id(&self, id: &[u8; 32]) -> io::Result<()> {
        self.inner.put_identity_key_id(id)
    }
    fn identity_mode(&self) -> std::io::Result<Option<crate::identity::IdentityMode>> {
        let r = self.inner.identity_mode();
        if let Some(m) = self.racing_mode.lock().unwrap().take() {
            self.inner.put_identity_mode(m).unwrap();
        }
        r
    }
    fn put_identity_mode(&self, mode: crate::identity::IdentityMode) -> std::io::Result<()> {
        self.inner.put_identity_mode(mode)
    }
    fn claim_identity_mode(
        &self,
        mode: crate::identity::IdentityMode,
    ) -> std::io::Result<crate::identity::IdentityMode> {
        self.inner.claim_identity_mode(mode)
    }
    fn put_blob(&self, sha256: &str, bytes: &[u8]) -> io::Result<()> {
        self.inner.put_blob(sha256, bytes)
    }
    fn put_data_blob(&self, sha256: &str, bytes: &[u8], pin: &BlobPin) -> io::Result<()> {
        self.inner.put_data_blob(sha256, bytes, pin)
    }
    fn release_blob_pins(&self, scope: &str, tree: Option<&str>) -> io::Result<Reclaimed> {
        self.inner.release_blob_pins(scope, tree)
    }
    fn discard_writer_temp(&self, pid: u32) -> io::Result<()> {
        self.inner.discard_writer_temp(pid)
    }
    fn recount_blob_refs(&self) -> io::Result<()> {
        self.inner.recount_blob_refs()
    }
    fn reclaim_unreferenced_blobs(&self) -> io::Result<Reclaimed> {
        self.inner.reclaim_unreferenced_blobs()
    }
    fn get_blob_bounded(&self, sha256: &str, max: u64) -> io::Result<crate::store::BlobRead> {
        self.inner.get_blob_bounded(sha256, max)
    }
    fn put_deployment(&self, rec: &DeploymentRecord) -> io::Result<()> {
        self.inner.put_deployment(rec)
    }
    fn delete_deployment(&self, route: &str) -> io::Result<()> {
        self.inner.delete_deployment(route)
    }
    fn label(&self) -> &'static str {
        self.inner.label()
    }
    fn backend_tag(&self) -> &'static str {
        self.inner.backend_tag()
    }
    fn get_attrs(&self, object_path: &str) -> io::Result<Attrs> {
        self.inner.get_attrs(object_path)
    }
    fn put_attrs(&self, object_path: &str, attrs: &Attrs) -> io::Result<()> {
        self.inner.put_attrs(object_path, attrs)
    }
    fn delete_attrs(&self, object_path: &str) -> io::Result<()> {
        self.inner.delete_attrs(object_path)
    }
    fn object_cap(&self) -> Option<u64> {
        self.inner.object_cap()
    }
    fn storage_cap(&self) -> Option<u64> {
        self.inner.storage_cap()
    }
    fn owner_stored_bytes(&self, owner: &str) -> io::Result<u64> {
        self.inner.owner_stored_bytes(owner)
    }
    fn owner_object_count(&self, owner: &str) -> io::Result<u64> {
        self.inner.owner_object_count(owner)
    }
    fn put_attrs_owner_move(&self, object_path: &str, attrs: &Attrs) -> io::Result<()> {
        self.inner.put_attrs_owner_move(object_path, attrs)
    }
    fn recount_owner_objects(&self) -> io::Result<()> {
        self.inner.recount_owner_objects()
    }
    fn list_objects(&self) -> io::Result<Vec<String>> {
        self.inner.list_objects()
    }
    fn put_registration(&self, rec: &RegistrationRecord) -> io::Result<()> {
        self.inner.put_registration(rec)
    }
    fn create_registration(&self, rec: &RegistrationRecord, cap: usize) -> io::Result<bool> {
        self.inner.create_registration(rec, cap)
    }
    fn registrations(&self) -> io::Result<Vec<RegistrationRecord>> {
        self.inner.registrations()
    }
    fn delete_registration(&self, id: &str) -> io::Result<()> {
        self.inner.delete_registration(id)
    }
    fn registration_present_shared(&self, id: &str) -> io::Result<Option<bool>> {
        self.inner.registration_present_shared(id)
    }
    fn put_grant(&self, rec: &GrantRecord) -> io::Result<()> {
        self.inner.put_grant(rec)
    }
    fn create_grant_record(
        &self,
        rec: &GrantRecord,
        now: u64,
        prune_limit: usize,
        cap: usize,
    ) -> io::Result<Option<usize>> {
        self.inner.create_grant_record(rec, now, prune_limit, cap)
    }
    fn patch_grant_fields(
        &self,
        id: &str,
        subject: &str,
        now: u64,
        patch: &GrantPatch,
    ) -> io::Result<Option<GrantRecord>> {
        self.inner.patch_grant_fields(id, subject, now, patch)
    }
    fn record_exchange(
        &self,
        id: &str,
        now: u64,
        rotation: Option<&SecretRotation>,
    ) -> io::Result<Option<GrantRecord>> {
        self.inner.record_exchange(id, now, rotation)
    }
    fn consume_client_code(&self, code_hash: &str) -> io::Result<Option<GrantRecord>> {
        self.inner.consume_client_code(code_hash)
    }
    fn set_initial_secret(&self, id: &str, now: u64, secret_hash: &str) -> io::Result<bool> {
        self.inner.set_initial_secret(id, now, secret_hash)
    }
    fn grants(&self) -> io::Result<Vec<GrantRecord>> {
        self.inner.grants()
    }
    fn delete_grant(&self, id: &str) -> io::Result<()> {
        self.inner.delete_grant(id)
    }
    fn wipe_all(&self) -> io::Result<()> {
        self.inner.wipe_all()
    }
    fn page_token_key(&self, fresh: &[u8; 32]) -> io::Result<zeroize::Zeroizing<[u8; 32]>> {
        self.inner.page_token_key(fresh)
    }
    fn load_page_token_key(&self) -> io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        self.inner.load_page_token_key()
    }
    fn checkpoint(&self, dest: &Path) -> io::Result<()> {
        self.inner.checkpoint(dest)
    }
}

fn holds_data_is_read_before_the_key_so_a_racing_first_boot_cannot_refuse_spuriously() {
    let store = RacedStore::new();
    let got = resolve_boot_key(&store, false, &FRESH)
        .unwrap_or_else(|e| panic!("a store that gained its key and data mid-boot must not refuse: {e}"));
    assert!(store.fired.load(Ordering::SeqCst), "the race fired, so this is not a vacuous pass");
    assert_eq!(*got.key.expect("a key is held"), K, "the racer's key wins");
}

#[test]
fn boot_identity_mode_and_race_matrix() {
    crate::tests::test_support::run_cases!(
        boot_with_no_data_writes_the_configured_mode_whatever_was_recorded,
        boot_with_data_and_no_recorded_mode_writes_the_configured_mode_and_runs,
        boot_with_data_and_no_key_or_mode_while_disclosing_runs_keyless_and_writes_real,
        boot_with_data_and_the_matching_recorded_mode_runs_and_changes_nothing,
        boot_with_data_and_a_different_recorded_mode_refuses_naming_both_modes_the_variable_and_the_command,
        the_mode_check_comes_before_the_key_rows,
        a_node_that_loses_the_first_boot_race_over_the_mode_refuses_and_leaves_the_winners_record,
        a_boot_that_races_a_node_of_the_same_mode_runs,
        a_malformed_mode_file_refuses_boot_with_and_without_data,
        holds_data_is_read_before_the_key_so_a_racing_first_boot_cannot_refuse_spuriously,
    );
}
