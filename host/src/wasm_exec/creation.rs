//! The rules a write that creates an object is judged by, in one order. The write sites take their admission rules
//! from here, and the answer for an object the caller may not read walks every rule over an empty path.

use super::data::{check_object_write, FreePre, InflightOf, WriteFlags, NO_SUBJECT_REFUSAL};
use super::*;
use crate::ancestry_guard::{CreateOrigin, CLAIM_CODE};
use std::collections::BTreeSet;

#[derive(Clone, Copy)]
pub(super) enum CreationRule {
    Depth,
    Gate,
    Resolved,
    PolicyAuthority,
    WriteCheck,
    HeldMount,
    Precondition,
    Connector,
    MountBirth,
    Size,
    GovernorHold,
    Count,
    Ancestry,
    Storage,
    Subject,
}

/// May this caller create here at all? Only the hidden answer walks this list: every write site decides the same
/// rules itself, so a rule added here belongs at each of them.
pub(super) const AUTHORITY: &[CreationRule] = &[
    CreationRule::Depth,
    CreationRule::Gate,
    CreationRule::Resolved,
    CreationRule::PolicyAuthority,
    CreationRule::WriteCheck,
    CreationRule::HeldMount,
    CreationRule::Precondition,
    CreationRule::Connector,
    CreationRule::MountBirth,
];

/// Then: may what they create be stored? The order is ADR-0129 D4's (size, count, guard), with ADR-0209's hold,
/// ADR-0152's storage and ADR-0173 D7's missing subject.
pub(super) const ADMISSION: &[CreationRule] = &[
    CreationRule::Size,
    CreationRule::GovernorHold,
    CreationRule::Count,
    CreationRule::Ancestry,
    CreationRule::Storage,
    CreationRule::Subject,
];

const NO_ATTRS: &crate::store::Attrs = &BTreeMap::new();
const NO_REMOVALS: &BTreeSet<String> = &BTreeSet::new();

/// What the size rule measures: `base` with `extra` merged in, and the caller's `$owner` where the write stamps it.
pub(super) struct SizedRow<'a> {
    pub(super) base: &'a crate::store::Attrs,
    pub(super) extra: Option<(&'a str, &'a serde_json::Value)>,
    pub(super) stamps_owner: bool,
}

/// The binary write the storage rule charges, over the row `current`.
pub(super) struct BlobCharge<'a> {
    pub(super) current: &'a crate::store::Attrs,
    pub(super) len: u64,
    pub(super) inflight: InflightOf<'a>,
}

/// Asks the governor hold: `Ok(false)` stores nothing and runs the write body again (ADR-0209).
pub(super) type HoldFn<'h> = dyn FnMut() -> std::result::Result<bool, InvokeError> + 'h;

/// One write as the rules see it. A rule whose input is absent passes.
pub(super) struct Creation<'a, 'h> {
    pub(super) path: &'a str,
    pub(super) principal: &'a Principal,
    pub(super) origin: CreateOrigin,
    pub(super) site: &'a str,
    /// The members the write carries, as `AUTHORITY` judges them.
    pub(super) incoming: &'a crate::store::Attrs,
    /// The names in `incoming` that the write removes.
    pub(super) removals: &'a BTreeSet<String>,
    /// The request's precondition.
    pub(super) pre: FreePre<'a>,
    /// A write the invocation holds until commit.
    pub(super) held: bool,
    /// False for a write of a stored object, which takes no place in the owner's count and claims no path.
    pub(super) creates: bool,
    /// The invocation deleted the stored object, so the write takes a place in the count again.
    pub(super) recreates: bool,
    /// The answer for an object the caller may not read: nothing is admitted, so no exemption is logged.
    pub(super) hidden: bool,
    pub(super) sized: Option<SizedRow<'a>>,
    /// The frame's buffer already leaves something set here, so its creation is counted.
    pub(super) counted: bool,
    /// The other creations staged and not yet stored.
    pub(super) pending: u64,
    pub(super) blob: Option<BlobCharge<'a>>,
    /// The anonymous `set-subject`: every other rule, then no write (ADR-0173 D7).
    pub(super) no_subject: bool,
    pub(super) hold: Option<&'a mut HoldFn<'h>>,
    /// The guard's answer the frame keeps: `None` not asked, `Some(None)` admitted, else the refusal's detail.
    pub(super) verdict: Option<&'a mut Option<Option<String>>>,
}

impl<'a> Creation<'a, '_> {
    /// A write with nothing to judge yet.
    pub(super) fn new(path: &'a str, principal: &'a Principal, origin: CreateOrigin, site: &'a str) -> Self {
        Creation {
            path,
            principal,
            origin,
            site,
            incoming: NO_ATTRS,
            removals: NO_REMOVALS,
            pre: None,
            held: false,
            creates: false,
            recreates: false,
            hidden: false,
            sized: None,
            counted: false,
            pending: 0,
            blob: None,
            no_subject: false,
            hold: None,
            verdict: None,
        }
    }
}

/// How far `admit` got without a refusal.
pub(super) enum Admitted {
    Yes,
    /// The governor hold's first pass: store nothing.
    RunAgain,
}

impl ExecCtx {
    /// The first refusal of `rules`, in their order. `AUTHORITY` judges the write over an empty path.
    pub(super) fn admit(
        &self,
        rules: &[CreationRule],
        c: &mut Creation<'_, '_>,
    ) -> std::result::Result<Admitted, InvokeError> {
        let mut effective = None;
        let mut policy_write_authorized = false;
        for rule in rules {
            match rule {
                CreationRule::Depth => refuse_new_object_depth(c.path)?,
                CreationRule::Gate => {
                    let has_policy = c.incoming.contains_key("$policy");
                    self.check_creation_gate(c.path, NO_ATTRS, c.principal, has_policy)?;
                }
                CreationRule::Resolved => {
                    effective.insert(self.effective_object_policy(c.path, NO_ATTRS)).require_resolved()?;
                }
                CreationRule::PolicyAuthority => {
                    if c.incoming.contains_key("$policy") {
                        policy_write_authorized = self.authorize_policy_write(c.path, NO_ATTRS, c.principal)?;
                    }
                }
                CreationRule::WriteCheck => check_object_write(
                    &self.registry,
                    c.path,
                    c.principal,
                    NO_ATTRS,
                    c.incoming,
                    effective.get_or_insert_with(|| self.effective_object_policy(c.path, NO_ATTRS)),
                    WriteFlags { policy_write_authorized, pending_create: false },
                )?,
                CreationRule::HeldMount => {
                    if c.held && self.is_secret_mount_path(c.path) {
                        return Err(InvokeError::Forbidden(format!(
                            "'{}' is on the secrets mount and is born only through the 'seal' verb or a data-plane write",
                            c.path
                        )));
                    }
                }
                CreationRule::Precondition => {
                    if let Some(check) = c.pre {
                        check(NO_ATTRS)?;
                    }
                }
                CreationRule::Connector => {
                    if let Some(e) = crate::egress::connector_birth_refusal(
                        self.egress_connector_prefix.as_deref(),
                        c.path,
                        true,
                        c.incoming.str_of("$policy"),
                    ) {
                        return Err(InvokeError::Refused { code: e.code.to_string(), detail: e.detail });
                    }
                }
                CreationRule::MountBirth => {
                    if self.is_secret_mount_path(c.path) {
                        if let Some(detail) = crate::secrets::birth_policy_refusal(c.incoming.str_of("$policy")) {
                            return Err(InvokeError::BadRequest(detail));
                        }
                    }
                }
                CreationRule::Size => {
                    if let Some(row) = &c.sized {
                        let stamp = row.stamps_owner.then(|| c.principal.label());
                        check_object_size_stamped(row.base, row.extra, stamp)?;
                    }
                }
                CreationRule::GovernorHold => {
                    if let Some(hold) = c.hold.as_mut() {
                        if !hold()? {
                            return Ok(Admitted::RunAgain);
                        }
                    }
                }
                CreationRule::Count => {
                    if (c.creates || c.recreates) && !c.counted {
                        self.check_object_count(c.path, c.principal, c.pending)?;
                    }
                }
                CreationRule::Ancestry => {
                    if c.creates {
                        self.ancestry_rule(c)?;
                    }
                }
                CreationRule::Storage => {
                    if let Some(b) = &c.blob {
                        self.check_blob_storage(c.path, c.principal, b.current, b.len, b.inflight)?;
                    }
                }
                CreationRule::Subject => {
                    if c.no_subject {
                        return Err(InvokeError::Forbidden(NO_SUBJECT_REFUSAL.into()));
                    }
                }
            }
        }
        Ok(Admitted::Yes)
    }

    /// The guard, asked once where the frame keeps its answer. Only an admission or a refusal is kept.
    fn ancestry_rule(&self, c: &mut Creation<'_, '_>) -> std::result::Result<(), InvokeError> {
        let ask = || self.guard_creation(c.path, c.principal, c.origin, c.site, c.hidden);
        let Some(kept) = c.verdict.as_deref_mut() else { return ask() };
        let answer = match kept {
            Some(answer) => answer.clone(),
            None => {
                let answer = match ask() {
                    Ok(()) => None,
                    Err(InvokeError::Refused { detail, .. }) => Some(detail),
                    Err(e) => return Err(e),
                };
                kept.insert(answer).clone()
            }
        };
        match answer {
            Some(detail) => Err(InvokeError::Refused { code: CLAIM_CODE.into(), detail }),
            None => Ok(()),
        }
    }

    /// What `c` is told with nothing stored at its path: the first refusal of the rules, else `not-found`, so never
    /// a success. `own` is what a held write's frame would leave there besides `c.incoming`.
    pub(super) fn hidden_answer(&self, c: Creation<'_, '_>, own: &crate::store::Attrs) -> InvokeError {
        // The size of what this write alone would create, never of what is stored.
        let mut created = own.clone();
        created.extend(c.incoming.clone());
        // A mount birth stamps `$policy` whether or not the write removes it.
        created.retain(|k, _| k == "$policy" || !c.removals.contains(k));
        let sized = SizedRow { base: &created, extra: None, stamps_owner: true };
        let blob = c.blob.map(|b| BlobCharge { current: NO_ATTRS, ..b });
        let mut c = Creation { creates: true, hidden: true, sized: Some(sized), blob, ..c };
        match self.admit(AUTHORITY, &mut c) {
            Ok(_) => self.hidden_admission(c),
            Err(e) => e,
        }
    }

    /// The admission rules alone over an empty path, for a write whose authority is already decided. Never a
    /// success.
    pub(super) fn hidden_admission(&self, c: Creation<'_, '_>) -> InvokeError {
        let mut c = Creation { creates: true, hidden: true, counted: false, hold: None, ..c };
        match self.admit(ADMISSION, &mut c) {
            Ok(_) => InvokeError::NotFound,
            Err(e) => e,
        }
    }
}
