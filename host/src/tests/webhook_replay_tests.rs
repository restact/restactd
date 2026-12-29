//! The replay guard (ADR-0161 D21) on every store. One set of cases runs against Mem, Fs and
//! PostgreSQL through a [`Rig`]; the store-specific halves follow. A case that reads time reads the
//! rig's, never the wall clock, and none of them waits on a timer.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::shared_state::{InProcessSharedState, SharedState};
use crate::webhook_replay::*;

pub(crate) const T0: u64 = 1_800_000_000;

/// A clock a test moves by hand.
pub(crate) struct ManualClock(pub(crate) AtomicU64);

impl ManualClock {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self(AtomicU64::new(T0)))
    }
    pub(crate) fn advance(&self, secs: u64) {
        self.0.fetch_add(secs, Ordering::SeqCst);
    }
}

impl ReplayClock for ManualClock {
    fn now_secs(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// One store under test, with a way to read and move the time that ages its identities.
pub(crate) trait Rig {
    fn name(&self) -> &'static str;
    /// A guard with nothing in it.
    fn open(&self, cfg: ReplayConfig) -> Arc<dyn SharedState>;
    fn now(&self) -> u64;
    fn advance(&self, secs: u64);
}

pub(crate) fn id(n: u8) -> ReplayId {
    [n; 32]
}

pub(crate) fn owner(n: u8) -> OwnerTag {
    [0xA0 + n; 16]
}

pub(crate) fn cfg(host: usize, per_owner: Option<usize>) -> ReplayConfig {
    ReplayConfig { caps: ReplayCaps { host, per_owner }, lease_secs: 60, count_refresh_secs: 0 }
}

fn token_of(c: WebhookClaim, what: &str) -> HolderToken {
    match c {
        WebhookClaim::Claimed(t) => t,
        other => panic!("{what}: expected Claimed, got {other:?}"),
    }
}

/// Claim `n` for owner `o` under a retention ten minutes out, expecting the claim to win.
fn take(g: &dyn SharedState, rig: &dyn Rig, n: u8, o: u8) -> HolderToken {
    token_of(g.webhook_claim(&id(n), &owner(o), Retention::Until(rig.now() + 600)), &format!("claim id {n} owner {o}"))
}

// ---- the cases every store runs ---------------------------------------------------------------

fn claim_accept_release(rig: &dyn Rig) {
    let g = rig.open(cfg(100, None));
    let ret = Retention::Until(rig.now() + 600);
    let t = token_of(g.webhook_claim(&id(1), &owner(0), ret), "first claim");
    assert_eq!(g.webhook_claim(&id(1), &owner(0), ret), WebhookClaim::InFlight, "a second claim while pending");
    assert!(g.webhook_accept(&id(1), &t), "the holder accepts");
    assert_eq!(g.webhook_claim(&id(1), &owner(0), ret), WebhookClaim::Accepted, "claim after accept");
    let t2 = token_of(g.webhook_claim(&id(2), &owner(0), ret), "a different identity");
    assert!(g.webhook_release(&id(2), &t2), "the holder releases");
    let t3 = token_of(g.webhook_claim(&id(2), &owner(0), ret), "claim after release");
    assert_ne!(t2, t3, "a new claim gets a new token");
    assert_eq!(g.webhook_claim(&id(1), &owner(0), ret), WebhookClaim::Accepted, "an unrelated release changed nothing");
}

fn tokens_are_128_random_bits(rig: &dyn Rig) {
    let g = rig.open(cfg(100, None));
    let a = take(&*g, rig, 1, 0);
    let b = take(&*g, rig, 2, 0);
    assert_ne!(a, b);
    assert_ne!(a.as_bytes(), &[0u8; 16], "not a zeroed token");
    assert_ne!(a.as_bytes()[..8], a.as_bytes()[8..], "both halves carry entropy");
}

/// Only the holder's token moves a claim; a forged token and a stale one change nothing.
fn token_fence(rig: &dyn Rig) {
    let g = rig.open(cfg(100, None));
    let ret = Retention::Until(rig.now() + 600);
    let forged = HolderToken::from_bytes([0xAB; 16]);
    let t = token_of(g.webhook_claim(&id(1), &owner(0), ret), "claim");
    assert!(!g.webhook_accept(&id(1), &forged), "a forged token accepts nothing");
    assert!(!g.webhook_release(&id(1), &forged), "a forged token releases nothing");
    assert_eq!(g.webhook_claim(&id(1), &owner(0), ret), WebhookClaim::InFlight, "still pending, still held");
    assert!(!g.webhook_accept(&id(9), &t), "a token is for its own identity only");
    assert!(!g.webhook_release(&id(9), &t));

    // The holder lets go and another takes over; the first holder is stale now.
    assert!(g.webhook_release(&id(1), &t));
    let t2 = token_of(g.webhook_claim(&id(1), &owner(0), ret), "re-claim");
    assert!(!g.webhook_accept(&id(1), &t), "a stale token must not accept the new holder's claim");
    assert!(!g.webhook_release(&id(1), &t), "a stale token must not release the new holder's claim");
    assert_eq!(g.webhook_claim(&id(1), &owner(0), ret), WebhookClaim::InFlight, "the new holder's claim stands");
    assert!(g.webhook_accept(&id(1), &t2));

    // An accepted identity is never erased, by anyone.
    assert!(!g.webhook_release(&id(1), &t2), "release after accept is not a release");
    assert!(!g.webhook_release(&id(1), &t));
    assert_eq!(g.webhook_claim(&id(1), &owner(0), ret), WebhookClaim::Accepted);
}

fn start_by_the_holder_runs(rig: &dyn Rig) {
    let g = rig.open(cfg(100, None));
    let t = take(&*g, rig, 1, 0);
    assert_eq!(g.webhook_start(&id(1), &t), WebhookStart::Run);
    assert!(g.webhook_accept(&id(1), &t), "a started claim is accepted by its holder");
    assert_eq!(g.webhook_claim(&id(1), &owner(0), Retention::Until(rig.now() + 600)), WebhookClaim::Accepted);
}

/// The host cap: it refuses new identities and evicts nothing.
fn host_cap(rig: &dyn Rig) {
    let g = rig.open(cfg(3, None));
    let ret = Retention::Until(rig.now() + 600);
    let t1 = take(&*g, rig, 1, 0);
    let t2 = take(&*g, rig, 2, 1);
    let _t3 = take(&*g, rig, 3, 0);
    assert_eq!(g.webhook_claim(&id(4), &owner(0), ret), WebhookClaim::Full(FullScope::Host));
    assert_eq!(
        g.webhook_claim(&id(4), &owner(2), ret),
        WebhookClaim::Full(FullScope::Host),
        "any owner meets the host cap"
    );
    // An identity already present answers before the cap is tested.
    assert_eq!(g.webhook_claim(&id(1), &owner(0), ret), WebhookClaim::InFlight);
    assert!(g.webhook_accept(&id(2), &t2));
    assert_eq!(
        g.webhook_claim(&id(2), &owner(1), ret),
        WebhookClaim::Accepted,
        "an accepted identity still answers when full"
    );
    assert_eq!(
        g.webhook_claim(&id(4), &owner(0), ret),
        WebhookClaim::Full(FullScope::Host),
        "no unexpired identity was evicted"
    );
    assert_eq!(g.webhook_claim(&id(3), &owner(0), ret), WebhookClaim::InFlight);
    // A release frees one slot, and only one.
    assert!(g.webhook_release(&id(1), &t1));
    token_of(g.webhook_claim(&id(4), &owner(0), ret), "the freed slot");
    assert_eq!(g.webhook_claim(&id(5), &owner(0), ret), WebhookClaim::Full(FullScope::Host));
}

/// The per-owner cap: a full owner is refused and no one else is.
fn owner_cap(rig: &dyn Rig) {
    let g = rig.open(cfg(10, Some(2)));
    let ret = Retention::Until(rig.now() + 600);
    let _a1 = take(&*g, rig, 1, 0);
    let a2 = take(&*g, rig, 2, 0);
    assert_eq!(g.webhook_claim(&id(3), &owner(0), ret), WebhookClaim::Full(FullScope::Owner));
    token_of(g.webhook_claim(&id(4), &owner(1), ret), "owner B while A is full");
    assert_eq!(
        g.webhook_claim(&id(2), &owner(0), ret),
        WebhookClaim::InFlight,
        "a present identity answers before the owner cap"
    );
    assert!(g.webhook_accept(&id(2), &a2));
    assert_eq!(
        g.webhook_claim(&id(2), &owner(0), ret),
        WebhookClaim::Accepted,
        "an accepted identity answers at the cap"
    );
    assert_eq!(
        g.webhook_claim(&id(3), &owner(0), ret),
        WebhookClaim::Full(FullScope::Owner),
        "accepting freed nothing"
    );
}

/// With the owner cap off one owner is held only by the host cap.
fn owner_cap_off(rig: &dyn Rig) {
    let g = rig.open(cfg(5, None));
    for n in 1..=5 {
        take(&*g, rig, n, 0);
    }
    assert_eq!(
        g.webhook_claim(&id(6), &owner(0), Retention::Until(rig.now() + 600)),
        WebhookClaim::Full(FullScope::Host)
    );
}

/// An identity ages out at its retention and frees its slot; before that it still answers.
fn retention_until(rig: &dyn Rig) {
    let g = rig.open(cfg(2, None));
    let ret = Retention::Until(rig.now() + 100);
    let t1 = token_of(g.webhook_claim(&id(1), &owner(0), ret), "claim 1");
    let t2 = token_of(g.webhook_claim(&id(2), &owner(0), ret), "claim 2");
    assert!(g.webhook_accept(&id(1), &t1));
    assert!(g.webhook_accept(&id(2), &t2));
    rig.advance(50);
    assert_eq!(g.webhook_claim(&id(1), &owner(0), ret), WebhookClaim::Accepted, "kept until its retention");
    assert_eq!(g.webhook_claim(&id(3), &owner(0), ret), WebhookClaim::Full(FullScope::Host));
    rig.advance(51);
    token_of(
        g.webhook_claim(&id(3), &owner(0), Retention::Until(rig.now() + 100)),
        "expired identities freed the guard",
    );
    token_of(
        g.webhook_claim(&id(1), &owner(0), Retention::Until(rig.now() + 100)),
        "an expired identity may be claimed again",
    );
}

/// `For` is added to the store's own clock.
fn retention_for(rig: &dyn Rig) {
    let g = rig.open(cfg(100, None));
    let t = token_of(g.webhook_claim(&id(1), &owner(0), Retention::For(3600)), "claim");
    assert!(g.webhook_accept(&id(1), &t));
    rig.advance(3599);
    assert_eq!(g.webhook_claim(&id(1), &owner(0), Retention::For(3600)), WebhookClaim::Accepted);
    rig.advance(2);
    token_of(g.webhook_claim(&id(1), &owner(0), Retention::For(3600)), "past its retention");
}

/// `github` keeps an identity for 72 hours after the server accepted it (the draft's "Replay"), so a run
/// that takes a minute between the claim and the accept does not shorten the retention by that minute.
pub(crate) fn github_retention_runs_from_acceptance(rig: &dyn Rig) {
    const RETAIN: u64 = 72 * 3600;
    let g = rig.open(cfg(100, None));
    let t = token_of(g.webhook_claim(&id(1), &owner(0), Retention::For(RETAIN)), "claim");
    rig.advance(60);
    assert!(g.webhook_accept(&id(1), &t), "the holder accepts after its minute-long run");
    rig.advance(RETAIN - 30);
    assert_eq!(
        g.webhook_claim(&id(1), &owner(0), Retention::For(RETAIN)),
        WebhookClaim::Accepted,
        "[{}] 72 h less 30 s after acceptance is inside the retention, though 72 h and 30 s after the claim",
        rig.name()
    );
    rig.advance(31);
    token_of(
        g.webhook_claim(&id(1), &owner(0), Retention::For(RETAIN)),
        "72 h and 1 s after acceptance the identity has aged out",
    );
}

fn exactly_one_racer_wins(rig: &dyn Rig) {
    let g = rig.open(cfg(1000, None));
    let ret = Retention::Until(rig.now() + 600);
    let results: Vec<WebhookClaim> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..16).map(|_| s.spawn(|| g.webhook_claim(&id(1), &owner(0), ret))).collect();
        hs.into_iter().map(|h| h.join().expect("racer")).collect()
    });
    let won = results.iter().filter(|c| matches!(c, WebhookClaim::Claimed(_))).count();
    let in_flight = results.iter().filter(|c| matches!(c, WebhookClaim::InFlight)).count();
    assert_eq!((won, in_flight), (1, 15), "{results:?}");
}

type Case = (&'static str, fn(&dyn Rig));

pub(crate) const SHARED_CASES: &[Case] = &[
    ("claim_accept_release", claim_accept_release),
    ("tokens_are_128_random_bits", tokens_are_128_random_bits),
    ("token_fence", token_fence),
    ("start_by_the_holder_runs", start_by_the_holder_runs),
    ("host_cap", host_cap),
    ("owner_cap", owner_cap),
    ("owner_cap_off", owner_cap_off),
    ("retention_until", retention_until),
    ("retention_for", retention_for),
    ("exactly_one_racer_wins", exactly_one_racer_wins),
];

pub(crate) fn run_shared_cases(rig: &dyn Rig) {
    for (name, case) in SHARED_CASES {
        eprintln!("[{}] {name}", rig.name());
        case(rig);
    }
}

// ---- pure rules --------------------------------------------------------------------------------

fn the_owner_cap_defaults_to_a_quarter_of_the_host_cap_and_at_least_one() {
    let c = ReplayCaps::parse(None, None).unwrap();
    assert_eq!((c.host, c.per_owner), (262_144, Some(65_536)));
    assert_eq!(ReplayCaps::parse(Some("8"), None).unwrap().per_owner, Some(2));
    assert_eq!(ReplayCaps::parse(Some("2"), None).unwrap().per_owner, Some(1), "a quarter of 2 is 0, so 1");
    assert_eq!(ReplayCaps::parse(Some("1"), None).unwrap().per_owner, Some(1));
    assert_eq!(ReplayCaps::parse(Some("100"), Some("7")).unwrap().per_owner, Some(7));
    assert_eq!(ReplayCaps::parse(Some("8"), Some("8")).unwrap().per_owner, Some(8), "equal to the host cap is allowed");
}

fn the_owner_cap_is_off_for_zero_and_off() {
    for off in ["0", "off"] {
        assert_eq!(ReplayCaps::parse(Some("100"), Some(off)).unwrap().per_owner, None, "{off}");
    }
}

fn a_bad_cap_refuses_boot_naming_its_variable() {
    let e = ReplayCaps::parse(Some("8"), Some("9")).unwrap_err();
    assert!(e.contains("RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER"), "an owner cap above the host cap: {e}");
    for bad in ["abc", "1.5", "-1", "", " "] {
        let e = ReplayCaps::parse(Some("8"), Some(bad)).unwrap_err();
        assert!(e.contains("RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER"), "owner {bad:?}: {e}");
        let e = ReplayCaps::parse(Some(bad), None).unwrap_err();
        assert!(e.contains("RESTACT_WEBHOOK_MAX_REPLAY_IDS"), "host {bad:?}: {e}");
    }
}

/// The one formula: max(wall + PG op timeout, worker timeout) + 30 s.
fn the_lease_is_the_longer_bound_plus_thirty_seconds() {
    assert_eq!(lease_secs(30_000, 35_000, 30_000), 95, "the defaults");
    assert_eq!(lease_secs(30_000, 35_000, 200_000), 230, "the worker kill timeout dominates");
    assert_eq!(lease_secs(120_000, 5_000, 30_000), 155, "the wall limit and the PG op timeout add");
}

#[test]
fn replay_caps_and_lease_rules() {
    crate::tests::test_support::run_cases!(
        the_owner_cap_defaults_to_a_quarter_of_the_host_cap_and_at_least_one,
        the_owner_cap_is_off_for_zero_and_off,
        a_bad_cap_refuses_boot_naming_its_variable,
        the_lease_is_the_longer_bound_plus_thirty_seconds,
    );
}

// ---- Mem ---------------------------------------------------------------------------------------

struct MemRig(Arc<ManualClock>);

impl Rig for MemRig {
    fn name(&self) -> &'static str {
        "mem"
    }
    fn open(&self, cfg: ReplayConfig) -> Arc<dyn SharedState> {
        Arc::new(InProcessSharedState::with_replay(cfg, self.0.clone()))
    }
    fn now(&self) -> u64 {
        self.0.now_secs()
    }
    fn advance(&self, secs: u64) {
        self.0.advance(secs)
    }
}

fn mem_github_retention_runs_from_acceptance() {
    github_retention_runs_from_acceptance(&MemRig(ManualClock::new()));
}

fn mem_cap_semantics_and_claim_table() {
    run_shared_cases(&MemRig(ManualClock::new()));
}

/// A pending claim ends only with its execution's outcome, however far the clock moves.
fn mem_a_pending_claim_never_lapses() {
    let clock = ManualClock::new();
    let rig = MemRig(clock.clone());
    let g = rig.open(cfg(100, None));
    let t = token_of(g.webhook_claim(&id(1), &owner(0), Retention::Until(T0 + 10)), "claim");
    let tf = token_of(g.webhook_claim(&id(2), &owner(0), Retention::For(10)), "claim for");
    clock.advance(10 * 86_400);
    assert_eq!(g.webhook_claim(&id(1), &owner(0), Retention::Until(T0 + 10)), WebhookClaim::InFlight);
    assert_eq!(g.webhook_claim(&id(2), &owner(0), Retention::For(10)), WebhookClaim::InFlight);
    assert_eq!(g.webhook_start(&id(1), &t), WebhookStart::Run, "the start re-stamp is a no-op");
    assert!(g.webhook_release(&id(1), &t));
    assert!(g.webhook_accept(&id(2), &tf));
    token_of(g.webhook_claim(&id(1), &owner(0), Retention::Until(T0 + 10 + 10 * 86_400)), "after the release");
}

/// A guard survives the operator reset; idempotency does not.
fn mem_reset_keeps_the_guard_and_clears_idempotency() {
    use crate::shared_state::IdemOutcome;
    let rig = MemRig(ManualClock::new());
    let g = rig.open(cfg(100, None));
    let ret = Retention::Until(T0 + 600);
    let t = token_of(g.webhook_claim(&id(1), &owner(0), ret), "claim");
    assert!(g.webhook_accept(&id(1), &t));
    token_of(g.webhook_claim(&id(2), &owner(0), ret), "a pending one");
    assert!(matches!(g.idem_claim("ck"), IdemOutcome::Claimed));
    g.idem_commit("ck", b"x".to_vec());
    g.reset();
    assert_eq!(
        g.webhook_claim(&id(1), &owner(0), ret),
        WebhookClaim::Accepted,
        "an accepted identity survives a reset"
    );
    assert_eq!(g.webhook_claim(&id(2), &owner(0), ret), WebhookClaim::InFlight, "so does a pending claim");
    assert!(matches!(g.idem_claim("ck"), IdemOutcome::Claimed), "the idempotency cache was cleared");
}

fn capture() -> (crate::telemetry::test_capture::CaptureLayer, tracing::subscriber::DefaultGuard) {
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let g = tracing::subscriber::set_default(tracing_subscriber::layer::SubscriberExt::with(
        tracing_subscriber::registry(),
        layer.clone(),
    ));
    (layer, g)
}

pub(crate) fn audit_lines(layer: &crate::telemetry::test_capture::CaptureLayer, reason: &str) -> Vec<String> {
    layer
        .events()
        .iter()
        .filter(|e| e.target == crate::telemetry::facade::TARGET_WEBHOOK_AUDIT)
        .filter_map(|e| e.fields.get("message").cloned())
        .filter(|m| m.starts_with("webhook-audit:") && m.contains(reason))
        .collect()
}

/// The fill gauge, and one warning each time an owner crosses 80% of its cap.
pub(crate) fn fill_gauge_and_warning(rig: &dyn Rig) {
    let g = rig.open(cfg(100, Some(10)));
    let (layer, _guard) = capture();
    let mut held = Vec::new();
    for n in 1..=7u8 {
        held.push((n, take(&*g, rig, n, 0)));
    }
    let f = g.webhook_replay_fill(&owner(0));
    assert_eq!(
        f,
        ReplayFill { owner_count: 7, owner_cap: Some(10), host_count: 7, host_cap: 100 },
        "[{}] pending counts",
        rig.name()
    );
    assert_eq!(g.webhook_replay_fill(&owner(1)).owner_count, 0, "[{}] another owner's fill is its own", rig.name());
    assert!(audit_lines(&layer, "guard-near-full").is_empty(), "[{}] no warning below 80%", rig.name());
    held.push((8, take(&*g, rig, 8, 0)));
    assert_eq!(audit_lines(&layer, "guard-near-full").len(), 1, "[{}] the crossing warns", rig.name());
    held.push((9, take(&*g, rig, 9, 0)));
    held.push((10, take(&*g, rig, 10, 0)));
    assert_eq!(
        g.webhook_claim(&id(11), &owner(0), Retention::Until(rig.now() + 600)),
        WebhookClaim::Full(FullScope::Owner)
    );
    assert_eq!(audit_lines(&layer, "guard-near-full").len(), 1, "[{}] once per crossing, not per claim", rig.name());
    // Fall back under 80%, then cross again.
    for (n, t) in held.drain(5..) {
        assert!(g.webhook_release(&id(n), &t));
    }
    assert_eq!(g.webhook_replay_fill(&owner(0)).owner_count, 5);
    for n in 6..=8u8 {
        take(&*g, rig, n, 0);
    }
    assert_eq!(audit_lines(&layer, "guard-near-full").len(), 2, "[{}] a second crossing warns again", rig.name());
}

/// Expired identities are not in the fill.
pub(crate) fn fill_counts_unexpired_only(rig: &dyn Rig) {
    let g = rig.open(cfg(100, Some(10)));
    let t = token_of(g.webhook_claim(&id(1), &owner(0), Retention::Until(rig.now() + 5)), "claim");
    assert!(g.webhook_accept(&id(1), &t));
    assert_eq!(g.webhook_replay_fill(&owner(0)).owner_count, 1);
    rig.advance(6);
    let f = g.webhook_replay_fill(&owner(0));
    assert_eq!((f.owner_count, f.host_count), (0, 0), "[{}] an expired identity does not count", rig.name());
}

fn mem_the_fill_gauge_and_the_eighty_percent_warning() {
    let rig = MemRig(ManualClock::new());
    fill_gauge_and_warning(&rig);
    fill_counts_unexpired_only(&rig);
}

#[test]
fn mem_replay_guard_cases() {
    crate::tests::test_support::run_cases!(
        mem_github_retention_runs_from_acceptance,
        mem_cap_semantics_and_claim_table,
        mem_a_pending_claim_never_lapses,
        mem_reset_keeps_the_guard_and_clears_idempotency,
        mem_the_fill_gauge_and_the_eighty_percent_warning,
    );
}

// ---- Fs ----------------------------------------------------------------------------------------

pub(crate) const LOG: &str = "webhook-replay.log";

pub(crate) struct FsRig {
    pub(crate) clock: Arc<ManualClock>,
    dir: tempfile::TempDir,
    n: AtomicU64,
}

impl FsRig {
    pub(crate) fn new() -> Self {
        Self { clock: ManualClock::new(), dir: tempfile::tempdir().unwrap(), n: AtomicU64::new(0) }
    }
    fn fresh_root(&self) -> std::path::PathBuf {
        let p = self.dir.path().join(format!("case{}", self.n.fetch_add(1, Ordering::SeqCst)));
        std::fs::create_dir(&p).unwrap();
        p
    }
}

pub(crate) fn open_fs(root: &std::path::Path, clock: &Arc<ManualClock>, cfg: ReplayConfig) -> Arc<dyn SharedState> {
    Arc::new(InProcessSharedState::with_replay_fs(root, cfg, clock.clone()).expect("open the Fs guard"))
}

impl Rig for FsRig {
    fn name(&self) -> &'static str {
        "fs"
    }
    fn open(&self, cfg: ReplayConfig) -> Arc<dyn SharedState> {
        open_fs(&self.fresh_root(), &self.clock, cfg)
    }
    fn now(&self) -> u64 {
        self.clock.now_secs()
    }
    fn advance(&self, secs: u64) {
        self.clock.advance(secs)
    }
}

fn fs_github_retention_runs_from_acceptance() {
    github_retention_runs_from_acceptance(&FsRig::new());
}

/// The log holds the accept-time expiry, so a reopened store ages a github identity from acceptance, not from its claim.
fn fs_github_retention_from_acceptance_survives_a_reopen() {
    const RETAIN: u64 = 72 * 3600;
    let rig = FsRig::new();
    let root = rig.fresh_root();
    let ret = Retention::For(RETAIN);
    {
        let g = open_fs(&root, &rig.clock, cfg(100, None));
        let t = token_of(g.webhook_claim(&id(1), &owner(0), ret), "claim");
        rig.advance(60);
        assert!(g.webhook_accept(&id(1), &t));
    }
    let g = open_fs(&root, &rig.clock, cfg(100, None));
    rig.advance(RETAIN - 30);
    assert_eq!(
        g.webhook_claim(&id(1), &owner(0), ret),
        WebhookClaim::Accepted,
        "72 h less 30 s after acceptance is still a replay"
    );
    rig.advance(31);
    token_of(g.webhook_claim(&id(1), &owner(0), ret), "72 h and 1 s after acceptance the identity is claimable again");
}

fn fs_cap_semantics_and_claim_table() {
    run_shared_cases(&FsRig::new());
}

fn fs_a_pending_claim_never_lapses() {
    let rig = FsRig::new();
    let g = rig.open(cfg(100, None));
    let t = token_of(g.webhook_claim(&id(1), &owner(0), Retention::Until(T0 + 10)), "claim");
    rig.advance(10 * 86_400);
    assert_eq!(g.webhook_claim(&id(1), &owner(0), Retention::Until(T0 + 10)), WebhookClaim::InFlight);
    assert_eq!(g.webhook_start(&id(1), &t), WebhookStart::Run);
}

fn fs_reset_keeps_the_guard_and_clears_idempotency() {
    use crate::shared_state::IdemOutcome;
    let rig = FsRig::new();
    let g = rig.open(cfg(100, None));
    let ret = Retention::Until(T0 + 600);
    let t = token_of(g.webhook_claim(&id(1), &owner(0), ret), "claim");
    assert!(g.webhook_accept(&id(1), &t));
    assert!(matches!(g.idem_claim("ck"), IdemOutcome::Claimed));
    g.idem_commit("ck", b"x".to_vec());
    g.reset();
    assert_eq!(g.webhook_claim(&id(1), &owner(0), ret), WebhookClaim::Accepted);
    assert!(matches!(g.idem_claim("ck"), IdemOutcome::Claimed));
}

fn fs_the_fill_gauge_and_the_eighty_percent_warning() {
    let rig = FsRig::new();
    fill_gauge_and_warning(&rig);
    fill_counts_unexpired_only(&rig);
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// Accept is on disk before it returns: a reader that never saw the guard drop finds the identity.
fn fs_accept_is_appended_before_it_returns() {
    let rig = FsRig::new();
    let root = rig.fresh_root();
    let g = open_fs(&root, &rig.clock, cfg(100, None));
    let t = token_of(g.webhook_claim(&id(0x5A), &owner(0), Retention::Until(T0 + 600)), "claim");
    assert!(g.webhook_accept(&id(0x5A), &t));
    let bytes = std::fs::read(root.join(LOG)).expect("the log exists once an identity is accepted");
    assert!(contains(&bytes, &id(0x5A)), "the accepted identity is in the file already");
    assert!(contains(&bytes, &owner(0)), "with its owner tag");
}

/// A restart keeps accepted identities and forgets every pending claim.
fn fs_an_accepted_identity_survives_a_restart_and_a_pending_one_does_not() {
    let rig = FsRig::new();
    let root = rig.fresh_root();
    let ret = Retention::Until(T0 + 600);
    let pending_token;
    {
        let g = open_fs(&root, &rig.clock, cfg(100, None));
        let a = token_of(g.webhook_claim(&id(1), &owner(0), ret), "a");
        assert!(g.webhook_accept(&id(1), &a));
        pending_token = token_of(g.webhook_claim(&id(2), &owner(0), ret), "pending");
        let r = token_of(g.webhook_claim(&id(3), &owner(0), ret), "released");
        assert!(g.webhook_release(&id(3), &r));
    }
    let g = open_fs(&root, &rig.clock, cfg(100, None));
    assert_eq!(g.webhook_claim(&id(1), &owner(0), ret), WebhookClaim::Accepted, "accepted before the restart");
    let again = token_of(g.webhook_claim(&id(2), &owner(0), ret), "a pending claim lapses at boot");
    assert_ne!(again, pending_token);
    token_of(g.webhook_claim(&id(3), &owner(0), ret), "a released identity");
    assert!(!g.webhook_accept(&id(2), &pending_token), "the old holder's token is not the new claim's");
}

fn fs_the_caps_count_what_the_restart_loaded() {
    let rig = FsRig::new();
    let root = rig.fresh_root();
    let ret = Retention::Until(T0 + 600);
    {
        let g = open_fs(&root, &rig.clock, cfg(2, Some(2)));
        for n in 1..=2 {
            let t = token_of(g.webhook_claim(&id(n), &owner(0), ret), "claim");
            assert!(g.webhook_accept(&id(n), &t));
        }
    }
    let g = open_fs(&root, &rig.clock, cfg(2, Some(2)));
    assert_eq!(
        g.webhook_claim(&id(3), &owner(0), ret),
        WebhookClaim::Full(FullScope::Owner),
        "the loaded identities count against their owner"
    );
    assert_eq!(g.webhook_claim(&id(3), &owner(1), ret), WebhookClaim::Full(FullScope::Host), "and against the host");
}

/// Boot loads the unexpired records only and compacts the file.
fn fs_boot_drops_expired_records_from_memory_and_from_the_file() {
    let rig = FsRig::new();
    let root = rig.fresh_root();
    {
        let g = open_fs(&root, &rig.clock, cfg(100, None));
        let t = token_of(g.webhook_claim(&id(0x77), &owner(0), Retention::Until(T0 + 10)), "claim");
        assert!(g.webhook_accept(&id(0x77), &t));
        let k = token_of(g.webhook_claim(&id(0x78), &owner(0), Retention::Until(T0 + 1000)), "claim");
        assert!(g.webhook_accept(&id(0x78), &k));
    }
    rig.clock.advance(11);
    let g = open_fs(&root, &rig.clock, cfg(100, None));
    token_of(g.webhook_claim(&id(0x77), &owner(0), Retention::Until(T0 + 1000)), "an expired identity is not loaded");
    assert_eq!(g.webhook_claim(&id(0x78), &owner(0), Retention::Until(T0 + 1000)), WebhookClaim::Accepted);
    let bytes = std::fs::read(root.join(LOG)).unwrap();
    assert!(!contains(&bytes, &id(0x77)), "the compacted file no longer holds the expired record");
    assert!(contains(&bytes, &id(0x78)));
}

/// A crash mid-append leaves a short last record; the whole ones before it still count.
fn fs_a_torn_last_record_is_ignored() {
    let rig = FsRig::new();
    let root = rig.fresh_root();
    let ret = Retention::Until(T0 + 600);
    {
        let g = open_fs(&root, &rig.clock, cfg(100, None));
        for n in [1u8, 2] {
            let t = token_of(g.webhook_claim(&id(n), &owner(0), ret), "claim");
            assert!(g.webhook_accept(&id(n), &t));
        }
    }
    let path = root.join(LOG);
    let len = std::fs::metadata(&path).unwrap().len();
    std::fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(len - 1).unwrap();
    let g = open_fs(&root, &rig.clock, cfg(100, None));
    assert_eq!(g.webhook_claim(&id(1), &owner(0), ret), WebhookClaim::Accepted, "the whole record before the tear");
    let t = token_of(g.webhook_claim(&id(2), &owner(0), ret), "the torn record is not an identity");
    assert!(g.webhook_accept(&id(2), &t));
    drop(g);
    let g = open_fs(&root, &rig.clock, cfg(100, None));
    assert_eq!(
        g.webhook_claim(&id(2), &owner(0), ret),
        WebhookClaim::Accepted,
        "the file is sound again after the boot"
    );
}

/// Boot removes a half-written compaction and does not install it.
fn fs_boot_removes_a_leftover_tmp_and_keeps_the_log() {
    let rig = FsRig::new();
    let root = rig.fresh_root();
    let ret = Retention::Until(T0 + 600);
    {
        let g = open_fs(&root, &rig.clock, cfg(100, None));
        let t = token_of(g.webhook_claim(&id(1), &owner(0), ret), "claim");
        assert!(g.webhook_accept(&id(1), &t));
    }
    let tmp = root.join(format!("{LOG}.tmp"));
    std::fs::write(&tmp, vec![0x42u8; 200]).unwrap();
    let g = open_fs(&root, &rig.clock, cfg(100, None));
    assert!(!tmp.exists(), "the leftover tmp is removed at boot");
    assert_eq!(g.webhook_claim(&id(1), &owner(0), ret), WebhookClaim::Accepted, "the log, not the tmp, is the truth");
}

/// A growing log is compacted when it is twice its live size, so the file stays bounded.
fn fs_the_log_is_compacted_when_it_doubles() {
    let rig = FsRig::new();
    let root = rig.fresh_root();
    let g = open_fs(&root, &rig.clock, cfg(10_000, None));
    let mut one = 0;
    for round in 0..200u8 {
        // Each short-lived identity is accepted, then ages out: dead weight in the file.
        let n = round;
        let t = token_of(g.webhook_claim(&id(n), &owner(0), Retention::Until(rig.clock.now_secs() + 5)), "claim");
        assert!(g.webhook_accept(&id(n), &t));
        if round == 0 {
            one = std::fs::metadata(root.join(LOG)).unwrap().len();
        }
        rig.clock.advance(6);
    }
    let live = std::fs::metadata(root.join(LOG)).unwrap().len();
    assert!(one > 0);
    assert!(
        live < 100 * one,
        "200 expired records were compacted away, the file holds {live} bytes (one record is {one})"
    );
}

/// The guard file is parent-only and lives in the data directory, not the store: it is not a store
/// artifact, and a snapshot carries it beside `store/` (see the live-checkpoint test below for its place
/// in the copy order).
fn fs_the_replay_log_is_not_a_store_artifact() {
    let root = std::path::Path::new("/store");
    let plan = crate::store::checkpoint_plan(root);
    assert!(!plan.iter().any(|p| p == &root.join(LOG)), "{LOG} is not in the store's plan: {plan:?}");
    assert!(!crate::store::STORE_ARTIFACTS.contains(&LOG));
}

/// An operator reset empties the store but never unlinks the open guard file.
fn fs_wipe_all_leaves_the_log_in_place_and_appendable() {
    let rig = FsRig::new();
    let root = rig.fresh_root();
    let store = crate::store::FsStore::open(&root).unwrap();
    let ret = Retention::Until(T0 + 600);
    let g = open_fs(&root, &rig.clock, cfg(100, None));
    let a = token_of(g.webhook_claim(&id(1), &owner(0), ret), "a");
    assert!(g.webhook_accept(&id(1), &a));
    crate::store::Store::wipe_all(&store).unwrap();
    assert!(root.join(LOG).is_file(), "wipe_all did not unlink the guard file");
    let b = token_of(g.webhook_claim(&id(2), &owner(0), ret), "b");
    assert!(g.webhook_accept(&id(2), &b), "an append after the wipe lands in the file");
    drop(g);
    let g = open_fs(&root, &rig.clock, cfg(100, None));
    assert_eq!(g.webhook_claim(&id(1), &owner(0), ret), WebhookClaim::Accepted);
    assert_eq!(g.webhook_claim(&id(2), &owner(0), ret), WebhookClaim::Accepted);
}

/// A worker opens the store too; only the parent's guard build may load, compact or clean up.
fn fs_opening_the_store_leaves_the_log_and_a_tmp_alone() {
    let rig = FsRig::new();
    let root = rig.fresh_root();
    let log = root.join(LOG);
    let tmp = root.join(format!("{LOG}.tmp"));
    std::fs::write(&log, vec![0x11u8; 123]).unwrap();
    std::fs::write(&tmp, vec![0x22u8; 45]).unwrap();
    drop(crate::store::FsStore::open(&root).unwrap());
    drop(crate::store::FsStore::open_with_object_cap(&root, Some(10)).unwrap());
    drop(crate::store::FsStore::open_for_worker(&root, None, None).unwrap());
    assert_eq!(std::fs::read(&log).unwrap(), vec![0x11u8; 123], "the log is as it was");
    assert_eq!(std::fs::read(&tmp).unwrap(), vec![0x22u8; 45], "the tmp is as it was");
}

/// A log that cannot be written keeps the accepted identity in memory but admits no new one, and
/// recovers once a rewrite works. An identity already present still answers.
fn fs_an_unwritable_log_refuses_new_claims_until_a_rewrite_succeeds() {
    let rig = FsRig::new();
    let root = rig.fresh_root();
    let state = InProcessSharedState::with_replay_fs(&root, cfg(100, None), rig.clock.clone()).unwrap();
    let ret = Retention::Until(T0 + 600);
    let t = token_of(state.webhook_claim(&id(1), &owner(0), ret), "claim");
    let pending = token_of(state.webhook_claim(&id(2), &owner(0), ret), "a pending one");
    let fault = state.replay_fault();
    fault.store(true, Ordering::SeqCst);
    assert!(state.webhook_accept(&id(1), &t), "the identity is accepted in memory");
    assert_eq!(
        state.webhook_claim(&id(3), &owner(0), ret),
        WebhookClaim::Unavailable,
        "a new identity is refused while the log is unwritable"
    );
    assert_eq!(
        state.webhook_claim(&id(1), &owner(0), ret),
        WebhookClaim::Accepted,
        "the accepted identity still answers"
    );
    assert_eq!(state.webhook_claim(&id(2), &owner(0), ret), WebhookClaim::InFlight, "so does a pending one");
    fault.store(false, Ordering::SeqCst);
    token_of(state.webhook_claim(&id(3), &owner(0), ret), "claims resume once a rewrite succeeds");
    assert!(state.webhook_release(&id(2), &pending));
    drop(state);
    let g = open_fs(&root, &rig.clock, cfg(100, None));
    assert_eq!(
        g.webhook_claim(&id(1), &owner(0), ret),
        WebhookClaim::Accepted,
        "the recovered log holds the identity accepted during the fault"
    );
}

/// With no random bytes there is no holder token, so the claim is refused as unavailable and records nothing.
fn a_failed_random_source_refuses_the_claim_as_unavailable() {
    let g = InProcessSharedState::with_replay(cfg(100, None), ManualClock::new());
    let ret = Retention::Until(T0 + 600);
    crate::webhook_replay::RANDOM_DOWN.set(true);
    let refused = g.webhook_claim(&id(1), &owner(0), ret);
    crate::webhook_replay::RANDOM_DOWN.set(false);
    assert_eq!(refused, WebhookClaim::Unavailable);
    token_of(g.webhook_claim(&id(1), &owner(0), ret), "nothing was recorded");
}

/// An identity accepted while `state/` is being copied is in the snapshot's log, because the log is
/// copied after it, so an identity is not left behind by a delivery that finished before the log copy.
fn fs_a_live_checkpoint_copies_the_log_after_state() {
    let rig = FsRig::new();
    let root = rig.fresh_root();
    drop(crate::store::FsStore::open(crate::store::fs_store_root(&root)).unwrap());
    let g = open_fs(&root, &rig.clock, cfg(100, None));
    let t = token_of(g.webhook_claim(&id(1), &owner(0), Retention::Until(T0 + 600)), "claim");
    let snap = rig.fresh_root().join("snap");
    crate::store::copy_snapshot_with(&crate::store::fs_store_root(&root), Some(&root.join(LOG)), &snap, |p| {
        if p.ends_with("state") {
            assert!(g.webhook_accept(&id(1), &t), "the delivery commits while the snapshot is being taken");
        }
    })
    .unwrap();
    let bytes = std::fs::read(snap.join(LOG)).expect("the snapshot has the log");
    assert!(contains(&bytes, &id(1)), "the identity accepted after state/ was copied is in the snapshot's log");
}

#[test]
fn fs_replay_guard_core_and_restart_cases() {
    crate::tests::test_support::run_cases!(
        fs_github_retention_runs_from_acceptance,
        fs_github_retention_from_acceptance_survives_a_reopen,
        fs_cap_semantics_and_claim_table,
        fs_a_pending_claim_never_lapses,
        fs_reset_keeps_the_guard_and_clears_idempotency,
        fs_the_fill_gauge_and_the_eighty_percent_warning,
        fs_accept_is_appended_before_it_returns,
        fs_an_accepted_identity_survives_a_restart_and_a_pending_one_does_not,
        fs_the_caps_count_what_the_restart_loaded,
        fs_boot_drops_expired_records_from_memory_and_from_the_file,
    );
}

#[test]
fn fs_replay_guard_recovery_and_checkpoint_cases() {
    crate::tests::test_support::run_cases!(
        fs_a_torn_last_record_is_ignored,
        fs_boot_removes_a_leftover_tmp_and_keeps_the_log,
        fs_the_log_is_compacted_when_it_doubles,
        fs_the_replay_log_is_not_a_store_artifact,
        fs_wipe_all_leaves_the_log_in_place_and_appendable,
        fs_opening_the_store_leaves_the_log_and_a_tmp_alone,
        fs_an_unwritable_log_refuses_new_claims_until_a_rewrite_succeeds,
        a_failed_random_source_refuses_the_claim_as_unavailable,
        fs_a_live_checkpoint_copies_the_log_after_state,
    );
}
