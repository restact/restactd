//! ADR-0108 D1 — the second `Policy` constructor, beside
//! `Policy::default_for`, that a verb created through `POST /v1/modules` is
//! born with: owner-only for every stored action.
//!
//! RED-BEFORE-GREEN: `Policy::owner_only` does not exist yet, so this target
//! fails to compile (E0599). The ADR suggests the name `owner_only`; if the
//! implementer picks another name, renaming the one call here is the only
//! permitted change to this file. It is a separate integration target so the
//! missing symbol does not mask the in-crate HTTP tests' own failures.
//!
//! `Subject` is not exported, so the lists are compared through `Debug`.

use restactd::Policy;

fn owner_only_is_owner_only_for_every_action() {
    let p = Policy::owner_only("alice");
    assert_eq!(p.owner, "alice");
    assert_eq!(format!("{:?}", p.read), "[Owner]");
    assert_eq!(format!("{:?}", p.execute), "[Owner]");
    assert_eq!(format!("{:?}", p.write), "[Owner]");
}

fn default_for_keeps_its_public_profile() {
    let p = Policy::default_for("alice");
    assert_eq!(p.owner, "alice");
    assert_eq!(format!("{:?}", p.read), "[Public]");
    assert_eq!(format!("{:?}", p.execute), "[Public]");
    assert_eq!(format!("{:?}", p.write), "[Owner]");
}

#[test]
fn adr0108_born_private_policy_batch_01() {
    batch!(
        owner_only_is_owner_only_for_every_action,
        default_for_keeps_its_public_profile,
    );
}
