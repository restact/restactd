//! Persistence: a content-addressed blob store + a verb-deployment manifest.
//!
//! Two backends behind the `Store` trait (ADR-0016): `MemStore` (in-memory,
//! ephemeral — the default, for tests and the spike) and `FsStore` (a
//! content-addressed directory + a JSON manifest, durable across restarts).
//! Component bytes are addressed by SHA-256, so identical modules are stored
//! once.

use crate::object_log::{self, Change};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;
use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(crate) mod path_set;
mod rule_files;

use path_set::PathSet;

use crate::policy::{
    parse_subjects, render_subjects, ObjectPolicy, PropAcl, PropScope, PropertyDef, PublishList, Subject,
};
use crate::sync::LockExt;
use crate::wasm_exec::{VerbKind, UNKNOWN_KIND};

mod record_scan;

/// An object's attribute map: property name to typed JSON value (ADR-0136).
pub type Attrs = BTreeMap<String, serde_json::Value>;

/// String view of an attribute: a non-string member reads as absent, so every `$` reader fails
/// closed on a typed value instead of coercing it (ADR-0136 D6).
pub trait AttrsExt {
    fn str_of(&self, key: &str) -> Option<&str>;
}
impl AttrsExt for Attrs {
    fn str_of(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(serde_json::Value::as_str)
    }
}
/// The owner a non-string `$owner` resolves to (ADR-0136 D6): it contains a control character, which
/// no subject may carry, so it equals no caller and `Subject::Owner` matches nobody, anonymous included.
pub const UNMATCHABLE_OWNER: &str = "\u{0}non-string-owner";

/// A value as text for the text-only readers (`get`, the string shims): a string verbatim, anything
/// else its canonical JSON (ADR-0136 D7).
pub fn value_text(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        other => crate::canonical_json::canonical_json(other),
    }
}

/// Bytes a value counts toward `MAX_OBJECT_BYTES`: a string's UTF-8 length, else its canonical JSON
/// length (ADR-0136 D6).
pub fn value_size(v: &serde_json::Value) -> usize {
    match v {
        serde_json::Value::String(s) => s.len(),
        other => crate::canonical_json::canonical_json_len(other),
    }
}

/// Lowercase hex SHA-256 of `bytes` — the content-address key.
pub fn sha256_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(2 * digest.len());
    for b in digest {
        hex.push(char::from(DIGITS[usize::from(b >> 4)]));
        hex.push(char::from(DIGITS[usize::from(b & 0xf)]));
    }
    hex
}

/// Seconds since the Unix epoch (0 if the clock is before it).
pub fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// A persisted verb deployment: provenance plus everything needed to rebuild
/// the in-memory resolution index on restart. The component bytes live in the
/// blob store, referenced by `sha256`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeploymentRecord {
    pub route: String,
    pub kind: VerbKind,
    pub sha256: String,
    pub fuel: u64,
    pub memory_bytes: usize,
    pub wall_clock_ms: u64,
    #[serde(default)]
    pub allowed_calls: Vec<String>,
    /// The declared edges recorded as action calls, a sorted subset of `allowed_calls`; every other edge
    /// is a function call, so a record without the field reads as all function calls (ADR-0043).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub action_calls: Vec<String>,
    /// The owner each exact declared edge reached when the code or declarations were written; lent authority reaches
    /// only these and the lender (ADR-0197). Absent reads empty. Server-side only.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub call_owners: std::collections::BTreeMap<String, String>,
    /// Interface ids the verb imports (its capability manifest), captured at
    /// deploy time so the verb can be indexed WITHOUT recompiling on load
    /// (PERF-C2). Authoritative: an empty list means the verb imports nothing.
    #[serde(default)]
    pub imports: Vec<String>,
    #[serde(default = "default_media_type")]
    pub source_media_type: String,
    #[serde(default)]
    pub created_at_unix: u64,
    // Authorization (ADR-0017/ADR-0007/ADR-0032): each action is an OR-list of
    // canonical subject matchers (`public`/`owner`/`sub:`/`role:`/`group:`/
    // `scope:`/`claim:`). A pre-ADR-0032 record stored a single string ("public" |
    // "owner"); `de_string_or_vec` still loads that as a one-element list, so old
    // manifests upgrade transparently.
    #[serde(default = "anon_owner")]
    pub owner: String,
    #[serde(default = "default_read_acl", deserialize_with = "de_string_or_vec")]
    pub read: Vec<String>,
    #[serde(default = "default_read_acl", deserialize_with = "de_string_or_vec")]
    pub execute: Vec<String>,
    #[serde(default = "default_write_acl", deserialize_with = "de_string_or_vec")]
    pub write: Vec<String>,
    // The DECLARED capability grants (`?compose=`/`?object=`/`?event=`/`?llm=`; ADR-0205 says what an
    // omitted flag records), not the effective ones: the effective grant is the declaration AND the code's imports, computed
    // where the verb is indexed. A code-only replacement keeps these, so one that drops an import and a
    // later one that restores it end granted.
    // Whether the host grants compose.
    #[serde(default = "grant_true")]
    pub granted_compose: bool,
    // Whether the host grants object-data access (ADR-0023). Default true so a record whose code later
    // gains an `object` import is granted; a verb that never imports `object` is unaffected
    // (AND-ed with declares_data at index time).
    #[serde(default = "grant_true")]
    pub granted_data: bool,
    // Whether the host grants event publish (ADR-0030). Default true; AND-ed with declares_event at
    // index time.
    #[serde(default = "grant_true")]
    pub granted_event: bool,
    // Whether the host grants the `llm` typed-connector capability (ADR-0095). Default FALSE, unlike
    // the three above: `llm` is credentialed and spend-bearing (D6), and the AND with `declares_llm`
    // alone is not enough, since for a script verb `declares_llm` reads the RUNNER's imports, so
    // with a true default a rebuilt runner would grant every stored script manifest, a
    // `function`-kind one included (it is never effective for a function either). See
    // `legacy_record_with_no_granted_llm_field_reloads_as_not_granted`
    // (`wasm_exec/deploy.rs`).
    #[serde(default)]
    pub granted_llm: bool,
    // The capabilities (by grant-flag name) that some deployment of this verb's code declared, so the
    // `granted_*` value above is a decision and not a default (ADR-0205). Absent in an older record,
    // which holds a decision for each capability its current code imports (`held_grants`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grants_held: Option<Vec<String>>,
    /// The HTTP-verb declaration (ADR-0161 D4); absent for a verb that is not one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http: Option<crate::http_verb::HttpDecl>,
    // The output media type the author declared (e.g. `text/html`); absent → the default for the
    // current code's language, which is never stored (ADR-0198).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub produces: Option<String>,
    // Deployer-authored description (ADR-0102): declared at deploy
    // (`?description=`), reflected verbatim (never redacted) in discovery,
    // `:meta`, `/openapi.json` and the `/mcp` facet's `list_verbs`. Absent in a
    // pre-ADR-0102 record → reloads as none, as a pre-grant record reloads as
    // not granted (`legacy_record_with_no_description_field_reloads_as_none`,
    // `wasm_exec/deploy.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    // Feature tokens the verb requires; absent means none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
    // ADR-0137: declared input/output JSON Schemas; absent = none (legacy records reload as none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<serde_json::Value>,
    // Content hash of the SOURCE representation for a verb deployed from a source
    // language interpreted by a shared runtime (ADR-0024). `sha256` then points at
    // the shared runner component; this points at the stored source. `None` for an
    // ordinary wasm verb (so framing/interpretation is keyed on its presence).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sha256: Option<String>,
    /// `sha256` names a component, set by the host when it writes the record (never a deploy parameter), so a
    /// restore in an isolation worker need not read the blob to learn it. Absent means unknown (the restore
    /// reads the blob); a rewrite carries it unchanged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub component: bool,
    // Declared data properties on this verb's object (ADR-0020). Empty = none
    // declared → all attributes default to instance-scoped, mutable, public.
    #[serde(default)]
    pub data_properties: Vec<PropertyDefRecord>,
    // Runs-as-owner (ADR-0044): the verb executes with its owner's authority,
    // opted in at deploy (`?runs_as=owner`). Absent in older manifests → false
    // (today's runs-as-caller), so pre-existing records are unaffected.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub runs_as_owner: bool,
    // The invoker grant (ADR-0084): the verb may read `identity.invoker()`,
    // opted in at deploy (`?invoker=1`). Absent in older manifests → false
    // (deny-by-default), so pre-existing records are unaffected.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub invoker_grant: bool,
    // The policy's `invokerVia` accounts, as `sub:<id>` (ADR-0084 rule 7).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invoker_via: Vec<String>,
    // ADR-0111 D4: a lifecycle hook paused by an operator reown does not fire until its owner
    // runs a code act. Absent in older manifests -> false (unpaused).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
    // ---- ADR-0089 (verb deployment history and rollback) -------------------
    // The authenticated subject that performed the CURRENT deployment (the
    // actual redeployer under ADR-0060 D2, which may differ from `owner`
    // above). `None` when the deploy was anonymous, or when this record
    // predates this ADR. Carried FORWARD unchanged by a policy/props rewrite
    // (see `apply_history`) — it names who deployed the CODE currently bound,
    // not who last touched the record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployed_by: Option<String>,
    // Set once, at fresh-key creation, and carried forward VERBATIM on every
    // subsequent rewrite (including a code change) — `created_at_unix` above
    // means "last rewrite"; this means "first ever deploy of this route".
    // `None` for a record predating this ADR (never backfilled — see the
    // "zero migration" consequence in ADR-0089).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_deployed_at_unix: Option<u64>,
    // Refreshed ONLY when the effective hash triple (`sha256`,
    // `source_sha256`, `source_media_type`) changes; a policy/props/meta
    // rewrite carries it forward unchanged, paired with `deployed_by` above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_deployed_at_unix: Option<u64>,
    // Newest-first bounded ring of superseded deployments (ADR-0089 D1/D2),
    // capped at `HISTORY_LIMIT`. Default empty — absent entirely on the wire
    // for a record with no history yet (`skip_serializing_if`), so an
    // unrelated deploy on a route that has never had a code change costs
    // nothing extra in the FsStore manifest rewrite.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<DeploymentHistoryEntry>,
    // ADR-0109 D6 c: the delegation state of this verb -- the elevated-code
    // stamp and the provenance of the current version. Server-side only: the
    // grant ids in it are NEVER on the wire (D9); `meta`/`history` show the
    // actor id alone. Absent in an older manifest and for every verb no
    // delegated credential ever wrote.
    #[serde(default, skip_serializing_if = "DelegationState::is_empty")]
    pub delegation: DelegationState,
    // ADR-0191 D7: who put this verb in place, one principal per kind of write, so the discovery
    // ownership marker can tell the owner's own work from a write-grantee's. Each is refreshed by
    // every write of its kind, changed or not, which `deployed_by` is not. Absent means another
    // principal's: a record from before the fields, a bootstrap install, an anonymous write.
    /// The latest write of the verb's code (a deployment, `PUT :verb/code`, a rollback).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_written_by: Option<String>,
    /// The latest code write was made by the verb's owner with a full-authority credential, not a delegated
    /// one (ADR-0196 D3). Absent reads false, so a record without it is refused under lent authority.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub code_full_authority: bool,
    /// The latest code write was made by the verb's owner through a delegated credential (ADR-0196 D3). Only
    /// this mark answers `403 delegation-bound`; a record with neither member is `503 unavailable`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub code_written_delegated: bool,
    /// The latest deployment, which sets the description and schemas with the call graph.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declarations_written_by: Option<String>,
    /// The latest write of the data-property declarations (`PUT :verb/props`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub props_written_by: Option<String>,
}

/// A delegation a write was made under, as the host remembers it (ADR-0109
/// D6 c): the grant id (server-side only), the actor (the only part ever shown,
/// as `boundVia`/`deployedVia`) and the grant's subject AT THAT TIME, so the
/// subject's own "keep this" still clears the stamp after the grant record is
/// gone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegatedWrite {
    pub grant: String,
    pub actor: String,
    pub subject: String,
}

/// The provenance of one deployed VERSION (ADR-0109 D6 c, D9): `via` is the
/// actor of the delegated credential that performed the deployment (shown beside
/// `deployedBy`, tied to it); `version` is the delegation the CODE was written
/// under, which travels with the version into the history ring and back on a
/// rollback, so a rollback can re-stamp it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionProvenance {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<DelegatedWrite>,
}

impl VersionProvenance {
    pub fn is_empty(&self) -> bool {
        self.via.is_none() && self.version.is_none()
    }
}

/// A verb's delegation state: the elevated-code stamp (`elevatedUnderGrant`)
/// and the current version's provenance.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegationState {
    /// `elevatedUnderGrant` (D6 c): checked at every authority switch into the
    /// verb, every firing of a stamped hook, and (by the registration's own
    /// recorded grant) every registration firing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stamp: Option<DelegatedWrite>,
    #[serde(default, skip_serializing_if = "VersionProvenance::is_empty")]
    pub prov: VersionProvenance,
}

impl DelegationState {
    pub fn is_empty(&self) -> bool {
        self.stamp.is_none() && self.prov.is_empty()
    }
}

/// Which of a verb's writer records a write sets (ADR-0191 D7); the rest carry forward.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Authored {
    /// A deployment: the code and the declarations (the creating one sets the props writer too).
    #[default]
    Deployment,
    /// A replacement of the code alone: `PUT :verb/code` or a rollback.
    Code,
    /// A policy rewrite, which sets none.
    Nothing,
}

/// What a stamping write is, for [`next_stamp`] (ADR-0109 D6 c).
#[derive(Clone, Debug, Default)]
pub struct StampCtx {
    /// Which writer records the write sets.
    pub authored: Authored,
    /// The delegation the write was made under; `None` for a non-delegated
    /// credential.
    pub via: Option<DelegatedWrite>,
    /// `Some(provenance of the target entry's version)` for a rollback.
    pub rollback_of: Option<Option<DelegatedWrite>>,
}

/// The stamp a verb carries after a write (ADR-0109 D6 c). `prior` is the stamp
/// before it, `owner` the verb's owner, `writer` the writing credential's
/// subject label, `elevated` whether the result runs as its owner or is a
/// lifecycle hook.
///
/// - A write under delegation that leaves the verb elevated stamps it with its
///   own grant, replacing any earlier stamp; otherwise the stamp is untouched
///   (a delegated write NEVER clears).
/// - A rollback by a non-delegated credential to a version written under a
///   delegation re-applies that delegation, unless the writer is that
///   delegation's subject (her "keep this").
/// - Any other non-delegated stamping write by the stamp's subject or the
///   verb's owner clears it; by anyone else it leaves it.
pub fn next_stamp(
    prior: Option<&DelegatedWrite>,
    owner: &str,
    writer: &str,
    elevated: bool,
    ctx: &StampCtx,
) -> Option<DelegatedWrite> {
    if let Some(d) = &ctx.via {
        return if elevated { Some(d.clone()) } else { prior.cloned() };
    }
    if let (true, Some(Some(p))) = (elevated, &ctx.rollback_of) {
        return if p.subject == writer { None } else { Some(p.clone()) };
    }
    match prior {
        Some(s) if s.subject == writer || owner == writer => None,
        other => other.cloned(),
    }
}

/// The bound on [`DeploymentRecord::history`]'s length (ADR-0089): the
/// FsStore manifest is a whole-file rewrite serializing every route's record
/// on each deployment, so the ring is bounded rather than unbounded — ≤ 10
/// metadata entries (~0.3 KB each) adds a bounded constant to every deploy's
/// rewrite instead of an unbounded inflation. Ten covers realistic
/// operational rollback depth for a single-host product.
pub const HISTORY_LIMIT: usize = 10;

/// One retired deployment, captured when a code change supersedes it
/// (ADR-0089 D1/D2): the superseded version's full hash triple, its kind, who
/// deployed it, when its code landed (absent for an entry captured from a
/// record predating this ADR), and when it was superseded. All fields are
/// serialized; `Option` fields are honest-absent (never null-fabricated) per
/// the ADR's entry-shape note.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct DeploymentHistoryEntry {
    pub sha256: String,
    /// `None` for a wasm verb (there is no source representation to name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sha256: Option<String>,
    /// `None` exactly when `source_sha256` is `None` (a wasm entry never
    /// carries a source media type — the paired absence is what makes the
    /// echo triple in a rollback request unambiguous).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_media_type: Option<String>,
    pub kind: VerbKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployed_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_deployed_at_unix: Option<u64>,
    pub superseded_at_unix: u64,
    /// ADR-0109 D6 c / D9: the version's provenance, kept with the entry.
    #[serde(default, skip_serializing_if = "VersionProvenance::is_empty")]
    pub delegation: VersionProvenance,
}

/// A declaration's name and scope.
pub struct DeclaredName {
    pub name: String,
    pub scope: String,
}

/// What a stored record declares, and the policy a read of it is checked against.
pub struct StoredDeclarations {
    pub route: String,
    /// The owner and the `read` list; the other actions are empty, so they admit nobody.
    pub policy: crate::policy::Policy,
    pub declared: Vec<DeclaredName>,
}

impl StoredDeclarations {
    pub(crate) fn new(route: String, owner: String, read: &[String], declared: Vec<DeclaredName>) -> Self {
        let read = crate::policy::parse_verb_subjects(read);
        let policy = crate::policy::Policy { owner, read, execute: Vec::new(), write: Vec::new() };
        Self { route, policy, declared }
    }
}

impl From<DeploymentRecord> for StoredDeclarations {
    fn from(rec: DeploymentRecord) -> Self {
        let declared = rec.data_properties.into_iter().map(|p| DeclaredName { name: p.name, scope: p.scope });
        Self::new(rec.route, rec.owner, &rec.read, declared.collect())
    }
}

impl DeploymentRecord {
    /// The output media type a response of this version carries when the verb sets none.
    pub(crate) fn effective_produces(&self) -> Option<String> {
        crate::write_rules::effective_produces(self.produces.as_deref(), &self.source_media_type)
    }

    /// The record's authorization policy. Lenient load: an unknown token becomes
    /// `Subject::Never` (denies, fail-closed). An *empty* persisted action list stays empty,
    /// deny-all: it can only arise from a corrupt or hand-edited record (the management write
    /// path rejects an empty list), and denying beats defaulting open (read/execute default to
    /// `public`, so re-defaulting an empty list would fail OPEN). The owner can still recover via
    /// `PUT …/policy` since `write` persists its own list (defaulting to `[owner]`).
    pub fn policy(&self) -> crate::policy::Policy {
        crate::policy::Policy {
            owner: self.owner.clone(),
            read: crate::policy::parse_verb_subjects(&self.read),
            execute: crate::policy::parse_verb_subjects(&self.execute),
            write: crate::policy::parse_verb_subjects(&self.write),
        }
    }

    /// Advance the ADR-0089 history/attribution fields on `self` — a record
    /// already built with today's fields (route/kind/sha256/source_sha256/
    /// source_media_type/etc.) for THIS deploy call — given the record
    /// previously stored at the same route (`None` for a fresh key) and the
    /// identity performing this specific `deploy`/`deploy_source` call
    /// (`deployed_by_now`).
    ///
    /// Push rule (D2): a history entry is pushed, and `deployed_by`/
    /// `code_deployed_at_unix` refreshed, IFF the effective hash triple
    /// changed from `prior`. Otherwise (a policy/props/meta rewrite that
    /// re-persists the same code) both fields — and the history ring itself
    /// — are carried forward from `prior` unchanged; nothing is pushed.
    /// `first_deployed_at_unix` is set once, at fresh-key creation, and is
    /// NEVER touched again regardless of which branch runs.
    ///
    /// "The effective hash triple" is **not** simply `(sha256, source_sha256,
    /// source_media_type)` compared verbatim (PR #71 security review item 2):
    /// for a source-language verb, `sha256` names the SHARED RUNNER, which is
    /// host-integrity infrastructure re-registered at startup — it can change
    /// (a runner rebuild across a version bump) with NO change to the verb's
    /// own source at all. Comparing it as part of the triple would make the
    /// very next `PUT :verb/policy` on every source verb after any runner
    /// rebuild look like a code change: it would push a phantom history
    /// entry, overwrite `deployed_by` with the policy editor (not the code's
    /// actual deployer), and reset `code_deployed_at_unix` — all three
    /// outcomes D2 forbids for a policy-only rewrite. So: when EITHER side of
    /// the comparison is source-backed (`source_sha256.is_some()`), the
    /// triple comparison is `(source_sha256, source_media_type)` only — the
    /// verb's actual semantic unit; `sha256` (the runner) is excluded. When
    /// NEITHER side is source-backed (an ordinary wasm verb, both before and
    /// after), the comparison is `sha256` alone, unchanged from before. A
    /// verb REPRESENTATION change (wasm → source or source → wasm on the same
    /// route) is still correctly detected: `source_sha256` itself flips
    /// between `None` and `Some`, which the source-backed comparison catches.
    pub fn apply_history(&mut self, prior: Option<&DeploymentRecord>, deployed_by_now: Option<String>) {
        let now = now_unix();
        let prior = match prior {
            None => {
                // Fresh key: nothing to supersede, nothing carried forward.
                self.first_deployed_at_unix = Some(now);
                self.code_deployed_at_unix = Some(now);
                self.deployed_by = deployed_by_now;
                self.history = Vec::new();
                return;
            }
            Some(p) => p,
        };
        self.first_deployed_at_unix = prior.first_deployed_at_unix;
        self.history = prior.history.clone();
        let triple_changed = code_identity(&prior.sha256, prior.source_sha256.as_deref(), &prior.source_media_type)
            != code_identity(&self.sha256, self.source_sha256.as_deref(), &self.source_media_type);
        if !triple_changed {
            self.code_deployed_at_unix = prior.code_deployed_at_unix;
            self.deployed_by = prior.deployed_by.clone();
            // The version is unchanged, so is its provenance (the caller has
            // already set the stamp, which is NOT a property of the version).
            self.delegation.prov = prior.delegation.prov.clone();
            self.dedupe_live_from_history();
            return;
        }
        self.code_deployed_at_unix = Some(now);
        self.deployed_by = deployed_by_now;
        self.history.insert(
            0,
            DeploymentHistoryEntry {
                sha256: prior.sha256.clone(),
                source_sha256: prior.source_sha256.clone(),
                source_media_type: prior.source_sha256.as_ref().map(|_| prior.source_media_type.clone()),
                kind: prior.kind,
                deployed_by: prior.deployed_by.clone(),
                code_deployed_at_unix: prior.code_deployed_at_unix,
                superseded_at_unix: now,
                delegation: prior.delegation.prov.clone(),
            },
        );
        self.history.truncate(HISTORY_LIMIT);
        self.dedupe_live_from_history();
    }

    /// Advance the ADR-0191 D7 writer records for a write by `writer` of the kind `authored`; `delegated`
    /// says the credential carried a delegation (ADR-0196 D3). A write that creates a definition is recorded
    /// as a deployment (an override through `PUT :verb/code` too), so a code or policy write with no prior
    /// record leaves them unset.
    pub fn apply_writers(
        &mut self,
        prior: Option<&DeploymentRecord>,
        authored: Authored,
        writer: Option<&str>,
        delegated: bool,
    ) {
        let writer = writer.map(str::to_string);
        // Both marks need the writer to be the owner at this write, so a verb reowned to its writer carries neither.
        let by_owner = writer.as_deref() == Some(self.owner.as_str());
        let (full, by_delegate) = (by_owner && !delegated, by_owner && delegated);
        let Some(prior) = prior else {
            let deployment = authored == Authored::Deployment;
            self.code_full_authority = deployment && full;
            self.code_written_delegated = deployment && by_delegate;
            if authored == Authored::Deployment {
                self.code_written_by = writer.clone();
                self.declarations_written_by = writer.clone();
                self.props_written_by = writer;
            } else {
                self.code_written_by = None;
                self.declarations_written_by = None;
                self.props_written_by = None;
            }
            return;
        };
        self.props_written_by = prior.props_written_by.clone();
        (self.code_full_authority, self.code_written_delegated) = match authored {
            Authored::Deployment | Authored::Code => (full, by_delegate),
            Authored::Nothing => (prior.code_full_authority, prior.code_written_delegated),
        };
        match authored {
            Authored::Deployment => {
                self.code_written_by = writer.clone();
                self.declarations_written_by = writer;
            }
            Authored::Code => {
                self.code_written_by = writer;
                self.declarations_written_by = prior.declarations_written_by.clone();
            }
            Authored::Nothing => {
                self.code_written_by = prior.code_written_by.clone();
                self.declarations_written_by = prior.declarations_written_by.clone();
            }
        }
    }

    /// Who wrote the current code, as the lent-authority check reads it (ADR-0196 D2): the owner with a
    /// full-authority credential, the owner under a delegation (only when the record says so), or anyone else.
    /// A missing member, a different writer or a reown reads as the last, which fails closed.
    pub fn code_writer(&self) -> crate::registry::CodeWriter {
        let by_owner = self.code_written_by.as_deref() == Some(self.owner.as_str());
        match (by_owner, self.code_full_authority, self.code_written_delegated) {
            (true, true, _) => crate::registry::CodeWriter::OwnerFull,
            (true, false, true) => crate::registry::CodeWriter::OwnerDelegated,
            _ => crate::registry::CodeWriter::NotOwner,
        }
    }

    /// Does anonymous own the verb with no named principal having replaced its code (ADR-0223 D3)? An
    /// anonymous write records no writer.
    pub fn anonymous_code(&self) -> bool {
        self.owner == "anonymous" && self.code_written_by.is_none()
    }

    /// Did the record's owner write its code, its declarations and its data-property declarations
    /// (ADR-0191 D7)? A missing writer is another principal's.
    pub fn owner_authored(&self) -> bool {
        [&self.code_written_by, &self.declarations_written_by, &self.props_written_by]
            .into_iter()
            .all(|w| w.as_deref() == Some(self.owner.as_str()))
    }

    /// Invariant (PR #71 security review item 6): the ring never holds an
    /// entry whose code identity duplicates the record's OWN (now-live)
    /// identity. Without this, a multi-hop rollback sequence (roll back past
    /// more than one superseded version) can leave an older entry sitting in
    /// the ring that happens to equal whatever the rollback just made live —
    /// so re-echoing that same (now-live) triple would silently 204/no-op
    /// through the residual entry instead of refusing 409 like every other
    /// "echo names the current live state, not a ring entry" attempt does.
    /// Called after every `history` mutation in `apply_history` so the
    /// invariant holds unconditionally, not just on the push path.
    fn dedupe_live_from_history(&mut self) {
        let live = code_identity(&self.sha256, self.source_sha256.as_deref(), &self.source_media_type);
        self.history.retain(|e| {
            code_identity(&e.sha256, e.source_sha256.as_deref(), e.source_media_type.as_deref().unwrap_or("")) != live
        });
    }
}

/// The comparison key for "what code is this?" — ADR-0089's effective hash
/// triple, normalized: a wasm identity is `sha256` alone; a source-backed
/// identity is `(source_sha256, source_media_type)`, deliberately excluding
/// the shared-runner `sha256` (PR #71 security review item 2 — see
/// `DeploymentRecord::apply_history`'s doc comment for why). Shared by the
/// triple-changed test and the ring's live-entry dedup (item 6).
#[derive(PartialEq, Eq, Debug)]
enum CodeIdentity<'a> {
    Wasm(&'a str),
    Source(&'a str, &'a str),
}

fn code_identity<'a>(sha256: &'a str, source_sha256: Option<&'a str>, source_media_type: &'a str) -> CodeIdentity<'a> {
    match source_sha256 {
        Some(s) => CodeIdentity::Source(s, source_media_type),
        None => CodeIdentity::Wasm(sha256),
    }
}

/// Persisted form of a declared data property (policy::PropertyDef). ACL subjects
/// are stored as their wire tokens (`public`, `owner`, `role:x`, …).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AclRecord {
    #[serde(default)]
    pub read: Vec<String>,
    #[serde(default)]
    pub write: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PropertyDefRecord {
    pub name: String,
    #[serde(default = "scope_instance")]
    pub scope: String, // "instance" | "shared"
    #[serde(rename = "final", default)]
    pub final_: bool,
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub ty: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<serde_json::Value>,
    #[serde(default, rename = "maxBytes", skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<std::num::NonZeroU32>,
    /// Value inheritance (ADR-0031). Absent in older manifests → false, so
    /// behavior is unchanged unless the declaration opts in.
    #[serde(default)]
    pub inherit: bool,
    #[serde(default)]
    pub acl: AclRecord,
}

fn scope_instance() -> String {
    "instance".to_string()
}

impl PropertyDefRecord {
    /// Resolve into the in-memory model, applying ACL defaults (world-read,
    /// owner-write) when a list is omitted.
    pub fn to_def(&self) -> PropertyDef {
        let defaults = PropAcl::default_acl();
        let acl = PropAcl {
            read: if self.acl.read.is_empty() { defaults.read } else { parse_subjects(&self.acl.read) },
            write: if self.acl.write.is_empty() { defaults.write } else { parse_subjects(&self.acl.write) },
        };
        PropertyDef {
            name: self.name.clone(),
            scope: PropScope::from_str(&self.scope),
            final_: self.final_,
            ty: self.ty.clone(),
            default: self.default.clone(),
            max_bytes: self.max_bytes,
            inherit: self.inherit,
            acl,
        }
    }

    pub fn from_def(d: &PropertyDef) -> Self {
        Self { default: d.default.clone(), ..Self::without_default(d) }
    }

    /// `d` as `GET …/props` shows it: every stored word, a matcher this host does not know included.
    pub(crate) fn as_stored(d: &PropertyDef) -> Self {
        let acl = AclRecord {
            read: crate::policy::render_stored_subjects(&d.acl.read),
            write: crate::policy::render_stored_subjects(&d.acl.write),
        };
        Self { acl, ..Self::from_def(d) }
    }

    /// [`PropertyDefRecord::from_def`] for a surface that shows no `default`, so none is copied.
    pub(crate) fn without_default(d: &PropertyDef) -> Self {
        Self {
            name: d.name.clone(),
            scope: d.scope.as_str().to_string(),
            final_: d.final_,
            ty: d.ty.clone(),
            default: None,
            max_bytes: d.max_bytes,
            inherit: d.inherit,
            acl: AclRecord { read: render_subjects(&d.acl.read), write: render_subjects(&d.acl.write) },
        }
    }
}

/// What a `$policy` hands to the objects below it (ADR-0062, ADR-0226, ADR-0228). Written as `false`, `true` or
/// an array that names `read`, `list` or both; any other value does not parse, so it resolves as a malformed policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Inherit {
    /// The policy governs its own object only.
    #[default]
    Off,
    /// `true`: a governing anchor, which decides for the objects below it that have no `$policy`. Applies only
    /// on a host with `RESTACT_POLICY_INHERITANCE`.
    Folder,
    /// `["read"]`: the `read` list also decides who may read the objects below it that have no `$policy`.
    Read,
    /// `["list"]`: the `list` list, or `read` without one, also decides who is shown those objects in a listing.
    List,
    /// `["read","list"]`: both.
    ReadAndList,
}

impl Inherit {
    fn is_off(&self) -> bool {
        matches!(self, Inherit::Off)
    }

    pub(crate) fn hands_read(self) -> bool {
        matches!(self, Inherit::Read | Inherit::ReadAndList)
    }

    pub(crate) fn hands_list(self) -> bool {
        matches!(self, Inherit::List | Inherit::ReadAndList)
    }

    /// Hands a list to the objects below without governing them.
    pub(crate) fn hands_down(self) -> bool {
        self.hands_read() || self.hands_list()
    }
}

impl Serialize for Inherit {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Inherit::Off => s.serialize_bool(false),
            Inherit::Folder => s.serialize_bool(true),
            Inherit::Read => ["read"].serialize(s),
            Inherit::List => ["list"].serialize(s),
            Inherit::ReadAndList => ["read", "list"].serialize(s),
        }
    }
}

impl<'de> Deserialize<'de> for Inherit {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let named = match serde_json::Value::deserialize(d)? {
            serde_json::Value::Bool(false) => return Ok(Inherit::Off),
            serde_json::Value::Bool(true) => return Ok(Inherit::Folder),
            serde_json::Value::Array(a) => a,
            _ => Vec::new(),
        };
        match named.iter().map(|x| x.as_str()).collect::<Vec<_>>().as_slice() {
            [Some("read")] => Ok(Inherit::Read),
            [Some("list")] => Ok(Inherit::List),
            [Some("read"), Some("list")] | [Some("list"), Some("read")] => Ok(Inherit::ReadAndList),
            _ => Err(serde::de::Error::custom(
                "inherit must be false, true, or an array that names \"read\", \"list\" or both, each once",
            )),
        }
    }
}

/// Persisted form of an object-level policy (ADR-0031), stored as the JSON value
/// of the reserved `$policy` attribute. Subjects are wire tokens (`public`,
/// `owner`, `role:x`, …). A written record names `read` and holds no empty list;
/// a list it does not set admits the owner alone.
///
/// Strict (restact#221): an unknown top-level member fails to parse, so a `deny`
/// list, a typo or the `{"rules": [...]}` form is refused instead of silently
/// dropped and stored as all-defaults. The write paths name the member via
/// [`policy_unknown_member`]; a stored value that no longer parses is "cannot
/// evaluate" and resolves to deny-all ([`object_policy_parseable`]).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectPolicyRecord {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub write: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delete: Vec<String>,
    /// What this policy hands to the objects below it (see `wasm_exec::data`'s policy resolver). Left out of
    /// the stored form when `false`.
    #[serde(default, skip_serializing_if = "Inherit::is_off")]
    pub inherit: Inherit,
    /// Who may publish to the object's topic (ADR-0223), `None` where the policy sets no list. A stored list
    /// that does not validate, `null` included, leaves the whole record unparseable, so it denies.
    #[serde(default, deserialize_with = "present_publish_list", skip_serializing_if = "Option::is_none")]
    pub publish: Option<PublishList>,
    /// Who is shown the object in a listing (ADR-0228), `None` where it follows `read`.
    #[serde(default, deserialize_with = "present_list", skip_serializing_if = "Option::is_none")]
    pub list: Option<Vec<String>>,
    /// Who may create an object below a folder, `None` where its `write` list decides that too.
    #[serde(default, deserialize_with = "present_list", skip_serializing_if = "Option::is_none")]
    pub create: Option<Vec<String>>,
}

/// As [`present_publish_list`], for `list` and `create`.
fn present_list<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Vec<String>>, D::Error> {
    Vec::<String>::deserialize(d).map(Some)
}

/// An absent member is no list; a written one must be a list, so `null` is refused.
fn present_publish_list<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<PublishList>, D::Error> {
    PublishList::deserialize(d).map(Some)
}

/// The top-level members an [`ObjectPolicyRecord`] accepts.
const POLICY_MEMBERS: [&str; 7] = ["read", "write", "delete", "inherit", "publish", "list", "create"];

/// The first top-level member of a `$policy` value that [`ObjectPolicyRecord`]
/// does not know, rendered safe for an error detail (ASCII-escaped, so no control
/// character survives, and length-capped). `None` for a non-object or a value
/// with only known members.
pub fn policy_unknown_member(v: &serde_json::Value) -> Option<String> {
    let k = v.as_object()?.keys().find(|k| !POLICY_MEMBERS.contains(&k.as_str()))?;
    let esc: String = k.chars().flat_map(char::escape_default).take(64).collect();
    Some(esc)
}

impl ObjectPolicyRecord {
    /// Resolve into the in-memory [`ObjectPolicy`]. An omitted or empty list admits the owner alone, `read`
    /// included, so no stored record is read wider than it says.
    pub fn to_policy(&self) -> ObjectPolicy {
        let closed = |list: &[String]| if list.is_empty() { vec![Subject::Owner] } else { parse_subjects(list) };
        let read = if self.read.is_empty() { vec![Subject::Owner] } else { crate::policy::parse_read_list(&self.read) };
        // A folder's rule alone takes `creator`; stored anywhere else the word admits nobody.
        let changes = |list: &[String]| match self.inherit {
            Inherit::Folder if !list.is_empty() => crate::policy::parse_change_list(list),
            _ => closed(list),
        };
        ObjectPolicy { read, write: changes(&self.write), delete: changes(&self.delete) }
    }

    /// The parsed `list`, exact: the owner is on it only when it says so. `None` where it follows `read`.
    pub(crate) fn list_subjects(&self) -> Option<Vec<Subject>> {
        self.list.as_deref().map(parse_subjects)
    }

    /// The parsed `create`, exact as `list` is. `None` where `write` decides a creation.
    pub(crate) fn create_subjects(&self) -> Option<Vec<Subject>> {
        self.create.as_deref().map(parse_subjects)
    }

    /// The properties the `prop:` matchers of its lists name, every list counted.
    pub(crate) fn named_properties(&self) -> std::collections::BTreeSet<String> {
        let policy = self.to_policy();
        let list = self.list_subjects().unwrap_or_default();
        let create = self.create_subjects().unwrap_or_default();
        let lists = [&policy.read, &policy.write, &policy.delete, &list, &create];
        let named = lists.into_iter().flatten().filter_map(|s| match s {
            Subject::Prop(name) => Some(name.clone()),
            _ => None,
        });
        named.chain(self.publish.iter().flat_map(PublishList::named_properties).map(str::to_string)).collect()
    }

    /// Render an in-memory [`ObjectPolicy`] back to wire tokens (the inverse of
    /// [`to_policy`](Self::to_policy)) — used by the `?meta=policy` read-back
    /// channel (ADR-0031). `Subject::Never` is **dropped**, never emitted: it has
    /// no canonical token (`as_token` would yield the non-round-trippable literal
    /// `"never"`), and it can only arise from an already-corrupt stored `$policy`
    /// (every write refuses an unknown token). So a
    /// corrupt dimension reads back as the surviving valid tokens (possibly empty)
    /// rather than surfacing a sentinel a client could not re-`PUT`.
    pub fn from_policy(p: &ObjectPolicy) -> Self {
        Self {
            read: render_subjects(&p.read),
            write: render_subjects(&p.write),
            delete: render_subjects(&p.delete),
            // The effective (defaults-filled) view does not surface the anchor
            // marker; governance is reported through `?meta=policy`'s `source`
            // field (ADR-0062). The `raw=1` view reads the STORED record verbatim,
            // so it still shows the `inherit` member.
            inherit: Inherit::Off,
            // Not part of [`ObjectPolicy`]: the read-back adds the governing lists itself.
            publish: None,
            list: None,
            create: None,
        }
    }
}

/// Parses of a stored `$policy` on this thread, so a test can bound what one lookup costs.
/// Any new place that parses one calls `note`.
#[cfg(test)]
pub(crate) mod policy_parses {
    thread_local!(static COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });

    pub(crate) fn note() {
        COUNT.with(|c| c.set(c.get() + 1));
    }

    pub(crate) fn count() -> usize {
        COUNT.with(std::cell::Cell::get)
    }
}

/// One parse of a stored `$policy` string: `None` when it is not a well-formed [`ObjectPolicyRecord`].
pub(crate) fn parse_object_policy(raw: &str) -> Option<ObjectPolicyRecord> {
    #[cfg(test)]
    policy_parses::note();
    serde_json::from_str(raw).ok()
}

/// The members of a record that what is below it is judged by: its `$policy`, its `$owner`, the seeding mark and the
/// properties that policy names. Empty where the record stores no `$policy`. A `$policy` that does not parse is among them.
pub(crate) fn rule_of(record: &Attrs) -> Attrs {
    let Some(policy) = record.get("$policy") else { return Attrs::new() };
    let named = policy.as_str().filter(|raw| may_name_properties(raw)).and_then(parse_object_policy);
    let named = named.map(|p| p.named_properties()).unwrap_or_default();
    ["$policy", "$owner", crate::policy::SEEDED_ATTR]
        .into_iter()
        .chain(named.iter().map(String::as_str))
        .filter_map(|name| record.get_key_value(name).map(|(k, v)| (k.clone(), v.clone())))
        .collect()
}

/// Whether a stored `$policy` can hold a `prop:` matcher, a JSON escape being able to spell one. PostgreSQL asks the
/// same (`RULE_SQL` in `pg/store.rs`).
fn may_name_properties(raw: &str) -> bool {
    raw.contains("prop:") || raw.contains('\\')
}

/// True when the stored `$policy` string `raw` is a **marked governing anchor**
/// (`"inherit": true`, ADR-0062) — the resolver's ancestor-walk predicate. `["read"]` is not an anchor. A
/// malformed/absent marker (or unparseable `$policy`) is not an anchor
/// (fail-safe to non-governance, i.e. today's per-object behavior).
pub fn object_policy_marked_inherit(raw: &str) -> bool {
    parse_object_policy(raw).is_some_and(|r| r.inherit == Inherit::Folder)
}

/// True when `raw` hands a list to the objects below it (an `inherit` array, ADR-0226 and ADR-0228).
pub(crate) fn object_policy_hands_down(raw: &str) -> bool {
    parse_object_policy(raw).is_some_and(|r| r.inherit.hands_down())
}

/// Is a stored `$policy` value well-formed (parses as an [`ObjectPolicyRecord`])?
/// An unparseable value is "cannot evaluate": the object plane resolves it to
/// deny-all (restact#205) and the `readers:` resolver (ADR-0108 D7) fails closed.
pub fn object_policy_parseable(raw: &str) -> bool {
    parse_object_policy(raw).is_some()
}

/// The object's own policy from its attribute map: parse the reserved `$policy`
/// attribute, or [`ObjectPolicy::unwritten`] for its `$owner` when absent. An
/// UNPARSEABLE value yields the owner-only default here, so an object-plane caller must deny it first, by
/// [`object_policy_parseable`] or by its own [`parse_object_policy`] (`effective_object_policy_from` does).
/// Defined here so both the data plane and the
/// executor read `$policy` identically.
pub fn object_policy_from_attrs(attrs: &Attrs) -> ObjectPolicy {
    match attrs.get("$policy") {
        Some(serde_json::Value::String(raw)) => parse_object_policy(raw).map(|r| r.to_policy()).unwrap_or_default(),
        // ADR-0136 D6: a stored non-string `$policy` is unparseable, so it denies (never public).
        Some(_) => ObjectPolicy { read: Vec::new(), write: Vec::new(), delete: Vec::new() },
        None => match attrs.get("$owner") {
            None => ObjectPolicy::unwritten("anonymous"),
            Some(serde_json::Value::String(owner)) => ObjectPolicy::unwritten(owner),
            Some(_) => ObjectPolicy::default(),
        },
    }
}

/// The ADR-0136 D4 equality filter: a string matches its literal byte for byte; any other value
/// matches when the literal parses as JSON and the canonical forms are equal. The literal is
/// parsed once per query, not per row.
pub(crate) struct PredMatcher<'a> {
    key: &'a str,
    literal: &'a str,
    /// Canonical form of the literal read as JSON, `None` when it is not valid JSON.
    want: Option<String>,
}

impl<'a> PredMatcher<'a> {
    pub(crate) fn new(key: &'a str, literal: &'a str) -> Self {
        let want = serde_json::from_str::<serde_json::Value>(literal)
            .ok()
            .and_then(|p| crate::canonical_json::normalize_value(p).ok())
            .map(|p| crate::canonical_json::canonical_json(&p));
        Self { key, literal, want }
    }

    pub(crate) fn matches(&self, attrs: &Attrs) -> bool {
        use serde_json::Value;
        match attrs.get(self.key) {
            None | Some(Value::Null) => false,
            Some(Value::String(s)) => s == self.literal,
            Some(v) => self.want.as_deref().is_some_and(|w| crate::canonical_json::canonical_json(v) == w),
        }
    }
}

fn default_media_type() -> String {
    "application/wasm".to_string()
}
fn anon_owner() -> String {
    "anonymous".to_string()
}
fn default_read_acl() -> Vec<String> {
    vec!["public".to_string()]
}
fn default_write_acl() -> Vec<String> {
    vec!["owner".to_string()]
}

/// Deserialize a policy action that may be a single matcher string (the
/// pre-ADR-0032 on-disk form, e.g. `"public"`) OR an array of matcher strings
/// (the current form, e.g. `["role:editor","role:admin"]`). A bare string loads
/// as a one-element list, so old deployment manifests upgrade with no migration
/// step.
pub(crate) fn de_string_or_vec<'de, D>(d: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrVec {
        One(String),
        Many(Vec<String>),
    }
    Ok(match StringOrVec::deserialize(d)? {
        StringOrVec::One(s) => vec![s],
        StringOrVec::Many(v) => v,
    })
}
fn grant_true() -> bool {
    true
}

/// An ordered, prefix-scoped query over object state — the Collections query
/// conventions (AIP-160 `order_by`/`filter`, AIP-158 keyset paging). The store
/// returns CANDIDATE rows; per-property read-ACL filtering is applied ABOVE the
/// store (which has no principal). A page reads its keys ([`Store::page_keys`]), the replay floor's scan whole rows.
#[derive(Clone, Debug, Default)]
pub struct Query {
    /// Path-prefix scope (e.g. `"users/alice/timeline/"`). `""` = the whole store.
    pub prefix: String,
    /// Property name to order by; `None` orders by object path. Ordering is
    /// bytewise over the (string) value — callers store zero-padded / ISO-8601
    /// values so bytewise == chronological/numeric.
    pub order_by: Option<String>,
    /// Descending instead of ascending.
    pub descending: bool,
    /// Optional single `key == value` equality predicate (the `GET /act?filter=` grammar).
    pub predicate: Option<(String, String)>,
    /// Max rows to return. `0` = unbounded (the caller bounds it).
    pub limit: usize,
    /// Keyset continuation: return rows strictly after this `(order_value, path)`.
    pub cursor: Option<Cursor>,
    /// Wall limit of the calling invocation: Mem, Fs and the default methods fail `TimedOut` before a record
    /// read past it, PostgreSQL's `page_keys` before its statement. PostgreSQL's `query` ignores it; its
    /// LIMIT and `statement_timeout` bound a round trip.
    pub deadline: Option<std::time::Instant>,
}

/// `TimedOut` once `deadline` has passed, checked before each record read of a scan.
pub(crate) fn deadline_check(deadline: Option<std::time::Instant>) -> io::Result<()> {
    if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "the query's deadline passed"));
    }
    Ok(())
}

/// The exclusive upper end of the byte range holding every string that starts with `prefix`
/// (ADR-0028 L7): drop trailing U+10FFFF characters, then replace the last
/// remaining char with the next Unicode scalar value (skipping the surrogate gap). `None`
/// when the prefix is empty or nothing is left, meaning the range has no upper end.
pub(crate) fn prefix_upper_bound(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while chars.last() == Some(&'\u{10FFFF}') {
        chars.pop();
    }
    let last = chars.pop()?;
    let next = match last as u32 {
        0xD7FF => '\u{E000}',
        n => char::from_u32(n + 1)?,
    };
    chars.push(next);
    Some(chars.into_iter().collect())
}

/// A stored record as a read hands it out. `MemStore` shares the one it holds; a record from any other store has
/// one holder. Nobody edits a shared record: a write puts a new one in its place.
#[derive(Clone, Debug)]
pub struct Record(Arc<Measured>);

#[derive(Debug)]
struct Measured {
    attrs: Attrs,
    parsed: std::sync::OnceLock<usize>,
}

impl From<Attrs> for Record {
    fn from(attrs: Attrs) -> Self {
        Self(Arc::new(Measured { attrs, parsed: std::sync::OnceLock::new() }))
    }
}

impl std::ops::Deref for Record {
    type Target = Attrs;
    fn deref(&self) -> &Attrs {
        &self.0.attrs
    }
}

impl Record {
    /// [`row_parsed_size`], worked out once per record.
    pub(crate) fn parsed_size(&self) -> usize {
        *self.0.parsed.get_or_init(|| row_parsed_size(&self.0.attrs))
    }

    /// The attributes to keep: moved out where this is the only holder, else borrowed, so that a reader copies
    /// only what it returns. Call it last: moving them out leaves this record empty, with its old size.
    pub(crate) fn take_or_borrow(&mut self) -> std::borrow::Cow<'_, Attrs> {
        match Arc::get_mut(&mut self.0) {
            Some(sole) => std::borrow::Cow::Owned(std::mem::take(&mut sole.attrs)),
            None => std::borrow::Cow::Borrowed(&self.0.attrs),
        }
    }

    /// The sort value of `col`, without a copy where this is the only holder.
    fn into_sort_value(mut self, col: &str) -> (u8, String) {
        match Arc::get_mut(&mut self.0) {
            Some(sole) => take_sort_value(sole.attrs.remove(col)),
            None => sort_value(self.get(col)),
        }
    }
}

/// Where [`Store::reads_pairs_whole`], [`Store::load_rows`] reads at least this many records as of one moment.
pub(crate) const ONE_MOMENT_ROWS: usize = 64;

/// What [`Store::load_rows`] is asked to build of each record.
#[derive(Clone, Copy, Debug)]
pub enum Want<'a> {
    All,
    /// Every `$` member and the members in `names`; of any other, whether its value names `subject`.
    Only {
        names: &'a BTreeSet<String>,
        subject: Option<&'a str>,
    },
}

impl Want<'_> {
    /// Whether the value of `name` is asked for.
    pub(crate) fn builds(&self, name: &str) -> bool {
        match self {
            Want::All => true,
            Want::Only { names, .. } => name.starts_with('$') || names.contains(name),
        }
    }
}

/// The subject a value can name: `anonymous` names nobody, and no stored text holds U+0000 (ADR-0140).
pub(crate) fn nameable(subject: Option<&str>) -> Option<&str> {
    subject.filter(|s| *s != "anonymous" && !s.contains('\0'))
}

/// The members a load left out, each with whether its value names the subject. Empty for a whole record.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LeftOut(pub(crate) BTreeMap<String, bool>);

/// One row of a [`Query`] result: the object path and its record.
#[derive(Clone, Debug)]
pub struct QueryRow {
    pub path: String,
    pub attrs: Record,
    pub left_out: LeftOut,
}

/// One ACL-filtered result of a higher-level object query (`Executor::query_objects`):
/// the path, the caller-**readable** property map (`readMask` already applied), and
/// the raw `order_by` value used for ordering/cursoring. (`pub` so a caller of `RouteExecutor::query_objects` can name it.) `#[non_exhaustive]`: it is a
/// read-only query *result* a downstream embedder consumes by field; new fields can be
/// added without breaking them (ADR-0052's 0.x embedding surface).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct QueryObject {
    /// The object's full path.
    pub path: String,
    /// The object's attributes already filtered to what the caller may read.
    pub readable: Attrs,
    /// The raw `order_by` value for this row.
    pub order_value: String,
    /// D4 type rank of `order_value` (see `order_key`).
    pub order_rank: u8,
}

/// One row of a listing: how many members the caller reads on the object, and the values it asked for. `None` is
/// an object the caller may list and not open: its path is all there is to show (ADR-0228).
#[derive(Clone, Debug)]
pub(crate) struct ListedObject {
    pub(crate) path: String,
    pub(crate) members: Option<usize>,
    pub(crate) values: Attrs,
}

/// An opaque keyset cursor: the `(rank, order_value, path)` of the last row returned (ADR-0136 D4).
/// `order_value` is the row's `order_by` property value (or its path when
/// `order_by` is `None`); `path` is the stable tiebreaker. `#[non_exhaustive]` (it's
/// part of the 0.x embedding surface) — an embedder reconstructing a cursor from a
/// persisted page token uses [`Cursor::new`] rather than a struct literal.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Cursor {
    /// A string value verbatim; any other value its canonical JSON text (ADR-0136 D4).
    pub order_value: String,
    pub path: String,
    /// D4 type rank of `order_value` (see `order_key`); `1` (string) unless built by the engine.
    pub rank: u8,
}

impl Cursor {
    /// Build a keyset cursor from a persisted `(order_value, path)` (tests and
    /// store backends); page tokens are sealed, so callers thread the returned `next`.
    pub fn new(order_value: impl Into<String>, path: impl Into<String>) -> Self {
        Self { order_value: order_value.into(), path: path.into(), rank: 1 }
    }

    /// A cursor whose order value has D4 type rank `rank` (see `order_key`).
    pub fn with_rank(order_value: impl Into<String>, path: impl Into<String>, rank: u8) -> Self {
        Self { order_value: order_value.into(), path: path.into(), rank }
    }
}

/// The D4 sort key of a value: `(rank, text)`. Rank 1 strings and absent (text is the string, or
/// `""`), 2 numbers, 3 booleans, 4 arrays, 5 objects; `text` is the canonical JSON text for ranks 2-5.
pub(crate) fn order_key(v: Option<&serde_json::Value>) -> (u8, String) {
    use serde_json::Value;
    match v {
        None | Some(Value::Null) => (1, String::new()),
        Some(Value::String(s)) => (1, s.clone()),
        Some(Value::Number(_)) => (2, canon_text(v)),
        Some(Value::Bool(_)) => (3, canon_text(v)),
        Some(Value::Array(_)) => (4, canon_text(v)),
        Some(Value::Object(_)) => (5, canon_text(v)),
    }
}

fn canon_text(v: Option<&serde_json::Value>) -> String {
    v.map(crate::canonical_json::canonical_json).unwrap_or_default()
}

/// Total order over `(rank, text, path)` keys per D4: within a rank strings compare bytewise,
/// numbers numerically, booleans `false < true`, containers tie; the path breaks every tie.
pub(crate) fn cmp_keys(a: &(u8, String, String), b: &(u8, String, String)) -> std::cmp::Ordering {
    cmp_parts((a.0, &a.1, &a.2), (b.0, &b.1, &b.2))
}

pub(crate) fn cmp_parts(a: (u8, &str, &str), b: (u8, &str, &str)) -> std::cmp::Ordering {
    a.0.cmp(&b.0)
        .then_with(|| match a.0 {
            2 => {
                let n = |s: &str| s.parse::<f64>().unwrap_or(f64::NAN);
                n(a.1).partial_cmp(&n(b.1)).unwrap_or(std::cmp::Ordering::Equal)
            }
            4 | 5 => std::cmp::Ordering::Equal,
            _ => a.1.cmp(b.1),
        })
        .then_with(|| a.2.cmp(b.2))
}

/// The most bytes of a string sort value a [`PageKey`] holds; the order is still by all of them.
pub(crate) const ORDER_KEY_PREFIX_BYTES: usize = 1024;

/// One row of a page's order without its record, in bounded size: what [`Store::page_keys`] returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageKey {
    pub path: String,
    /// D4 type rank of the sort value (see `order_key`); `1` in path order.
    pub rank: u8,
    /// A string cut to [`ORDER_KEY_PREFIX_BYTES`] at a character boundary, or a number's or boolean's text.
    /// Empty in path order, and for an array or object, which tie.
    pub value: String,
    /// SHA-256 of the whole string, when `value` is cut.
    pub digest: Option<[u8; 32]>,
}

impl PageKey {
    /// The key of the record at `path` under `order_by`: a record still at its place has an equal one.
    pub(crate) fn of(order_by: Option<&str>, path: &str, attrs: &Attrs) -> Self {
        let (rank, value) = order_by.map_or((1, String::new()), |col| sort_value(attrs.get(col)));
        Self::cut(path.to_string(), rank, &value)
    }

    /// `value` is the whole sort value.
    pub(crate) fn cut(path: String, rank: u8, value: &str) -> Self {
        let digest = (value.len() > ORDER_KEY_PREFIX_BYTES).then(|| Sha256::digest(value.as_bytes()).into());
        let value = value[..value.floor_char_boundary(ORDER_KEY_PREFIX_BYTES)].to_string();
        PageKey { path, rank, value, digest }
    }
}

/// [`order_key`] with no text for an array or object, which ties.
pub(crate) fn sort_value(v: Option<&serde_json::Value>) -> (u8, String) {
    use serde_json::Value;
    match v {
        Some(Value::Array(_)) => (4, String::new()),
        Some(Value::Object(_)) => (5, String::new()),
        v => order_key(v),
    }
}

/// [`sort_value`] of a value the caller gives up, so a long string is not copied.
fn take_sort_value(v: Option<serde_json::Value>) -> (u8, String) {
    match v {
        Some(serde_json::Value::String(s)) => (1, s),
        v => sort_value(v.as_ref()),
    }
}

impl Cursor {
    /// The `(rank, primary, path)` sort key of a row under `order_by`.
    pub(crate) fn key_of(order_by: Option<&str>, path: &str, attrs: &Attrs) -> (u8, String, String) {
        let (rank, primary) = match order_by {
            Some(col) => order_key(attrs.get(col)),
            None => (1, path.to_string()),
        };
        (rank, primary, path.to_string())
    }
}

/// Sort + cursor-filter + limit a candidate row set per `q`, returning the page and
/// the next cursor (present only when more rows remain). Shared by the default
/// `Store::query` and any backend override that produces candidate rows another way,
/// so cross-backend ordering/pagination is identical.
pub(crate) fn finish_query(mut rows: Vec<QueryRow>, q: &Query) -> (Vec<QueryRow>, Option<Cursor>) {
    let ob = q.order_by.as_deref();
    rows.sort_by(|a, b| cmp_keys(&Cursor::key_of(ob, &a.path, &a.attrs), &Cursor::key_of(ob, &b.path, &b.attrs)));
    if q.descending {
        rows.reverse();
    }
    if let Some(cur) = &q.cursor {
        let cur_key = (cur.rank, cur.order_value.clone(), cur.path.clone());
        rows.retain(|r| {
            let k = Cursor::key_of(ob, &r.path, &r.attrs);
            let o = cmp_keys(&k, &cur_key);
            if q.descending {
                o.is_lt()
            } else {
                o.is_gt()
            }
        });
    }
    page_from_sorted(rows, q)
}

/// Trim an ALREADY-sorted, ALREADY-cursor-filtered row set to one page and emit the
/// next cursor. Shared by `finish_query` (in-memory backends) and the PostgreSQL
/// override (whose SQL does the ordering + keyset filter), so a continuation cursor is
/// emitted iff more than `limit` rows remain — identical semantics across backends.
pub(crate) fn page_from_sorted(mut rows: Vec<QueryRow>, q: &Query) -> (Vec<QueryRow>, Option<Cursor>) {
    if q.limit > 0 && rows.len() > q.limit {
        rows.truncate(q.limit);
        let next = rows.last().map(|r| {
            let (rank, ov, p) = Cursor::key_of(q.order_by.as_deref(), &r.path, &r.attrs);
            Cursor { order_value: ov, path: p, rank }
        });
        (rows, next)
    } else {
        (rows, None)
    }
}

// ---- ADR-0077: the path-ordered resuming range cursor (Fs/Mem cost parity) -------
//
// `finish_query` above is a POST-HOC sort + cursor-filter + truncate over a candidate
// row set some caller already assembled; it says nothing about how expensive
// assembling that candidate set was. Before this ADR, `FsStore`/`MemStore` assembled
// it by re-visiting EVERY path in the query's prefix on every page — so P pages over
// an N-object prefix cost P×N `get_attrs` reads, not the O(window) a resumed keyset
// scan should cost (PostgreSQL's SQL-pushed keyset predicate already gets this for
// free). The two functions below fix the COMMON case: path-ordered (`order_by: None`)
// queries, where the backing index's own sorted order over paths already IS the
// query's sort key, so a resumed page can range the index directly from the cursor
// instead of from the prefix's start. `MemStore` and `FsStore` share this core (only
// their `get_attrs` accessor differs — a locked map vs. a file read) so the two
// backends stay provably identical in behavior, not just in intent.
//
// Property-ordered (`order_by: Some(_)`) queries are NOT covered: Fs/Mem hold no
// index over property values, so an ordered page genuinely requires visiting every
// candidate in the prefix to sort them — this is the "hard case" ADR-0077 explicitly
// declines to fix for this pin (see `Store::query`'s doc comment). It uses
// `query_full_prefix_scan` below, which reads every row of the prefix on each call but
// keeps only the rows the page needs.

/// True when `cursor` (if any) is self-consistent with `prefix` — its path falls
/// at-or-after the prefix's own lexicographic start, so a range beginning at the
/// cursor cannot walk past matching entries before ever reaching them (see the proof
/// sketch in `query_path_ordered_resume`'s doc comment). `None` (no cursor: the first
/// page) is always in scope. A cursor that fails this check — e.g. a cursor value
/// reused across an unrelated prefix — routes to [`query_full_prefix_scan`] instead,
/// which stays correct for ANY cursor value (`finish_query`'s cursor filter is
/// authoritative regardless of how the candidate set was gathered), just without the
/// O(window) speedup.
fn cursor_in_scope(prefix: &str, cursor: Option<&Cursor>) -> bool {
    cursor.map(|c| c.path.as_str() >= prefix).unwrap_or(true)
}

/// Path-ordered (`order_by: None`) resuming range scan (ADR-0077), shared by
/// `MemStore` and `FsStore`. Ranges the sorted path index directly from the cursor —
/// `Bound::Excluded(cursor.path)` ascending, or `Bound::Excluded(cursor.path)` as the
/// UPPER bound descending — instead of from `q.prefix`'s start on every page, and
/// stops once `limit + 1` candidates have SURVIVED the optional predicate. A resumed
/// page therefore costs O(window), not O(prefix collection): the fix for the P×N
/// pagination cost ADR-0077 raises.
///
/// **Correctness (why no `starts_with` re-check is needed once ranging from a
/// known-matching cursor):** for a fixed `prefix`, the set of index entries
/// satisfying `entry.starts_with(prefix)` is lexicographically CONTIGUOUS — if two
/// entries `a < b` both start with `prefix`, then any entry `e` with `a <= e <= b`
/// also starts with `prefix` (a divergence from `prefix` at some byte position
/// `< prefix.len()` would place `e` strictly outside `[a, b]`, by a straightforward
/// case analysis on where `e` first differs from `prefix`). Since a cursor's `path`
/// always names a real, previously-matched row (or is rejected by `cursor_in_scope`
/// above and routed elsewhere), ranging between `prefix` and `cursor.path` can only
/// ever visit entries that also match `prefix`. A cursor past the prefix's block, which no
/// page token holds, is cut to the block's end.
///
/// **Caller contract:** only call this when [`cursor_in_scope`] holds, and — for a
/// DESCENDING query — only when a cursor is present. Descending with NO cursor (the
/// first page) is not handled here; it must route to [`query_full_prefix_scan`].
///
/// `get_attrs` is injected so this core does not depend on either backend's storage
/// concretely (a locked in-memory map for `MemStore`, a file read for `FsStore`).
fn query_path_ordered_resume(
    index: &PathSet,
    q: &Query,
    mut get_attrs: impl FnMut(&str) -> io::Result<Record>,
) -> io::Result<(Vec<QueryRow>, Option<Cursor>)> {
    use std::ops::Bound;
    debug_assert!(cursor_in_scope(&q.prefix, q.cursor.as_ref()));
    debug_assert!(!q.descending || q.cursor.is_some());
    let prefix = q.prefix.as_str();
    let want = if q.limit == 0 { usize::MAX } else { q.limit + 1 };
    let mut rows: Vec<QueryRow> = Vec::new();

    if q.descending {
        // Only reached with a cursor present (the caller contract above). Every
        // entry in `[prefix, cur_path)`, cut to the block's end, is guaranteed (by the
        // contiguity proof above) to start with `prefix`, so no `starts_with` re-check is needed —
        // ranging + reversing already yields exactly the surviving prefix, in the
        // correct descending order.
        let cur_path = match q.cursor.as_ref() {
            Some(c) => c.path.clone(),
            // Unreachable given `query_over_index`'s dispatch condition (only calls
            // here for descending WITH a cursor) — a safe fallback rather than a
            // panic if that contract is ever violated by a future caller.
            None => return query_full_prefix_scan(index, q, get_attrs),
        };
        let end = prefix_upper_bound(prefix);
        let cur_path = end.as_deref().map_or(cur_path.as_str(), |e| e.min(cur_path.as_str()));
        let pred = q.predicate.as_ref().map(|(k, v)| PredMatcher::new(k, v));
        for path in index.range::<str, _>((Bound::Included(prefix), Bound::Excluded(cur_path))).rev() {
            deadline_check(q.deadline)?;
            let attrs = get_attrs(path)?;
            if let Some(p) = &pred {
                if !p.matches(&attrs) {
                    continue;
                }
            }
            rows.push(QueryRow { path: path.clone(), attrs, left_out: LeftOut::default() });
            if rows.len() >= want {
                break;
            }
        }
    } else {
        let lower = match &q.cursor {
            Some(c) => Bound::Excluded(c.path.as_str()),
            None => Bound::Included(prefix),
        };
        let pred = q.predicate.as_ref().map(|(k, v)| PredMatcher::new(k, v));
        for path in index.range::<str, _>((lower, Bound::Unbounded)) {
            if !path.starts_with(prefix) {
                break; // sorted, contiguous prefix slice: past it → done
            }
            deadline_check(q.deadline)?;
            let attrs = get_attrs(path)?;
            if let Some(p) = &pred {
                if !p.matches(&attrs) {
                    continue;
                }
            }
            rows.push(QueryRow { path: path.clone(), attrs, left_out: LeftOut::default() });
            if rows.len() >= want {
                break;
            }
        }
    }
    Ok(finish_query(rows, q))
}

#[cfg(test)]
thread_local! {
    static PREFIX_PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many passes over a whole prefix this thread has made.
#[cfg(test)]
pub(crate) fn prefix_passes() -> usize {
    PREFIX_PASSES.with(std::cell::Cell::get)
}

fn note_prefix_pass() {
    #[cfg(test)]
    PREFIX_PASSES.with(|c| c.set(c.get() + 1));
}

/// Full prefix-slice scan: every index entry within the prefix's contiguous sorted
/// block is read, in ascending index order. Used for the property-ordered
/// (`order_by: Some`) case (the documented O(collection) read cost — see
/// `Store::query`), a descending first page, and a cursor [`cursor_in_scope`] rejects
/// (any cursor value stays correct here). With a `limit`, `PageSelector::offer` enforces
/// the cursor and keeps only the page's rows; with none, `finish_query` does both.
fn query_full_prefix_scan(
    index: &PathSet,
    q: &Query,
    mut get_attrs: impl FnMut(&str) -> io::Result<Record>,
) -> io::Result<(Vec<QueryRow>, Option<Cursor>)> {
    use std::ops::Bound;
    let prefix = q.prefix.as_str();
    let mut rows: Vec<QueryRow> = Vec::new();
    let mut page = (q.limit > 0).then(|| PageSelector::new(q));
    let pred = q.predicate.as_ref().map(|(k, v)| PredMatcher::new(k, v));
    note_prefix_pass();
    for path in index.range::<str, _>((Bound::Included(prefix), Bound::Unbounded)) {
        if !path.starts_with(prefix) {
            break; // sorted order: past the prefix's contiguous range → done
        }
        deadline_check(q.deadline)?;
        let attrs = get_attrs(path)?;
        if let Some(p) = &pred {
            if !p.matches(&attrs) {
                continue;
            }
        }
        let row = QueryRow { path: path.clone(), attrs, left_out: LeftOut::default() };
        match page.as_mut() {
            Some(sel) => sel.offer(row),
            None => rows.push(row),
        }
    }
    match page {
        Some(sel) => Ok(page_from_sorted(sel.into_sorted(), q)),
        None => Ok(finish_query(rows, q)),
    }
}

/// The first `limit + 1` rows strictly after the cursor in the query's order, kept as the scan goes so a
/// page holds O(limit) rows, not the whole prefix. It serves every limited query `query_full_prefix_scan` runs:
/// property order, a descending first page and an out-of-scope cursor. The sort key ends in the unique
/// path, so the selection is exactly what `finish_query` sorts, filters and truncates to.
struct PageSelector<'a> {
    q: &'a Query,
    cursor_key: Option<(u8, String, String)>,
    keep: usize,
    heap: std::collections::BinaryHeap<SelectedRow>,
}

struct SelectedRow {
    key: (u8, String, String),
    descending: bool,
    row: QueryRow,
}

impl SelectedRow {
    /// Ascending in the query's output order, so the heap's top is the row to drop first.
    fn output_cmp(&self, other: &Self) -> std::cmp::Ordering {
        let o = cmp_keys(&self.key, &other.key);
        if self.descending {
            o.reverse()
        } else {
            o
        }
    }
}

impl PartialEq for SelectedRow {
    fn eq(&self, other: &Self) -> bool {
        self.output_cmp(other).is_eq()
    }
}
impl Eq for SelectedRow {}
impl PartialOrd for SelectedRow {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for SelectedRow {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.output_cmp(other)
    }
}

impl<'a> PageSelector<'a> {
    fn new(q: &'a Query) -> Self {
        PageSelector {
            q,
            cursor_key: q.cursor.as_ref().map(|c| (c.rank, c.order_value.clone(), c.path.clone())),
            keep: q.limit.saturating_add(1),
            heap: std::collections::BinaryHeap::new(),
        }
    }

    fn offer(&mut self, row: QueryRow) {
        let key = Cursor::key_of(self.q.order_by.as_deref(), &row.path, &row.attrs);
        if let Some(cur) = &self.cursor_key {
            let o = cmp_keys(&key, cur);
            let not_after_cursor = if self.q.descending { o.is_ge() } else { o.is_le() };
            if not_after_cursor {
                return;
            }
        }
        self.heap.push(SelectedRow { key, descending: self.q.descending, row });
        if self.heap.len() > self.keep {
            self.heap.pop();
        }
    }

    fn into_sorted(self) -> Vec<QueryRow> {
        self.heap.into_sorted_vec().into_iter().map(|s| s.row).collect()
    }
}

/// Dispatch a prefix-scoped query over a sorted path `index` to the resuming fast
/// path when it applies, else the full-slice scan — the single decision point both
/// `MemStore` and `FsStore` call through, so they can never diverge on WHEN the fast
/// path is safe to take (only on HOW they read `get_attrs`).
fn query_over_index(
    index: &PathSet,
    q: &Query,
    get_attrs: impl FnMut(&str) -> io::Result<Record>,
) -> io::Result<(Vec<QueryRow>, Option<Cursor>)> {
    if q.order_by.is_none() && cursor_in_scope(&q.prefix, q.cursor.as_ref()) && (!q.descending || q.cursor.is_some()) {
        query_path_ordered_resume(index, q, get_attrs)
    } else {
        query_full_prefix_scan(index, q, get_attrs)
    }
}

/// Where the host's own keys, which start with `@`, begin in path order, and where the paths after them do.
pub(crate) const INTERNAL_KEYS: (&str, &str) = ("@", "A");

/// The paths of `index` under `prefix` that [`Store::page_keys`] gives, after `after` and before `before`. An
/// internal key is one of them only when the prefix names it: the range they fill is stepped over, not walked.
fn paths_under<'a>(
    index: &'a PathSet,
    prefix: &'a str,
    after: Option<&'a str>,
    before: Option<&'a str>,
) -> impl DoubleEndedIterator<Item = &'a String> {
    use std::ops::Bound::{Excluded, Included, Unbounded};
    let span = |from: &'a str, to: Option<&'a str>| {
        let to = to.into_iter().chain(before).min();
        let start = match after {
            Some(a) if a >= from => Excluded(a),
            _ => Included(from),
        };
        index.range::<str, _>((start, to.map_or(Unbounded, Excluded)))
    };
    let (own, rest) = INTERNAL_KEYS;
    let (first, second) = match prefix.is_empty() {
        true => (span("", Some(own)), span(rest, None)),
        false => (span(prefix, None), Default::default()),
    };
    first.chain(second)
}

/// [`Store::page_keys`] over a sorted path `index`: path order takes the keys from the index, property order
/// passes over the prefix.
fn keys_over_index(
    index: &PathSet,
    q: &Query,
    get_attrs: impl FnMut(&str) -> io::Result<Record>,
) -> io::Result<(Vec<PageKey>, Option<Cursor>)> {
    match q.order_by.as_deref() {
        None => path_keys(index, q, get_attrs),
        Some(col) => ordered_keys(index, q, col, get_attrs),
    }
}

/// Path order, either way: no record is read unless there is a predicate to judge.
fn path_keys(
    index: &PathSet,
    q: &Query,
    mut get_attrs: impl FnMut(&str) -> io::Result<Record>,
) -> io::Result<(Vec<PageKey>, Option<Cursor>)> {
    let prefix = q.prefix.as_str();
    let cursor = q.cursor.as_ref().map(|c| c.path.as_str());
    let end = prefix_upper_bound(prefix);
    let paths: Box<dyn Iterator<Item = &String> + '_> = if q.descending {
        let before = cursor.into_iter().chain(end.as_deref()).min();
        Box::new(paths_under(index, prefix, None, before).rev())
    } else {
        Box::new(paths_under(index, prefix, cursor, None))
    };
    let pred = q.predicate.as_ref().map(|(k, v)| PredMatcher::new(k, v));
    let want = if q.limit == 0 { usize::MAX } else { q.limit.saturating_add(1) };
    let mut keys: Vec<PageKey> = Vec::new();
    for path in paths.take_while(|p| p.starts_with(prefix)) {
        if let Some(p) = &pred {
            deadline_check(q.deadline)?;
            if !p.matches(&*get_attrs(path)?) {
                continue;
            }
        }
        keys.push(PageKey::cut(path.clone(), 1, ""));
        if keys.len() >= want {
            break;
        }
    }
    let mut next = None;
    if q.limit > 0 && keys.len() > q.limit {
        keys.truncate(q.limit);
        next = keys.last().map(|k| Cursor::new(k.path.clone(), k.path.clone()));
    }
    Ok((keys, next))
}

/// Property order: one pass, keeping the keys of the first rows after the cursor and one record at a time.
fn ordered_keys(
    index: &PathSet,
    q: &Query,
    col: &str,
    mut get_attrs: impl FnMut(&str) -> io::Result<Record>,
) -> io::Result<(Vec<PageKey>, Option<Cursor>)> {
    let prefix = q.prefix.as_str();
    let pred = q.predicate.as_ref().map(|(k, v)| PredMatcher::new(k, v));
    let mut kept = KeyList {
        q,
        col,
        keep: if q.limit == 0 { usize::MAX } else { q.limit.saturating_add(1) },
        keys: Vec::new(),
        head: String::new(),
        more: false,
    };
    note_prefix_pass();
    for path in paths_under(index, prefix, None, None).take_while(|p| p.starts_with(prefix)) {
        deadline_check(q.deadline)?;
        let attrs = get_attrs(path)?;
        if pred.as_ref().is_some_and(|p| !p.matches(&attrs)) {
            continue;
        }
        let (rank, value) = attrs.into_sort_value(col);
        kept.offer(path, rank, value, &mut get_attrs)?;
    }
    kept.finish(&mut get_attrs)
}

/// The keys of the first `keep` rows offered, in the query's order. Two cut strings that share their prefix and
/// differ are ordered by reading the listed row again.
struct KeyList<'a> {
    q: &'a Query,
    col: &'a str,
    keep: usize,
    keys: Vec<PageKey>,
    /// The whole sort value of `keys[0]`: the first row never has to be read again, so it is never lost.
    head: String,
    /// A row was left out past the end.
    more: bool,
}

impl KeyList<'_> {
    fn directed(&self, o: std::cmp::Ordering) -> std::cmp::Ordering {
        if self.q.descending {
            o.reverse()
        } else {
            o
        }
    }

    /// The row read again if its sort value is still the listed one.
    fn reread(
        &self,
        key: &PageKey,
        get_attrs: &mut impl FnMut(&str) -> io::Result<Record>,
    ) -> io::Result<Option<String>> {
        deadline_check(self.q.deadline)?;
        let (rank, value) = get_attrs(&key.path)?.into_sort_value(self.col);
        Ok((PageKey::cut(key.path.clone(), rank, &value) == *key).then_some(value))
    }

    /// The offered row against listed key `i`, in the query's order. `None`: that row changed since it was
    /// listed and could not be compared, so it has left the list, which is now one shorter for good (every
    /// row up to some point of the order is still in it).
    fn compare(
        &mut self,
        i: usize,
        (rank, value, path): (u8, &str, &str),
        get_attrs: &mut impl FnMut(&str) -> io::Result<Record>,
    ) -> io::Result<Option<std::cmp::Ordering>> {
        let key = &self.keys[i];
        let listed = if i == 0 { &self.head } else { &key.value };
        let undecided = i > 0 && key.digest.is_some() && key.rank == rank && value.starts_with(listed.as_str());
        let order = if !undecided {
            cmp_parts((rank, value, path), (key.rank, listed, &key.path))
        } else if value.len() == listed.len() {
            std::cmp::Ordering::Less
        } else if key.digest == Some(Sha256::digest(value.as_bytes()).into()) {
            path.cmp(&key.path)
        } else {
            match self.reread(key, get_attrs)? {
                Some(full) => cmp_parts((rank, value, path), (rank, &full, &key.path)),
                None => {
                    self.keys.remove(i);
                    self.keep -= 1;
                    return Ok(None);
                }
            }
        };
        Ok(Some(self.directed(order)))
    }

    fn offer(
        &mut self,
        path: &str,
        rank: u8,
        value: String,
        get_attrs: &mut impl FnMut(&str) -> io::Result<Record>,
    ) -> io::Result<()> {
        use std::cmp::Ordering::{Greater, Less};
        let row = (rank, value.as_str(), path);
        if let Some(c) = &self.q.cursor {
            if self.directed(cmp_parts(row, (c.rank, &c.order_value, &c.path))) != Greater {
                return Ok(());
            }
        }
        let at = 'place: loop {
            let (mut lo, mut hi) = (0, self.keys.len());
            // A full list drops a row past its end after one comparison.
            if hi >= self.keep {
                match self.compare(hi - 1, row, get_attrs)? {
                    None => continue,
                    Some(Less) => hi -= 1,
                    Some(_) => {
                        self.more = true;
                        return Ok(());
                    }
                }
            }
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                match self.compare(mid, row, get_attrs)? {
                    None => continue 'place,
                    Some(Less) => hi = mid,
                    Some(_) => lo = mid + 1,
                }
            }
            break lo;
        };
        self.keys.insert(at, PageKey::cut(path.to_string(), rank, &value));
        if at == 0 {
            self.head = value;
        }
        if self.keys.len() > self.keep {
            self.keys.pop();
            self.more = true;
        }
        Ok(())
    }

    fn finish(
        mut self,
        get_attrs: &mut impl FnMut(&str) -> io::Result<Record>,
    ) -> io::Result<(Vec<PageKey>, Option<Cursor>)> {
        let limit = self.q.limit;
        if limit == 0 || (self.keys.len() <= limit && !self.more) {
            return Ok((self.keys, None));
        }
        self.keys.truncate(limit);
        // The cursor needs the whole value of the last key. A row that changed since leaves the page's end.
        while let Some(last) = self.keys.last() {
            let value = if self.keys.len() == 1 {
                std::mem::take(&mut self.head)
            } else if last.digest.is_none() {
                last.value.clone()
            } else if let Some(full) = self.reread(last, get_attrs)? {
                full
            } else {
                self.keys.pop();
                continue;
            };
            let next = Cursor::with_rank(value, last.path.clone(), last.rank);
            return Ok((self.keys, Some(next)));
        }
        Ok((self.keys, None))
    }
}

/// The error of a state file that does not parse. ADR-0100 D10: a `Category::Data` error quotes the stored
/// value and reaches logs and responses, so only its position is kept; the other categories quote no input.
fn state_error(e: serde_json::Error) -> io::Error {
    if e.classify() == serde_json::error::Category::Data {
        io::Error::other(format!("invalid stored-object record at line {} column {}", e.line(), e.column()))
    } else {
        io::Error::other(e)
    }
}

/// A state file read without building every value: the members `keep` accepts, and for each other one whether
/// its value names `subject`. The last of two equal names wins, as in the map. A file with broken syntax is refused
/// as in a whole parse; other damage inside a skipped value, which no write stores, is met when that value is read.
fn parse_members(
    data: &[u8],
    keep: impl Fn(&str) -> bool,
    subject: Option<&str>,
) -> serde_json::Result<(Attrs, LeftOut)> {
    match record_scan::members(data, &keep, subject) {
        Some(row) => Ok(row),
        None => parse_members_by_token(data, keep, subject),
    }
}

/// [`parse_members`] of any JSON, one token at a time.
fn parse_members_by_token(
    data: &[u8],
    keep: impl Fn(&str) -> bool,
    subject: Option<&str>,
) -> serde_json::Result<(Attrs, LeftOut)> {
    let mut de = serde_json::Deserializer::from_slice(data);
    let row = serde::Deserializer::deserialize_map(&mut de, Members { keep, subject })?;
    de.end()?;
    Ok(row)
}

struct Members<'a, F> {
    keep: F,
    subject: Option<&'a str>,
}

impl<'de, F: Fn(&str) -> bool> Visitor<'de> for Members<'_, F> {
    type Value = (Attrs, LeftOut);

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a map")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let (mut attrs, mut left_out) = (Attrs::new(), LeftOut::default());
        while let Some(name) = map.next_key::<String>()? {
            if (self.keep)(&name) {
                attrs.insert(name, map.next_value()?);
            } else {
                let seed = NamesSubject { subject: self.subject, element: false };
                left_out.0.insert(name, map.next_value_seed(seed)?);
            }
        }
        Ok((attrs, left_out))
    }
}

/// Whether a value names `subject` by the `prop:` rule of ADR-0042: a text equal to it, or a list with an own
/// text element equal to it. Nothing is kept. The rule itself is `named_subjects` in `policy.rs`.
#[derive(Clone, Copy)]
struct NamesSubject<'a> {
    subject: Option<&'a str>,
    /// The value is an element of a list, where a further list names nobody.
    element: bool,
}

impl<'de> DeserializeSeed<'de> for NamesSubject<'_> {
    type Value = bool;

    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<bool, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for NamesSubject<'_> {
    type Value = bool;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_str<E>(self, v: &str) -> Result<bool, E> {
        Ok(self.subject == Some(v))
    }

    fn visit_bool<E>(self, _: bool) -> Result<bool, E> {
        Ok(false)
    }

    fn visit_i64<E>(self, _: i64) -> Result<bool, E> {
        Ok(false)
    }

    fn visit_u64<E>(self, _: u64) -> Result<bool, E> {
        Ok(false)
    }

    fn visit_f64<E>(self, _: f64) -> Result<bool, E> {
        Ok(false)
    }

    fn visit_unit<E>(self) -> Result<bool, E> {
        Ok(false)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<bool, A::Error> {
        if self.element {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            return Ok(false);
        }
        let mut named = false;
        while let Some(found) = seq.next_element_seed(NamesSubject { element: true, ..self })? {
            named |= found;
        }
        Ok(named)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<bool, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(false)
    }
}

/// [`load_rows_by_path`] of whole records.
#[cfg(test)]
pub(crate) fn load_by_path(
    paths: &[String],
    max_bytes: usize,
    deadline: Option<std::time::Instant>,
    mut read: impl FnMut(&str) -> io::Result<Option<Record>>,
) -> io::Result<(Vec<QueryRow>, usize)> {
    load_rows_by_path(paths, Want::All, max_bytes, deadline, |p| Ok(read(p)?.map(|a| (a, LeftOut::default()))))
}

/// [`Store::load_rows`] over `read`, which answers `None` for a path with no record.
fn load_rows_by_path(
    paths: &[String],
    want: Want<'_>,
    max_bytes: usize,
    deadline: Option<std::time::Instant>,
    mut read: impl FnMut(&str) -> io::Result<Option<(Record, LeftOut)>>,
) -> io::Result<(Vec<QueryRow>, usize)> {
    let mut rows = Vec::new();
    let mut held = 0usize;
    for (at, path) in paths.iter().enumerate() {
        deadline_check(deadline)?;
        let (attrs, left_out) = match read(path) {
            Ok(Some(found)) => found,
            Ok(None) => continue,
            Err(e) if at == 0 => return Err(e),
            Err(_) => return Ok((rows, at)),
        };
        let row = QueryRow { path: path.clone(), attrs, left_out };
        held = held.saturating_add(loaded_row_size(want, &row));
        rows.push(row);
        if held > max_bytes {
            return Ok((rows, at + 1));
        }
    }
    Ok((rows, paths.len()))
}

#[cfg(test)]
thread_local! {
    static ROW_PARSED_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many records and maps this thread has measured.
#[cfg(test)]
pub(crate) fn row_parsed_walks() -> usize {
    ROW_PARSED_WALKS.with(std::cell::Cell::get)
}

/// The estimate a load is bounded by: it reads lengths and counts only, so every store agrees on it.
pub(crate) fn row_parsed_size(attrs: &Attrs) -> usize {
    measured(attrs.iter().map(|(k, v)| (k.as_str(), v)))
}

fn measured<'a>(members: impl Iterator<Item = (&'a str, &'a serde_json::Value)>) -> usize {
    #[cfg(test)]
    ROW_PARSED_WALKS.with(|c| c.set(c.get() + 1));
    crate::strict_json::parsed_map_size(members)
}

/// What a load counts for one row: the values asked for, and a null for each other name, so a store counts the
/// same whatever it left out.
pub(crate) fn loaded_row_size(want: Want<'_>, row: &QueryRow) -> usize {
    static NULL: serde_json::Value = serde_json::Value::Null;
    match want {
        Want::All => row.attrs.parsed_size(),
        Want::Only { .. } => {
            let held = row.attrs.iter().map(|(k, v)| (k.as_str(), if want.builds(k) { v } else { &NULL }));
            let names = row.left_out.0.keys().map(|k| (k.as_str(), &NULL));
            measured(held.chain(names))
        }
    }
}

/// The one rule for "foreign" in the probe: no owner to compare, no stored `$owner`, the
/// anonymous identity, or anyone but `owner`.
pub(crate) fn probe_row_is_foreign(stored: Option<&str>, owner: Option<&str>) -> bool {
    match (owner, stored) {
        (None, _) | (_, None) => true,
        (Some(o), Some(s)) => s == "anonymous" || s != o,
    }
}

/// An `@`-prefixed key is internal and never addressable, so a probe of one is a caller bug.
pub(crate) fn check_probe_prefix(prefix: &str) -> io::Result<()> {
    if prefix.starts_with('@') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the foreign-descendant probe takes an addressable prefix",
        ));
    }
    Ok(())
}

thread_local! {
    /// When the ancestor-creation probe running on this thread must stop. The probe is synchronous on
    /// the calling thread, in a process-isolation worker too, so a thread-local reaches every store
    /// without widening `Store::probe_foreign_descendant`.
    static PROBE_DEADLINE: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}

/// Scopes the deadline the ancestor-creation probe on this thread must end by (ADR-0118). Dropping the
/// guard restores the previous deadline, so scopes nest and only tighten.
#[must_use]
pub(crate) struct ProbeDeadline(Option<std::time::Instant>);

impl ProbeDeadline {
    /// Make the tighter of this thread's probe deadline and `deadline` apply until the guard drops, so a
    /// nested scope (a hook inside its parent's host call) never loosens the caller's wall.
    pub(crate) fn enter(deadline: Option<std::time::Instant>) -> ProbeDeadline {
        let previous = PROBE_DEADLINE.with(std::cell::Cell::get);
        let tighter = match (previous, deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        PROBE_DEADLINE.with(|c| c.set(tighter));
        ProbeDeadline(previous)
    }
}

impl Drop for ProbeDeadline {
    fn drop(&mut self) {
        PROBE_DEADLINE.with(|c| c.set(self.0));
    }
}

/// This thread's probe deadline, if a scope set one.
pub(crate) fn probe_deadline() -> Option<std::time::Instant> {
    PROBE_DEADLINE.with(std::cell::Cell::get)
}

/// Whether this thread's probe deadline has passed (`false` with none set); the same predicate as
/// the frame's wall verdict, with no slack.
pub(crate) fn probe_deadline_passed() -> bool {
    probe_deadline().is_some_and(|d| std::time::Instant::now() >= d)
}

/// The typed marker inside the `TimedOut` error a probe returns once its deadline has passed.
#[derive(Debug)]
struct ProbeTimeout;

impl std::fmt::Display for ProbeTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the ancestor-creation probe ran past its deadline")
    }
}

impl std::error::Error for ProbeTimeout {}

/// Whether `e` is the probe's typed deadline error (kind `TimedOut` carrying the marker).
pub(crate) fn is_probe_timeout(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::TimedOut && e.get_ref().is_some_and(|inner| inner.is::<ProbeTimeout>())
}

/// The check each probe step makes before it reads: a passed deadline ends the walk with the typed error.
pub(crate) fn check_probe_deadline() -> io::Result<()> {
    if probe_deadline_passed() {
        return Err(io::Error::new(io::ErrorKind::TimedOut, ProbeTimeout));
    }
    Ok(())
}

/// Walk the descendants of `prefix` in `index` (path order), reading at most `bound` rows.
fn probe_over_index(
    index: &PathSet,
    prefix: &str,
    owner: Option<&str>,
    bound: usize,
    mut get_attrs: impl FnMut(&str) -> io::Result<Record>,
) -> io::Result<Probe> {
    check_probe_prefix(prefix)?;
    let lo = format!("{prefix}/");
    let mut visited = 0usize;
    for path in index.range(lo.clone()..).take_while(|p| p.starts_with(&lo)) {
        if visited >= bound {
            break;
        }
        check_probe_deadline()?;
        let attrs = get_attrs(path)?;
        let stored = attrs.str_of("$owner");
        if probe_row_is_foreign(stored, owner) {
            return Ok(Probe::Foreign { path: path.clone(), owner: stored.map(String::from) });
        }
        visited += 1;
    }
    Ok(if visited >= bound { Probe::BoundReached } else { Probe::None })
}

/// Index steps one children page may take before it hands back a resume cursor, so a parent with many
/// segments that hold only descendants cannot keep Mem's index lock, or one store call, busy for long.
const CHILDREN_PAGE_STEPS: usize = 1024;

#[cfg(test)]
thread_local! {
    static CHILDREN_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The ordered-set steps the children helper took on this thread since the last call; zeroes the count.
#[cfg(test)]
pub(crate) fn children_steps_take() -> usize {
    CHILDREN_STEPS.with(|c| c.replace(0))
}

/// One page of the direct children of `parent` in `index` (byte order), strictly after `after`.
///
/// A child is a key `parent/seg` with `seg` non-empty, no `/`, and the whole key within
/// `MAX_OBJECT_PATH_BYTES`. A child's subtree is skipped with one seek to `parent/seg0` (`0` is the byte
/// after `/`), so the cost is the children plus the child segments that have descendants, never the
/// store. `Some(resume)` means more may follow; a page may be short, or empty, and still resume.
fn children_over_index(
    index: &PathSet,
    parent: &str,
    after: Option<&str>,
    limit: usize,
) -> (Vec<String>, Option<String>) {
    use std::ops::Bound;
    let none = (Vec::new(), None);
    if parent.is_empty() || limit == 0 || parent.contains('\0') || after.is_some_and(|a| a.contains('\0')) {
        return none;
    }
    let pre = format!("{parent}/");
    let mut lo: (String, bool) = match after {
        Some(a) if a > pre.as_str() => {
            let Some(rest) = a.strip_prefix(pre.as_str()) else { return none };
            match rest.find('/') {
                Some(i) => (format!("{pre}{}0", &rest[..i]), true),
                None => (a.to_string(), false),
            }
        }
        _ => (pre.clone(), false),
    };
    let mut out: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    for steps in 0.. {
        if steps >= CHILDREN_PAGE_STEPS {
            // Every step before this one set a cursor, so this is always `Some`.
            debug_assert!(cursor.is_some());
            return (out, cursor);
        }
        #[cfg(test)]
        CHILDREN_STEPS.with(|c| c.set(c.get() + 1));
        let from = if lo.1 { Bound::Included(lo.0.as_str()) } else { Bound::Excluded(lo.0.as_str()) };
        let Some(k) = index.range::<str, _>((from, Bound::Unbounded)).next() else { break };
        let Some(rest) = k.strip_prefix(pre.as_str()) else { break };
        match rest.find('/') {
            None => {
                if k.len() <= crate::wasm_exec::MAX_OBJECT_PATH_BYTES {
                    out.push(k.clone());
                }
                cursor = Some(k.clone());
                lo = (k.clone(), false);
                if out.len() >= limit {
                    return (out, cursor);
                }
            }
            Some(i) => {
                cursor = Some(format!("{pre}{}/", &rest[..i]));
                lo = (format!("{pre}{}0", &rest[..i]), true);
            }
        }
    }
    (out, None)
}

/// The result of [`Store::probe_foreign_descendant`].
#[derive(Debug)]
pub enum Probe {
    /// No foreign descendant within the bound.
    None,
    /// The first foreign descendant in path order, with its stored owner (`None` = ownerless).
    Foreign { path: String, owner: Option<String> },
    /// `bound` descendants were visited and none was foreign.
    BoundReached,
}

/// The typed refusal a store returns, wrapped in an `io::Error`, when a write would create an
/// object past the owner's cap.
#[derive(Debug)]
pub struct ObjectQuotaRefusal {
    pub owner: String,
    /// Which cap was hit.
    pub dimension: QuotaDimension,
}

/// The per-owner caps a store enforces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaDimension {
    Objects,
    Storage,
}

impl QuotaDimension {
    /// The environment variable that sets this cap.
    pub fn env_var(self) -> &'static str {
        match self {
            Self::Objects => "RESTACT_QUOTA_OBJECTS",
            Self::Storage => "RESTACT_QUOTA_STORAGE_BYTES",
        }
    }
}

impl std::fmt::Display for QuotaDimension {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Objects => "objects",
            Self::Storage => "storage",
        })
    }
}

impl std::fmt::Display for ObjectQuotaRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.dimension {
            QuotaDimension::Storage => write!(f, "stored bytes cap reached for {}", self.owner),
            QuotaDimension::Objects => write!(f, "object count cap reached for {}", self.owner),
        }
    }
}

impl std::error::Error for ObjectQuotaRefusal {}

/// The typed refusal inside `e`, if `e` is one.
pub fn object_quota_refusal(e: &io::Error) -> Option<&ObjectQuotaRefusal> {
    e.get_ref().and_then(|inner| inner.downcast_ref::<ObjectQuotaRefusal>())
}

/// Whether a failed write certainly changed nothing and never will. After any other error it may still commit: the
/// answer can be lost, and a statement goes on when its caller has stopped waiting.
pub(crate) fn definitely_refused(e: &io::Error) -> bool {
    #[cfg(feature = "postgres")]
    if crate::pg::refused_by_the_database(e) {
        return true;
    }
    object_quota_refusal(e).is_some()
}

pub(crate) fn object_quota_error(owner: &str) -> io::Error {
    io::Error::other(ObjectQuotaRefusal { owner: owner.to_string(), dimension: QuotaDimension::Objects })
}

pub(crate) fn storage_quota_error(owner: &str) -> io::Error {
    io::Error::other(ObjectQuotaRefusal { owner: owner.to_string(), dimension: QuotaDimension::Storage })
}

/// The bytes a row charges its owner (ADR-0152 D1): N when `$owner` and `$blob` are JSON
/// strings and the text of `$blob-size` (a string's contents or a number's literal) is 1 to 18
/// decimal digits, else 0. `pg/store.rs` `ROW_CHARGE_SQL` is the same rule for PostgreSQL.
pub(crate) fn row_charge(attrs: &Attrs) -> u64 {
    if row_owner(attrs).is_none() || row_blob(attrs).is_none() {
        return 0;
    }
    let digits = match attrs.get("$blob-size") {
        Some(serde_json::Value::String(t)) => t.clone(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => return 0,
    };
    if digits.is_empty() || digits.len() > 18 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return 0;
    }
    digits.parse().unwrap_or(0)
}

/// An owner and the bytes a row charges it.
type Charged<'a> = Option<(&'a str, u64)>;
/// A row's owner and charge, and its blob, as a batch holds them.
type HeldRow = (Option<(String, u64)>, Option<String>);

/// A per-owner (rows, bytes) net change.
type OwnerDeltas = BTreeMap<String, (i64, i128)>;

/// The net per-owner (rows, bytes) change of row writes, each given as (the old row's owner and
/// charge, the new row's). Owners ascend, so every store judges the same owner first.
pub(crate) fn owner_charge_deltas<'a>(moves: impl IntoIterator<Item = (Charged<'a>, Charged<'a>)>) -> OwnerDeltas {
    let mut out = OwnerDeltas::new();
    for (old, new) in moves {
        if let Some((o, b)) = old {
            let e = out.entry(o.to_string()).or_default();
            e.0 -= 1;
            e.1 -= b as i128;
        }
        if let Some((o, b)) = new {
            let e = out.entry(o.to_string()).or_default();
            e.0 += 1;
            e.1 += b as i128;
        }
    }
    out.retain(|_, d| *d != (0, 0));
    out
}

/// Refuse when an owner's net rise carries its rows past `object_cap` or its bytes past
/// `storage_cap` (`None`: no cap). Owners ascend and rows are judged before bytes.
fn check_owner_caps(
    object_cap: Option<u64>,
    storage_cap: Option<u64>,
    deltas: &OwnerDeltas,
    current: impl Fn(&str) -> (u64, u64),
) -> io::Result<()> {
    for (owner, (dn, db)) in deltas {
        let (n, b) = current(owner);
        if let (Some(cap), true) = (object_cap, *dn > 0) {
            if n.saturating_add(*dn as u64) > cap {
                return Err(object_quota_error(owner));
            }
        }
        if let (Some(cap), true) = (storage_cap, *db > 0) {
            if b as i128 + *db > cap as i128 {
                return Err(storage_quota_error(owner));
            }
        }
    }
    Ok(())
}

/// Apply `deltas` to an owner tally map; an owner that reaches (0, 0) is dropped.
fn apply_owner_deltas<M: TallyMap>(counts: &mut M, deltas: &OwnerDeltas) {
    let add = |v: u64, d: i128| (v as i128).saturating_add(d).clamp(0, u64::MAX as i128) as u64;
    for (owner, (dn, db)) in deltas {
        let (n, b) = counts.tally(owner);
        counts.set_tally(owner, (add(n, *dn as i128), add(b, *db)));
    }
}

/// The owner a stored row is charged to: its `$owner` attribute. A row without one is not counted.
fn row_owner(attrs: &Attrs) -> Option<&str> {
    attrs.str_of("$owner")
}

/// The net per-owner count change of a set of row writes, each given as (the old row's owner,
/// the new row's owner). An unchanged owner contributes nothing.
fn owner_deltas<'a>(moves: impl IntoIterator<Item = (Option<&'a str>, Option<&'a str>)>) -> BTreeMap<String, i64> {
    let mut out: BTreeMap<String, i64> = BTreeMap::new();
    for (old, new) in moves {
        if old == new {
            continue;
        }
        if let Some(o) = old {
            *out.entry(o.to_string()).or_insert(0) -= 1;
        }
        if let Some(n) = new {
            *out.entry(n.to_string()).or_insert(0) += 1;
        }
    }
    out.retain(|_, d| *d != 0);
    out
}

/// An owner-to-(rows, bytes) map: Mem's in-memory tally and the Fs file image.
trait TallyMap {
    fn tally(&self, owner: &str) -> (u64, u64);
    fn set_tally(&mut self, owner: &str, t: (u64, u64));
}

impl TallyMap for HashMap<String, (u64, u64)> {
    fn tally(&self, owner: &str) -> (u64, u64) {
        self.get(owner).copied().unwrap_or((0, 0))
    }
    fn set_tally(&mut self, owner: &str, t: (u64, u64)) {
        if t == (0, 0) {
            self.remove(owner);
        } else {
            self.insert(owner.to_string(), t);
        }
    }
}

impl TallyMap for BTreeMap<String, (u64, u64)> {
    fn tally(&self, owner: &str) -> (u64, u64) {
        self.get(owner).copied().unwrap_or((0, 0))
    }
    fn set_tally(&mut self, owner: &str, t: (u64, u64)) {
        if t == (0, 0) {
            self.remove(owner);
        } else {
            self.insert(owner.to_string(), t);
        }
    }
}

/// File under the Fs data directory holding the per-owner tallies: a JSON object of owner to
/// `{"n": rows, "bytes": stored bytes}`. An older-format file (owner to a bare count) fails to parse and is rebuilt. Written under `locks/object-index.lock`.
pub const OBJECT_COUNTS_FILE: &str = "object-counts.json";

/// One owner's entry in the counts file.
#[derive(serde::Serialize, serde::Deserialize)]
struct OwnerTally {
    n: u64,
    bytes: u64,
}

/// Directory under the Fs data directory holding one [`BlobMeta`] file per blob.
const BLOB_REFS_DIR: &str = "blob-refs";

/// Directory under the Fs data directory holding, per pin scope, one empty file per pinned blob
/// (`blob-pins/<scope-escaped>/<sha>`). It lets a scope release read one directory instead of every
/// meta file. Derived state like `blob-refs/`: the boot rebuild wipes it.
const BLOB_PINS_DIR: &str = "blob-pins";

/// A scope as a directory name: anything outside `[A-Za-z0-9_-]` is `%XX`, so `/` and a leading `.`
/// cannot leave or hide the directory.
fn escape_pin_scope(scope: &str) -> String {
    let mut out = String::with_capacity(scope.len() + 1);
    out.push('s');
    for b in scope.bytes() {
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Who holds a pending (written-through, not yet committed) data blob: the process `scope` and the
/// invocation `tree` within it. A pin keeps the bytes from being reclaimed until its holder releases it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobPin {
    /// The process scope: the node instance id, or in an isolation worker the id the parent sent.
    pub scope: String,
    /// One `run_tree` within the scope (composed children share their root's tree).
    pub tree: String,
}

/// The process scope, set once: a worker takes the id its parent sent, any other process draws a random
/// one on first use.
static BLOB_SCOPE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
static BLOB_TREE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// This process's blob-pin scope (the node instance id).
pub fn process_blob_scope() -> &'static str {
    BLOB_SCOPE.get_or_init(|| {
        let mut raw = [0u8; 8];
        if getrandom::fill(&mut raw).is_err() {
            // No entropy source: the pid and the clock still keep two live processes apart.
            let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
            raw = (t as u64 ^ u64::from(std::process::id()).rotate_left(32)).to_le_bytes();
        }
        let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        format!("n{hex}")
    })
}

/// A worker adopts the scope its parent chose. It must run before the worker's first frame; a scope
/// already in use is kept.
pub(crate) fn set_worker_blob_scope(scope: &str) {
    if BLOB_SCOPE.set(scope.to_string()).is_err() {
        debug_assert_eq!(
            BLOB_SCOPE.get().map(String::as_str),
            Some(scope),
            "a worker's blob scope was already set to another value"
        );
    }
}

impl BlobPin {
    /// A pin for a new tree in this process's scope (an invocation tree, or one call of the blob funnel).
    pub fn new_tree() -> Self {
        let n = BLOB_TREE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self { scope: process_blob_scope().to_string(), tree: format!("t{n}") }
    }
}

/// What a release or reclaim freed, for the reclaim metric.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Reclaimed {
    /// Blobs deleted.
    pub blobs: u64,
    /// Their total size in bytes.
    pub bytes: u64,
}

/// What the store tracks per data blob: how many rows name it, whether a deployment does (code is never
/// reclaimed) and who has bytes written through but not yet committed. Reclaimable exactly when nothing
/// holds it. Written under the per-blob lock (Mem: the `blob_meta` mutex; Fs: the index flock).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BlobMeta {
    #[serde(default)]
    refs: u64,
    #[serde(default)]
    code: bool,
    #[serde(default)]
    pins: BTreeSet<(String, String)>,
}

impl BlobMeta {
    fn reclaimable(&self) -> bool {
        self.refs == 0 && !self.code && self.pins.is_empty()
    }

    /// Drop the pins of `scope` (only `tree` of it when given); whether any was held.
    fn unpin(&mut self, scope: &str, tree: Option<&str>) -> bool {
        let before = self.pins.len();
        self.pins.retain(|(s, t)| !(s == scope && tree.is_none_or(|want| want == t)));
        self.pins.len() != before
    }
}

/// A row that names a blob whose bytes are not stored: the commit is refused (Rule C), so a stored row
/// never dangles. Carried inside an `io::Error` of kind `NotFound`.
#[derive(Debug)]
pub struct BlobGoneFault(String);

impl std::fmt::Display for BlobGoneFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BlobGoneFault {}

pub(crate) fn blob_gone_error(sha256: &str) -> io::Error {
    // Rule C: a pin expired, or a node that does not pin raced a reclaim (ADR-0151). Rare; the caller answers 503.
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_STORE,
        "warning: a write named blob {sha256}, whose bytes are not stored, and was refused"
    );
    io::Error::new(io::ErrorKind::NotFound, BlobGoneFault(format!("blob {sha256} is not stored")))
}

/// Whether `e` is the refusal of a row that names an absent blob.
pub fn is_blob_gone_fault(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<BlobGoneFault>())
}

/// The blob a row names (`$blob` as a string; any other type names nothing).
fn row_blob(attrs: &Attrs) -> Option<&str> {
    attrs.str_of("$blob")
}

/// What the Fs write path needs of a stored row, read once: its owner, its blob and the owner's charge
/// for it ([`row_charge`]).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct RowKey {
    owner: Option<String>,
    blob: Option<String>,
    charge: u64,
}

impl RowKey {
    fn of(attrs: &Attrs) -> Self {
        let owner = row_owner(attrs).map(str::to_string);
        Self { owner, blob: row_blob(attrs).map(str::to_string), charge: row_charge(attrs) }
    }

    /// The owner and the bytes this row charges it.
    fn charged(&self) -> Charged<'_> {
        self.owner.as_deref().map(|o| (o, self.charge))
    }
}

/// Split net deltas into the rises and the falls of each dimension, so a store can raise a tally
/// before a row lands and lower it after (a crash leaves a tally high, never low).
fn split_rises_falls(deltas: OwnerDeltas) -> (OwnerDeltas, OwnerDeltas) {
    let (mut rises, mut falls) = (OwnerDeltas::new(), OwnerDeltas::new());
    for (o, (dn, db)) in deltas {
        if (dn.max(0), db.max(0)) != (0, 0) {
            rises.insert(o.clone(), (dn.max(0), db.max(0)));
        }
        if (dn.min(0), db.min(0)) != (0, 0) {
            falls.insert(o, (dn.min(0), db.min(0)));
        }
    }
    (rises, falls)
}

/// Count one row against its owner.
fn count_owner(counts: &mut BTreeMap<String, (u64, u64)>, attrs: &Attrs) {
    if let Some(owner) = row_owner(attrs) {
        let e = counts.entry(owner.to_string()).or_insert((0, 0));
        e.0 += 1;
        e.1 = e.1.saturating_add(row_charge(attrs));
    }
}

/// A blob name is joined into a path: refuse anything that could leave its directory.
fn check_blob_name(sha256: &str) -> io::Result<()> {
    if sha256.is_empty() || sha256.contains(['/', '\\', '\0']) || sha256.starts_with('.') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a blob name"));
    }
    Ok(())
}

/// The net per-blob reference change of a set of row writes, each given as (old `$blob`, new `$blob`).
fn blob_deltas<'a>(moves: impl IntoIterator<Item = (Option<&'a str>, Option<&'a str>)>) -> BTreeMap<String, i64> {
    owner_deltas(moves)
}

/// Warn that a reference count would have gone below zero. The count is clamped and the blob is kept.
fn warn_blob_ref_drift(sha256: &str) {
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_STORE,
        "warning: the reference count of blob {sha256} was already zero; it is kept until the next rebuild"
    );
}

/// Test seam for the blob reclaim races (cfg(test)). The store calls
/// [`fire_after_pin`](Self::fire_after_pin) inside `put_data_blob` between the pin and the bytes write, and
/// [`fire_after_reclaim_decision`](Self::fire_after_reclaim_decision) in a reclaim between deciding the blob
/// is unreferenced and deleting it. Both run while the per-blob lock is held, so a hook parks the thread and
/// lets the test drive another thread against it. Each hook fires once.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct BlobGcHooks {
    after_pin: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    after_reclaim_decision: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    release_kill: Mutex<Option<ReleaseKillPoint>>,
}

/// Where a test ends an `FsStore::release_blob_pins` as a SIGKILL would (cfg(test)): the release returns an
/// error there and leaves every file as it is.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ReleaseKillPoint {
    /// The blob's meta is read; nothing is changed yet.
    BeforeUnpin,
    /// The meta is rewritten or the blob reclaimed; the pin-index entry is still there.
    AfterMetaStep,
    /// A reclaim has removed the bytes and not the meta.
    AfterBytesRemoved,
}

#[cfg(test)]
impl BlobGcHooks {
    /// Run `f` the next time a `put_data_blob` has pinned and not yet written the bytes.
    pub(crate) fn after_next_pin(&self, f: Box<dyn FnOnce() + Send>) {
        *self.after_pin.lock_safe() = Some(f);
    }
    /// Run `f` the next time a reclaim has decided to delete a blob and not yet deleted it.
    pub(crate) fn after_next_reclaim_decision(&self, f: Box<dyn FnOnce() + Send>) {
        *self.after_reclaim_decision.lock_safe() = Some(f);
    }
    /// End the next release at `point`.
    pub(crate) fn kill_next_release_at(&self, point: ReleaseKillPoint) {
        *self.release_kill.lock_safe() = Some(point);
    }
    fn kill_at(&self, point: ReleaseKillPoint) -> io::Result<()> {
        let mut g = self.release_kill.lock_safe();
        if *g == Some(point) {
            *g = None;
            return Err(io::Error::other("test kill point reached"));
        }
        Ok(())
    }
    pub(crate) fn fire_after_pin(&self) {
        let f = self.after_pin.lock_safe().take();
        if let Some(f) = f {
            f();
        }
    }
    pub(crate) fn fire_after_reclaim_decision(&self) {
        let f = self.after_reclaim_decision.lock_safe().take();
        if let Some(f) = f {
            f();
        }
    }
}

/// The default `bound` of the foreign-descendant probe.
pub const FOREIGN_DESCENDANT_BOUND: usize = 10_000;

/// What [`Store::get_rules_beside`] answers: the rules by path, and the whole record asked for with them.
pub type RulesBeside = (BTreeMap<String, io::Result<Attrs>>, Option<io::Result<Attrs>>);

/// Durable storage for verb components (content-addressed) and their deployment
/// records. Implementations must be thread-safe.
pub trait Store: Send + Sync {
    /// Store component bytes under their content hash (written once; idempotent). Bytes already stored are not
    /// checked: [`repair_code_blob`](Self::repair_code_blob) replaces damaged ones.
    fn put_blob(&self, sha256: &str, bytes: &[u8]) -> io::Result<()>;
    /// Replace the bytes stored under `sha256` where a read would refuse them; sound or absent bytes are left
    /// alone. Only for a code write naming the code its verb's stored record already names, or a runner being
    /// registered. The default replaces nothing, for a store whose bytes cannot be damaged (memory).
    fn repair_code_blob(&self, _sha256: &str, _bytes: &[u8]) -> io::Result<()> {
        Ok(())
    }
    /// Data bytes: under the per-blob lock, pin `pin` on the blob, then write the bytes if they are absent or
    /// the stored ones are damaged: a write that succeeds means the value can be read. The pin keeps a reclaim
    /// from deleting them before the row that names them commits.
    /// No trait default: every store and wrapper decides.
    fn put_data_blob(&self, sha256: &str, bytes: &[u8], pin: &BlobPin) -> io::Result<()>;
    /// Drop every pin of `tree` (or, with `tree = None`, of the whole `scope`) and reclaim each blob left
    /// unreferenced. Idempotent. Returns what was freed. A release that is killed part-way never leaves
    /// a blob unpinned and unreferenced: its pin is still there for the next release or the prune to
    /// find, or the blob is gone.
    fn release_blob_pins(&self, scope: &str, tree: Option<&str>) -> io::Result<Reclaimed>;
    /// Remove the temp files a dead worker process `pid` left half-written, in the blob directory and the
    /// store root, which no release or reclaim visits, and from time to time those any dead writer left beside
    /// the rows and the blob counts. Called once the worker is gone. Only the filesystem
    /// store writes through temp files.
    /// No trait default: every store and wrapper decides.
    fn discard_writer_temp(&self, pid: u32) -> io::Result<()>;
    /// Rebuild the blob reference counts and code flags from the rows and the deployments: the repair
    /// path (Mem has nothing to repair). It never deletes bytes.
    // A repair and test method: boot rebuilds the counts through its own walk and nothing in production calls this.
    #[cfg_attr(not(test), allow(dead_code))]
    fn recount_blob_refs(&self) -> io::Result<()>;
    /// The boot pass, run once after the bootstrap and before the listener binds: delete every stored
    /// blob that no row references and no deployment, history entry or runner marks as code. Only the
    /// filesystem store has stray blobs to find; the others free nothing here.
    /// No trait default: every store and wrapper decides.
    fn reclaim_unreferenced_blobs(&self) -> io::Result<Reclaimed>;
    /// A stored blob read under a size bound, in one step so the bound holds for the bytes returned: an
    /// oversize blob is `TooLarge` (with its stored length) and never held in memory. The only blob read, with no
    /// default, so a store or wrapper cannot read a blob whole before it checks the size.
    fn get_blob_bounded(&self, sha256: &str, max: u64) -> io::Result<BlobRead>;
    /// Record (or replace) a verb deployment, keyed by route.
    fn put_deployment(&self, rec: &DeploymentRecord) -> io::Result<()>;
    /// All deployment records (to rebuild the in-memory index on startup).
    fn deployments(&self) -> io::Result<Vec<DeploymentRecord>>;

    /// A SINGLE deployment record by route (ADR-0050 / review P-H1): the cross-node
    /// reload path (`reload_route`) needs ONE route, not the whole table. The default
    /// filters `deployments()` (fine for the in-memory / filesystem stores, which already
    /// hold every record in memory); the PostgreSQL backend overrides it with an indexed
    /// `WHERE route = $1` point lookup (route is the PK) so a per-deploy notification on a
    /// large cluster doesn't full-table-scan once per node.
    fn deployment(&self, route: &str) -> io::Result<Option<DeploymentRecord>> {
        Ok(self.deployments()?.into_iter().find(|r| r.route == route))
    }
    /// The deployment records whose route sits at or beneath the concrete object `prefix`
    /// (`prefix:verb`, `prefix/...`), read from the store itself rather than this node's
    /// registry, so a definition another node deployed is listed before this node has
    /// loaded it. A superset by design: the caller refines with `concrete_ancestor`. An empty
    /// prefix lists nothing. The default filters `deployments()` (fine for the in-memory and
    /// filesystem stores, which hold every record in memory); PostgreSQL overrides it with a
    /// byte-range scan of the route index.
    fn deployments_anchored_under(&self, prefix: &str) -> io::Result<Vec<DeploymentRecord>> {
        let want = crate::registry::split_segments(prefix).join("/");
        if want.is_empty() {
            return Ok(Vec::new());
        }
        let (colon, slash) = (format!("{want}:"), format!("{want}/"));
        self.deployments_where(&|route| route.starts_with(&colon) || route.starts_with(&slash))
    }

    /// Stored routes beginning with `prefix` (bytewise), optionally only those ending `:<verb>`;
    /// routes only, sorted bytewise (restact#1167). An empty prefix or one holding a NUL lists
    /// nothing. The default filters `deployments()` (Mem/Fs hold every record in memory);
    /// PostgreSQL overrides it with an index-only range scan of the route index. Cost: the scan
    /// grows with the routes under `prefix`, and `refresh_definitions` runs it, for a caller who
    /// is not yet authorized, while holding the reconcile mutex.
    fn deployment_routes(&self, prefix: &str, verb: Option<&str>) -> io::Result<Vec<String>> {
        if prefix.is_empty() {
            return Ok(Vec::new());
        }
        let suffix = verb.map(|v| format!(":{v}"));
        let recs =
            self.deployments_where(&|r| r.starts_with(prefix) && suffix.as_deref().is_none_or(|s| r.ends_with(s)))?;
        Ok(recs.into_iter().map(|r| r.route).collect())
    }

    /// The registrants of every stored lifecycle hook (`onCreate`/`onChange`/`onDelete`): the
    /// same source the hooks themselves load from, so a hook a peer node stored counts before
    /// this node's registry has it. PostgreSQL reads a partial index of the hook routes.
    fn lifecycle_hook_owners(&self) -> io::Result<std::collections::HashSet<String>> {
        Ok(self
            .deployments_where(&|route| {
                matches!(route.rsplit_once(':').map(|(_, v)| v), Some("onCreate" | "onChange" | "onDelete"))
            })?
            .into_iter()
            .map(|r| r.owner)
            .collect())
    }

    /// The records whose route satisfies `keep`, sorted by route. The default of the in-memory
    /// and filesystem stores, which hold every record already: it filters BEFORE cloning.
    fn deployments_where(&self, keep: &dyn Fn(&str) -> bool) -> io::Result<Vec<DeploymentRecord>> {
        let mut v: Vec<DeploymentRecord> = self.deployments()?.into_iter().filter(|r| keep(&r.route)).collect();
        v.sort_by(|a, b| a.route.cmp(&b.route));
        Ok(v)
    }

    /// Visits what each stored record declares, for the records whose route begins with one of
    /// `prefixes` (any route when there are none) and satisfies `keep`, in no particular order.
    /// A record that cannot be read or parsed is an error. This default reads one record at a time, and
    /// with no prefix lists the routes through [`Store::deployments_where`]; PostgreSQL overrides it to
    /// list them from the route index and read them in small batches.
    fn visit_declarations(
        &self,
        prefixes: &[String],
        keep: &dyn Fn(&str) -> bool,
        visit: &mut dyn FnMut(StoredDeclarations),
    ) -> io::Result<()> {
        let mut routes = Vec::new();
        if prefixes.is_empty() {
            routes.extend(self.deployments_where(keep)?.into_iter().map(|r| r.route));
        }
        for prefix in prefixes {
            routes.extend(self.deployment_routes(prefix, None)?);
        }
        routes.retain(|r| keep(r));
        for route in routes {
            if let Some(rec) = self.deployment(&route)? {
                visit(rec.into());
            }
        }
        Ok(())
    }

    /// Remove a deployment record by route (the content-addressed blob is left
    /// in place — it may be shared by other verbs).
    fn delete_deployment(&self, route: &str) -> io::Result<()>;
    /// Human label for logs.
    fn label(&self) -> &'static str;

    /// Short backend tag for observability (`restact.store.backend`, ADR-0100
    /// D4) — `"fs"`/`"pg"` for the two durable backends the ADR's closed
    /// enum names; `MemStore` (the ephemeral, non-durable fallback) reports
    /// `"mem"`, a deliberate third value D4's `restact.store.backend` row
    /// documents alongside the two durable backends. Distinct from
    /// `label()` (a free-text human string for logs); this is a stable,
    /// closed-vocabulary token for a span field.
    fn backend_tag(&self) -> &'static str;

    /// Readiness probe for the store's connectivity (ADR-0050 / review 4B-H3): a cheap
    /// check that the backend is reachable, so a node whose DB link is down can be DRAINED
    /// by an orchestrator readiness probe rather than silently fail-opening idempotency /
    /// quota. The default (in-memory / filesystem) is always ready; the PostgreSQL backend
    /// runs `SELECT 1`.
    fn ping(&self) -> io::Result<()> {
        Ok(())
    }

    /// Read the attribute map for a CONCRETE object path (e.g. `counters/42`).
    /// Empty if the object has no state yet. This is the per-object state that a
    /// core (`restact`-ABI) verb reads and mutates; keyed by the concrete path,
    /// so two entities under one `{id}` definition keep independent state.
    fn get_attrs(&self, object_path: &str) -> io::Result<Attrs>;
    /// Whether [`get_attrs_pair`](Self::get_attrs_pair) reads its two records as of one moment.
    fn reads_pairs_whole(&self) -> bool {
        false
    }
    /// [`get_attrs`](Self::get_attrs) of two records, in one round trip where
    /// [`reads_pairs_whole`](Self::reads_pairs_whole). A caller of any other store holds the first one's write
    /// lock and reads them one at a time.
    fn get_attrs_pair(&self, first: &str, second: &str) -> io::Result<(Attrs, Attrs)> {
        Ok((self.get_attrs(first)?, self.get_attrs(second)?))
    }
    /// [`rule_of`] the record [`get_attrs`](Self::get_attrs) would answer, without the cost of the whole one. It is as
    /// current, and fails where that does.
    fn get_rule(&self, object_path: &str) -> io::Result<Attrs> {
        self.get_attrs(object_path).map(|record| rule_of(&record))
    }
    /// What [`get_rule`](Self::get_rule) answers for each of `paths`, all as of one moment, where asking for them
    /// together saves round trips. A later path is missing where its rule is long or takes the whole record: the caller asks
    /// again when it gets there. Empty where nothing is saved, and `paths` is then not asked for.
    fn get_rules(&self, paths: &mut dyn Iterator<Item = String>) -> io::Result<BTreeMap<String, io::Result<Attrs>>> {
        let _ = paths;
        Ok(BTreeMap::new())
    }
    /// [`get_rules`](Self::get_rules) with what [`get_attrs`](Self::get_attrs) answers for `row` as of the same moment.
    /// `None` where the two are not one request: the caller then reads the row after the rules. A failure of the whole
    /// request is one of the rules; a row that came but cannot be read is an error of its own.
    fn get_rules_beside(&self, paths: &mut dyn Iterator<Item = String>, row: &str) -> io::Result<RulesBeside> {
        let _ = row;
        Ok((self.get_rules(paths)?, None))
    }
    /// Replace the attribute map for a concrete object path.
    fn put_attrs(&self, object_path: &str, attrs: &Attrs) -> io::Result<()>;

    /// [`put_attrs`](Self::put_attrs) while the row is still `read`, what the caller read before (empty: there was no row).
    /// `false`: it is not, and nothing was written. The owner and the bytes charged to it may not change. The caller holds
    /// the path's lock; the condition is for what the lock cannot stop, a write whose answer was lost and that lands later.
    /// The default suits a store where no write lands after its error.
    fn put_attrs_if(&self, object_path: &str, attrs: &Attrs, read: &Attrs) -> io::Result<bool> {
        if self.get_attrs(object_path)? != *read {
            return Ok(false);
        }
        self.put_attrs(object_path, attrs).map(|()| true)
    }
    /// [`delete_attrs`](Self::delete_attrs) while the row is still `read`, as in [`put_attrs_if`](Self::put_attrs_if).
    fn delete_attrs_if(&self, object_path: &str, read: &Attrs) -> io::Result<bool> {
        if self.get_attrs(object_path)? != *read {
            return Ok(false);
        }
        self.delete_attrs(object_path).map(|()| true)
    }

    /// Persist a SET of object writes as ONE unit (ADR-0050, ADR-0184): the set is all or nothing
    /// on any error the call returns, and a concurrent reader on ANOTHER node never observes a torn
    /// subset (key 1 new, key 2 old). It is atomic across a crash only where the backend says so
    /// (PostgreSQL; `MemStore` has no crash). Used for the `atomic-invocation` commit (ADR-0046) and for
    /// a default save of an object with its shared record, each holding all the keys' write locks across
    /// this call. `MemStore` and `FsStore` check the owners' caps over the whole set before any row is
    /// written; `FsStore` rolls its rows back on a write error (ADR-0184) and PostgreSQL is one transaction. This default is the
    /// exception: it writes each key in turn, best-effort, so a store that keeps it can leave part
    /// of the set written when a key fails.
    fn put_attrs_batch(&self, writes: &[(String, Attrs)]) -> io::Result<()> {
        let mut result = Ok(());
        for (key, attrs) in writes {
            if let Err(e) = self.put_attrs(key, attrs) {
                result = Err(e); // attempt all keys (per-key best-effort), surface an error
            }
        }
        result
    }

    /// [`Self::put_attrs_batch`] with removals: the writes and the deletions of `deletes` land as ONE unit
    /// under the same guarantees, and a delete moves the owner's object count, stored bytes and the blob
    /// references exactly as [`Self::delete_attrs`] does (ADR-0046, ADR-0184). A path named in both ends
    /// deleted. Without deletions it is `put_attrs_batch`. This default is the exception: it runs the
    /// writes and then each deletion in turn, so a store that keeps it can leave part of the set applied
    /// when one fails; a failed write skips every deletion (fail closed, nothing is removed on a refused set).
    fn put_delete_batch(&self, writes: &[(String, Attrs)], deletes: &[String]) -> io::Result<()> {
        self.put_attrs_batch(writes)?;
        for key in deletes {
            self.delete_attrs(key)?;
        }
        Ok(())
    }

    /// Delete an object's stored state and remove it from the object index, so it
    /// no longer appears in `list_objects` (`GET /act`). Backs `DELETE /act/<obj>`
    /// (ADR-0028 "prune-on-DELETE" / ADR-0030). Deleting a path that was never
    /// written is a silent no-op. The store is a pure persistence layer and does
    /// NOT apply the addressability rule (the caller does), so this also removes an
    /// internal `@shared/<def>` key when the cascade prunes one.
    fn delete_attrs(&self, object_path: &str) -> io::Result<()>;

    /// Read now what a call's object operations need of the path index, because its wall-clock limit counts from
    /// when the verb starts. Only an isolation worker's store has anything left to read. A fault is answered by the
    /// operation that needs the index. A wrapper of a worker's store has to forward it.
    fn prepare_index(&self) {}

    /// The per-owner object cap this store enforces (`None`: no cap), fixed when it was opened. The
    /// host reads it to refuse a creation early and to hand a worker the same value. No trait
    /// default: every store and wrapper decides.
    fn object_cap(&self) -> Option<u64>;
    /// The per-owner stored-bytes cap, fixed at open (`None`: no cap; ADR-0152).
    fn storage_cap(&self) -> Option<u64>;
    /// The bytes `owner`'s rows charge ([`row_charge`]); 0 for an owner with none.
    fn owner_stored_bytes(&self, owner: &str) -> io::Result<u64>;
    /// The advisory object count charged to `owner`: rows whose attrs carry `$owner == owner`.
    /// No trait default: every store and wrapper decides.
    fn owner_object_count(&self, owner: &str) -> io::Result<u64>;
    /// Reown only: write `attrs`, moving the count from the old `$owner` to the new one, never
    /// refused by the cap.
    fn put_attrs_owner_move(&self, object_path: &str, attrs: &Attrs) -> io::Result<()>;
    /// Rebuild the counts from the rows. Fs reads every state file; PostgreSQL rebuilds the table
    /// from its rows under an exclusive lock; Mem has nothing to repair and does nothing. The
    /// server calls it at boot for the filesystem store only, under the data-directory lock,
    /// before serving; the PostgreSQL table is kept exact by the writes themselves.
    #[cfg_attr(not(test), allow(dead_code))] // the Fs boot rebuilds the counts in one pass with the blob metadata
    fn recount_owner_objects(&self) -> io::Result<()>;

    /// All object-state keys the store holds — every concrete object path ever
    /// written, plus the internal `@shared/<def>` keys. The store is a pure
    /// persistence layer and does NOT apply the addressability rule; callers
    /// filter to client-addressable paths (`is_addressable_object_path`). Backs
    /// the object-listing endpoint (`GET /act`, ADR-0028).
    ///
    /// Order is **unspecified** (`MemStore` returns hash-map order); a caller that
    /// needs a stable order must sort — the executor's `object_paths` does, and is
    /// the single ordering guarantee, so do not drop that sort.
    fn list_objects(&self) -> io::Result<Vec<String>>;

    /// Announce that a process OTHER than this one may have written the shared
    /// durable state since the last call, so any cached parse of it must be
    /// discarded (ADR-0077 item 2).
    ///
    /// The one such process is an isolation WORKER (ADR-0019): under
    /// `RESTACT_ISOLATION=process` every invocation runs in a re-exec'd subprocess
    /// that opens its own `Store` over the SAME data dir, so a worker's object
    /// writes must become visible to the parent (review OPS-1). `ProcessExecutor`
    /// calls this the moment it reaps a worker — before it republishes the worker's
    /// events or returns the worker's response, so nothing a client can observe
    /// ever precedes the invalidation. The anchor delete's walk also calls it, for
    /// the writes of a worker still running: under the anchor's lock at commit, with
    /// none at a verb's call-time check (ADR-0209).
    ///
    /// Default: a no-op. `MemStore` shares nothing across processes and the
    /// PostgreSQL backend re-reads the database on every call, so only `FsStore`
    /// (whose view of `objects.log` is cached) overrides it.
    fn note_foreign_write(&self) {}

    /// Whether a process that is about to end must still drop this store. True unless it is only memory and files,
    /// which the kernel reclaims: a connection holds session secrets that its drop wipes.
    fn must_drop_at_exit(&self) -> bool {
        true
    }

    /// Compact what other processes have appended, if it is due. The server calls this after reaping a
    /// worker, because a worker never compacts (ADR-0218 D9). Best effort; it may block.
    ///
    /// Default: a no-op.
    fn fold_if_due(&self) {}

    /// Ordered, prefix-scoped query (the Collections query conventions). Returns
    /// CANDIDATE rows — no ACL filtering (the store has no principal; filtering is
    /// applied above). The replay floor's scan uses it; a listing or query page, and the walk below
    /// a governing anchor, read [`Store::page_keys`] and [`Store::load_rows`]. The default is a full scan via
    /// `list_objects` + `get_attrs` (used only when a backend doesn't override this);
    /// `MemStore` and `FsStore` both override it with a range scan over a sorted
    /// path index, and PostgreSQL with a SQL query. Every backend returns
    /// identical rows/ordering (`finish_query`/`page_from_sorted` are shared).
    ///
    /// **Cost parity is backend-dependent (ADR-0077).** PostgreSQL pushes the keyset
    /// predicate into SQL. `MemStore` and `FsStore` match that for a path-ordered
    /// query (`order_by: None`, the majority of traffic): ranging their sorted path
    /// index directly from the cursor makes a resumed page O(window)
    /// (`query_path_ordered_resume`). A **property-ordered** query (`order_by:
    /// Some(_)`) is **O(collection) per page** on every store: none holds an index
    /// over property values. `MemStore` and `FsStore` read every candidate in the
    /// prefix and keep only the `limit + 1` rows the page needs
    /// (`query_full_prefix_scan`); PostgreSQL sorts the matching prefix in SQL.
    /// ADR-0077 examined and explicitly declined to build such an index for this pin.
    /// A consumer ordering a large collection by a property should expect page cost
    /// to scale with the collection's size, not the page's.
    fn query(&self, q: &Query) -> io::Result<(Vec<QueryRow>, Option<Cursor>)> {
        let mut rows: Vec<QueryRow> = Vec::new();
        let pred = q.predicate.as_ref().map(|(k, v)| PredMatcher::new(k, v));
        for path in self.list_objects()? {
            if !path.starts_with(&q.prefix) {
                continue;
            }
            deadline_check(q.deadline)?;
            let attrs = Record::from(self.get_attrs(&path)?);
            if let Some(p) = &pred {
                if !p.matches(&attrs) {
                    continue;
                }
            }
            rows.push(QueryRow { path, attrs, left_out: LeftOut::default() });
        }
        Ok(finish_query(rows, q))
    }

    /// The first `q.limit` rows of `query` as keys, without their records, and the cursor after them when
    /// more remain. That cursor carries the whole sort value of the last key; an array or object has none.
    /// An empty prefix gives the keys of objects alone, without the host's own `@` keys, and in path order no
    /// store reads those. A property-ordered call on `MemStore` and `FsStore` passes over the prefix once, holding one record, of
    /// which `FsStore` builds only the order and filter members.
    fn page_keys(&self, q: &Query) -> io::Result<(Vec<PageKey>, Option<Cursor>)> {
        let index: PathSet = self.list_objects()?.into_iter().collect();
        keys_over_index(&index, q, |p| self.get_attrs(p).map(Record::from))
    }

    /// The records of the first of `paths`, in that order, and how many paths that covers, at least one.
    ///
    /// `Want::All` gives whole records. `Want::Only` gives every `$` member and every named one. Each other stored
    /// member is in the row's `left_out`, which says whether its value names the subject as `prop:` does; a
    /// store with no reduced read may leave it in `attrs` instead, as this default does.
    ///
    /// A load ends after the record that takes the sizes ([`loaded_row_size`]) past `max_bytes`, and before a
    /// record it cannot read; only the first path's read error is the answer. A covered path with no record is
    /// left out. `TimedOut` once `deadline` has passed.
    fn load_rows(
        &self,
        paths: &[String],
        want: Want<'_>,
        max_bytes: usize,
        deadline: Option<std::time::Instant>,
    ) -> io::Result<(Vec<QueryRow>, usize)> {
        load_rows_by_path(paths, want, max_bytes, deadline, |p| {
            let whole = Some(self.get_attrs(p)?).filter(|a| !a.is_empty());
            Ok(whole.map(|a| (Record::from(a), LeftOut::default())))
        })
    }

    /// True when a property-ordered `query` reads the whole prefix on every call whatever its `limit`
    /// (`MemStore`, `FsStore`: no index over property values; ADR-0077). A caller that re-asks for more
    /// rows after filtering then asks once for all it can use, since a smaller batch costs the same scan.
    /// A store whose ordered query is `LIMIT`-bounded keeps the default.
    fn ordered_query_scans_prefix(&self) -> bool {
        false
    }

    /// The foreign-descendant probe: is any object strictly below `prefix` (no trailing slash) not
    /// owned by `owner`? A row with no `$owner`, or owned by the anonymous identity, is foreign
    /// even when `owner` is the literal `anonymous`; `owner: None` makes every descendant foreign.
    /// `prefix` itself is not a descendant, and an `@`-prefixed prefix (an internal key, never
    /// addressable) is refused `InvalidInput`. Visiting `bound` descendants with none foreign
    /// answers `BoundReached`, so a prefix holding exactly `bound` own rows does too.
    ///
    /// Every store must override this: there is no default walk, so a new store cannot inherit
    /// one silently and the guard fails closed on it.
    fn probe_foreign_descendant(&self, _prefix: &str, _owner: Option<&str>, _bound: usize) -> io::Result<Probe> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "this store does not implement the foreign-descendant probe"))
    }

    /// One page of the direct children of `parent`: stored keys `parent/seg` with `seg` non-empty, no `/`,
    /// and the whole key within `MAX_OBJECT_PATH_BYTES`, in byte order and strictly after `after`
    /// (everything when `None`), at most `limit` of them. `Some(resume)` means more may follow, so call
    /// again with `after = resume`; a page may be short, even empty, and still resume; `None` means the
    /// listing is complete. An empty `parent`, a NUL in `parent` or `after`, or a `limit` of 0 lists
    /// nothing. The cursor is defined only by byte order and never leaves the host.
    ///
    /// Every store must override this: a default built on `list_objects` would silently cost the whole
    /// store, so the default fails closed.
    fn object_children(
        &self,
        _parent: &str,
        _after: Option<&str>,
        _limit: usize,
    ) -> io::Result<(Vec<String>, Option<String>)> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "this store does not implement the children listing"))
    }

    /// Record (or replace) a schedule/subscription registration (ADR-0045),
    /// keyed by id. Backed by `registrations.json` on the durable store.
    fn put_registration(&self, rec: &RegistrationRecord) -> io::Result<()>;
    /// Record a NEW registration only while its owner holds fewer than `cap` registrations of
    /// `rec.kind`; `Ok(false)` means the cap is reached and nothing was written. A store shared by
    /// several nodes decides the count itself in the write's transaction. A single-node store writes
    /// unconditionally, because the caller's live-registry write lock already serializes creates
    /// (one server per data directory). No default body: a wrapper that forgot to forward this
    /// would silently skip the database's check.
    fn create_registration(&self, rec: &RegistrationRecord, cap: usize) -> io::Result<bool>;
    /// Whether this store, shared by several nodes, decides each outcome itself (see
    /// [`Store::record_registration_outcome`]), because a node's copy of a record can be stale.
    fn decides_outcomes(&self) -> bool {
        false
    }
    /// Persist one firing's outcome (restact#1002) for `rec`, whose `outcome` already has it
    /// applied. A single-node store rewrites the record and returns `None`. A store that
    /// `decides_outcomes` ignores `rec.outcome`: it applies the outcome to the stored row in one
    /// atomic statement, guarded by `started_at`, never inserts a row, and returns the row's
    /// outcome as it now stands (`None` when the row is gone).
    fn record_registration_outcome(
        &self,
        rec: &RegistrationRecord,
        _started_at: u64,
        _outcome: &str,
        _code: Option<&str>,
    ) -> io::Result<Option<RegOutcome>> {
        self.put_registration(rec)?;
        Ok(None)
    }
    /// All registration records, sorted by id (to rebuild the in-memory
    /// registries on startup).
    fn registrations(&self) -> io::Result<Vec<RegistrationRecord>>;
    /// Remove a registration record by id (no-op if absent).
    fn delete_registration(&self, id: &str) -> io::Result<()>;
    /// Whether a registration row exists in a store SHARED by several nodes, read fresh
    /// (one primary-key lookup), for the check made just before a firing starts. `None` when
    /// the store belongs to one node, where the in-memory table (checked first, for both
    /// schedules and subscriptions) is already exact.
    fn registration_present_shared(&self, id: &str) -> io::Result<Option<bool>>;

    /// Record (or replace) a delegation grant (ADR-0109 D1), keyed by id.
    /// Durable on `FsStore` (`grants.json`) and `PgStore` (the `grants` table);
    /// the record carries the snapshot and, for a client actor, the secret hash,
    /// so neither backend ever hands one to the wire (the handlers build the
    /// wire form field by field).
    ///
    /// An UPSERT: it would bring a just-revoked grant back, so no production
    /// read-modify-write may use it (B1). Production creates through
    /// [`create_grant_record`](Self::create_grant_record) and writes a stored
    /// grant only through the field-scoped updates
    /// ([`patch_grant_fields`](Self::patch_grant_fields),
    /// [`record_exchange`](Self::record_exchange),
    /// [`set_initial_secret`](Self::set_initial_secret),
    /// [`consume_client_code`](Self::consume_client_code)); this stays for tests
    /// that seed records directly.
    #[cfg_attr(not(test), allow(dead_code))]
    fn put_grant(&self, rec: &GrantRecord) -> io::Result<()>;
    /// Insert a NEW grant and, in the same write, remove up to `prune_limit` of
    /// the same subject's EXPIRED records (never `rec` itself): dead records
    /// cannot pile up, and the whole-file backend still rewrites once. Returns
    /// how many were removed.
    ///
    /// The per-subject live cap is enforced in the same atomic write: `Ok(None)`
    /// and nothing stored when the subject already holds `cap` live grants.
    fn create_grant_record(
        &self,
        rec: &GrantRecord,
        now: u64,
        prune_limit: usize,
        cap: usize,
    ) -> io::Result<Option<usize>>;
    /// Apply a [`GrantPatch`] to the stored grant `id`, atomically: only when it
    /// is stored, belongs to `subject` and is live at `now`; otherwise `Ok(None)`
    /// and nothing is written (a concurrent revocation wins, B1). Every other
    /// field is read under the same lock or row lock and kept as stored, so a
    /// PATCH never undoes what an exchange wrote (N3). Returns the updated record.
    fn patch_grant_fields(
        &self,
        id: &str,
        subject: &str,
        now: u64,
        patch: &GrantPatch,
    ) -> io::Result<Option<GrantRecord>>;
    /// Record a successful EXCHANGE on the stored grant `id` (ADR-0109 D3, E1),
    /// atomically and field by field: sets `last_used_at` = `now`, sets
    /// `exchanged_at` = `now` only when it is unset, and, for a client actor
    /// (`rotation`), swaps `secret_hash` from `rotation.expected_hash` to
    /// `rotation.new_hash`, remembering the old hash as superseded. Every other
    /// field is read under the same lock or row lock and kept as stored, so a
    /// PATCH that landed after the caller's read is never undone (X1).
    ///
    /// `Ok(None)` and nothing written when the grant is no longer stored, is not
    /// live at `now`, or (rotation) no longer holds `expected_hash`: a concurrent
    /// revocation or rotation won, and the caller issues no token. Returns the
    /// record as written.
    fn record_exchange(&self, id: &str, now: u64, rotation: Option<&SecretRotation>)
        -> io::Result<Option<GrantRecord>>;
    /// The pending sign-in code of a client grant, consumed (D8 "single use"):
    /// finds the grant whose `pending_code.hash` is `code_hash`, atomically
    /// clears `pending_code`, and returns the record AS IT WAS (so the caller
    /// checks the verifier and the expiry against what was stored). `None` when
    /// no grant holds that code, i.e. it is unknown or already consumed.
    fn consume_client_code(&self, code_hash: &str) -> io::Result<Option<GrantRecord>>;
    /// Install a client grant's FIRST secret (redeem, D8): only when the grant is
    /// stored, a client actor's, live at `now`, and has no secret yet. `false`
    /// and nothing written otherwise.
    fn set_initial_secret(&self, id: &str, now: u64, secret_hash: &str) -> io::Result<bool>;
    /// One stored grant by id, live or not. The default filters
    /// [`grants`](Self::grants); every shipped backend overrides it.
    fn grant(&self, id: &str) -> io::Result<Option<GrantRecord>> {
        Ok(self.grants()?.into_iter().find(|g| g.id == id))
    }
    /// Revoke EVERY stored grant (the off boot, D12). The default deletes one by
    /// one; shipped backends do it in one write. An error means the revocation
    /// was not committed.
    fn delete_all_grants(&self) -> io::Result<()> {
        for g in self.grants()? {
            self.delete_grant(&g.id)?;
        }
        Ok(())
    }
    /// Every stored grant record, live or not (liveness is the caller's check,
    /// [`GrantRecord::is_live`]), sorted by id.
    fn grants(&self) -> io::Result<Vec<GrantRecord>>;
    /// Remove a grant record by id (no-op if absent) — the revocation.
    fn delete_grant(&self, id: &str) -> io::Result<()>;
    /// One subject's grant records, live or not. The default filters
    /// [`grants`](Self::grants); `PgStore` overrides it with an indexed query.
    fn grants_of_subject(&self, subject: &str) -> io::Result<Vec<GrantRecord>> {
        Ok(self.grants()?.into_iter().filter(|g| g.subject == subject).collect())
    }
    /// The grant records that name `actor_sub` AND that the actor has exchanged
    /// (D7's lookup, E1). The default filters; `PgStore` overrides it with a query
    /// the narrowed `grants_actor` index answers.
    fn exchanged_grants_for_actor(&self, actor_sub: &str) -> io::Result<Vec<GrantRecord>> {
        Ok(self.grants_for_actor(actor_sub)?.into_iter().filter(|g| g.exchanged_at.is_some()).collect())
    }
    /// The grant records that name `actor_sub` as their principal actor, live or
    /// not (D2's "actor of any live grant" rule). The default filters
    /// [`grants`](Self::grants); `PgStore` overrides it with an indexed query.
    fn grants_for_actor(&self, actor_sub: &str) -> io::Result<Vec<GrantRecord>> {
        Ok(self
            .grants()?
            .into_iter()
            .filter(|g| matches!(&g.actor, GrantActor::Principal { sub } if sub == actor_sub))
            .collect())
    }

    /// Wipe EVERYTHING this store holds — blobs, deployments, object state +
    /// index, registrations — returning it to a freshly-opened store over an
    /// empty root (the operator clean-reset, ADR-0047). The store is a pure
    /// persistence layer: the caller is responsible for clearing any in-memory
    /// indexes built over it (registry, caches) and for re-running bootstrap.
    fn wipe_all(&self) -> io::Result<()>;

    /// The page-token AEAD key (ADR-0071 A4), insert-if-absent: the store adopts `fresh` only
    /// when it holds no key, and ALWAYS returns the stored one, so every node and worker over
    /// this store agree. Called only by the server at boot; it is outside the object namespace.
    fn page_token_key(&self, fresh: &[u8; 32]) -> io::Result<zeroize::Zeroizing<[u8; 32]>>;

    /// Load-only twin of [`page_token_key`](Self::page_token_key) (ADR-0071 A4) for the
    /// isolation worker: `Ok(None)` when no key exists, creating nothing.
    fn load_page_token_key(&self) -> io::Result<Option<zeroize::Zeroizing<[u8; 32]>>>;

    /// The identity key (ADR-0173 D3), or `Ok(None)` when none exists; creates nothing. A key file that
    /// fails its checks is an error.
    fn load_identity_key(&self) -> io::Result<Option<zeroize::Zeroizing<[u8; 32]>>>;

    /// Store `key` as the identity key and return the stored one: insert-if-absent, or an overwrite when
    /// `replace`. Outside the object namespace, and kept by `wipe_all`.
    fn put_identity_key(&self, key: &[u8; 32], replace: bool) -> io::Result<zeroize::Zeroizing<[u8; 32]>>;

    /// The recorded id of the key the store's data was written under (not a secret), if any.
    fn identity_key_id(&self) -> io::Result<Option<[u8; 32]>>;

    /// Record the key id.
    fn put_identity_key_id(&self, id: &[u8; 32]) -> io::Result<()>;

    /// The identity mode the store's data was written under, if recorded (ADR-0173 D3).
    fn identity_mode(&self) -> io::Result<Option<crate::identity::IdentityMode>>;

    /// Record the identity mode: an upsert.
    fn put_identity_mode(&self, mode: crate::identity::IdentityMode) -> io::Result<()>;

    /// Record `mode` only if none is recorded, and return the mode on record afterwards: `mode` for the node that
    /// recorded it, the winner's for one that lost. Two nodes first-booting under different settings must not both
    /// win. The default is read-then-write, which holds where one process owns the store (Mem, and Fs under the
    /// data-directory lock); PostgreSQL overrides it with an atomic insert.
    fn claim_identity_mode(&self, mode: crate::identity::IdentityMode) -> io::Result<crate::identity::IdentityMode> {
        match self.identity_mode()? {
            Some(recorded) => Ok(recorded),
            None => self.put_identity_mode(mode).map(|()| mode),
        }
    }

    /// Whether the store holds a deployment or an object (`@shared` rows included): the places verb data keyed
    /// by pairwise subjects can live. Registrations, grants and blobs alone cannot.
    ///
    /// Boot reads the store here first, so an error says which read failed.
    fn holds_data(&self) -> io::Result<bool> {
        let unread = |what: &str, e: io::Error| {
            io::Error::new(e.kind(), format!("could not read the {what} from the store: {e}"))
        };
        if !self.deployments().map_err(|e| unread("deployments", e))?.is_empty() {
            return Ok(true);
        }
        match self.query(&Query { limit: 1, ..Query::default() }) {
            Ok((rows, _)) => Ok(!rows.is_empty()),
            // A row that cannot be decoded is still a row: boot must not turn corruption into "no data".
            Err(e) => match self.list_objects() {
                Ok(paths) if !paths.is_empty() => Ok(true),
                _ => Err(unread("objects", e)),
            },
        }
    }

    /// Copy the durable state to `dest` (created). Best-effort point-in-time:
    /// a file replaced by rename is copied whole, the appended index log is copied
    /// under its lock, and `webhook-replay.log` can end in part of a record, which
    /// its loader ignores. There is no global lock, so a write
    /// racing the copy lands in the snapshot or not, i.e.
    /// a crash-stop image (exactly LambdaMOO fork-and-dump's consistency;
    /// ADR-0048 records the race).
    fn checkpoint(&self, dest: &Path) -> io::Result<()>;

    /// Whether [`checkpoint`](Self::checkpoint) is meaningful for this backend
    /// (ADR-0050). The file-copy checkpoint (ADR-0048) is an `FsStore`/`MemStore`
    /// affordance; the PostgreSQL backend has its own backup story (`pg_dump`, WAL
    /// archiving, managed snapshots) and refuses, so it returns `false`. The host
    /// uses this to keep discovery honest — `admin-checkpoint` is advertised only
    /// when the configured store actually supports it, so a client never sees a
    /// token for an endpoint that would error.
    fn supports_checkpoint(&self) -> bool {
        true
    }
}

/// A persisted server-initiated-invocation registration (ADR-0014/ADR-0045):
/// a **schedule** (fire `target` every `interval_seconds`) or a **subscription**
/// (fire `target` when an event is published on `topic`). Both run under the
/// registrant's attenuated authority and are billed to the registrant.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RegistrationRecord {
    pub id: String,
    /// `"schedule"` | `"subscription"`.
    pub kind: String,
    /// The registrant (owner): the authority each firing runs as, and the
    /// tenant each firing is billed to. Captured at registration.
    pub owner: String,
    /// The verb route each firing invokes (must be an action).
    pub target: String,
    /// Schedule recurrence (seconds). `None` for a subscription.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_seconds: Option<u64>,
    /// Subscribed topic (an object path). `None` for a schedule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    /// Optional event-name filter for a subscription (e.g. `onChange`); absent →
    /// every event on the topic fires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    #[serde(default)]
    pub created_at_unix: u64,
    /// Last firing (unix seconds) — persisted per firing so a restart never
    /// bursts missed intervals (at most one catch-up firing).
    #[serde(default)]
    pub last_fired_unix: u64,
    /// ADR-0109 D6 b: the delegation grant this registration follows -- made
    /// under a delegated request, or by the actor of the grant that stamps its
    /// target. Server-side only (never in the representation). A firing is
    /// skipped when the grant is not live, or read-only (a target is always an
    /// action). Absent for an ordinary registration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<String>,
    /// The owner of the target's definition at create: the one owner besides the registrant whose code a firing runs on
    /// the registrant's lent authority (ADR-0197). Server-side only; absent reaches only the registrant's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_owner: Option<String>,
    /// The last firing outcome (restact#1002). Host-written only; a caller can never set it.
    #[serde(default, skip_serializing_if = "RegOutcome::is_empty")]
    pub outcome: RegOutcome,
}

/// What a registration's last firing did: the host-written, read-only record behind
/// `lastOutcome` / `lastError` / `consecutiveFailures`. Holds the reserved code only, never a
/// message. `at` is the start (claim) time of the newest firing applied, so a firing that finishes
/// out of order never overwrites a newer one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegOutcome {
    /// `"ok"`, `"error"` or `"skipped"`; `None` until the first firing is recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<String>,
    /// The reserved code of the last `error` or `skipped` outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    /// Start time (unix seconds) of the firing behind `error_code`.
    #[serde(default)]
    pub error_at: u64,
    /// Consecutive `error` outcomes; `ok` resets it and `skipped` leaves it.
    #[serde(default)]
    pub consecutive_failures: u64,
    /// Start time (unix seconds) of the newest firing applied.
    #[serde(default)]
    pub at: u64,
}

impl RegOutcome {
    pub fn is_empty(&self) -> bool {
        self.last.is_none()
    }

    /// Apply one firing's outcome. Returns whether the PERSISTED record must change: the first
    /// firing, any `error`, a `skipped` that differs from the stored one, and the first `ok` after
    /// a non-`ok` (an `ok` streak and a repeated identical skip write nothing).
    /// A firing older than the newest applied one is ignored entirely. The start time always
    /// advances in memory, so a later stale firing is still refused after an unwritten `ok`.
    pub fn apply(&mut self, started_at: u64, outcome: &str, code: Option<&str>) -> bool {
        if self.last.is_some() && started_at < self.at {
            return false;
        }
        // A repeated identical skip is not a change: the streak keeps its first `error_at`.
        let repeat_skip =
            outcome == "skipped" && self.last.as_deref() == Some("skipped") && self.error_code.as_deref() == code;
        let write = match outcome {
            "ok" => self.last.as_deref() != Some("ok"),
            "skipped" => !repeat_skip,
            _ => true,
        };
        self.at = started_at;
        if repeat_skip {
            return false;
        }
        match outcome {
            "ok" => self.consecutive_failures = 0,
            "error" => self.consecutive_failures = self.consecutive_failures.saturating_add(1),
            _ => {}
        }
        if outcome != "ok" {
            self.error_code = code.map(str::to_string);
            self.error_at = started_at;
        }
        self.last = Some(outcome.to_string());
        write
    }
}

/// Who a delegation grant lets act (ADR-0109 D1). Immutable once created.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum GrantActor {
    /// An ordinary principal, named by its subject.
    Principal { sub: String },
    /// A client actor (D8): `client:<random>` plus a display label.
    Client { id: String, label: String },
}

/// The creating (or last renewing) credential's roles, groups, scopes and
/// scalar claims (ADR-0109 D1). Never on the wire.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantSnapshot {
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default)]
    pub groups: Vec<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub claims: std::collections::BTreeMap<String, String>,
}

/// What `PATCH /act/tokens/grants/{id}` may change (ADR-0109 D2). A patch writes
/// ONLY these fields, so a stale PATCH can never write back a field an exchange
/// owns (`last_used_at`, `secret_hash`, `exchanged_at`): see
/// [`Store::patch_grant_fields`].
#[derive(Clone, Debug, PartialEq)]
pub struct GrantPatch {
    pub read_only: Option<bool>,
    /// The new absolute `expires_at`, already clamped by the caller.
    pub expires_at: Option<u64>,
    /// `Some(None)` clears the label.
    pub label: Option<Option<String>>,
    /// Always re-captured from the presenting credential (replace, not merge).
    pub snapshot: GrantSnapshot,
}

impl GrantPatch {
    pub fn apply(&self, g: &mut GrantRecord) {
        if let Some(r) = self.read_only {
            g.read_only = r;
        }
        if let Some(t) = self.expires_at {
            g.expires_at = t;
        }
        if let Some(l) = &self.label {
            g.label = l.clone();
        }
        g.snapshot = self.snapshot.clone();
    }
}

/// A persisted delegation grant (ADR-0109 D1).
///
/// Room for later work: every optional member is serde-defaulted on read, so new grant
/// state lands as new defaulted members (or a sibling record keyed by grant
/// id) with no migration of stored grants.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct GrantRecord {
    pub id: String,
    pub subject: String,
    pub actor: GrantActor,
    pub read_only: bool,
    pub snapshot: GrantSnapshot,
    pub created_at: u64,
    pub expires_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<u64>,
    /// Client actors only (D8). Never on the wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_hash: Option<String>,
    /// The time of the grant's first successful EXCHANGE by its actor (ADR-0109
    /// E1). Set once, never cleared (an update
    /// keeps a stored value), never on the wire. D7 binds an actor only while it
    /// has exchanged a live grant, so being named binds no one. Only the
    /// exchange's `apply_exchange` sets it (tests seed it directly).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exchanged_at: Option<u64>,
    /// A client grant's pending sign-in (D8): the hashed one-time code, the PKCE
    /// challenge and the code's deadline. Cleared by the first redeem attempt,
    /// successful or not. Never on the wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_code: Option<PendingCode>,
    /// Hashes of this client grant's SUPERSEDED secrets, oldest first, capped at
    /// [`SUPERSEDED_SECRETS_MAX`] (D3 step 5, D8: presenting one revokes the
    /// grant). Never on the wire.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub superseded_secrets: Vec<String>,
    /// RESERVED (D1). A stored grant carrying this member is NOT
    /// LIVE while `delegated-prefixes` is unadvertised (a downgrade or restore
    /// can produce one). Any value, including `[]`, makes the grant not live.
    #[serde(default, deserialize_with = "present_value", skip_serializing_if = "Option::is_none")]
    pub prefixes: Option<serde_json::Value>,
}

/// `Debug` names the grant but never prints the snapshot (the subject's roles,
/// groups, scopes, claims) or the secret hash: a store error or a stray `{:?}`
/// must not carry them into a log.
impl std::fmt::Debug for GrantRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GrantRecord")
            .field("id", &self.id)
            .field("subject", &self.subject)
            .field("actor", &self.actor)
            .field("read_only", &self.read_only)
            .field("snapshot", &"<redacted>")
            .field("created_at", &self.created_at)
            .field("expires_at", &self.expires_at)
            .field("label", &self.label)
            .field("last_used_at", &self.last_used_at)
            .field("secret_hash", &self.secret_hash.as_ref().map(|_| "<redacted>"))
            .field("exchanged_at", &self.exchanged_at)
            .field("pending_code", &self.pending_code.as_ref().map(|_| "<redacted>"))
            .field("superseded_secrets", &self.superseded_secrets.len())
            .field("prefixes", &self.prefixes)
            .finish()
    }
}

/// A client grant's pending sign-in (ADR-0109 D8 steps 3 and 6).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingCode {
    /// Hex SHA-256 of the one-time code. The code itself is never stored.
    pub hash: String,
    /// The PKCE S256 challenge the redeem's `code_verifier` must hash to.
    pub challenge: String,
    /// Unix seconds: the code is dead from this instant (created + 120 s).
    pub expires_at: u64,
}

/// How many superseded secret hashes one client grant remembers. A secret older
/// than the window is an ordinary mismatch (`401`) rather than a revocation: the
/// record stays bounded however long the grant lives and however often it
/// refreshes. A stolen secret more than this many exchanges old is also long
/// dead by every other measure (256 refreshes at the 15-minute token ceiling is
/// 64 hours).
pub const SUPERSEDED_SECRETS_MAX: usize = 256;

/// The secret swap of a client actor's exchange (D8): the hash it presented
/// (which must still be the stored one) and the hash of its replacement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretRotation {
    pub expected_hash: String,
    pub new_hash: String,
}

/// The ids to prune when `subject` writes a new grant: that subject's expired
/// records (never `keep`), oldest-expired first, at most `limit`.
pub(crate) fn expired_grant_ids<'a>(
    records: impl Iterator<Item = &'a GrantRecord>,
    subject: &str,
    keep: &str,
    now: u64,
    limit: usize,
) -> Vec<String> {
    let mut dead: Vec<&GrantRecord> =
        records.filter(|g| g.subject == subject && g.id != keep && g.expires_at <= now).collect();
    dead.sort_by(|a, b| a.expires_at.cmp(&b.expires_at).then_with(|| a.id.cmp(&b.id)));
    dead.into_iter().take(limit).map(|g| g.id.clone()).collect()
}

/// Deserialize a member so that its mere PRESENCE is kept: a stored
/// `"prefixes": null` becomes `Some(Null)`, not `None` (serde's default for an
/// `Option` maps `null` to `None`, which would make a downgraded record look
/// prefix-free and therefore live). Absent stays `None` via `#[serde(default)]`.
fn present_value<'de, D>(d: D) -> Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde_json::Value::deserialize(d).map(Some)
}

impl GrantRecord {
    /// Whether this grant is live at `now` (ADR-0109 D1/D2): not expired, and
    /// carrying no `prefixes` member of any value (reserved by D1 and
    /// refused until `delegated-prefixes` is advertised, so a stored one, after
    /// a downgrade or restore, is never live). Revocation removes the record,
    /// so a record that is stored and passes this check is live.
    pub fn is_live(&self, now: u64) -> bool {
        self.prefixes.is_none() && self.expires_at > now
    }

    /// Does this grant bind its actor under D7? Only a LIVE grant the actor has
    /// EXCHANGED does (E1): being named binds no one. The single
    /// definition; [`crate::grants::binding_grants`] and every D7 refusal use it.
    pub fn binds_its_actor(&self, now: u64) -> bool {
        self.is_live(now) && self.exchanged_at.is_some()
    }

    /// The actor's id as a delegated token's `act.sub` names it: the principal's
    /// subject, or the client actor's id.
    pub fn actor_id(&self) -> &str {
        match &self.actor {
            GrantActor::Principal { sub } => sub,
            GrantActor::Client { id, .. } => id,
        }
    }

    /// The field-scoped exchange write ([`Store::record_exchange`]'s one
    /// definition, shared by every backend). `false` and no change when the
    /// grant is not live at `now` or a rotation's `expected_hash` is not the
    /// stored one.
    pub fn apply_exchange(&mut self, now: u64, rotation: Option<&SecretRotation>) -> bool {
        if !self.is_live(now) {
            return false;
        }
        if let Some(r) = rotation {
            if self.secret_hash.as_deref() != Some(r.expected_hash.as_str()) {
                return false;
            }
            self.superseded_secrets.push(r.expected_hash.clone());
            let over = self.superseded_secrets.len().saturating_sub(SUPERSEDED_SECRETS_MAX);
            self.superseded_secrets.drain(..over);
            self.secret_hash = Some(r.new_hash.clone());
        }
        self.last_used_at = Some(now);
        if self.exchanged_at.is_none() {
            self.exchanged_at = Some(now);
        }
        true
    }

    /// The first-secret write ([`Store::set_initial_secret`]'s one definition).
    pub fn apply_initial_secret(&mut self, now: u64, secret_hash: &str) -> bool {
        if !self.is_live(now) || !matches!(self.actor, GrantActor::Client { .. }) || self.secret_hash.is_some() {
            return false;
        }
        self.secret_hash = Some(secret_hash.to_string());
        true
    }
}

/// In-memory, ephemeral store (default). Nothing survives a restart.
#[derive(Default)]
pub struct MemStore {
    blobs: Mutex<HashMap<String, Vec<u8>>>,
    /// Reference count, code flag and pins per blob; this mutex is the per-blob lock. Lock order:
    /// `attrs`, then `counts`, then `blob_meta`, then `blobs`.
    blob_meta: Mutex<HashMap<String, BlobMeta>>,
    /// The blobs each (scope, tree) pinned, so a release touches those blobs and not every blob. Taken
    /// only while `blob_meta` is held, and after it.
    pin_index: Mutex<HashMap<(String, String), BTreeSet<String>>>,
    deployments: Mutex<HashMap<String, DeploymentRecord>>,
    attrs: Mutex<HashMap<String, Record>>,
    /// Rows per `$owner` (restact#391). Always taken AFTER `attrs`, under which every change
    /// to it is made, so a count and the rows it tallies move together.
    /// Per owner (rows, charged bytes) under the same lock rule.
    counts: Mutex<HashMap<String, (u64, u64)>>,
    /// The per-owner creation cap, fixed at construction (`None`: no cap).
    object_cap: Option<u64>,
    /// The per-owner stored-bytes cap, fixed at construction (`None`: no cap).
    storage_cap: Option<u64>,
    registrations: Mutex<HashMap<String, RegistrationRecord>>,
    grants: Mutex<HashMap<String, GrantRecord>>,
    /// Sorted mirror of `attrs`'s keys (ADR-0077): `attrs` is a `HashMap`, so it has
    /// no usable order on its own; `query`'s path-ordered resume needs a sorted
    /// range to scan, exactly like `FsStore`'s `objects.log` index. Maintained
    /// alongside every `attrs` insert/remove; `list_objects` deliberately keeps
    /// reading `attrs` directly and stays documented UNORDERED.
    index: Mutex<PathSet>,
    /// The page-token key (ADR-0071 A4); `wipe_all` leaves it, as every store does.
    page_token_key: std::sync::OnceLock<[u8; 32]>,
    /// The identity key, its id and the mode the data was written under (ADR-0173 D3); `wipe_all` leaves all three.
    identity_key: Mutex<Option<[u8; 32]>>,
    identity_key_id: Mutex<Option<[u8; 32]>>,
    identity_mode: Mutex<Option<crate::identity::IdentityMode>>,
    /// Records read, shared or copied (test-only instrumentation, ADR-0077): a cost test
    /// proves a resumed page doesn't re-read attrs for rows at-or-before the cursor
    /// by observing this counter's delta across two calls, rather than by timing
    /// (timing is flaky; a call count is exact and portable).
    #[cfg(test)]
    read_calls: std::sync::atomic::AtomicUsize,
    /// Whole records that reads copied out of the map (test-only).
    #[cfg(test)]
    records_copied: std::sync::atomic::AtomicUsize,
    /// Index entries copied for `query` and `page_keys` (test-only).
    #[cfg(test)]
    index_copied: std::sync::atomic::AtomicUsize,
    /// The reclaim race hooks (test-only).
    #[cfg(test)]
    blob_gc_hooks: BlobGcHooks,
}

impl MemStore {
    /// The indexed paths under `prefix`, copied so that the index lock is not held while attrs are read:
    /// a delete takes the attrs lock before this one. Those of the whole store hold the host's own keys only
    /// where `internal` asks for them.
    fn index_under(&self, prefix: &str, internal: bool) -> PathSet {
        let index = self.index.lock_safe();
        let under: PathSet = if internal && prefix.is_empty() {
            index.clone()
        } else {
            paths_under(&index, prefix, None, None).take_while(|p| p.starts_with(prefix)).cloned().collect()
        };
        #[cfg(test)]
        self.index_copied.fetch_add(under.len(), std::sync::atomic::Ordering::Relaxed);
        under
    }
    /// The whole batch (writes, and deletions as `None` rows) is checked, then applied, under the rows lock:
    /// no row of a refused batch lands, and a deletion moves the counts and blob references as a write of an
    /// owner-less, blob-less row would.
    fn batch_apply(&self, writes: &[(&str, Option<&Attrs>)]) -> io::Result<()> {
        let mut rows = self.attrs.lock_safe();
        // The owner and blob each path holds as the batch is applied (a path may repeat).
        let mut seen: HashMap<&str, HeldRow> = HashMap::new();
        let mut first_blob: HashMap<&str, Option<String>> = HashMap::new();
        let mut moves: Vec<(Option<(String, u64)>, Charged)> = Vec::with_capacity(writes.len());
        let mut blob_moves: Vec<(Option<String>, Option<&str>)> = Vec::with_capacity(writes.len());
        for (key, attrs) in writes {
            let key: &str = key;
            let (old, old_blob) = match seen.get(key) {
                Some(o) => o.clone(),
                None => {
                    let row = rows.get(key);
                    (
                        row.and_then(|a| row_owner(a).map(|o| (o.to_string(), row_charge(a)))),
                        row.and_then(|a| row_blob(a)).map(str::to_string),
                    )
                }
            };
            first_blob.entry(key).or_insert_with(|| old_blob.clone());
            let (new, new_blob) = match attrs {
                Some(a) => (row_owner(a).map(|o| (o, row_charge(a))), row_blob(a)),
                None => (None, None),
            };
            seen.insert(key, (new.map(|(o, c)| (o.to_string(), c)), new_blob.map(str::to_string)));
            moves.push((old, new));
            blob_moves.push((old_blob, new_blob));
        }
        let deltas = owner_charge_deltas(moves.iter().map(|(o, n)| (o.as_ref().map(|(o, c)| (o.as_str(), *c)), *n)));
        let mut counts = (!deltas.is_empty()).then(|| self.counts.lock_safe());
        if let Some(counts) = counts.as_mut() {
            check_owner_caps(self.object_cap, self.storage_cap, &deltas, |o| counts.get(o).copied().unwrap_or((0, 0)))?;
        }
        let net = blob_deltas(blob_moves.iter().map(|(o, n)| (o.as_deref(), *n)));
        // A blob a path ends the batch with, and did not hold before it, must have its bytes.
        let gains: Vec<&str> = seen
            .iter()
            .filter_map(|(key, (_, fin))| {
                let fin = fin.as_deref()?;
                (first_blob.get(key).and_then(|o| o.as_deref()) != Some(fin)).then_some(fin)
            })
            .collect();
        let mut meta = (!net.is_empty() || !gains.is_empty()).then(|| self.blob_meta.lock_safe());
        if meta.is_some() {
            self.require_blob_bytes(gains)?;
        }
        if let Some(counts) = counts.as_mut() {
            apply_owner_deltas(&mut **counts, &deltas);
        }
        let mut index = self.index.lock_safe();
        for (key, attrs) in writes {
            match attrs {
                Some(a) => {
                    rows.insert((*key).to_string(), Record::from((*a).clone()));
                    index.insert((*key).to_string());
                }
                None => {
                    rows.remove(*key);
                    index.remove(key);
                }
            }
        }
        if let Some(meta) = meta.as_mut() {
            self.apply_ref_deltas(meta, &net);
        }
        Ok(())
    }
    /// The reclaim race hooks (test-only).
    #[cfg(test)]
    pub(crate) fn blob_gc_hooks(&self) -> &BlobGcHooks {
        &self.blob_gc_hooks
    }

    #[cfg_attr(not(test), allow(dead_code))] // the server opens with the cap; plain constructors are for tests
    pub fn new() -> Self {
        Self::default()
    }

    /// A store that refuses a creation past `cap` objects per owner (`None`: no cap).
    #[cfg_attr(not(test), allow(dead_code))] // the server opens with `with_caps`
    pub fn with_object_cap(cap: Option<u64>) -> Self {
        Self::with_caps(cap, None)
    }

    /// A store with both per-owner caps (`None`: no cap).
    pub fn with_caps(objects: Option<u64>, storage: Option<u64>) -> Self {
        Self { object_cap: objects, storage_cap: storage, ..Self::default() }
    }

    /// Delete `sha256`'s bytes and meta if nothing holds it. The caller holds `blob_meta` (the per-blob
    /// lock), which this takes as `meta`.
    fn reclaim_locked(&self, meta: &mut HashMap<String, BlobMeta>, sha256: &str, out: &mut Reclaimed) {
        if !meta.get(sha256).is_some_and(BlobMeta::reclaimable) {
            return;
        }
        #[cfg(test)]
        self.blob_gc_hooks.fire_after_reclaim_decision();
        meta.remove(sha256);
        if let Some(bytes) = self.blobs.lock_safe().remove(sha256) {
            out.blobs += 1;
            out.bytes += bytes.len() as u64;
        }
    }

    /// Apply net reference changes under the per-blob lock: gains first, then drops, each drop
    /// reclaiming a blob it leaves unheld. A drop below zero clamps and keeps the blob (the count is
    /// known wrong). A blob with no meta is never reclaimed here.
    fn apply_ref_deltas(&self, meta: &mut HashMap<String, BlobMeta>, net: &BTreeMap<String, i64>) {
        for (sha, d) in net.iter().filter(|(_, d)| **d > 0) {
            let m = meta.entry(sha.clone()).or_default();
            m.refs = m.refs.saturating_add(*d as u64);
        }
        let mut freed = Reclaimed::default();
        for (sha, d) in net.iter().filter(|(_, d)| **d < 0) {
            let Some(m) = meta.get_mut(sha) else { continue };
            let n = d.unsigned_abs();
            if m.refs < n {
                m.refs = 0;
                warn_blob_ref_drift(sha);
                continue;
            }
            m.refs -= n;
            self.reclaim_locked(meta, sha, &mut freed);
        }
        crate::telemetry::facade::record_blob_reclaimed(
            "mem",
            crate::telemetry::facade::BlobReclaimPath::Overwrite,
            &freed,
        );
    }

    /// Rule C: every blob a row gains must have its bytes. The caller holds `blob_meta`.
    fn require_blob_bytes<'a>(&self, gains: impl IntoIterator<Item = &'a str>) -> io::Result<()> {
        let blobs = self.blobs.lock_safe();
        match gains.into_iter().find(|h| !blobs.contains_key(*h)) {
            Some(h) => Err(blob_gone_error(h)),
            None => Ok(()),
        }
    }

    /// The single-row write, with the cap enforced unless `enforce` is false (a reown).
    fn put_counted(&self, object_path: &str, attrs: &Attrs, enforce: bool) -> io::Result<()> {
        let mut rows = self.attrs.lock_safe();
        let old_row = rows.get(object_path);
        let old = old_row.and_then(|a| row_owner(a).map(|o| (o.to_string(), row_charge(a))));
        let old_blob = old_row.and_then(|a| row_blob(a)).map(str::to_string);
        let new_blob = row_blob(attrs);
        let deltas = owner_charge_deltas([(
            old.as_ref().map(|(o, c)| (o.as_str(), *c)),
            row_owner(attrs).map(|o| (o, row_charge(attrs))),
        )]);
        let mut counts = (!deltas.is_empty()).then(|| self.counts.lock_safe());
        if let (Some(counts), true) = (counts.as_mut(), enforce) {
            check_owner_caps(self.object_cap, self.storage_cap, &deltas, |o| counts.get(o).copied().unwrap_or((0, 0)))?;
        }
        let net = blob_deltas([(old_blob.as_deref(), new_blob)]);
        let mut meta = (!net.is_empty()).then(|| self.blob_meta.lock_safe());
        if let (Some(_), Some(h)) = (meta.as_ref(), new_blob) {
            self.require_blob_bytes([h])?;
        }
        if let Some(counts) = counts.as_mut() {
            apply_owner_deltas(&mut **counts, &deltas);
        }
        rows.insert(object_path.to_string(), Record::from(attrs.clone()));
        // Keep the sorted path index (ADR-0077) in step with `attrs` — `query`'s
        // path-ordered resume ranges this, not `attrs` itself (a `HashMap`, unordered).
        self.index.lock_safe().insert(object_path.to_string());
        if let Some(meta) = meta.as_mut() {
            self.apply_ref_deltas(meta, &net);
        }
        Ok(())
    }

    /// The stored record, shared, so that no reader copies one under the lock of all objects.
    fn record(&self, object_path: &str) -> Option<Record> {
        #[cfg(test)]
        self.read_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.attrs.lock_safe().get(object_path).cloned()
    }

    /// [`Self::record`], empty for a path with none.
    fn record_or_empty(&self, object_path: &str) -> io::Result<Record> {
        Ok(self.record(object_path).unwrap_or_else(|| Record::from(Attrs::new())))
    }

    /// Cumulative record read count (ADR-0077 test instrumentation): lets a
    /// cost test observe how many attribute reads a `query` call actually performed,
    /// rather than inferring it from wall-clock timing (flaky, environment-dependent).
    #[cfg(test)]
    pub(crate) fn read_calls(&self) -> usize {
        self.read_calls.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// How many whole records reads have copied.
    #[cfg(test)]
    pub(crate) fn records_copied(&self) -> usize {
        self.records_copied.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl Store for MemStore {
    fn put_blob(&self, sha256: &str, bytes: &[u8]) -> io::Result<()> {
        let mut meta = self.blob_meta.lock_safe();
        meta.entry(sha256.to_string()).or_default().code = true;
        self.blobs.lock_safe().entry(sha256.to_string()).or_insert_with(|| bytes.to_vec());
        Ok(())
    }
    fn put_data_blob(&self, sha256: &str, bytes: &[u8], pin: &BlobPin) -> io::Result<()> {
        let mut meta = self.blob_meta.lock_safe();
        meta.entry(sha256.to_string()).or_default().pins.insert((pin.scope.clone(), pin.tree.clone()));
        self.pin_index.lock_safe().entry((pin.scope.clone(), pin.tree.clone())).or_default().insert(sha256.to_string());
        #[cfg(test)]
        self.blob_gc_hooks.fire_after_pin();
        self.blobs.lock_safe().entry(sha256.to_string()).or_insert_with(|| bytes.to_vec());
        Ok(())
    }
    fn discard_writer_temp(&self, _pid: u32) -> io::Result<()> {
        Ok(())
    }
    fn release_blob_pins(&self, scope: &str, tree: Option<&str>) -> io::Result<Reclaimed> {
        let mut meta = self.blob_meta.lock_safe();
        let mut held: BTreeSet<String> = BTreeSet::new();
        self.pin_index.lock_safe().retain(|(s, t), shas| {
            let mine = s == scope && tree.is_none_or(|want| want == t);
            if mine {
                held.append(shas);
            }
            !mine
        });
        let mut freed = Reclaimed::default();
        for sha in held {
            if let Some(m) = meta.get_mut(&sha) {
                m.unpin(scope, tree);
            }
            self.reclaim_locked(&mut meta, &sha, &mut freed);
        }
        crate::telemetry::facade::record_blob_reclaimed(
            "mem",
            crate::telemetry::facade::BlobReclaimPath::Release,
            &freed,
        );
        Ok(freed)
    }
    fn recount_blob_refs(&self) -> io::Result<()> {
        Ok(())
    }
    fn reclaim_unreferenced_blobs(&self) -> io::Result<Reclaimed> {
        // Nothing survives a restart, and every write reclaims as it drops the last reference.
        Ok(Reclaimed::default())
    }
    fn get_blob_bounded(&self, sha256: &str, max: u64) -> io::Result<BlobRead> {
        Ok(match self.blobs.lock_safe().get(sha256) {
            None => BlobRead::Missing,
            Some(b) if b.len() as u64 > max => BlobRead::TooLarge { len: b.len() as u64 },
            Some(b) => BlobRead::Found(b.clone()),
        })
    }
    fn put_deployment(&self, rec: &DeploymentRecord) -> io::Result<()> {
        self.deployments.lock_safe().insert(rec.route.clone(), rec.clone());
        Ok(())
    }
    fn deployments(&self) -> io::Result<Vec<DeploymentRecord>> {
        // Sorted by route: a deterministic order so the rebuilt registry is
        // reproducible (a HashMap iterates in a per-process-random order).
        let mut v: Vec<DeploymentRecord> = self.deployments.lock_safe().values().cloned().collect();
        v.sort_by(|a, b| a.route.cmp(&b.route));
        Ok(v)
    }
    fn deployment(&self, route: &str) -> io::Result<Option<DeploymentRecord>> {
        Ok(self.deployments.lock_safe().get(route).cloned())
    }
    fn deployments_where(&self, keep: &dyn Fn(&str) -> bool) -> io::Result<Vec<DeploymentRecord>> {
        let mut v: Vec<DeploymentRecord> =
            self.deployments.lock_safe().values().filter(|r| keep(&r.route)).cloned().collect();
        v.sort_by(|a, b| a.route.cmp(&b.route));
        Ok(v)
    }
    fn delete_deployment(&self, route: &str) -> io::Result<()> {
        self.deployments.lock_safe().remove(route);
        Ok(())
    }
    fn put_registration(&self, rec: &RegistrationRecord) -> io::Result<()> {
        self.registrations.lock_safe().insert(rec.id.clone(), rec.clone());
        Ok(())
    }
    fn create_registration(&self, rec: &RegistrationRecord, _cap: usize) -> io::Result<bool> {
        self.put_registration(rec).map(|()| true)
    }
    fn registrations(&self) -> io::Result<Vec<RegistrationRecord>> {
        let mut v: Vec<RegistrationRecord> = self.registrations.lock_safe().values().cloned().collect();
        v.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(v)
    }
    fn registration_present_shared(&self, _id: &str) -> io::Result<Option<bool>> {
        Ok(None)
    }
    fn delete_registration(&self, id: &str) -> io::Result<()> {
        self.registrations.lock_safe().remove(id);
        Ok(())
    }
    fn put_grant(&self, rec: &GrantRecord) -> io::Result<()> {
        self.grants.lock_safe().insert(rec.id.clone(), rec.clone());
        Ok(())
    }
    fn create_grant_record(
        &self,
        rec: &GrantRecord,
        now: u64,
        prune_limit: usize,
        cap: usize,
    ) -> io::Result<Option<usize>> {
        let mut map = self.grants.lock_safe();
        let live = map.values().filter(|g| g.subject == rec.subject && g.is_live(now)).count();
        if live >= cap {
            return Ok(None);
        }
        let dead = expired_grant_ids(map.values(), &rec.subject, &rec.id, now, prune_limit);
        for id in &dead {
            map.remove(id);
        }
        map.insert(rec.id.clone(), rec.clone());
        Ok(Some(dead.len()))
    }
    fn record_exchange(
        &self,
        id: &str,
        now: u64,
        rotation: Option<&SecretRotation>,
    ) -> io::Result<Option<GrantRecord>> {
        let mut map = self.grants.lock_safe();
        Ok(map.get_mut(id).and_then(|g| g.apply_exchange(now, rotation).then(|| g.clone())))
    }
    fn consume_client_code(&self, code_hash: &str) -> io::Result<Option<GrantRecord>> {
        let mut map = self.grants.lock_safe();
        Ok(map.values_mut().find(|g| g.pending_code.as_ref().is_some_and(|c| c.hash == code_hash)).map(|g| {
            let before = g.clone();
            g.pending_code = None;
            before
        }))
    }
    fn set_initial_secret(&self, id: &str, now: u64, secret_hash: &str) -> io::Result<bool> {
        let mut map = self.grants.lock_safe();
        Ok(map.get_mut(id).is_some_and(|g| g.apply_initial_secret(now, secret_hash)))
    }
    fn grant(&self, id: &str) -> io::Result<Option<GrantRecord>> {
        Ok(self.grants.lock_safe().get(id).cloned())
    }
    fn delete_all_grants(&self) -> io::Result<()> {
        self.grants.lock_safe().clear();
        Ok(())
    }
    fn patch_grant_fields(
        &self,
        id: &str,
        subject: &str,
        now: u64,
        patch: &GrantPatch,
    ) -> io::Result<Option<GrantRecord>> {
        let mut map = self.grants.lock_safe();
        match map.get_mut(id) {
            Some(g) if g.subject == subject && g.is_live(now) => {
                patch.apply(g);
                Ok(Some(g.clone()))
            }
            _ => Ok(None),
        }
    }
    fn grants(&self) -> io::Result<Vec<GrantRecord>> {
        let mut v: Vec<GrantRecord> = self.grants.lock_safe().values().cloned().collect();
        v.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(v)
    }
    fn delete_grant(&self, id: &str) -> io::Result<()> {
        self.grants.lock_safe().remove(id);
        Ok(())
    }
    fn label(&self) -> &'static str {
        "in-memory (ephemeral)"
    }
    fn backend_tag(&self) -> &'static str {
        "mem"
    }
    fn get_attrs(&self, object_path: &str) -> io::Result<Attrs> {
        #[cfg(test)]
        self.records_copied.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(self.record(object_path).map(|r| Attrs::clone(&r)).unwrap_or_default())
    }
    fn get_rule(&self, object_path: &str) -> io::Result<Attrs> {
        Ok(self.record(object_path).map(|r| rule_of(&r)).unwrap_or_default())
    }
    fn put_attrs(&self, object_path: &str, attrs: &Attrs) -> io::Result<()> {
        self.put_counted(object_path, attrs, true)
    }
    fn put_attrs_owner_move(&self, object_path: &str, attrs: &Attrs) -> io::Result<()> {
        self.put_counted(object_path, attrs, false)
    }
    /// The whole batch is checked, then written, under the rows lock: no row of a refused batch
    /// lands.
    fn put_attrs_batch(&self, writes: &[(String, Attrs)]) -> io::Result<()> {
        let ops: Vec<(&str, Option<&Attrs>)> = writes.iter().map(|(k, a)| (k.as_str(), Some(a))).collect();
        self.batch_apply(&ops)
    }
    fn put_delete_batch(&self, writes: &[(String, Attrs)], deletes: &[String]) -> io::Result<()> {
        let ops: Vec<(&str, Option<&Attrs>)> = writes
            .iter()
            .map(|(k, a)| (k.as_str(), Some(a)))
            .chain(deletes.iter().map(|k| (k.as_str(), None)))
            .collect();
        self.batch_apply(&ops)
    }
    fn delete_attrs(&self, object_path: &str) -> io::Result<()> {
        // The `attrs` map IS the `list_objects` source, so removing the key prunes
        // both the data and the index in one step.
        let mut rows = self.attrs.lock_safe();
        if let Some(gone) = rows.remove(object_path) {
            if let Some(owner) = row_owner(&gone) {
                let deltas = owner_charge_deltas([(Some((owner, row_charge(&gone))), None)]);
                apply_owner_deltas(&mut *self.counts.lock_safe(), &deltas);
            }
            if let Some(h) = row_blob(&gone) {
                let net = blob_deltas([(Some(h), None)]);
                self.apply_ref_deltas(&mut self.blob_meta.lock_safe(), &net);
            }
        }
        self.index.lock_safe().remove(object_path);
        Ok(())
    }
    fn object_cap(&self) -> Option<u64> {
        self.object_cap
    }
    fn owner_object_count(&self, owner: &str) -> io::Result<u64> {
        Ok(self.counts.lock_safe().get(owner).map_or(0, |c| c.0))
    }
    fn storage_cap(&self) -> Option<u64> {
        self.storage_cap
    }
    fn owner_stored_bytes(&self, owner: &str) -> io::Result<u64> {
        Ok(self.counts.lock_safe().get(owner).map_or(0, |c| c.1))
    }
    fn recount_owner_objects(&self) -> io::Result<()> {
        Ok(())
    }
    fn list_objects(&self) -> io::Result<Vec<String>> {
        Ok(self.attrs.lock_safe().keys().cloned().collect())
    }
    /// Ordered query over a sorted mirror of `attrs`'s keys (ADR-0077): a
    /// path-ordered (`order_by: None`) query resumes the scan from the cursor
    /// instead of re-visiting every key in the prefix on every page — see
    /// `query_path_ordered_resume`/`query_over_index`. A property-ordered query
    /// still visits every candidate in the prefix (the documented O(collection)
    /// case; see `Store::query`'s doc comment).
    fn query(&self, q: &Query) -> io::Result<(Vec<QueryRow>, Option<Cursor>)> {
        let index = self.index_under(&q.prefix, true);
        query_over_index(&index, q, |p| self.record_or_empty(p))
    }
    fn page_keys(&self, q: &Query) -> io::Result<(Vec<PageKey>, Option<Cursor>)> {
        let index = self.index_under(&q.prefix, false);
        keys_over_index(&index, q, |p| self.record_or_empty(p))
    }
    /// The record is shared as it is, so nothing is left out.
    fn load_rows(
        &self,
        paths: &[String],
        want: Want<'_>,
        max_bytes: usize,
        deadline: Option<std::time::Instant>,
    ) -> io::Result<(Vec<QueryRow>, usize)> {
        load_rows_by_path(paths, want, max_bytes, deadline, |p| Ok(self.record(p).map(|r| (r, LeftOut::default()))))
    }
    fn ordered_query_scans_prefix(&self) -> bool {
        true
    }
    fn object_children(
        &self,
        parent: &str,
        after: Option<&str>,
        limit: usize,
    ) -> io::Result<(Vec<String>, Option<String>)> {
        // Borrows the index under its lock, never clones it, and reads no attrs: delete_attrs takes
        // the attrs lock before this one.
        Ok(children_over_index(&self.index.lock_safe(), parent, after, limit))
    }
    fn probe_foreign_descendant(&self, prefix: &str, owner: Option<&str>, bound: usize) -> io::Result<Probe> {
        check_probe_prefix(prefix)?;
        check_probe_deadline()?;
        let lo = format!("{prefix}/");
        let window: PathSet = self
            .index
            .lock_safe()
            .range(lo.clone()..)
            .take_while(|p| p.starts_with(&lo))
            .take(bound)
            .cloned()
            .collect();
        probe_over_index(&window, prefix, owner, bound, |p| self.record_or_empty(p))
    }
    fn wipe_all(&self) -> io::Result<()> {
        self.deployments.lock_safe().clear();
        let mut rows = self.attrs.lock_safe();
        rows.clear();
        self.counts.lock_safe().clear();
        {
            let mut meta = self.blob_meta.lock_safe();
            meta.clear();
            self.pin_index.lock_safe().clear();
            self.blobs.lock_safe().clear();
        }
        drop(rows);
        self.registrations.lock_safe().clear();
        self.grants.lock_safe().clear();
        self.index.lock_safe().clear();
        Ok(())
    }
    fn page_token_key(&self, fresh: &[u8; 32]) -> io::Result<zeroize::Zeroizing<[u8; 32]>> {
        Ok(zeroize::Zeroizing::new(*self.page_token_key.get_or_init(|| *fresh)))
    }
    fn load_page_token_key(&self) -> io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        Ok(self.page_token_key.get().map(|k| zeroize::Zeroizing::new(*k)))
    }
    fn load_identity_key(&self) -> io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        Ok((*self.identity_key.lock_safe()).map(zeroize::Zeroizing::new))
    }
    fn put_identity_key(&self, key: &[u8; 32], replace: bool) -> io::Result<zeroize::Zeroizing<[u8; 32]>> {
        let mut slot = self.identity_key.lock_safe();
        if replace || slot.is_none() {
            *slot = Some(*key);
        }
        Ok(zeroize::Zeroizing::new(slot.unwrap_or(*key)))
    }
    fn identity_key_id(&self) -> io::Result<Option<[u8; 32]>> {
        Ok(*self.identity_key_id.lock_safe())
    }
    fn put_identity_key_id(&self, id: &[u8; 32]) -> io::Result<()> {
        *self.identity_key_id.lock_safe() = Some(*id);
        Ok(())
    }
    fn identity_mode(&self) -> io::Result<Option<crate::identity::IdentityMode>> {
        Ok(*self.identity_mode.lock_safe())
    }
    fn put_identity_mode(&self, mode: crate::identity::IdentityMode) -> io::Result<()> {
        *self.identity_mode.lock_safe() = Some(mode);
        Ok(())
    }
    fn checkpoint(&self, dest: &Path) -> io::Result<()> {
        // A single-file JSON dump (testability; restore is an FsStore story —
        // ADR-0048 records the asymmetry). Blobs are hex-encoded: the dump is a
        // diagnostic artifact, not a hot path. It is not reference-closed: each map is read under its own
        // lock, so a write or a reclaim between them can leave a row naming a blob the dump lacks. It has
        // no restore, so nothing depends on it being closed (ADR-0151 D7).
        fs::create_dir_all(dest)?;
        let blobs: BTreeMap<String, String> = self
            .blobs
            .lock_safe()
            .iter()
            .map(|(k, v)| (k.clone(), v.iter().map(|b| format!("{b:02x}")).collect()))
            .collect();
        let records: BTreeMap<String, Record> =
            self.attrs.lock_safe().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let state: BTreeMap<&str, &Attrs> = records.iter().map(|(k, v)| (k.as_str(), &**v)).collect();
        let dump = serde_json::json!({
            "format": "restact-memstore-dump/1",
            "state": state,
            "deployments": self.deployments()?,
            "registrations": self.registrations()?,
            "grants": self.grants()?,
            "blobsHex": blobs,
        });
        write_atomic(&dest.join("memstore.json"), dump.to_string().as_bytes())
    }
}

/// A step of `wipe_all` that a test makes fail.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WipeFault {
    SetAside,
    NewRowsDir,
    Removal,
    Unlist,
}

/// Filesystem store: `blobs/<sha>.wasm` (content-addressed) plus a
/// `deployments.json` manifest. Durable across restarts (ADR-0016).
pub struct FsStore {
    blobs_dir: PathBuf,
    manifest_path: PathBuf,
    manifest: Mutex<HashMap<String, DeploymentRecord>>,
    /// Schedule/subscription registrations (`registrations.json`, ADR-0045) —
    /// same whole-file pattern as the deployments manifest.
    regs_path: PathBuf,
    regs: Mutex<HashMap<String, RegistrationRecord>>,
    /// Set while a worker has not read `registrations.json`; [`FsStore::loaded_regs`] reads it. Changed under `regs`.
    regs_unread: std::sync::atomic::AtomicBool,
    /// Delegation grants (`grants.json`, ADR-0109) — the same whole-file pattern.
    grants_path: PathBuf,
    grants: Mutex<HashMap<String, GrantRecord>>,
    /// As `regs_unread`, for `grants.json`.
    grants_unread: std::sync::atomic::AtomicBool,
    /// Per-object attribute state: `state/<sha256(object_path)>.json`. Each write
    /// is atomic (temp + rename) and each object maps to its own file, so a torn
    /// read/write is impossible; the read-modify-write *cycle* is serialized by
    /// the executor's per-storage-key lock (`ExecCtx::lock_for`). No store-level
    /// global lock is needed — one would only serialize unrelated objects (PERF-H3).
    state_dir: PathBuf,
    rule_files: rule_files::RuleFiles,
    /// The object-path index, an append-only log (`objects.log`, `object_log`). The state filename is a hash of
    /// the path (`state_path`), so a path is otherwise unrecoverable from disk; this records every key written so
    /// `list_objects` can enumerate them (ADR-0028). Holds raw keys (concrete paths and the internal
    /// `@shared/<def>` keys); the caller applies the addressability filter.
    log_path: PathBuf,
    /// What has been read of the log. See the comment above [`ObjectIndexFault`].
    index: Mutex<IndexView>,
    /// Rows per `$owner` (`object-counts.json`, restact#391) and the lock that orders every
    /// change to it and to `objects.log` across the processes sharing the directory. Lock
    /// order: this flock, then `index`.
    counts_path: PathBuf,
    index_lock_path: PathBuf,
    /// When [`FsStore::sweep_locked_dirs`] last ran.
    last_locked_sweep: Mutex<Option<std::time::Instant>>,
    /// The per-owner creation cap, fixed at open (`None`: no cap).
    object_cap: Option<u64>,
    /// The per-owner stored-bytes cap, fixed at open (`None`: no cap).
    storage_cap: Option<u64>,
    /// Per-blob metadata (`blob-refs/<sha>.json`: [`BlobMeta`]). Derived state, outside the store
    /// artifacts: the boot rebuild recreates it from the rows and the deployments. Read and written only
    /// under the index flock, which is the per-blob lock across processes, and never cached.
    blob_refs_dir: PathBuf,
    /// The per-scope pin index (`blob-pins/<scope>/<sha>`), written under the index flock beside the meta
    /// pin, so a scope release reads one directory.
    blob_pins_dir: PathBuf,
    /// The blobs each (scope, tree) pinned through this handle, so releasing a tree touches those
    /// blobs only. The pins themselves live in the meta files.
    pin_index: Mutex<HashMap<(String, String), BTreeSet<String>>>,
    /// The parent's webhook replay log, which a live checkpoint carries beside `store/`: it lives in the
    /// data directory, outside the store root (`None`: no log to carry, as in a worker).
    replay_log: Option<PathBuf>,
    /// Where `identity.key` lives: the data directory, beside `store/`, because only the parent reads the key and
    /// the store root is what a worker is granted. `None` (a bare store in a test) keeps it in the store root.
    identity_key_dir: Option<PathBuf>,
    /// Set when the boot rebuild met a state file it could not read: that row's blob would look
    /// unreferenced, so the boot pass deletes nothing.
    rebuild_incomplete: std::sync::atomic::AtomicBool,
    /// Bumped on every event that can change the log behind `index`: this process's appends and wipes, and
    /// [`Store::note_foreign_write`] (a reaped isolation worker).
    index_gen: std::sync::atomic::AtomicU64,
    /// An isolation worker's handle: a torn last line may be another process's unfinished write.
    worker: bool,
    /// The one load of the index a worker makes ([`Store::prepare_index`]).
    worker_index: std::sync::Once,
    /// Whether this handle may rewrite the log ([`FsStore::with_folding`]).
    folds: bool,
    /// Whether the view last read wants a fold, so that asking costs no lock.
    fold_due: std::sync::atomic::AtomicBool,
    /// [`object_log::LogView::fold_above`] of the view last read, so [`Store::fold_if_due`] needs only the file's length.
    fold_above: std::sync::atomic::AtomicU64,
    /// After a failed fold, the next one waits for the log to pass this length (0: none failed).
    fold_retry_above: std::sync::atomic::AtomicU64,
    /// Cumulative `get_attrs` call count (ADR-0077 test instrumentation): lets a
    /// cost test observe how many attribute reads a `query` call actually performed,
    /// rather than inferring it from wall-clock timing (flaky, environment-dependent).
    #[cfg(test)]
    read_calls: std::sync::atomic::AtomicUsize,
    /// Member values built from state files (test-only).
    #[cfg(test)]
    values_built: std::sync::atomic::AtomicUsize,
    /// Reads served to a listing that went to disk, whole file or tail.
    #[cfg(test)]
    index_parses: std::sync::atomic::AtomicUsize,
    /// Index log bytes read and written.
    #[cfg(test)]
    index_bytes: (std::sync::atomic::AtomicU64, std::sync::atomic::AtomicU64),
    /// Test fault flag: an append writes half its line and fails, so a test can reach "state file landed,
    /// index write failed".
    #[cfg(test)]
    fail_index_write: std::sync::atomic::AtomicBool,
    /// Test fault flag: cutting that half line back fails too.
    #[cfg(test)]
    fail_index_cut: std::sync::atomic::AtomicBool,
    /// Test fault flag: the failing append writes its whole line, not half.
    #[cfg(test)]
    fail_index_whole: std::sync::atomic::AtomicBool,
    /// Test instrumentation: calls to `write_counts`, so a redundant write is observed by count.
    #[cfg(test)]
    counts_writes: std::sync::atomic::AtomicUsize,
    /// Test fault flag: when set, `write_counts` fails and the counts file keeps its old image.
    #[cfg(test)]
    fail_counts_write: std::sync::atomic::AtomicBool,
    /// Test fault flag: when set, the state-file write of `put_row` fails before anything lands, so a
    /// test can reach "counts moved, state file did not".
    #[cfg(test)]
    fail_state_write: std::sync::atomic::AtomicBool,
    /// Test fault flag: when set, putting a row back from its shadow fails, so a test can reach "the batch
    /// failed and its rollback did too".
    #[cfg(test)]
    fail_undo: std::sync::atomic::AtomicBool,
    /// Test fault: the object path whose row a batch rollback cannot put back.
    #[cfg(test)]
    fail_undo_for: Mutex<Option<String>>,
    /// Test fault flag: when set, removing the shadow of a row the refused batch never wrote fails.
    #[cfg(test)]
    fail_shadow_unlink: std::sync::atomic::AtomicBool,
    /// Test fault: the object path whose state-file write fails inside `put_attrs_batch`, after the
    /// keys before it have landed (#1793). `RESTACT_TEST_FS_BATCH_FAIL_AT` sets it at open, in debug builds only.
    #[cfg(any(test, debug_assertions))]
    batch_fail_at: Mutex<Option<String>>,
    /// The reclaim race hooks (test-only).
    #[cfg(test)]
    blob_gc_hooks: BlobGcHooks,
    /// Test-only: a directory in which the next live `checkpoint` parks between `state/` and `blobs/`
    /// (the same `reached` / `release` protocol as `RESTACT_TEST_CHECKPOINT_PAUSE_DIR`, but per store,
    /// so it cannot stall the other checkpoint tests of this process).
    #[cfg(test)]
    checkpoint_pause_dir: Mutex<Option<PathBuf>>,
    /// Test-only: the same protocol, parking the next live `checkpoint` as it is about to copy the index log.
    #[cfg(test)]
    log_copy_pause_dir: Mutex<Option<PathBuf>>,
    /// Test-only: torn-line warnings emitted.
    #[cfg(test)]
    torn_warnings: std::sync::atomic::AtomicUsize,
    /// Test fault: the step at which the next `wipe_all` fails.
    #[cfg(test)]
    wipe_fault: Mutex<Vec<WipeFault>>,
}

// ---- The object index: an append-only log and the view read from it (#2357) ----
//
// Every writer holds the exclusive index flock, catches the view up and appends one record, so disk stays
// authoritative across a parent and its workers. A listing takes no flock and is served from the view while
// its generation stamp matches `index_gen`. The stamp, not file metadata, decides that: mtime and length can
// match across two different states of a file (ADR-0077). This process's appends and wipes bump it, and so
// does the reap of an isolation worker, before anything the worker did is published. Two servers on one data
// directory are not supported.
//
// A reader without the flock can catch a writer part-way. An incomplete last line is left out; anything that
// reads as damage is read again under the shared flock before it is refused. A damaged file is never
// rewritten: the operator repairs or restores it.

/// Where a parse failed, without serde's own text: a type error there quotes the offending value.
fn parse_position(e: &serde_json::Error) -> String {
    format!("{:?} error at line {} column {}", e.classify(), e.line(), e.column())
}

/// The set read from `objects.log`, and the `index_gen` value it was read at (`None`: read it again).
#[derive(Default)]
struct IndexView {
    generation: Option<u64>,
    log: object_log::LogView,
    /// Where the last torn line reported started.
    torn_at: Option<u64>,
}

/// An unreadable or damaged `objects.log`, carried inside an `io::Error` so a caller can tell it
/// from any other store fault and say so without echoing the host path.
#[derive(Debug)]
pub struct ObjectIndexFault(String);

impl std::fmt::Display for ObjectIndexFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ObjectIndexFault {}

pub(crate) fn object_index_error(kind: io::ErrorKind, message: String) -> io::Error {
    io::Error::new(kind, ObjectIndexFault(message))
}

/// Whether `e` is the object-index fault.
pub fn is_object_index_fault(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<ObjectIndexFault>())
}

/// A filesystem batch the store refused after writing some rows and then put every row back
/// (ADR-0184): nothing of it is in place, so the caller knows the outcome.
#[derive(Debug)]
pub struct BatchRolledBack(String);

impl std::fmt::Display for BatchRolledBack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BatchRolledBack {}

/// Whether `e` is a batch the filesystem store refused and fully rolled back.
pub fn is_batch_rolled_back(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<BatchRolledBack>())
}

/// A filesystem batch that failed and whose rollback also failed (ADR-0184): some rows may be in
/// place, so the outcome is unknown.
#[derive(Debug)]
pub struct BatchTorn(String);

impl std::fmt::Display for BatchTorn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BatchTorn {}

/// Whether `e` is a batch the filesystem store could not roll back.
#[cfg(test)]
pub fn is_batch_torn(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<BatchTorn>())
}

/// A stored blob whose bytes do not hash to their content address (on-disk or in-database
/// corruption, or tampering), carried inside an `io::Error` so a reader can tell an integrity
/// failure (a `500`) from an I/O fault (a `503`) by type, never by message text (restact#999).
/// Every store that re-verifies on read (`FsStore`, the PostgreSQL store) returns it; the memory
/// store never holds mismatched bytes. A blob stored over its class ceiling (see `read_blob`) and a blob
/// name that is a link or not a regular file are faults of the same kind.
#[derive(Debug)]
pub struct BlobIntegrityFault {
    msg: String,
    /// The stored length when the fault is a blob over its class ceiling.
    oversize: Option<u64>,
}

impl std::fmt::Display for BlobIntegrityFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for BlobIntegrityFault {}

/// Reads `r` to its end if that is at most `max` bytes, else `None`. `len` is the size the descriptor reported;
/// the read is capped at `max + 1` regardless, so a file that grew since is still refused.
fn read_within(r: impl io::Read, len: u64, max: u64) -> io::Result<Option<Vec<u8>>> {
    use io::Read as _;
    if len > max {
        return Ok(None);
    }
    let mut buf = Vec::with_capacity(len as usize);
    r.take(max.saturating_add(1)).read_to_end(&mut buf)?;
    Ok((buf.len() as u64 <= max).then_some(buf))
}

/// What [`Store::get_blob_bounded`] found. `TooLarge` carries the stored length (at least `max + 1` for a file
/// that grew mid-read); it is for the log and never for a client.
#[derive(Debug)]
pub enum BlobRead {
    Found(Vec<u8>),
    Missing,
    TooLarge { len: u64 },
}

/// The error a blob read returns for bytes that fail content-address verification, or a stored object that is
/// not a plain blob file.
pub(crate) fn blob_integrity_error(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, BlobIntegrityFault { msg: message, oversize: None })
}

/// The largest stored blob a read of each kind may allocate: the largest write cap that can store that kind,
/// so a read never holds more than a write could. A stored blob over it is damage, not a larger legitimate value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlobClass {
    /// A verb component or runner (the upload and compile cap).
    Component,
    /// A JS or Python script (the deploy cap), kept small because the source cache holds many.
    Source,
    /// A `$blob` object value (`RESTACT_MAX_BLOB_BYTES`).
    Data,
}

impl BlobClass {
    pub fn ceiling(self) -> u64 {
        match self {
            BlobClass::Component => crate::MAX_MODULE_BYTES as u64,
            BlobClass::Source => crate::wasm_exec::MAX_SOURCE_BYTES as u64,
            BlobClass::Data => max_blob_bytes() as u64,
        }
    }
    fn name(self) -> &'static str {
        match self {
            BlobClass::Component => "component",
            BlobClass::Source => "source",
            BlobClass::Data => "value",
        }
    }
}

/// The per-blob size ceiling for binary object values (ADR-0053): `RESTACT_MAX_BLOB_BYTES`, default 8 MiB.
/// It bounds an upload and, equally, a read of the stored value. The bytes live in the content-addressed blob
/// store, so it is independent of the per-object attribute cap (which only sees the tiny `$blob` reference).
pub(crate) fn max_blob_bytes() -> usize {
    std::env::var("RESTACT_MAX_BLOB_BYTES")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(8 * 1024 * 1024)
}

/// The fault for a blob stored over its class ceiling: an integrity fault (so every caller's existing damaged-blob
/// arm answers it) marked oversize. The text names no length because it can reach a client; the log line carries it.
pub(crate) fn blob_oversize_error(sha256: &str, class: BlobClass, len: u64) -> io::Error {
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_STORE,
        "warning: blob {sha256} is {len} bytes, over the {} ceiling of {}; refused unread",
        class.name(),
        class.ceiling()
    );
    io::Error::new(
        io::ErrorKind::InvalidData,
        BlobIntegrityFault {
            msg: format!("blob {sha256} is over the {} size ceiling of {} bytes", class.name(), class.ceiling()),
            oversize: Some(len),
        },
    )
}

/// The stored length of a blob refused as oversize, or `None` for any other error.
pub(crate) fn blob_oversize_len(e: &io::Error) -> Option<u64> {
    e.get_ref().and_then(|inner| inner.downcast_ref::<BlobIntegrityFault>()).and_then(|f| f.oversize)
}

/// A stored blob read under its class ceiling. `None` is absent; an oversize blob is an integrity fault
/// ([`blob_oversize_error`]), the same answer a corrupt one gets at every call site.
pub(crate) fn read_blob(store: &dyn Store, sha256: &str, class: BlobClass) -> io::Result<Option<Vec<u8>>> {
    match store.get_blob_bounded(sha256, class.ceiling())? {
        BlobRead::Found(b) => Ok(Some(b)),
        BlobRead::Missing => Ok(None),
        BlobRead::TooLarge { len } => Err(blob_oversize_error(sha256, class, len)),
    }
}

/// Whether the bytes stored under `sha256` are damaged, so that `bytes` may replace them. `bytes` that do not hash
/// to `sha256` never replace damaged ones: they are refused.
pub(crate) fn blob_is_damaged(store: &dyn Store, sha256: &str, bytes: &[u8]) -> io::Result<bool> {
    // Bounded by the new length: anything longer is not these bytes.
    match store.get_blob_bounded(sha256, bytes.len() as u64) {
        Ok(BlobRead::Found(_) | BlobRead::Missing) => return Ok(false),
        Err(e) if !is_blob_integrity_fault(&e) => return Err(e),
        Ok(BlobRead::TooLarge { .. }) | Err(_) => {}
    }
    if sha256_hex(bytes) != sha256 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the bytes do not hash to the blob's name"));
    }
    Ok(true)
}

/// Whether `e` is a blob integrity failure.
pub fn is_blob_integrity_fault(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<BlobIntegrityFault>())
}

/// Where a stored record holds a kind that is neither `function` nor `action`, for the guest log line.
pub(crate) struct UnknownKind {
    route: String,
    field: String,
    value: String,
}

impl UnknownKind {
    // Caps on stored text in the log line; the route cap covers the default route limit. A cut text ends in `…`.
    const ROUTE_CHARS: usize = 1100;
    const VALUE_CHARS: usize = 64;

    /// The first such kind in a deployment record, its history included.
    pub(crate) fn in_record(record: &serde_json::Value) -> Option<Self> {
        let unknown = |holder: &serde_json::Value| {
            holder.get("kind").and_then(|k| k.as_str()).filter(|k| VerbKind::parse(k).is_none()).map(str::to_string)
        };
        let (field, value) = unknown(record).map(|v| ("kind".to_string(), v)).or_else(|| {
            let history = record.get("history")?.as_array()?;
            history.iter().enumerate().find_map(|(i, e)| unknown(e).map(|v| (format!("history[{i}].kind"), v)))
        })?;
        let route = record.get("route").and_then(|r| r.as_str()).unwrap_or_default();
        Some(Self { route: route.to_string(), field, value })
    }

    /// When `e` is the refusal of an unknown kind, names the record on the guest log target and returns the detail
    /// for the error, which holds no stored text (ADR-0100 D10).
    pub(crate) fn refusal(e: &serde_json::Error, found: impl FnOnce() -> Option<Self>) -> Option<String> {
        if !e.to_string().starts_with(UNKNOWN_KIND) {
            return None;
        }
        // The plain re-read can miss it: a repeated key, or a syntax error further on. Then no line is promised.
        let Some(at) = found() else { return Some(UNKNOWN_KIND.to_string()) };
        let capped = |s: &str, n: usize| {
            let mut out: String = s.chars().take(n).collect();
            if out.len() < s.len() {
                out.push('…');
            }
            out
        };
        let route = capped(&at.route, Self::ROUTE_CHARS);
        let value = capped(&at.value, Self::VALUE_CHARS);
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_GUEST_WASM,
            "refused a deployment record: route '{}', field {}, value '{}'",
            crate::egress::escape_field(&route),
            at.field,
            crate::egress::escape_field(&value)
        );
        let target = crate::telemetry::facade::TARGET_GUEST_WASM;
        Some(format!("{UNKNOWN_KIND}; the {target} log line names the record"))
    }
}

/// Parse a whole-file JSON manifest (`deployments.json`/`registrations.json`),
/// refusing rather than silently substituting an empty list when the file is
/// PRESENT but fails to parse (ADR-0100 F-2). A MISSING
/// file still means "no records" — unchanged — only a present-but-corrupt one
/// is an error. Shared by `FsStore::open` (the initial load) and the
/// read-before-write tripwire in `put_deployment`/`delete_deployment`/
/// `put_registration`/`delete_registration`: each of these manifests holds
/// EVERY record of its kind in one file, so a caller that silently treated
/// corruption as "empty" and then wrote would permanently destroy every
/// pre-corruption record with no signal (the sibling `format.json` stamp and
/// `get_attrs` already refuse instead of defaulting). The message never
/// echoes the file's own bytes — a deployer's own route/policy/subject
/// strings live in these files — only the path, the serde error's category,
/// and its line/column (mirrors `get_attrs`'s position-only substitution and
/// PG's `map_deployment_row_err`), plus the operator remediation.
fn read_manifest_or_refuse<T: serde::de::DeserializeOwned>(path: &Path, kind: &str) -> io::Result<Vec<T>> {
    match fs::read(path) {
        Ok(data) => serde_json::from_slice(&data).map_err(|e| {
            // Only a deployment record holds a `VerbKind`; the file is re-read as plain JSON to name it.
            let bad_kind = UnknownKind::refusal(&e, || {
                let records: Vec<serde_json::Value> = serde_json::from_slice(&data).ok()?;
                records.iter().find_map(UnknownKind::in_record)
            });
            let at = parse_position(&e);
            let why = match bad_kind {
                Some(detail) => format!(
                    "({at}: {detail}); refusing to load — set that record's kind to 'function' or 'action', \
                     or restore {kind} from a backup"
                ),
                None => format!(
                    "({at}); refusing to load — restore {kind} from a backup, or move the file aside \
                     to start with no {kind}"
                ),
            };
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{kind} manifest at {} is corrupt {why}", path.display()),
            )
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
thread_local! {
    /// How long a worker's index load on this thread takes at least.
    pub(crate) static INDEX_LOAD_DELAY: std::cell::Cell<std::time::Duration> = const { std::cell::Cell::new(std::time::Duration::ZERO) };
}

fn read_regs(path: &Path) -> io::Result<HashMap<String, RegistrationRecord>> {
    let records = read_manifest_or_refuse::<RegistrationRecord>(path, "registrations")?;
    Ok(records.into_iter().map(|r| (r.id.clone(), r)).collect())
}

fn read_grants(path: &Path) -> io::Result<HashMap<String, GrantRecord>> {
    let records = read_manifest_or_refuse::<GrantRecord>(path, "grants")?;
    Ok(records.into_iter().map(|r| (r.id.clone(), r)).collect())
}

impl FsStore {
    /// Open (creating if needed) a store rooted at `root`, loading any existing
    /// manifest.
    #[cfg_attr(not(test), allow(dead_code))] // the server opens with the cap; plain constructors are for tests
    pub fn open(root: impl Into<PathBuf>) -> io::Result<Self> {
        Self::open_with_object_cap(root, None)
    }

    /// `open`, with a per-owner object cap fixed for the store's life (`None`: no cap).
    pub fn open_with_object_cap(root: impl Into<PathBuf>, object_cap: Option<u64>) -> io::Result<Self> {
        Self::open_with_caps(root, object_cap, None)
    }

    /// `open`, with both per-owner caps fixed for the store's life (`None`: no cap).
    pub fn open_with_caps(root: impl Into<PathBuf>, objects: Option<u64>, storage: Option<u64>) -> io::Result<Self> {
        Self::open_inner(root.into(), objects, storage, false, true)
    }

    /// `open` for a command that only reports: an interrupted wipe is left as it is. The caller has checked the root.
    pub(crate) fn open_for_inspection(root: impl Into<PathBuf>) -> io::Result<Self> {
        Self::open_inner(root.into(), None, None, false, false)
    }

    /// `open_with_object_cap` for an isolation worker, which reads `objects.log` and `registrations.json` only for a
    /// call that needs them ([`Store::prepare_index`]), so that no other call pays for their size. A verb saved under
    /// a delegation needs its grant, so `grants.json` is read, and refused if damaged, where one is deployed. Damage to
    /// `objects.log` keeps the server from starting, never a worker ([`Self::load_worker_index`]).
    pub fn open_for_worker(root: impl Into<PathBuf>, objects: Option<u64>, storage: Option<u64>) -> io::Result<Self> {
        Self::open_inner(root.into(), objects, storage, true, false)
    }

    fn open_inner(
        root: PathBuf,
        object_cap: Option<u64>,
        storage_cap: Option<u64>,
        worker: bool,
        finish_wipe: bool,
    ) -> io::Result<Self> {
        let blobs_dir = root.join("blobs");
        let state_dir = root.join("state");
        let manifest_path = root.join("deployments.json");
        let log_path = root.join(object_log::OBJECT_LOG_FILE);
        let regs_path = root.join("registrations.json");
        let grants_path = root.join("grants.json");
        let counts_path = root.join(OBJECT_COUNTS_FILE);
        let blob_refs_dir = root.join(BLOB_REFS_DIR);
        let blob_pins_dir = root.join(BLOB_PINS_DIR);
        let index_lock_path = root.join(crate::coordinator::LOCK_SUBDIR).join("object-index.lock");
        // Self-identifying store (ADR-0048): a `format.json` stamp names the
        // layout this root holds, so a future host (or a different system) can
        // tell what it is looking at instead of guessing — the LambdaMOO
        // un-self-identifying-dump lesson. A foreign or unparseable stamp is
        // refused outright (fail-closed); a missing stamp on a root that already
        // holds data is ADOPTED (refusing would brick every pre-stamp
        // deployment) and stamped going forward.
        //
        // When a stamp is ALREADY present, this
        // half of the check is read-only (parse + compare, no write), so it
        // runs FIRST — before the two manifest tripwires below. Run after
        // them, a foreign-format root with a coincidentally-unparseable
        // manifest would surface the manifest refusal's remediation ("restore
        // deployments from a backup, or move the file aside") for a directory
        // that was never restact's to begin with; ADR-0048's own text ("this
        // host reads restact-fsstore/3") is the one an operator actually
        // needs there. Adopting a MISSING stamp IS a write, so that half stays
        // below, alongside the other post-tripwire side effects (`create_dir_all`
        // and the stamp write itself) — this half alone must never run before
        // the manifests are known-good.
        let stamp = root.join(FORMAT_FILE);
        if stamp.is_file() {
            let v: serde_json::Value = serde_json::from_str(&fs::read_to_string(&stamp)?).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("state store at {} has an unparseable format.json ({e}); refusing to load", root.display()),
                )
            })?;
            if v.get("format").and_then(|f| f.as_str()) != Some(STORE_FORMAT) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "state store at {} declares format {} — this host reads {STORE_FORMAT}; refusing to load",
                        root.display(),
                        v.get("format").map(|f| f.to_string()).unwrap_or_else(|| "<none>".into())
                    ),
                ));
            }
        }
        // Validate BOTH manifests BEFORE any side effect —
        // a refused corrupt manifest must never leave `blobs/`, `state/` or a
        // freshly-written `format.json` behind first. The refusal's own
        // remediation text ("restore <kind> from a backup, or move the file
        // aside to start with no <kind>") is written for an operator looking
        // at the dir exactly as `FsStore::open` first found it — creating
        // those side effects before the refusal would falsify that premise. A
        // missing manifest file is unchanged by this move: still "no records".
        let mut manifests_phase = worker.then(|| crate::phase_timing::worker("store_manifests"));
        let manifest: HashMap<String, DeploymentRecord> =
            read_manifest_or_refuse::<DeploymentRecord>(&manifest_path, "deployments")?
                .into_iter()
                .map(|r| (r.route.clone(), r))
                .collect();
        let regs = if worker { HashMap::new() } else { read_regs(&regs_path)? };
        // Code saved under a delegation asks for its grant when it runs, and a hook's answer comes after the write
        // that fires it, so a file that cannot be read has to fail the call before it starts.
        let grants_unread = worker && manifest.values().all(|r| r.delegation.stamp.is_none());
        let grants = if grants_unread { HashMap::new() } else { read_grants(&grants_path)? };
        if let Some(p) = manifests_phase.as_mut() {
            p.note(format_args!("deployments={}", manifest.len()));
        }
        drop(manifests_phase);
        let aside = root.join(WIPED_STATE_DIR);
        let make_dirs = || -> io::Result<()> {
            make_store_dir(&aside, &blobs_dir)?;
            ensure_state_dir(&state_dir, &aside)
        };
        if let Err(e) = make_dirs() {
            // On a full disk, what a reset set aside has to go before a directory can be made.
            if !finish_wipe || !stands_at(&aside)? {
                return Err(e);
            }
            empty_set_aside(&aside)?;
            make_dirs()?;
        }
        if !stamp.is_file() {
            if manifest_path.is_file() || log_path.is_file() {
                tracing::info!(
                    target: crate::telemetry::facade::TARGET_STORE,
                    "restact: adopting pre-stamp state store at {} (writing format.json)",
                    root.display()
                );
            }
            write_atomic(
                &stamp,
                serde_json::json!({ "format": STORE_FORMAT, "createdAt": now_unix() }).to_string().as_bytes(),
            )?;
        }
        let store = Self {
            blobs_dir,
            manifest_path,
            manifest: Mutex::new(manifest),
            regs_path,
            regs: Mutex::new(regs),
            regs_unread: std::sync::atomic::AtomicBool::new(worker),
            grants_path,
            grants: Mutex::new(grants),
            grants_unread: std::sync::atomic::AtomicBool::new(grants_unread),
            state_dir,
            rule_files: Default::default(),
            log_path,
            index: Mutex::new(IndexView::default()),
            counts_path,
            index_lock_path,
            last_locked_sweep: Default::default(),
            object_cap,
            storage_cap,
            blob_refs_dir,
            blob_pins_dir,
            pin_index: Mutex::new(HashMap::new()),
            replay_log: None,
            identity_key_dir: None,
            rebuild_incomplete: std::sync::atomic::AtomicBool::new(false),
            index_gen: std::sync::atomic::AtomicU64::new(0),
            worker,
            worker_index: std::sync::Once::new(),
            folds: false,
            fold_due: Default::default(),
            fold_above: Default::default(),
            fold_retry_above: Default::default(),
            #[cfg(test)]
            read_calls: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            values_built: Default::default(),
            #[cfg(test)]
            index_parses: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            index_bytes: Default::default(),
            #[cfg(test)]
            fail_index_write: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_index_cut: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_index_whole: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            counts_writes: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            fail_counts_write: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_state_write: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_undo: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_undo_for: Mutex::new(None),
            #[cfg(test)]
            fail_shadow_unlink: std::sync::atomic::AtomicBool::new(false),
            #[cfg(debug_assertions)]
            batch_fail_at: Mutex::new(std::env::var("RESTACT_TEST_FS_BATCH_FAIL_AT").ok().filter(|v| !v.is_empty())),
            #[cfg(all(test, not(debug_assertions)))]
            batch_fail_at: Mutex::new(None),
            #[cfg(test)]
            blob_gc_hooks: BlobGcHooks::default(),
            #[cfg(test)]
            checkpoint_pause_dir: Mutex::new(None),
            #[cfg(test)]
            log_copy_pause_dir: Mutex::new(None),
            #[cfg(test)]
            torn_warnings: Default::default(),
            #[cfg(test)]
            wipe_fault: Default::default(),
        };
        if !worker {
            store.load_index_at_open()?;
        }
        // Off for a worker, which may open beside a running wipe, and for a command that only reports.
        if finish_wipe {
            store.finish_interrupted_wipe()?;
        }
        Ok(store)
    }

    /// When a wipe left rows set aside, bring the index and counts in line with `state/`, then remove them.
    pub(crate) fn finish_interrupted_wipe(&self) -> io::Result<()> {
        let aside = self.root_dir().join(WIPED_STATE_DIR);
        if !stands_at(&aside)? {
            return Ok(());
        }
        // A wipe on another handle holds this lock until it is done.
        let _guard = self.index_lock()?;
        if !stands_at(&aside)? {
            return Ok(());
        }
        // Emptying first frees the space the rewrites need. The directory stays until the index and counts agree
        // with `state/`, so a crash at any point here is finished by the next start.
        let emptied = empty_set_aside(&aside);
        let rewritten = self.unlist_missing_rows().and_then(|()| self.recount_locked().map(drop));
        if rewritten.is_err() {
            return both(emptied, rewritten);
        }
        if let Err(e) = emptied.and_then(|()| cannot_remove(&aside, fs::remove_dir(&aside))) {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE,
                "warning: {e}; the next start or reset tries again"
            );
        }
        Ok(())
    }

    /// Rename `state/` to `aside` in one step; an error leaves every row where it was.
    fn set_rows_aside(&self, aside: &Path) -> io::Result<()> {
        let state = &self.state_dir;
        // A file or a link there is no leftover, and would stop the rename.
        if fs::symlink_metadata(aside).is_ok_and(|found| !found.is_dir()) {
            cannot_remove(aside, fs::remove_file(aside))?;
        }
        // The rows leave in one rename, so a failure part-way leaves every object or none.
        let rename = || {
            #[cfg(test)]
            if self.wipe_faults_at(WipeFault::SetAside) {
                return Err(io::Error::other("test: setting the rows aside fails"));
            }
            fs::rename(state, aside)
        };
        // The rename goes first, so that a mount point refuses it before an earlier leftover is touched.
        let mut renamed = rename();
        let in_the_way = renamed
            .as_ref()
            .is_err_and(|e| matches!(e.kind(), io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::AlreadyExists));
        if in_the_way {
            // It is emptied and kept: it is the mark a start reads.
            empty_set_aside(aside)?;
            renamed = rename();
        }
        renamed.map_err(|e| {
            // A mount point answers "busy".
            let why = match e.kind() {
                io::ErrorKind::ResourceBusy => {
                    format!("; {STATE_DIR_RULE}, and nothing may be mounted on {}", aside.display())
                }
                _ => String::new(),
            };
            io::Error::new(e.kind(), format!("cannot move {} to {} ({e}){why}", state.display(), aside.display()))
        })
    }

    /// The rest of a reset, once no row from before is in `state/`. An error names its path.
    fn clear_after_rows(&self, aside: &Path, perms: Option<fs::Permissions>) -> io::Result<()> {
        let root = self.root_dir();
        let flush = || sync_dir(root).map_err(|e| cannot("flush", root, e));
        let make_state = || {
            #[cfg(test)]
            if self.wipe_faults_at(WipeFault::NewRowsDir) {
                return Err(cannot("make", &self.state_dir, io::Error::other("test: making it fails")));
            }
            // A worker opening now may create it first, with the same bits.
            let made = match &perms {
                Some(perms) => create_dir_with(&self.state_dir, perms.clone()),
                None => fs::create_dir_all(&self.state_dir),
            };
            made.map_err(|e| cannot("make", &self.state_dir, e))
        };
        // A full disk can refuse this. What is removed after it makes room for a second try.
        let first = make_state();
        if let Err(e) = &first {
            tracing::warn!(target: crate::telemetry::facade::TARGET_STORE, "warning: {e}; trying again after the removals");
        }
        let removed = flush().and_then(|()| self.remove_old_data(aside));
        // Tried again whatever else failed: object writes and the recount need it.
        let made = first.or_else(|_| make_state().and_then(|()| flush()));
        both(removed, made)?;
        // Removed last: until then it is the mark a start reads.
        // `page-token.key` is deliberately not removed: a wipe resets data, not the host's key, and a running
        // server holds it in memory (ADR-0071 A4).
        cannot_remove(aside, fs::remove_dir(aside))
    }

    /// What a reset removes after the rows left: the other artifacts, the tallies, then the set-aside rows.
    fn remove_old_data(&self, aside: &Path) -> io::Result<()> {
        let root = self.root_dir();
        // Not final yet: on a full disk, emptying `aside` is what makes room.
        let mut unmade = None;
        // The artifact list is the one `checkpoint` and `restore` use. The format stamp stays: a wiped root is
        // still a store root.
        for name in STORE_ARTIFACTS.into_iter().filter(|n| *n != "state") {
            let path = root.join(name);
            if is_dir_artifact(name) {
                // A missing one is made, so that a binary value can be stored again.
                if make_store_dir(aside, &path).is_err() {
                    unmade = Some(path);
                    continue;
                }
                for entry in fs::read_dir(&path).map_err(|e| cannot("read", &path, e))? {
                    let entry = entry.map_err(|e| cannot("read", &path, e))?;
                    if entry.file_type().map_err(|e| cannot("read", &entry.path(), e))?.is_file() {
                        cannot_remove(&entry.path(), fs::remove_file(entry.path()))?;
                    }
                }
            // The key id and the mode stay with the key: a reset keeps the key, so a later checkpoint must still name them (ADR-0173 D3).
            } else if name != FORMAT_FILE && name != IDENTITY_KEY_ID_FILE && name != IDENTITY_MODE_FILE {
                cannot_remove(&path, fs::remove_file(&path))?;
            }
        }
        // The per-owner counts go with the rows they tally, and the blob metadata and pins with the blobs.
        cannot_remove(&self.counts_path, fs::remove_file(&self.counts_path))?;
        cannot_remove(&self.blob_refs_dir, fs::remove_dir_all(&self.blob_refs_dir))?;
        cannot_remove(&self.blob_pins_dir, fs::remove_dir_all(&self.blob_pins_dir))?;
        self.pin_index.lock_safe().clear();
        // The root's own entries are flushed before the mark goes.
        sync_dir(root).map_err(|e| cannot("flush", root, e))?;
        // Whatever removes the old rows keeps this fault point.
        #[cfg(test)]
        if self.wipe_faults_at(WipeFault::Removal) {
            if let Some(entry) = fs::read_dir(aside)?.next() {
                fs::remove_file(entry?.path())?;
            }
            return Err(io::Error::other("test: removing the object rows fails"));
        }
        let emptied = empty_set_aside(aside);
        let made = match unmade {
            Some(path) => make_store_dir(aside, &path).map_err(|e| cannot("make", &path, e)),
            None => Ok(()),
        };
        both(emptied, made)
    }

    /// Rewrite the index without the paths that have no row. A row does not name its path, so the log
    /// supplies the names. Caller holds the exclusive index lock.
    fn unlist_missing_rows(&self) -> io::Result<()> {
        #[cfg(test)]
        if self.wipe_faults_at(WipeFault::Unlist) {
            return Err(io::Error::other("test: rewriting the object index fails"));
        }
        let mut log = object_log::LogView::default();
        object_log::catch_up(&self.log_path, &mut log)?;
        let mut kept: Vec<&str> = Vec::new();
        for path in log.paths.iter() {
            match fs::symlink_metadata(self.state_path(path)) {
                Ok(_) => kept.push(path),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        if kept.len() < log.paths.len() {
            write_atomic(&self.log_path, &object_log::encode(&kept)?)?;
        }
        // Flushed even when unchanged: an interrupted attempt may have written it without this.
        sync_dir(self.root_dir())
    }

    /// Read the log once at open, so a damaged one refuses the boot.
    fn load_index_at_open(&self) -> io::Result<()> {
        self.catch_up_unlocked(true).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("refusing to open the store: {e}. Restore objects.log from a snapshot or repair it (see docs/operate/storage.md), then start the host again"),
            )
        })?;
        // The first listing reads the file again: another handle may have written since.
        self.index.lock_safe().generation = None;
        Ok(())
    }

    /// In a worker, load the index unless [`Store::prepare_index`] did; a server has read it at open. A call that
    /// gets here unprepared pays for the load out of its verb's wall-clock limit, hence the warning.
    fn load_index_in_worker(&self) {
        if self.worker && !self.worker_index.is_completed() {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE,
                "warning: a worker read the object index at its first use, so the time counts toward the verb's wall-clock limit"
            );
            self.load_worker_index();
        }
    }

    /// Read the log, once. The caller holds no index lock, because this read grows with the store and would hold up
    /// every other writer. Damage is logged here and leaves the view empty: every write then takes the slow path, which reads
    /// the log under the lock and refuses, and a listing or a query reads it too and errors.
    fn load_worker_index(&self) {
        self.worker_index.call_once(|| {
            #[cfg(test)]
            std::thread::sleep(INDEX_LOAD_DELAY.get());
            let mut phase = crate::phase_timing::worker("store_index");
            match self.catch_up_unlocked(false) {
                Ok(paths) => phase.note(format_args!("objects={}", paths.len())),
                // A tracing event on stderr: a worker's stdout carries nothing but its response.
                Err(e) => tracing::warn!(
                    target: crate::telemetry::facade::TARGET_STORE,
                    "warning: {e}; this worker starts with an empty object hint and refuses requests that need the index"
                ),
            }
            self.index.lock_safe().generation = None;
        });
    }

    /// The registrations held in memory, read from disk first where a worker has not yet.
    fn loaded_regs(&self) -> io::Result<std::sync::MutexGuard<'_, HashMap<String, RegistrationRecord>>> {
        let mut map = self.regs.lock_safe();
        if self.regs_unread.load(std::sync::atomic::Ordering::Relaxed) {
            *map = read_regs(&self.regs_path)?;
            self.regs_unread.store(false, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(map)
    }

    /// As [`Self::loaded_regs`], for the grants.
    fn loaded_grants(&self) -> io::Result<std::sync::MutexGuard<'_, HashMap<String, GrantRecord>>> {
        let mut map = self.grants.lock_safe();
        if self.grants_unread.load(std::sync::atomic::Ordering::Relaxed) {
            *map = read_grants(&self.grants_path)?;
            self.grants_unread.store(false, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(map)
    }

    /// Let this handle rewrite the log. Only the server asks: a command beside it would take the file over.
    /// An isolation worker's handle stays unable to.
    pub(crate) fn with_folding(mut self) -> Self {
        self.folds = !self.worker;
        self
    }

    /// The replay log a live checkpoint copies beside `store/` (the parent's data-directory file).
    pub(crate) fn with_replay_log(mut self, log: PathBuf) -> Self {
        self.replay_log = Some(log);
        self
    }

    /// Keep `identity.key` in `dir` (the data directory), out of the store root a worker opens (ADR-0173 D3).
    pub(crate) fn with_identity_key_dir(mut self, dir: PathBuf) -> Self {
        self.identity_key_dir = Some(dir);
        self
    }

    fn identity_key_dir(&self) -> &Path {
        self.identity_key_dir.as_deref().unwrap_or_else(|| self.root_dir())
    }

    /// Make the index append fail part-way (or work again): the state file lands, the index write does not.
    #[cfg(test)]
    pub(crate) fn set_fail_index_write(&self, on: bool) {
        self.fail_index_write.store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// Make the cut-back of a failed append fail too (or work again).
    #[cfg(test)]
    pub(crate) fn set_fail_index_cut(&self, on: bool) {
        self.fail_index_cut.store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// Make a failing append leave its whole line, not half (or stop).
    #[cfg(test)]
    pub(crate) fn set_fail_index_whole(&self, on: bool) {
        self.fail_index_whole.store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// Make the next `wipe_all` fail after it has removed one object row.
    #[cfg(test)]
    pub(crate) fn fail_next_wipe_after_one_row(&self) {
        self.fail_next_wipe_at(WipeFault::Removal);
    }

    /// Make the next `wipe_all` that reaches `step` fail there. Armed twice, the step fails twice.
    #[cfg(test)]
    pub(crate) fn fail_next_wipe_at(&self, step: WipeFault) {
        self.wipe_fault.lock_safe().push(step);
    }

    #[cfg(test)]
    fn wipe_faults_at(&self, step: WipeFault) -> bool {
        let mut armed = self.wipe_fault.lock_safe();
        armed.iter().position(|a| *a == step).map(|i| armed.remove(i)).is_some()
    }

    /// Whether that fault is still waiting to fire.
    #[cfg(test)]
    pub(crate) fn wipe_fault_pending(&self) -> bool {
        !self.wipe_fault.lock_safe().is_empty()
    }

    /// Index log bytes (read, written) so far.
    #[cfg(test)]
    pub(crate) fn index_bytes(&self) -> (u64, u64) {
        use std::sync::atomic::Ordering::Relaxed;
        (self.index_bytes.0.load(Relaxed), self.index_bytes.1.load(Relaxed))
    }

    /// The index view as it stands, without catching it up.
    #[cfg(test)]
    pub(crate) fn index_view(&self) -> object_log::LogView {
        self.index.lock_safe().log.clone()
    }

    /// Make the write of the counts file fail (or work again).
    #[cfg(test)]
    pub(crate) fn set_fail_counts_write(&self, on: bool) {
        self.fail_counts_write.store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// Make the state-file write of `put_row` fail (or work again).
    #[cfg(test)]
    pub(crate) fn set_fail_state_write(&self, on: bool) {
        self.fail_state_write.store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// Make the rollback of a refused `put_attrs_batch` fail (or work again): the shadow is not put back.
    #[cfg(test)]
    pub(crate) fn set_fail_undo(&self, on: bool) {
        self.fail_undo.store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// Make the rollback of this one path fail (or work again).
    #[cfg(test)]
    pub(crate) fn set_fail_undo_for(&self, object_path: Option<String>) {
        *self.fail_undo_for.lock_safe() = object_path;
    }

    /// Make the removal of an unwritten row's shadow fail (or work again).
    #[cfg(test)]
    pub(crate) fn set_fail_shadow_unlink(&self, on: bool) {
        self.fail_shadow_unlink.store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// Make the state-file write of `object_path` fail inside `put_attrs_batch` (`None` heals it): the
    /// keys before it have landed, the key itself does not.
    #[cfg(test)]
    pub(crate) fn set_fail_state_write_for(&self, object_path: Option<String>) {
        *self.batch_fail_at.lock_safe() = object_path;
    }

    /// The state-file step of one key of a batch: the write of its row, or (`None`) the unlink of a deleted
    /// one; a file that is already gone is a no-op.
    fn batch_apply_state(&self, object_path: &str, data: Option<&[u8]>) -> io::Result<()> {
        match data {
            Some(d) => self.batch_write_state(object_path, d),
            None => match fs::remove_file(self.state_path(object_path)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        }
    }

    /// The state-file write of one key of `put_attrs_batch` (a seam for the batch fault).
    fn batch_write_state(&self, object_path: &str, data: &[u8]) -> io::Result<()> {
        #[cfg(any(test, debug_assertions))]
        if self.batch_fail_at.lock_safe().as_deref() == Some(object_path) {
            return Err(io::Error::other("injected batch state write failure"));
        }
        write_atomic(&self.state_path(object_path), data)
    }

    /// The reclaim race hooks (test-only).
    #[cfg(test)]
    pub(crate) fn blob_gc_hooks(&self) -> &BlobGcHooks {
        &self.blob_gc_hooks
    }

    /// Park the next live `checkpoint` of this store between `state/` and `blobs/`, writing `reached` in
    /// `dir` and waiting (up to 60 s) for `release` there.
    #[cfg(test)]
    pub(crate) fn pause_next_checkpoint_in(&self, dir: PathBuf) {
        *self.checkpoint_pause_dir.lock_safe() = Some(dir);
    }

    #[cfg(test)]
    pub(crate) fn pause_next_log_copy_in(&self, dir: PathBuf) {
        *self.log_copy_pause_dir.lock_safe() = Some(dir);
    }

    /// Puts `bytes` in place of the state file of `object_path`, as a disk fault or an operator would.
    #[cfg(test)]
    pub(crate) fn damage_state(&self, object_path: &str, bytes: &[u8]) {
        fs::write(self.state_path(object_path), bytes).expect("damage the state file");
    }

    #[cfg(test)]
    pub(crate) fn torn_warnings(&self) -> usize {
        self.torn_warnings.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// See [`MemStore::read_calls`] — the same test-only instrumentation, for `FsStore`.
    #[cfg(test)]
    pub(crate) fn read_calls(&self) -> usize {
        self.read_calls.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// How many member values reads of state files have built.
    #[cfg(test)]
    pub(crate) fn values_built(&self) -> usize {
        self.values_built.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn note_values_built(&self, _n: usize) {
        #[cfg(test)]
        self.values_built.fetch_add(_n, std::sync::atomic::Ordering::Relaxed);
    }

    /// Reads served to a listing that went to disk (test-only, ADR-0077 item 2).
    #[cfg(test)]
    pub(crate) fn index_parses(&self) -> usize {
        self.index_parses.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Cumulative count of `write_counts` calls (test-only).
    #[cfg(test)]
    pub(crate) fn counts_writes(&self) -> usize {
        self.counts_writes.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Advance the generation stamp, returning the new value.
    fn bump_index_gen(&self) -> u64 {
        self.index_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1
    }

    /// Bring the view up to the file and stamp it `generation`, which was taken before the read, so a
    /// later event forces another one. On an error the view is unchanged.
    fn catch_up_view(&self, view: &mut IndexView, generation: u64) -> io::Result<object_log::CatchUp> {
        let done = object_log::catch_up(&self.log_path, &mut view.log)?;
        #[cfg(test)]
        self.index_bytes.0.fetch_add(done.bytes_read, std::sync::atomic::Ordering::Relaxed);
        self.stamp_view(view, generation);
        Ok(done)
    }

    /// Stamp a view just brought up to the file, and note whether it wants a fold.
    fn stamp_view(&self, view: &mut IndexView, generation: u64) {
        view.generation = Some(generation);
        self.fold_due.store(object_log::wants_fold(&view.log), std::sync::atomic::Ordering::Relaxed);
        self.fold_above.store(view.log.fold_above(), std::sync::atomic::Ordering::Relaxed);
    }

    /// Once per position: a write that appends nothing leaves the line in place.
    fn warn_torn(&self, view: &mut IndexView, done: &object_log::CatchUp) {
        let at = view.log.tail().end();
        if done.torn && !self.worker && view.torn_at != Some(at) {
            view.torn_at = Some(at);
            #[cfg(test)]
            self.torn_warnings.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE,
                "warning: {} ends in an incomplete record, which was dropped",
                self.log_path.display()
            );
        }
    }

    /// Catch up without the index lock, which the caller must not hold. A writer part-way can read as
    /// damage, so a failure is tried again under the shared lock. `at_boot`: no writer is at work, so a
    /// torn line is reported.
    fn catch_up_unlocked(&self, at_boot: bool) -> io::Result<PathSet> {
        let read = |view: &mut IndexView| {
            let generation = self.index_gen.load(std::sync::atomic::Ordering::Acquire);
            let done = self.catch_up_view(view, generation)?;
            if at_boot {
                self.warn_torn(view, &done);
            }
            Ok::<_, io::Error>(view.log.paths.clone())
        };
        let first = read(&mut self.index.lock_safe());
        first.or_else(|e| {
            let Ok(_shared) = self.index_lock_shared() else { return Err(e) };
            read(&mut self.index.lock_safe())
        })
    }

    /// The object-path index for a listing: the view while its stamp holds, else caught up from disk.
    pub(crate) fn index_for_read(&self) -> io::Result<PathSet> {
        self.load_index_in_worker();
        {
            let view = self.index.lock_safe();
            if view.generation == Some(self.index_gen.load(std::sync::atomic::Ordering::Acquire)) {
                return Ok(view.log.paths.clone());
            }
        }
        #[cfg(test)]
        self.index_parses.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let paths = self.catch_up_unlocked(false)?;
        self.maybe_fold();
        Ok(paths)
    }

    /// Rewrite the log, if the view last read wants it. The caller holds neither the index
    /// lock nor the view. Best effort: a busy lock leaves it to a later call, and a failure is a warning.
    fn maybe_fold(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        if !self.folds || !self.fold_due.load(Relaxed) {
            return;
        }
        let wait = self.fold_retry_above.load(Relaxed);
        if wait != 0 && self.log_len() <= wait {
            return;
        }
        self.try_fold();
    }

    fn log_len(&self) -> u64 {
        fs::metadata(&self.log_path).map_or(0, |m| m.len())
    }

    fn try_fold(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        if let Err(e) = self.fold_index() {
            let len = self.log_len();
            self.fold_retry_above.store(len.saturating_add(object_log::FOLD_SLACK), Relaxed);
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE,
                "warning: {} could not be folded: {e}",
                self.log_path.display()
            );
        }
    }

    fn fold_index(&self) -> io::Result<()> {
        let lock = self.open_index_lock()?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Ok(()),
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
        // A worker may have appended since the view that decided: folding that view would drop its records.
        self.index_for_write()?;
        let log = self.index.lock_safe().log.clone();
        if !object_log::wants_fold(&log) {
            return Ok(());
        }
        let new = object_log::fold(&self.log_path, &log)?;
        self.fold_retry_above.store(0, std::sync::atomic::Ordering::Relaxed);
        // The fold stands either way; a lost rename would bring back a file without the appends since.
        if let Err(e) = sync_dir(self.root_dir()) {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE,
                "warning: the fold of {} may not survive a power loss: {e}",
                self.log_path.display()
            );
        }
        #[cfg(test)]
        self.index_bytes.1.fetch_add(new, std::sync::atomic::Ordering::Relaxed);
        tracing::info!(
            target: crate::telemetry::facade::TARGET_STORE,
            "folded {}: {} bytes to {new}",
            self.log_path.display(),
            log.tail().end()
        );
        let mut view = self.index.lock_safe();
        // A position in the old file means nothing in the new one.
        view.torn_at = None;
        let generation = self.index_gen.load(std::sync::atomic::Ordering::Acquire);
        // The fold is stored: if this read fails, the next one reads the file again.
        if self.catch_up_view(&mut view, generation).is_err() {
            view.generation = None;
        }
        Ok(())
    }

    /// Catch the view up before a write, so a damaged index refuses before anything is written. Caller
    /// holds the exclusive index lock.
    fn index_for_write(&self) -> io::Result<()> {
        let mut view = self.index.lock_safe();
        let generation = self.index_gen.load(std::sync::atomic::Ordering::Acquire);
        let done = self.catch_up_view(&mut view, generation)?;
        self.warn_torn(&mut view, &done);
        Ok(())
    }

    /// Append the part of `change` that changes the set, if any. Caller holds the exclusive index lock and
    /// has called [`Self::index_for_write`] under it.
    fn index_record(&self, change: Change<'_>) -> io::Result<()> {
        let (tail, add, del) = {
            let view = self.index.lock_safe();
            let listed = |p: &&str| view.log.paths.contains(p);
            let add: Vec<&str> = change.add.iter().copied().filter(|p| !listed(p)).collect();
            let del: Vec<&str> = change.del.iter().copied().filter(listed).collect();
            (view.log.tail(), add, del)
        };
        if add.is_empty() && del.is_empty() {
            return Ok(());
        }
        let change = Change { add: &add, del: &del };
        #[cfg(test)]
        object_log::set_append_fault(
            self.fail_index_write.load(std::sync::atomic::Ordering::Relaxed),
            self.fail_index_cut.load(std::sync::atomic::Ordering::Relaxed),
            self.fail_index_whole.load(std::sync::atomic::Ordering::Relaxed),
        );
        let appended = object_log::append_line(&self.log_path, tail.clone(), &change);
        #[cfg(test)]
        object_log::set_append_fault(false, false, false);
        // Moved after a failure too: a listing may have applied a line that was then cut back.
        let generation = self.bump_index_gen();
        let appended = appended?;
        #[cfg(test)]
        self.index_bytes.1.fetch_add(appended.bytes, std::sync::atomic::Ordering::Relaxed);
        let mut view = self.index.lock_safe();
        if view.log.applied(&tail, &change, &appended) {
            self.stamp_view(&mut view, generation);
        } else {
            // The record is stored: if this read fails, the stale stamp makes the next one try again.
            let _ = self.catch_up_view(&mut view, generation);
        }
        Ok(())
    }

    /// The record at `object_path`, or `None` when there is no state file. A file that does not parse is an
    /// error, never an empty map, which the next write would store over the object.
    fn read_state(&self, object_path: &str) -> io::Result<Option<Attrs>> {
        let Some(data) = self.state_bytes(object_path)? else { return Ok(None) };
        self.parse_state(&data).map(Some)
    }

    fn parse_state(&self, data: &[u8]) -> io::Result<Attrs> {
        let attrs: Attrs = serde_json::from_slice(data).map_err(state_error)?;
        self.note_values_built(attrs.len());
        Ok(attrs)
    }

    /// [`Self::read_state`] building only the members `keep` accepts ([`parse_members`]).
    fn read_members(
        &self,
        object_path: &str,
        keep: impl Fn(&str) -> bool,
        subject: Option<&str>,
    ) -> io::Result<Option<(Attrs, LeftOut)>> {
        let Some(data) = self.state_bytes(object_path)? else { return Ok(None) };
        let row = parse_members(&data, keep, subject).map_err(state_error)?;
        self.note_values_built(row.0.len());
        Ok(Some(row))
    }

    fn state_bytes(&self, object_path: &str) -> io::Result<Option<Vec<u8>>> {
        #[cfg(test)]
        self.read_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        match fs::read(self.state_path(object_path)) {
            Ok(data) => Ok(Some(data)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Take the exclusive index lock (`locks/object-index.lock`), held until the guard drops.
    /// Each call opens its own descriptor, so it excludes other threads, other handles on the
    /// directory and other processes alike.
    fn index_lock(&self) -> io::Result<fs::File> {
        let f = self.open_index_lock()?;
        f.lock()?;
        Ok(f)
    }

    /// The index lock file, not yet locked.
    fn open_index_lock(&self) -> io::Result<fs::File> {
        if let Some(dir) = self.index_lock_path.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::OpenOptions::new().create(true).truncate(false).write(true).open(&self.index_lock_path)
    }

    /// Remove the temp files killed writers left in `state/` and `blob-refs/`, at most once per
    /// [`LOCKED_SWEEP_EVERY`], because `state/` holds a file per object. Every write there holds the index lock,
    /// so under the exclusive lock no temp file belongs to a live writer, whatever its pid. A busy lock leaves
    /// them to the next killed worker. A batch's shadow stays: it can be the only copy of a row (ADR-0184).
    fn sweep_locked_dirs(&self) -> io::Result<()> {
        {
            let mut last = self.last_locked_sweep.lock_safe();
            if last.is_some_and(|at| at.elapsed() < LOCKED_SWEEP_EVERY) {
                return Ok(());
            }
            *last = Some(std::time::Instant::now());
        }
        // Found without the lock, so a large directory holds up no writer.
        let mut found = leftover_temps(&self.state_dir)?;
        found.extend(leftover_temps(&self.blob_refs_dir)?);
        if found.is_empty() {
            return Ok(());
        }
        let lock = self.open_index_lock()?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                *self.last_locked_sweep.lock_safe() = None;
                return Ok(());
            }
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
        for path in &found {
            remove_leftover_temp(path);
        }
        Ok(())
    }

    /// Let the next [`Store::discard_writer_temp`] sweep again.
    #[cfg(test)]
    pub(crate) fn forget_locked_sweep(&self) {
        *self.last_locked_sweep.lock_safe() = None;
    }

    /// Take the index lock shared: it excludes every writer that holds it exclusively, but not another
    /// shared holder. The lock-free write paths hold it across their check and their write, so a
    /// writer that moves a count or a reference can never have its row overwritten from a stale read.
    fn index_lock_shared(&self) -> io::Result<fs::File> {
        let f = self.open_index_lock()?;
        f.lock_shared()?;
        Ok(f)
    }

    /// Whether a write of `object_path` can leave the index alone. The view may hold a path another handle
    /// has deleted, and an ownerless row has the same [`RowKey`] as a missing one, so the file must exist.
    fn listed_row(&self, object_path: &str) -> bool {
        self.state_path(object_path).is_file() && self.index.lock_safe().log.paths.contains(object_path)
    }

    /// The owner, blob and charge of the row now stored at `object_path`; a missing or unreadable file
    /// has none.
    fn stored_row_key(&self, object_path: &str) -> RowKey {
        fs::read(self.state_path(object_path))
            .ok()
            .and_then(|data| serde_json::from_slice::<Attrs>(&data).ok())
            .map(|attrs| RowKey::of(&attrs))
            .unwrap_or_default()
    }

    /// The counts file as written. A missing file reads as no counts only when `state/` is empty;
    /// beside rows it is an `InvalidData` error (rebuilt under the lock), as an unparsable one is.
    fn read_counts(&self) -> io::Result<BTreeMap<String, (u64, u64)>> {
        match fs::read(&self.counts_path) {
            Ok(data) => serde_json::from_slice::<BTreeMap<String, OwnerTally>>(&data)
                .map(|m| m.into_iter().map(|(o, t)| (o, (t.n, t.bytes))).collect())
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{OBJECT_COUNTS_FILE}: {e}"))),
            // Missing beside existing rows is a lost file, not an empty store: rebuild it.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // Only real rows (`*.json`) count: a leftover write temp file is not one, and no `state/` is no rows.
                let rows = match fs::read_dir(&self.state_dir) {
                    Ok(mut d) => {
                        d.any(|e| e.is_ok_and(|e| e.path().extension().and_then(|x| x.to_str()) == Some("json")))
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                    Err(e) => return Err(e),
                };
                if rows {
                    Err(io::Error::new(io::ErrorKind::InvalidData, format!("{OBJECT_COUNTS_FILE}: missing")))
                } else {
                    Ok(BTreeMap::new())
                }
            }
            Err(e) => Err(e),
        }
    }

    /// An owner's (rows, bytes); a torn or old-format file is rebuilt under the lock.
    fn owner_tally(&self, owner: &str) -> io::Result<(u64, u64)> {
        match self.read_counts() {
            Ok(counts) => Ok(counts.tally(owner)),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                let _guard = self.index_lock()?;
                Ok(self.counts_locked()?.tally(owner))
            }
            Err(e) => Err(e),
        }
    }

    /// The counts for a change made under the index lock: a torn file is rebuilt from the rows.
    fn counts_locked(&self) -> io::Result<BTreeMap<String, (u64, u64)>> {
        match self.read_counts() {
            Err(e) if e.kind() == io::ErrorKind::InvalidData => self.recount_locked(),
            other => other,
        }
    }

    fn write_counts(&self, counts: &BTreeMap<String, (u64, u64)>) -> io::Result<()> {
        #[cfg(test)]
        self.counts_writes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        #[cfg(test)]
        if self.fail_counts_write.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(io::Error::other("injected counts write failure"));
        }
        let image: BTreeMap<&String, OwnerTally> =
            counts.iter().map(|(o, (n, bytes))| (o, OwnerTally { n: *n, bytes: *bytes })).collect();
        let data = serde_json::to_vec(&image).map_err(io::Error::other)?;
        write_atomic(&self.counts_path, &data)
    }

    /// [`Self::write_counts`] after the rows have landed: an error would report a write that is in place, and the
    /// count left too high is repaired by the boot rebuild.
    fn write_landed_counts(&self, counts: &BTreeMap<String, (u64, u64)>) {
        if let Err(e) = self.write_counts(counts) {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE,
                "warning: the owner counts could not be written after a committed write: {e}"
            );
        }
    }

    /// Visit every readable row under `state/`, once. An unreadable file is warned about and skipped;
    /// the return value says whether any was. One pass feeds every derived tally, so a new tally adds a
    /// visitor rather than another walk. `sweep_temp` also deletes leftover temp files (boot only).
    fn walk_state_rows(&self, sweep_temp: bool, mut visit: impl FnMut(&Attrs)) -> io::Result<bool> {
        let mut skipped = false;
        for entry in fs::read_dir(&self.state_dir)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                // Boot only: this deletes a batch's shadows with the temp files of killed writers, and a shadow
                // can be the only copy of a row (ADR-0184).
                if sweep_temp && path.extension().and_then(|e| e.to_str()) == Some("tmp") {
                    remove_leftover_temp(&path);
                }
                continue;
            }
            let attrs = fs::read(&path).ok().and_then(|data| serde_json::from_slice::<Attrs>(&data).ok());
            match attrs {
                Some(a) => visit(&a),
                None => {
                    skipped = true;
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_STORE,
                        "warning: state file {} is unreadable and is not counted",
                        path.file_name().and_then(|n| n.to_str()).unwrap_or("?")
                    );
                }
            }
        }
        Ok(skipped)
    }

    /// Rebuild the counts from the state files, which are the truth (not `objects.log`, which a
    /// crash can leave short of a row). Caller holds the index lock.
    fn recount_locked(&self) -> io::Result<BTreeMap<String, (u64, u64)>> {
        let mut counts: BTreeMap<String, (u64, u64)> = BTreeMap::new();
        self.walk_state_rows(false, |a| count_owner(&mut counts, a))?;
        self.write_counts(&counts)?;
        Ok(counts)
    }

    /// The boot rebuild of every derived tally from one pass over `state/`: the per-owner counts and the
    /// blob metadata. Caller holds the index lock, and no other process may hold a pin (the data-directory
    /// lock guarantees it at boot; a wipe that set the rows aside drops pins itself). The blob metadata is rebuilt from nothing: the reference counts from the
    /// rows, the code flags from the deployments and their history; pins and a stale reclaim hold are dropped.
    /// `boot` also deletes the temp files a killed writer left in `state/`; [`Self::rebuild_derived_state`] sweeps the root.
    fn rebuild_derived_locked(&self, owners: bool, blobs: bool, boot: bool) -> io::Result<()> {
        let mut counts: BTreeMap<String, (u64, u64)> = BTreeMap::new();
        let mut refs: BTreeMap<String, u64> = BTreeMap::new();
        let skipped = self.walk_state_rows(boot, |a| {
            if owners {
                count_owner(&mut counts, a);
            }
            if blobs {
                if let Some(h) = row_blob(a) {
                    *refs.entry(h.to_string()).or_insert(0) += 1;
                }
            }
        })?;
        if owners {
            self.write_counts(&counts)?;
        }
        if !blobs {
            return Ok(());
        }
        let mut metas: BTreeMap<String, BlobMeta> =
            refs.into_iter().map(|(h, refs)| (h, BlobMeta { refs, ..BlobMeta::default() })).collect();
        for rec in self.manifest.lock_safe().values() {
            let hashes = [Some(&rec.sha256), rec.source_sha256.as_ref()]
                .into_iter()
                .chain(rec.history.iter().flat_map(|h| [Some(&h.sha256), h.source_sha256.as_ref()]))
                .flatten();
            for h in hashes {
                metas.entry(h.clone()).or_default().code = true;
            }
        }
        // A checkpoint cannot be running at boot, so a hold left by a crash is stale.
        match fs::remove_file(self.reclaim_hold_path()) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        match fs::remove_dir_all(&self.blob_refs_dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        fs::create_dir_all(&self.blob_refs_dir)?;
        match fs::remove_dir_all(&self.blob_pins_dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        for (sha, meta) in &metas {
            check_blob_name(sha)?;
            // Derived and rebuilt at every boot: no fsync per file.
            fs::write(self.meta_path(sha), serde_json::to_vec(meta).map_err(io::Error::other)?)?;
        }
        self.pin_index.lock_safe().clear();
        self.rebuild_incomplete.store(skipped, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    /// The boot rebuild of all derived state in one pass (see [`Self::rebuild_derived_locked`]). Run at
    /// open, under the data-directory lock, before anything is served or bootstrapped.
    pub(crate) fn rebuild_derived_state(&self) -> io::Result<()> {
        let _guard = self.index_lock()?;
        remove_root_temp_files(self.root_dir());
        self.rebuild_derived_locked(true, true, true)
    }

    fn meta_path(&self, sha256: &str) -> PathBuf {
        self.blob_refs_dir.join(format!("{sha256}.json"))
    }

    /// The meta of `sha256`; `None` when it has none. An unparsable file is an error (never read as
    /// "unheld"). Caller holds the index lock.
    fn read_meta(&self, sha256: &str) -> io::Result<Option<BlobMeta>> {
        check_blob_name(sha256)?;
        match fs::read(self.meta_path(sha256)) {
            Ok(data) => serde_json::from_slice(&data)
                .map(Some)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("blob-refs/{sha256}.json: {e}"))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Caller holds the index lock.
    fn write_meta(&self, sha256: &str, meta: &BlobMeta) -> io::Result<()> {
        check_blob_name(sha256)?;
        fs::create_dir_all(&self.blob_refs_dir)?;
        // The meta is derived state that the boot rebuild recreates, so it is replaced atomically but not
        // fsynced: a torn file after a crash is discarded with the rest.
        let path = self.meta_path(sha256);
        // The temp file stays a sibling of its target: Landlock below ABI 2 refuses a cross-directory rename (#1512).
        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = path.with_file_name(temp_file_name(&format!("{sha256}.json"), std::process::id(), seq));
        let staged =
            fs::write(&tmp, serde_json::to_vec(meta).map_err(io::Error::other)?).and_then(|()| fs::rename(&tmp, &path));
        if staged.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        staged
    }

    fn pin_scope_dir(&self, scope: &str) -> PathBuf {
        self.blob_pins_dir.join(escape_pin_scope(scope))
    }

    /// Record `sha256` in `scope`'s pin index. Caller holds the index lock.
    fn index_pin(&self, scope: &str, sha256: &str) -> io::Result<()> {
        check_blob_name(sha256)?;
        let dir = self.pin_scope_dir(scope);
        fs::create_dir_all(&dir)?;
        fs::write(dir.join(sha256), b"")
    }

    /// Drop `sha256` from `scope`'s pin index; an emptied directory goes too. Caller holds the index lock.
    fn unindex_pin(&self, scope: &str, sha256: &str) {
        let dir = self.pin_scope_dir(scope);
        if fs::remove_file(dir.join(sha256)).is_ok() {
            let _ = fs::remove_dir(&dir);
        }
    }

    /// Caller holds the index lock.
    fn restore_meta(&self, sha256: &str, meta: Option<&BlobMeta>) -> io::Result<()> {
        match meta {
            Some(m) => self.write_meta(sha256, m),
            None => match fs::remove_file(self.meta_path(sha256)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        }
    }

    /// Delete `sha256`'s bytes and meta if nothing holds it. Caller holds the index lock (the per-blob
    /// lock) and `meta` is what it read under it.
    fn reclaim_locked(&self, sha256: &str, meta: &BlobMeta, out: &mut Reclaimed) -> io::Result<()> {
        if !meta.reclaimable() {
            return Ok(());
        }
        // A live checkpoint is copying `state/`, which may still name this blob: keep the bytes and the
        // meta (refs 0, no pins) for the pass that runs when the hold ends (ADR-0151 D7).
        if self.reclaim_hold_path().exists() {
            return self.write_meta(sha256, meta);
        }
        #[cfg(test)]
        self.blob_gc_hooks.fire_after_reclaim_decision();
        let path = self.blob_path(sha256);
        let len = fs::metadata(&path).map(|m| m.len()).ok();
        match fs::remove_file(&path) {
            Ok(()) => {
                out.blobs += 1;
                out.bytes += len.unwrap_or(0);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        #[cfg(test)]
        self.blob_gc_hooks.kill_at(ReleaseKillPoint::AfterBytesRemoved)?;
        self.restore_meta(sha256, None)
    }

    /// The reclaim hold a live checkpoint keeps while it copies. It sits beside the index lock, outside
    /// the store artifacts, so a snapshot never carries it.
    fn reclaim_hold_path(&self) -> PathBuf {
        self.index_lock_path.with_file_name("blob-reclaim.hold")
    }

    /// Start a reclaim hold for a live checkpoint; the guard ends it, also when the copy fails.
    fn begin_reclaim_hold(&self) -> io::Result<ReclaimHold<'_>> {
        let _guard = self.index_lock()?;
        fs::write(self.reclaim_hold_path(), b"")?;
        Ok(ReclaimHold { store: self })
    }

    /// Reclaim every blob whose reclaim a hold deferred. Caller holds the index lock.
    fn reclaim_deferred_locked(&self) -> io::Result<Reclaimed> {
        let mut freed = Reclaimed::default();
        let entries = match fs::read_dir(&self.blob_refs_dir) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(freed),
            Err(e) => return Err(e),
        };
        for entry in entries {
            let name = entry?.file_name();
            let Some(sha) = name.to_str().and_then(|n| n.strip_suffix(".json")) else { continue };
            if let Some(meta) = self.read_meta(sha)? {
                self.reclaim_locked(sha, &meta, &mut freed)?;
            }
        }
        crate::telemetry::facade::record_blob_reclaimed(
            "fs",
            crate::telemetry::facade::BlobReclaimPath::Checkpoint,
            &freed,
        );
        Ok(freed)
    }

    /// Rule C: every blob a row gains must have its bytes. Caller holds the index lock.
    fn require_blob_bytes<'a>(&self, gains: impl IntoIterator<Item = &'a str>) -> io::Result<()> {
        for h in gains {
            check_blob_name(h)?;
            if !self.blob_path(h).is_file() {
                return Err(blob_gone_error(h));
            }
        }
        Ok(())
    }

    /// Add the net gains to the reference counts, returning each blob's previous meta so a failed row
    /// write can put them back. Caller holds the index lock.
    fn add_refs_locked(&self, net: &BTreeMap<String, i64>) -> io::Result<Vec<(String, Option<BlobMeta>)>> {
        let mut prior = Vec::new();
        for (sha, d) in net.iter().filter(|(_, d)| **d > 0) {
            let old = self.read_meta(sha)?;
            let mut m = old.clone().unwrap_or_default();
            m.refs = m.refs.saturating_add(*d as u64);
            if let Err(e) = self.write_meta(sha, &m) {
                self.put_back_refs(prior);
                return Err(e);
            }
            prior.push((sha.clone(), old));
        }
        Ok(prior)
    }

    fn put_back_refs(&self, prior: Vec<(String, Option<BlobMeta>)>) {
        for (sha, old) in prior {
            if let Err(e) = self.restore_meta(&sha, old.as_ref()) {
                tracing::warn!(target: crate::telemetry::facade::TARGET_STORE, "warning: cannot restore the meta of blob {sha}: {e}");
            }
        }
    }

    /// Drop the net losses from the reference counts and reclaim each blob left unheld. A fault leaves
    /// the count high (the boot rebuild repairs it), so it is logged, not surfaced: the row write it
    /// follows has landed. Caller holds the index lock.
    fn drop_refs_locked(&self, net: &BTreeMap<String, i64>) -> Reclaimed {
        let mut freed = Reclaimed::default();
        for (sha, d) in net.iter().filter(|(_, d)| **d < 0) {
            let mut step = || -> io::Result<()> {
                let Some(mut m) = self.read_meta(sha)? else { return Ok(()) };
                let n = d.unsigned_abs();
                if m.refs < n {
                    m.refs = 0;
                    warn_blob_ref_drift(sha);
                    return self.write_meta(sha, &m);
                }
                m.refs -= n;
                if m.reclaimable() {
                    self.reclaim_locked(sha, &m, &mut freed)
                } else {
                    self.write_meta(sha, &m)
                }
            };
            if let Err(e) = step() {
                tracing::warn!(target: crate::telemetry::facade::TARGET_STORE, "warning: cannot drop a reference to blob {sha}: {e}");
            }
        }
        crate::telemetry::facade::record_blob_reclaimed(
            "fs",
            crate::telemetry::facade::BlobReclaimPath::Overwrite,
            &freed,
        );
        freed
    }

    /// The single-row write. The count follows `$owner`; a creation (or a change of owner) that
    /// would carry the new owner past the cap is refused before anything is written, unless
    /// `enforce` is false (a reown). A row that gains a `$blob` is refused unless the bytes are stored
    /// (Rule C).
    ///
    /// Order under the index lock, so a crash leaves each counter too high, never too low: the owner
    /// increments, the new blob's count, the state file, the index, then the old blob's count (and its
    /// reclaim) and the owner decrements. A failed state write puts the first two back.
    fn put_row(&self, object_path: &str, attrs: &Attrs, enforce: bool) -> io::Result<()> {
        // Compact (not pretty): per-object attribute state is machine-only and
        // rewritten on every property write — avoid the pretty-printer's cost and
        // bytes (review M-perf4). The deployments manifest stays pretty.
        let data = serde_json::to_vec(attrs).map_err(io::Error::other)?;
        let new = RowKey::of(attrs);
        self.load_index_in_worker();
        // A repeat write that moves no count, no blob and no charge, and adds no index entry, needs no
        // exclusive lock (the common case). It holds the lock shared so that no writer that does move
        // one is between its read of the row and its write.
        {
            let _shared = self.index_lock_shared()?;
            if self.stored_row_key(object_path) == new && self.listed_row(object_path) {
                return self.write_state_file(object_path, &data);
            }
        }
        let _guard = self.index_lock()?;
        // A damaged index refuses here, with the counts and the state file untouched.
        self.index_for_write()?;
        // Re-read under the lock: the decision above was only a hint.
        let old = self.stored_row_key(object_path);
        let deltas = owner_charge_deltas([(old.charged(), new.charged())]);
        let net = blob_deltas([(old.blob.as_deref(), new.blob.as_deref())]);
        let mut before = None;
        if !deltas.is_empty() {
            let counts = self.counts_locked()?;
            if enforce {
                check_owner_caps(self.object_cap, self.storage_cap, &deltas, |o| counts.tally(o))?;
            }
            before = Some(counts);
        }
        if let Some(h) = new.blob.as_deref().filter(|_| !net.is_empty()) {
            self.require_blob_bytes([h])?;
        }
        let (rises, falls) = split_rises_falls(deltas);
        let mut moved_counts = false;
        if let (Some(snapshot), false) = (before.as_ref(), rises.is_empty()) {
            let mut counts = snapshot.clone();
            apply_owner_deltas(&mut counts, &rises);
            self.write_counts(&counts)?;
            moved_counts = true;
        }
        let prior = match self.add_refs_locked(&net) {
            Ok(p) => p,
            Err(e) => {
                if let (Some(b), true) = (before.as_ref(), moved_counts) {
                    let _ = self.write_counts(b);
                }
                return Err(e);
            }
        };
        // The state file is written first so a crash between the two writes just leaves the
        // path unindexed until its next write (`write_atomic` is rename-atomic and syncs the
        // file). The index append is under the lock and follows a catch-up, so a parent and an isolation
        // worker (each its own `FsStore`) never clobber each other's additions.
        if let Err(e) = self.write_state_file(object_path, &data) {
            // Nothing landed: put the counts back. Once the state file is stored the owner stays
            // charged even if the index write below fails (never an undercount).
            self.put_back_refs(prior);
            if let (Some(b), true) = (before.as_ref(), moved_counts) {
                let _ = self.write_counts(b);
            }
            return Err(e);
        }
        let indexed = self.index_record(Change::add(&[object_path]));
        self.drop_refs_locked(&net);
        // With no falls the image written before the state file is already final.
        if let Some(mut counts) = before.filter(|_| !falls.is_empty()) {
            apply_owner_deltas(&mut counts, &rises);
            apply_owner_deltas(&mut counts, &falls);
            self.write_landed_counts(&counts);
        }
        drop(_guard);
        self.maybe_fold();
        indexed
    }

    /// The state-file write of `put_row` (a seam for the test fault flag).
    fn write_state_file(&self, object_path: &str, data: &[u8]) -> io::Result<()> {
        #[cfg(test)]
        if self.fail_state_write.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(io::Error::other("injected state write failure"));
        }
        write_atomic(&self.state_path(object_path), data)
    }

    /// The whole batch (writes, and deletions as `None` rows) is checked against the cap, and every blob it gains
    /// against the stored bytes, under the index lock, before any row is written. The rows are then written
    /// or unlinked with a rollback (ADR-0184): an error leaves every row, the listing and the owner counts as they
    /// were, or returns [`BatchTorn`] when the rollback itself failed. The batch's references net out across
    /// its rows.
    fn batch_ops(&self, writes: &[(&str, Option<&Attrs>)]) -> io::Result<()> {
        if writes.is_empty() {
            return Ok(());
        }
        let rows = final_rows(writes);
        let deletes = rows.iter().any(|(_, a)| a.is_none());
        self.load_index_in_worker();
        // A batch that moves no count, no blob and no charge, and adds no index entry, needs no index
        // lock (as `put_row`).
        {
            let _shared = self.index_lock_shared().map_err(refused_before_write)?;
            let prelim = self.batch_moves(writes);
            if !deletes && prelim.iter().all(|(o, n)| o == n) && writes.iter().all(|(k, _)| self.listed_row(k)) {
                return self.write_batch_rows(&rows, || Ok(()));
            }
        }
        let _guard = self.index_lock().map_err(refused_before_write)?;
        // A damaged index refuses the whole batch before any count or state file is written.
        self.index_for_write()?;
        let moves = self.batch_moves(writes);
        let deltas = owner_charge_deltas(moves.iter().map(|(o, n)| (o.charged(), n.charged())));
        let net = blob_deltas(moves.iter().map(|(o, n)| (o.blob.as_deref(), n.blob.as_deref())));
        // A fault before any row is written leaves nothing in place: the batch is refused as one that was put back.
        let mut before = None;
        if !deltas.is_empty() {
            let counts = self.counts_locked().map_err(refused_before_write)?;
            check_owner_caps(self.object_cap, self.storage_cap, &deltas, |o| counts.tally(o))?;
            before = Some(counts);
        }
        // A blob a path ends the batch with, and did not hold before it, must have its bytes.
        let mut first: HashMap<&str, Option<&str>> = HashMap::new();
        let mut last: HashMap<&str, Option<&str>> = HashMap::new();
        for ((key, _), (old, new)) in writes.iter().zip(&moves) {
            first.entry(*key).or_insert(old.blob.as_deref());
            last.insert(*key, new.blob.as_deref());
        }
        self.require_blob_bytes(last.iter().filter_map(|(k, fin)| fin.filter(|f| first[k] != Some(*f))))
            .map_err(refused_before_write)?;
        let (rises, falls) = split_rises_falls(deltas);
        if let (Some(snapshot), false) = (before.as_ref(), rises.is_empty()) {
            let mut counts = snapshot.clone();
            apply_owner_deltas(&mut counts, &rises);
            self.write_counts(&counts).map_err(refused_before_write)?;
        }
        let prior = match self.add_refs_locked(&net) {
            Ok(p) => p,
            Err(e) => {
                if let (Some(b), false) = (before.as_ref(), rises.is_empty()) {
                    let _ = self.write_counts(b);
                }
                return Err(refused_before_write(e));
            }
        };
        // The one index record is the commit point when the batch creates or deletes a path.
        let named = |written: bool| -> Vec<&str> {
            rows.iter().filter(|(_, a)| a.is_some() == written).map(|(k, _)| *k).collect()
        };
        let (add, del) = (named(true), named(false));
        let result = self.write_batch_rows(&rows, || self.index_record(Change { add: &add, del: &del }));
        if let Err(e) = result {
            // A batch put back whole gives back the references it raised; one in doubt leaves them high,
            // never low, until the next rebuild.
            if is_batch_rolled_back(&e) {
                self.put_back_refs(prior);
            }
            if let Some(b) = &before {
                // A batch that put its rows back restores the counts it read; one that could not may have
                // left any row, so the counts are rebuilt from what is there.
                let restored = if is_batch_rolled_back(&e) {
                    self.write_counts(b)
                } else {
                    Err(io::Error::other("rows in doubt"))
                };
                if restored.is_err() {
                    if let Err(re) = self.recount_locked() {
                        tracing::warn!(
                            target: crate::telemetry::facade::TARGET_STORE,
                            "warning: the owner counts could not be restored after a refused batch: {re}"
                        );
                    }
                }
            }
            return Err(e);
        }
        drop(prior);
        // The rows have landed: a fault past this point leaves a count too high, which the boot rebuild
        // repairs, and answering an error would report a write that is in place.
        self.drop_refs_locked(&net);
        // With no falls the image written before the rows is already final.
        if let Some(mut counts) = before.filter(|_| !falls.is_empty()) {
            apply_owner_deltas(&mut counts, &rises);
            apply_owner_deltas(&mut counts, &falls);
            self.write_landed_counts(&counts);
        }
        drop(_guard);
        self.maybe_fold();
        Ok(())
    }
    /// Write the final row of each key of a batch, then run `publish` (the index write, the commit point when
    /// the batch creates or deletes a path); on any failure put every row back (ADR-0184). Each existing row is first hard-linked
    /// to a shadow in `state/` (a temp-shaped name, so the boot sweep removes one a crash leaves): the write
    /// renames a new file over the target, so the shadow keeps the old bytes, and putting it back is a rename,
    /// which needs no free blocks. The caller holds the index lock and every key's write lock.
    fn write_batch_rows(
        &self,
        rows: &[(&str, Option<&Attrs>)],
        publish: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let rolled_back = |e: io::Error| {
            io::Error::new(
                e.kind(),
                BatchRolledBack(format!("the filesystem batch was refused and nothing of it was kept: {e}")),
            )
        };
        let mut data = Vec::with_capacity(rows.len());
        for (_, attrs) in rows {
            data.push(match attrs {
                Some(a) => Some(serde_json::to_vec(a).map_err(|e| rolled_back(io::Error::other(e)))?),
                None => None,
            });
        }
        let mut shadows: Vec<Option<PathBuf>> = Vec::with_capacity(rows.len());
        for (key, _) in rows {
            match link_shadow(&self.state_path(key)) {
                Ok(shadow) => shadows.push(shadow),
                Err(e) => {
                    for shadow in shadows.iter().flatten() {
                        let _ = fs::remove_file(shadow);
                    }
                    return Err(rolled_back(e));
                }
            }
        }
        let mut written = 0;
        let mut failure = None;
        // Set once shared state is unlinked: that is made durable before the object's row goes, so a crash never
        // leaves the value without its object.
        let mut unsynced_shared = false;
        for (((key, _), bytes), shadow) in rows.iter().zip(&data).zip(&shadows) {
            let deletes_shared = bytes.is_none() && key.starts_with("@shared/");
            if bytes.is_none() && !deletes_shared && unsynced_shared {
                if let Err(e) = sync_dir(&self.state_dir) {
                    failure = Some(e);
                    break;
                }
                unsynced_shared = false;
            }
            if let Err(e) = self.batch_apply_state(key, bytes.as_deref()) {
                failure = Some(e);
                break;
            }
            unsynced_shared |= deletes_shared && shadow.is_some();
            written += 1;
            if written == 1 {
                test_pause("RESTACT_TEST_FS_BATCH_PAUSE_DIR");
            }
        }
        if failure.is_none() && unsynced_shared {
            failure = sync_dir(&self.state_dir).err();
        }
        if failure.is_none() {
            failure = publish().err();
        }
        let Some(cause) = failure else {
            for shadow in shadows.iter().flatten() {
                let _ = fs::remove_file(shadow);
            }
            return Ok(());
        };
        // A key still holding its old file leaks at most its shadow; a written key that cannot be put back
        // is torn, and the shadow that holds its old row is the only copy.
        let mut stuck: Vec<(&str, Option<&Path>)> = Vec::new();
        // In reverse, so an object's row is back, and durable, before its shared state is; where the row cannot be put
        // back, the shared state stays removed.
        let mut unsynced_row = false;
        for (i, ((key, attrs), shadow)) in rows.iter().zip(&shadows).enumerate().rev() {
            let target = self.state_path(key);
            let removed_row = attrs.is_none() && i < written && shadow.is_some();
            if let (true, Some(def)) = (removed_row, key.strip_prefix("@shared/")) {
                let orphaned = stuck
                    .iter()
                    .any(|(k, _)| def.strip_prefix(*k).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')));
                if orphaned || (unsynced_row && sync_dir(&self.state_dir).is_err()) {
                    stuck.push((key, shadow.as_deref()));
                    continue;
                }
                unsynced_row = false;
            } else if removed_row {
                unsynced_row = true;
            }
            let undone = match shadow {
                Some(shadow) if i >= written => {
                    if let Err(e) = self.remove_unwritten_shadow(shadow) {
                        let name = shadow.file_name().and_then(|n| n.to_str()).unwrap_or("?");
                        tracing::warn!(
                            target: crate::telemetry::facade::TARGET_STORE,
                            "warning: a refused filesystem batch left the temp file {} in state/ ({e}); the boot sweep removes it",
                            crate::egress::escape_field(name)
                        );
                    }
                    Ok(())
                }
                Some(shadow) => self.restore_shadow(shadow, &target),
                None if i >= written => Ok(()),
                None => match fs::remove_file(&target) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                    other => other,
                },
            };
            if undone.is_err() {
                stuck.push((key, shadow.as_deref()));
            }
        }
        if let Ok(d) = fs::File::open(&self.state_dir) {
            let _ = d.sync_all();
        }
        if stuck.is_empty() {
            // The rows are back, but the batch's index record may still be in the log.
            if object_log::is_append_in_doubt(&cause) {
                let hidden: Vec<_> = rows
                    .iter()
                    .filter(|(_, a)| a.is_none())
                    .map(|(k, _)| crate::egress::escape_field(k).into_owned())
                    .collect();
                if !hidden.is_empty() {
                    tracing::error!(
                        target: crate::telemetry::facade::TARGET_STORE,
                        "error: a refused filesystem batch put its rows back, but its index record may still apply; \
                         these objects may be stored yet missing from listings until their next write: {} ({cause})",
                        hidden.join(", ")
                    );
                }
                return Err(io::Error::new(
                    cause.kind(),
                    BatchTorn(format!("the filesystem batch failed and its index record is in doubt: {cause}")),
                ));
            }
            return Err(rolled_back(cause));
        }
        let names: Vec<_> = stuck.iter().map(|(k, _)| crate::egress::escape_field(k).into_owned()).collect();
        let kept: Vec<_> = stuck
            .iter()
            .filter_map(|(_, s)| s.and_then(|s| s.file_name()).and_then(|n| n.to_str()))
            .map(|n| crate::egress::escape_field(n).into_owned())
            .collect();
        tracing::error!(
            target: crate::telemetry::facade::TARGET_STORE,
            "error: a refused filesystem batch could not be rolled back; these objects may hold the batch's values: {}; \
             the old row of each is kept in state/ as: {}; recover it from there before a restart, which removes these temp files ({cause})",
            names.join(", "),
            kept.join(", ")
        );
        Err(io::Error::new(
            cause.kind(),
            BatchTorn(format!(
                "the filesystem batch failed and {} object(s) could not be put back: {cause}",
                stuck.len()
            )),
        ))
    }

    /// Remove the shadow of a row the refused batch never wrote.
    fn remove_unwritten_shadow(&self, shadow: &Path) -> io::Result<()> {
        #[cfg(test)]
        if self.fail_shadow_unlink.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(io::Error::other("injected shadow unlink failure"));
        }
        fs::remove_file(shadow)
    }

    /// Rename `shadow` back over `target` (the rollback of one written row).
    fn restore_shadow(&self, shadow: &Path, target: &Path) -> io::Result<()> {
        #[cfg(test)]
        if self.fail_undo.load(std::sync::atomic::Ordering::Relaxed)
            || self.fail_undo_for.lock_safe().as_deref().is_some_and(|p| self.state_path(p) == target)
        {
            return Err(io::Error::other("injected rollback failure"));
        }
        fs::rename(shadow, target)
    }

    /// The (old, new) row key of every write of a batch, applied in order (a path may repeat); a deletion's
    /// new row holds nothing.
    fn batch_moves(&self, writes: &[(&str, Option<&Attrs>)]) -> Vec<(RowKey, RowKey)> {
        let mut seen: HashMap<&str, RowKey> = HashMap::new();
        let mut moves = Vec::with_capacity(writes.len());
        for (key, attrs) in writes {
            let old = match seen.get(key) {
                Some(o) => o.clone(),
                None => self.stored_row_key(key),
            };
            let new = attrs.map(RowKey::of).unwrap_or_default();
            seen.insert(key, new.clone());
            moves.push((old, new));
        }
        moves
    }

    /// Delete every temp file in `blobs/`: a writer killed inside `write_atomic` leaves one that no row,
    /// pin or reclaim names. Boot only, where the data-dir lock means no writer is running. They are not
    /// blobs, so they are not counted in what a pass reclaims.
    fn remove_blob_temp_files(&self) -> io::Result<()> {
        let mut removed = 0u64;
        for entry in fs::read_dir(&self.blobs_dir)? {
            let entry = entry?;
            if entry.file_name().to_str().is_some_and(|n| n.ends_with(".tmp")) && remove_leftover_temp(&entry.path()) {
                removed += 1;
            }
        }
        if removed > 0 {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE,
                "warning: removed {removed} half-written blob file(s) left by an interrupted writer"
            );
        }
        Ok(())
    }

    fn blob_path(&self, sha256: &str) -> PathBuf {
        self.blobs_dir.join(format!("{sha256}.wasm"))
    }

    fn state_path(&self, object_path: &str) -> PathBuf {
        let mut name = sha256_hex(object_path.as_bytes());
        name.push_str(".json");
        self.state_dir.join(name)
    }

    fn write_regs(&self, map: &HashMap<String, RegistrationRecord>) -> io::Result<()> {
        let mut recs: Vec<&RegistrationRecord> = map.values().collect();
        recs.sort_by(|a, b| a.id.cmp(&b.id));
        let data = serde_json::to_vec_pretty(&recs).map_err(io::Error::other)?;
        write_atomic(&self.regs_path, &data)
    }

    fn write_grants(&self, map: &HashMap<String, GrantRecord>) -> io::Result<()> {
        let mut recs: Vec<&GrantRecord> = map.values().collect();
        recs.sort_by(|a, b| a.id.cmp(&b.id));
        let data = serde_json::to_vec_pretty(&recs).map_err(io::Error::other)?;
        write_atomic(&self.grants_path, &data)
    }

    fn write_manifest(&self, map: &HashMap<String, DeploymentRecord>) -> io::Result<()> {
        let mut recs: Vec<&DeploymentRecord> = map.values().collect();
        recs.sort_by(|a, b| a.route.cmp(&b.route));
        let data = serde_json::to_vec_pretty(&recs).map_err(io::Error::other)?;
        write_atomic(&self.manifest_path, &data)
    }
}

impl Store for FsStore {
    fn put_blob(&self, sha256: &str, bytes: &[u8]) -> io::Result<()> {
        // Mark the blob as code first, under the per-blob lock: a reclaim that comes later sees the flag,
        // and one that came earlier has deleted the bytes, which are then written again below.
        {
            let _guard = self.index_lock()?;
            let mut meta = self.read_meta(sha256)?.unwrap_or_default();
            if !meta.code {
                meta.code = true;
                self.write_meta(sha256, &meta)?;
            }
        }
        let path = self.blob_path(sha256);
        if path.exists() {
            return Ok(()); // content-addressed: identical bytes, write once
        }
        write_atomic(&path, bytes)
    }
    fn repair_code_blob(&self, sha256: &str, bytes: &[u8]) -> io::Result<()> {
        if blob_is_damaged(self, sha256, bytes)? {
            write_atomic(&self.blob_path(sha256), bytes)?; // a planted link is replaced, not followed
        }
        Ok(())
    }
    fn put_data_blob(&self, sha256: &str, bytes: &[u8], pin: &BlobPin) -> io::Result<()> {
        let path = self.blob_path(sha256);
        let stored = {
            // Pin before the bytes, under the per-blob lock. From here until the pin is released no
            // reclaim can delete them, so they may be checked and written after the lock is let go.
            let _guard = self.index_lock()?;
            let mut meta = self.read_meta(sha256)?.unwrap_or_default();
            meta.pins.insert((pin.scope.clone(), pin.tree.clone()));
            // The index first: an entry without a pin is harmless, a pin without an entry would leak.
            self.index_pin(&pin.scope, sha256)?;
            self.write_meta(sha256, &meta)?;
            self.pin_index
                .lock_safe()
                .entry((pin.scope.clone(), pin.tree.clone()))
                .or_default()
                .insert(sha256.to_string());
            #[cfg(test)]
            self.blob_gc_hooks.fire_after_pin();
            path.is_file()
        };
        if stored && !blob_is_damaged(self, sha256, bytes)? {
            return Ok(());
        }
        write_atomic(&path, bytes) // a planted link is replaced, not followed
    }
    fn discard_writer_temp(&self, pid: u32) -> io::Result<()> {
        // Only this host's workers write into `blobs/` and the root. If the pid was reused by one that is
        // writing, it loses its rename and reports an error: no file is corrupted.
        let in_blobs = remove_writer_temp(&self.blobs_dir, pid, |stem| stem.ends_with(".wasm"));
        let in_root = remove_writer_temp(self.root_dir(), pid, |_| true);
        in_blobs.and(in_root).and(self.sweep_locked_dirs())
    }
    fn release_blob_pins(&self, scope: &str, tree: Option<&str>) -> io::Result<Reclaimed> {
        let held: BTreeSet<String> = match tree {
            Some(t) => {
                let held = self.pin_index.lock_safe().remove(&(scope.to_string(), t.to_string()));
                match held {
                    Some(h) => h,
                    None => return Ok(Reclaimed::default()),
                }
            }
            // A scope also holds the pins a worker took through its own handle, which only the
            // on-disk index knows. A scope that wrote no blob has no directory.
            None => {
                self.pin_index.lock_safe().retain(|(s, _), _| s != scope);
                match fs::read_dir(self.pin_scope_dir(scope)) {
                    Ok(rd) => {
                        let mut held = BTreeSet::new();
                        for entry in rd {
                            if let Some(sha) = entry?.file_name().to_str() {
                                held.insert(sha.to_string());
                            }
                        }
                        held
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Reclaimed::default()),
                    Err(e) => return Err(e),
                }
            }
        };
        let _guard = self.index_lock()?;
        let mut freed = Reclaimed::default();
        let mut first_err = None;
        for sha in held {
            let mut step = || -> io::Result<()> {
                let Some(mut m) = self.read_meta(&sha)? else {
                    self.unindex_pin(scope, &sha);
                    return Ok(());
                };
                #[cfg(test)]
                self.blob_gc_hooks.kill_at(ReleaseKillPoint::BeforeUnpin)?;
                let changed = m.unpin(scope, tree);
                // The meta (or the reclaim) goes before the index entry, so a death between them leaves an
                // entry the parent's release visits and clears, never a pinned meta nothing points at.
                if changed {
                    if m.reclaimable() {
                        self.reclaim_locked(&sha, &m, &mut freed)?;
                    } else {
                        self.write_meta(&sha, &m)?;
                    }
                }
                #[cfg(test)]
                self.blob_gc_hooks.kill_at(ReleaseKillPoint::AfterMetaStep)?;
                if !m.pins.iter().any(|(s, _)| s == scope) {
                    self.unindex_pin(scope, &sha);
                }
                Ok(())
            };
            if let Err(e) = step() {
                first_err.get_or_insert(e);
            }
        }
        crate::telemetry::facade::record_blob_reclaimed(
            "fs",
            crate::telemetry::facade::BlobReclaimPath::Release,
            &freed,
        );
        match first_err {
            Some(e) => Err(e),
            None => Ok(freed),
        }
    }
    fn recount_blob_refs(&self) -> io::Result<()> {
        let _guard = self.index_lock()?;
        self.rebuild_derived_locked(false, true, false)
    }
    fn reclaim_unreferenced_blobs(&self) -> io::Result<Reclaimed> {
        let mut freed = Reclaimed::default();
        self.remove_blob_temp_files()?;
        if self.rebuild_incomplete.load(std::sync::atomic::Ordering::Relaxed) {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE,
                "warning: a state file could not be read at boot, so no unreferenced blob is deleted"
            );
            return Ok(freed);
        }
        let _guard = self.index_lock()?;
        for entry in fs::read_dir(&self.blobs_dir)? {
            let name = entry?.file_name();
            let Some(sha) = name.to_str().and_then(|n| n.strip_suffix(".wasm")) else { continue };
            // No meta after the rebuild means no row and no deployment names it.
            let meta = self.read_meta(sha)?.unwrap_or_default();
            self.reclaim_locked(sha, &meta, &mut freed)?;
        }
        crate::telemetry::facade::record_blob_reclaimed("fs", crate::telemetry::facade::BlobReclaimPath::Boot, &freed);
        Ok(freed)
    }
    fn get_blob_bounded(&self, sha256: &str, max: u64) -> io::Result<BlobRead> {
        use std::os::unix::fs::OpenOptionsExt;
        // Opened without following a link or waiting on a special file, and sized from the open descriptor, so a
        // file swapped after this check is the one measured; the read itself is capped too, for one that grows.
        let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32;
        let file = match fs::OpenOptions::new().read(true).custom_flags(flags).open(self.blob_path(sha256)) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BlobRead::Missing),
            // Nothing in the store links a blob name, so a link here was planted.
            Err(e) if e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => {
                return Err(blob_integrity_error(format!("blob {sha256} is a link, not a stored file")));
            }
            Err(e) => return Err(e),
        };
        let md = file.metadata()?;
        if !md.is_file() {
            return Err(blob_integrity_error(format!("blob {sha256} is not a regular file")));
        }
        // A file that grew past its fstat size reports `max + 1`, "at least".
        let Some(bytes) = read_within(file, md.len(), max)? else {
            return Ok(BlobRead::TooLarge { len: md.len().max(max.saturating_add(1)) });
        };
        let actual = sha256_hex(&bytes);
        if actual != sha256 {
            return Err(blob_integrity_error(format!(
                "blob {sha256} failed content-address verification (on-disk hash {actual})"
            )));
        }
        Ok(BlobRead::Found(bytes))
    }
    fn put_deployment(&self, rec: &DeploymentRecord) -> io::Result<()> {
        let mut map = self.manifest.lock_safe();
        // F-2 (2026-09-24) tamper/corruption tripwire: re-read and parse the
        // on-disk manifest before writing. This does NOT feed `map` — the
        // in-memory cache (loaded at `open`, kept live by every prior
        // put/delete) stays the sole source of the content this call writes;
        // the re-read exists only to refuse a write that would otherwise
        // silently clobber a manifest corrupted since `open` (external edit,
        // disk corruption, a concurrent process) with no error and no trace.
        // Checked BEFORE mutating `map` so a refusal leaves the in-memory
        // cache exactly as it was — never insert-then-fail-to-persist.
        read_manifest_or_refuse::<DeploymentRecord>(&self.manifest_path, "deployments")?;
        // Write first, cache after: a refused write must never leave the cache
        // holding a record the disk does not (the F-2 cache-coherence rule).
        let mut next = map.clone();
        next.insert(rec.route.clone(), rec.clone());
        self.write_manifest(&next)?;
        *map = next;
        Ok(())
    }
    fn deployments(&self) -> io::Result<Vec<DeploymentRecord>> {
        // Sorted by route: a deterministic order so the rebuilt registry is
        // reproducible across restarts and isolation workers (a HashMap iterates
        // in a per-process-random order).
        let mut v: Vec<DeploymentRecord> = self.manifest.lock_safe().values().cloned().collect();
        v.sort_by(|a, b| a.route.cmp(&b.route));
        Ok(v)
    }
    fn deployment(&self, route: &str) -> io::Result<Option<DeploymentRecord>> {
        Ok(self.manifest.lock_safe().get(route).cloned())
    }
    fn deployments_where(&self, keep: &dyn Fn(&str) -> bool) -> io::Result<Vec<DeploymentRecord>> {
        let mut v: Vec<DeploymentRecord> =
            self.manifest.lock_safe().values().filter(|r| keep(&r.route)).cloned().collect();
        v.sort_by(|a, b| a.route.cmp(&b.route));
        Ok(v)
    }
    fn delete_deployment(&self, route: &str) -> io::Result<()> {
        let mut map = self.manifest.lock_safe();
        if !map.contains_key(route) {
            return Ok(()); // no-op: nothing would be written, so no tripwire needed
        }
        // Same tripwire as `put_deployment`, checked before removing from `map`.
        read_manifest_or_refuse::<DeploymentRecord>(&self.manifest_path, "deployments")?;
        let mut next = map.clone();
        next.remove(route);
        self.write_manifest(&next)?;
        *map = next;
        Ok(())
    }
    fn put_registration(&self, rec: &RegistrationRecord) -> io::Result<()> {
        let mut map = self.loaded_regs()?;
        // Same tripwire as `put_deployment` — `registrations.json` has the
        // identical whole-file-manifest shape and the identical risk (F-2).
        read_manifest_or_refuse::<RegistrationRecord>(&self.regs_path, "registrations")?;
        // Write first, cache after (restact#280): a failed manifest write must never leave
        // the cache holding a record the disk does not.
        let mut next = map.clone();
        next.insert(rec.id.clone(), rec.clone());
        self.write_regs(&next)?;
        *map = next;
        Ok(())
    }
    fn create_registration(&self, rec: &RegistrationRecord, _cap: usize) -> io::Result<bool> {
        self.put_registration(rec).map(|()| true)
    }
    fn registrations(&self) -> io::Result<Vec<RegistrationRecord>> {
        let mut v: Vec<RegistrationRecord> = self.loaded_regs()?.values().cloned().collect();
        v.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(v)
    }
    fn registration_present_shared(&self, _id: &str) -> io::Result<Option<bool>> {
        Ok(None)
    }
    fn delete_registration(&self, id: &str) -> io::Result<()> {
        let mut map = self.loaded_regs()?;
        if !map.contains_key(id) {
            return Ok(());
        }
        read_manifest_or_refuse::<RegistrationRecord>(&self.regs_path, "registrations")?;
        let mut next = map.clone();
        next.remove(id);
        self.write_regs(&next)?;
        *map = next;
        Ok(())
    }
    fn put_grant(&self, rec: &GrantRecord) -> io::Result<()> {
        let mut map = self.loaded_grants()?;
        // Same tripwire as `put_registration` — `grants.json` is the same
        // whole-file manifest shape.
        read_manifest_or_refuse::<GrantRecord>(&self.grants_path, "grants")?;
        // Write first, cache after: a refused write must never leave the cache
        // holding a grant the disk does not (the F-2 cache-coherence rule).
        let mut next = map.clone();
        next.insert(rec.id.clone(), rec.clone());
        self.write_grants(&next)?;
        *map = next;
        Ok(())
    }
    fn create_grant_record(
        &self,
        rec: &GrantRecord,
        now: u64,
        prune_limit: usize,
        cap: usize,
    ) -> io::Result<Option<usize>> {
        let mut map = self.loaded_grants()?;
        let live = map.values().filter(|g| g.subject == rec.subject && g.is_live(now)).count();
        if live >= cap {
            return Ok(None);
        }
        read_manifest_or_refuse::<GrantRecord>(&self.grants_path, "grants")?;
        let dead = expired_grant_ids(map.values(), &rec.subject, &rec.id, now, prune_limit);
        let mut next = map.clone();
        for id in &dead {
            next.remove(id);
        }
        next.insert(rec.id.clone(), rec.clone());
        // ONE whole-file rewrite, exactly as a plain `put_grant` costs.
        self.write_grants(&next)?;
        *map = next;
        Ok(Some(dead.len()))
    }
    fn record_exchange(
        &self,
        id: &str,
        now: u64,
        rotation: Option<&SecretRotation>,
    ) -> io::Result<Option<GrantRecord>> {
        // The check and the write happen under the same lock `delete_grant` takes.
        let mut map = self.loaded_grants()?;
        if !map.contains_key(id) {
            return Ok(None);
        }
        read_manifest_or_refuse::<GrantRecord>(&self.grants_path, "grants")?;
        let mut next = map.clone();
        let Some(g) = next.get_mut(id) else {
            return Ok(None);
        };
        if !g.apply_exchange(now, rotation) {
            return Ok(None);
        }
        let out = g.clone();
        self.write_grants(&next)?;
        *map = next;
        Ok(Some(out))
    }
    fn consume_client_code(&self, code_hash: &str) -> io::Result<Option<GrantRecord>> {
        let mut map = self.loaded_grants()?;
        let Some(id) =
            map.values().find(|g| g.pending_code.as_ref().is_some_and(|c| c.hash == code_hash)).map(|g| g.id.clone())
        else {
            return Ok(None);
        };
        read_manifest_or_refuse::<GrantRecord>(&self.grants_path, "grants")?;
        let mut next = map.clone();
        let Some(g) = next.get_mut(&id) else {
            return Ok(None);
        };
        let before = g.clone();
        g.pending_code = None;
        self.write_grants(&next)?;
        *map = next;
        Ok(Some(before))
    }
    fn set_initial_secret(&self, id: &str, now: u64, secret_hash: &str) -> io::Result<bool> {
        let mut map = self.loaded_grants()?;
        if !map.contains_key(id) {
            return Ok(false);
        }
        read_manifest_or_refuse::<GrantRecord>(&self.grants_path, "grants")?;
        let mut next = map.clone();
        let Some(g) = next.get_mut(id) else {
            return Ok(false);
        };
        if !g.apply_initial_secret(now, secret_hash) {
            return Ok(false);
        }
        self.write_grants(&next)?;
        *map = next;
        Ok(true)
    }
    fn grant(&self, id: &str) -> io::Result<Option<GrantRecord>> {
        Ok(self.loaded_grants()?.get(id).cloned())
    }
    fn delete_all_grants(&self) -> io::Result<()> {
        let mut map = self.loaded_grants()?;
        read_manifest_or_refuse::<GrantRecord>(&self.grants_path, "grants")?;
        let next = HashMap::new();
        self.write_grants(&next)?;
        *map = next;
        Ok(())
    }
    fn patch_grant_fields(
        &self,
        id: &str,
        subject: &str,
        now: u64,
        patch: &GrantPatch,
    ) -> io::Result<Option<GrantRecord>> {
        let mut map = self.loaded_grants()?;
        if !map.get(id).is_some_and(|g| g.subject == subject && g.is_live(now)) {
            return Ok(None);
        }
        read_manifest_or_refuse::<GrantRecord>(&self.grants_path, "grants")?;
        let mut next = map.clone();
        let Some(g) = next.get_mut(id) else {
            return Ok(None);
        };
        patch.apply(g);
        let out = g.clone();
        self.write_grants(&next)?;
        *map = next;
        Ok(Some(out))
    }
    fn grants(&self) -> io::Result<Vec<GrantRecord>> {
        let mut v: Vec<GrantRecord> = self.loaded_grants()?.values().cloned().collect();
        v.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(v)
    }
    fn delete_grant(&self, id: &str) -> io::Result<()> {
        let mut map = self.loaded_grants()?;
        if !map.contains_key(id) {
            return Ok(());
        }
        read_manifest_or_refuse::<GrantRecord>(&self.grants_path, "grants")?;
        let mut next = map.clone();
        next.remove(id);
        self.write_grants(&next)?;
        *map = next;
        Ok(())
    }
    fn label(&self) -> &'static str {
        "filesystem (durable)"
    }
    fn backend_tag(&self) -> &'static str {
        "fs"
    }
    fn get_attrs(&self, object_path: &str) -> io::Result<Attrs> {
        Ok(self.read_state(object_path)?.unwrap_or_default())
    }
    fn get_rule(&self, object_path: &str) -> io::Result<Attrs> {
        self.rule_files.read(object_path, &self.state_path(object_path), |data| Ok(rule_of(&self.parse_state(data)?)))
    }
    fn put_attrs(&self, object_path: &str, attrs: &Attrs) -> io::Result<()> {
        self.put_row(object_path, attrs, true)
    }
    fn put_attrs_owner_move(&self, object_path: &str, attrs: &Attrs) -> io::Result<()> {
        self.put_row(object_path, attrs, false)
    }
    /// The whole batch is checked against the cap, and every blob it gains against the stored bytes,
    /// under the index lock, before any row is written. The rows are then written with a rollback
    /// (ADR-0184): an error leaves every row, the listing and the owner counts as they were, or returns
    /// [`BatchTorn`] when the rollback itself failed. The batch's references net out across its rows.
    fn put_attrs_batch(&self, writes: &[(String, Attrs)]) -> io::Result<()> {
        let ops: Vec<(&str, Option<&Attrs>)> = writes.iter().map(|(k, a)| (k.as_str(), Some(a))).collect();
        self.batch_ops(&ops)
    }
    /// The same batch with deletions: a deletion unlinks the state file (its shadow keeps the old row for the
    /// rollback), drops the path from the index in the batch's one record, and falls the owner's count,
    /// bytes and the blob reference as `delete_attrs` does.
    fn put_delete_batch(&self, writes: &[(String, Attrs)], deletes: &[String]) -> io::Result<()> {
        let ops: Vec<(&str, Option<&Attrs>)> = writes
            .iter()
            .map(|(k, a)| (k.as_str(), Some(a)))
            .chain(deletes.iter().map(|k| (k.as_str(), None)))
            .collect();
        self.batch_ops(&ops)
    }
    fn delete_attrs(&self, object_path: &str) -> io::Result<()> {
        self.load_index_in_worker();
        let _guard = self.index_lock()?;
        self.index_for_write()?; // a damaged index refuses before anything is removed
        let old = self.stored_row_key(object_path);
        // Read while the row is there: a rebuild after the unlink would leave it out, and the credit below would
        // then be given twice. Without the counts the credit is skipped, so a full disk never blocks a delete.
        let counts = old.owner.as_ref().and_then(|_| {
            self.counts_locked()
                .inspect_err(|e| {
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_STORE,
                        "warning: the owner counts could not be read for a delete: {e}"
                    )
                })
                .ok()
        });
        // Remove the per-object state file (a missing file is a no-op — the path
        // may have been indexed without data, or already deleted).
        match fs::remove_file(self.state_path(object_path)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        // Drop the blob's reference, then credit the row's owner, after the file is gone: a crash in
        // between leaves each count too high, never too low.
        self.drop_refs_locked(&blob_deltas([(old.blob.as_deref(), None)]));
        if let Some(mut counts) = counts {
            apply_owner_deltas(&mut counts, &owner_charge_deltas([(old.charged(), None)]));
            self.write_landed_counts(&counts);
        }
        // The state filename is a hash of the path, so without this record the path would stay listed.
        let unlisted = self.index_record(Change::del(&[object_path]));
        drop(_guard);
        self.maybe_fold();
        unlisted
    }
    fn prepare_index(&self) {
        if self.worker {
            self.load_worker_index();
        }
    }
    fn object_cap(&self) -> Option<u64> {
        self.object_cap
    }
    fn storage_cap(&self) -> Option<u64> {
        self.storage_cap
    }
    fn owner_stored_bytes(&self, owner: &str) -> io::Result<u64> {
        Ok(self.owner_tally(owner)?.1)
    }
    fn owner_object_count(&self, owner: &str) -> io::Result<u64> {
        Ok(self.owner_tally(owner)?.0)
    }
    fn recount_owner_objects(&self) -> io::Result<()> {
        let _guard = self.index_lock()?;
        self.recount_locked().map(|_| ())
    }
    fn must_drop_at_exit(&self) -> bool {
        false
    }
    fn note_foreign_write(&self) {
        // A worker subprocess was reaped (ADR-0077 item 2): it may have written
        // this same `objects.log`, so the parent's view is retired. Cheap
        // and unconditional — one atomic increment, no filesystem call.
        self.bump_index_gen();
    }
    fn fold_if_due(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        if !self.folds {
            return;
        }
        if self.log_len() <= self.fold_above.load(Relaxed).max(self.fold_retry_above.load(Relaxed)) {
            return;
        }
        self.try_fold();
    }
    fn list_objects(&self) -> io::Result<Vec<String>> {
        // A completed isolation-worker write always bumps the stamp (see the comment above
        // `ObjectIndexFault`). Sorted.
        let index = self.index_for_read()?;
        let mut paths = Vec::with_capacity(index.len());
        paths.extend(index.iter().cloned());
        Ok(paths)
    }

    /// Ordered query over the sorted object index. A path-ordered
    /// (`order_by: None`) query RESUMES the scan directly from the cursor
    /// (ADR-0077, `query_path_ordered_resume`), so a paginated walk touches only
    /// each page's own window rather than re-scanning the whole prefix slice on
    /// every page. A property-ordered query still visits every candidate in the
    /// prefix's contiguous slice (`query_full_prefix_scan`; the documented
    /// O(collection) case — see `Store::query`'s doc comment). The index itself is
    /// served from the generation-stamped view rather than read on every call
    /// (ADR-0077 item 2) — see the comment above `ObjectIndexFault` for why
    /// that stays freshness-safe under process isolation. `finish_query` gives
    /// identical rows/ordering to every backend.
    fn query(&self, q: &Query) -> io::Result<(Vec<QueryRow>, Option<Cursor>)> {
        let index = self.index_for_read()?;
        query_over_index(&index, q, |p| self.get_attrs(p).map(Record::from))
    }
    fn page_keys(&self, q: &Query) -> io::Result<(Vec<PageKey>, Option<Cursor>)> {
        let index = self.index_for_read()?;
        let order = q.order_by.as_deref();
        let filter = q.predicate.as_ref().map(|(k, _)| k.as_str());
        keys_over_index(&index, q, |p| {
            let row = self.read_members(p, |n| order == Some(n) || filter == Some(n), None)?;
            Ok(Record::from(row.map(|(attrs, _)| attrs).unwrap_or_default()))
        })
    }
    fn load_rows(
        &self,
        paths: &[String],
        want: Want<'_>,
        max_bytes: usize,
        deadline: Option<std::time::Instant>,
    ) -> io::Result<(Vec<QueryRow>, usize)> {
        load_rows_by_path(paths, want, max_bytes, deadline, |p| {
            let row = match want {
                Want::All => self.read_state(p)?.map(|a| (a, LeftOut::default())),
                Want::Only { subject, .. } => self.read_members(p, |n| want.builds(n), nameable(subject))?,
            };
            Ok(row.map(|(attrs, left_out)| (Record::from(attrs), left_out)))
        })
    }
    fn ordered_query_scans_prefix(&self) -> bool {
        true
    }
    /// Serves the generation-stamped index, as `query` does; the helper runs on that snapshot with no
    /// lock held, and an unreadable index is an error, not an empty listing.
    fn object_children(
        &self,
        parent: &str,
        after: Option<&str>,
        limit: usize,
    ) -> io::Result<(Vec<String>, Option<String>)> {
        let index = self.index_for_read()?;
        Ok(children_over_index(&index, parent, after, limit))
    }
    /// Always catches up from disk, whatever the stamp says, so a commit by another process on the same
    /// directory is seen; refuses on an unreadable or damaged index instead of reading it as empty.
    fn probe_foreign_descendant(&self, prefix: &str, owner: Option<&str>, bound: usize) -> io::Result<Probe> {
        check_probe_prefix(prefix)?;
        check_probe_deadline()?;
        self.load_index_in_worker();
        let index = self.catch_up_unlocked(false)?;
        self.maybe_fold();
        probe_over_index(&index, prefix, owner, bound, |p| self.get_attrs(p).map(Record::from))
    }
    fn wipe_all(&self) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        // Hold every cache lock across the disk wipe so a concurrent write can't
        // interleave a half-wiped view back into a cache (the residual race with a
        // writer already past its lock is accepted and recorded in ADR-0047).
        let not_reset = |e| reset_error(false, e);
        let _index_guard = self.index_lock().map_err(not_reset)?;
        let aside = self.root_dir().join(WIPED_STATE_DIR);
        // Refusals come first: nothing in `state/` moves until they pass.
        let state_stands = stands_at(&self.state_dir).map_err(not_reset)?;
        // Renaming a link would move the link and leave the rows.
        if state_stands {
            if !fs::symlink_metadata(&self.state_dir).map_err(not_reset)?.is_dir() {
                return Err(not_reset(io::Error::other(STATE_DIR_RULE)));
            }
            refuse_directories(&self.state_dir).map_err(not_reset)?;
            // It becomes the leftover, which is emptied only on the store's own filesystem.
            refuse_other_filesystem(&self.state_dir).map_err(not_reset)?;
        }
        refuse_other_filesystem(&aside).map_err(not_reset)?;
        let left = fs::symlink_metadata(&aside).ok().filter(fs::Metadata::is_dir);
        // With no `state/` to rename, nothing else looks at the leftover before the first removal.
        if let Some(left) = left.as_ref().filter(|_| !state_stands) {
            refuse_unremovable(&aside, left.dev()).map_err(not_reset)?;
        }
        // Rows an earlier reset set aside may still be listed.
        let had_mark = stands_at(&aside).map_err(not_reset)?;
        // The new `state/` takes the bits of the old one, from wherever that stands.
        let perms = match state_stands {
            true => Some(fs::symlink_metadata(&self.state_dir).map_err(not_reset)?.permissions()),
            false => left.map(|m| m.permissions()),
        };
        let mut manifest = self.manifest.lock_safe();
        let mut regs = self.regs.lock_safe();
        let mut grants = self.grants.lock_safe();
        let mut view = self.index.lock_safe();
        // Disk first, caches after (restact#280): on error the caches are rebuilt from what is on disk, so
        // that a later write cannot complete a wipe that failed part-way.
        // Whether `state/` holds no row from before this reset. Such rows are never put back.
        let mut gone = false;
        let wiped = (|| -> io::Result<()> {
            if state_stands {
                self.set_rows_aside(&aside)?;
            }
            gone = true;
            self.clear_after_rows(&aside, perms)
        })();
        if let Err(e) = wiped {
            if let Ok(v) = read_manifest_or_refuse::<DeploymentRecord>(&self.manifest_path, "deployments") {
                *manifest = v.into_iter().map(|r| (r.route.clone(), r)).collect();
            }
            if let Ok(v) = read_regs(&self.regs_path) {
                *regs = v;
            }
            if let Ok(v) = read_grants(&self.grants_path) {
                *grants = v;
            }
            // The listing must not outlive rows that were set aside, by this call or an earlier one.
            if gone || had_mark {
                if let Err(e) = self.unlist_missing_rows() {
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_STORE,
                        "warning: cannot rewrite the object index after a failed reset ({e}); the next start does"
                    );
                }
            }
            // Unknown: the next read refills the view from disk, or refuses.
            *view = IndexView::default();
            self.bump_index_gen();
            // Listings need not wait for the recount, which takes the other locks itself.
            drop(view);
            drop((manifest, regs, grants));
            // Blob references follow the rows that left. Their pins go too, as in a completed wipe.
            let rebuilt = match gone {
                true => self.rebuild_derived_locked(true, true, false),
                false => self.recount_locked().map(drop),
            };
            if let Err(e) = rebuilt {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_STORE,
                    "warning: cannot rebuild the counts after a failed reset ({e}); the next start does"
                );
            }
            return Err(reset_error(gone, e));
        }
        manifest.clear();
        regs.clear();
        grants.clear();
        // The emptied log's thresholds are unknown until it is read.
        self.fold_above.store(0, std::sync::atomic::Ordering::Relaxed);
        self.fold_retry_above.store(0, std::sync::atomic::Ordering::Relaxed);
        // An emptied store must stop listing objects (ADR-0077 item 2).
        *view = IndexView { generation: Some(self.bump_index_gen()), ..IndexView::default() };
        Ok(())
    }
    fn page_token_key(&self, fresh: &[u8; 32]) -> io::Result<zeroize::Zeroizing<[u8; 32]>> {
        crate::keyfile::get_or_create(self.root_dir(), PAGE_TOKEN_KEY_FILE, fresh).map_err(io::Error::other)
    }
    fn load_page_token_key(&self) -> io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        crate::keyfile::read_if_present(self.root_dir(), PAGE_TOKEN_KEY_FILE).map_err(io::Error::other)
    }
    fn load_identity_key(&self) -> io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        crate::keyfile::read_if_present(self.identity_key_dir(), IDENTITY_KEY_FILE).map_err(io::Error::other)
    }
    fn put_identity_key(&self, key: &[u8; 32], replace: bool) -> io::Result<zeroize::Zeroizing<[u8; 32]>> {
        if replace {
            crate::keyfile::replace(self.identity_key_dir(), IDENTITY_KEY_FILE, key).map_err(io::Error::other)
        } else {
            crate::keyfile::get_or_create(self.identity_key_dir(), IDENTITY_KEY_FILE, key).map_err(io::Error::other)
        }
    }
    fn identity_key_id(&self) -> io::Result<Option<[u8; 32]>> {
        // No symlink followed and at most 33 octets read, so a planted file can neither redirect nor flood the read.
        let bad = || io::Error::other(format!("{IDENTITY_KEY_ID_FILE} is not 32 octets"));
        match crate::datadir_lock::open_regular(&self.root_dir().join(IDENTITY_KEY_ID_FILE)) {
            Ok(f) => {
                let mut b = Vec::new();
                io::Read::read_to_end(&mut io::Read::take(f, 33), &mut b)?;
                <[u8; 32]>::try_from(b.as_slice()).map(Some).map_err(|_| bad())
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    fn put_identity_key_id(&self, id: &[u8; 32]) -> io::Result<()> {
        write_atomic(&self.root_dir().join(IDENTITY_KEY_ID_FILE), id)
    }
    fn identity_mode(&self) -> io::Result<Option<crate::identity::IdentityMode>> {
        // Same bounded, no-symlink read as the key id: a planted file can neither redirect nor flood it.
        let bad = |why: &str| io::Error::new(io::ErrorKind::InvalidData, format!("{IDENTITY_MODE_FILE} {why}"));
        match crate::datadir_lock::open_regular(&self.root_dir().join(IDENTITY_MODE_FILE)) {
            Ok(f) => {
                let mut b = Vec::new();
                io::Read::read_to_end(&mut io::Read::take(f, 16), &mut b)?;
                let text = std::str::from_utf8(&b).map_err(|_| bad("is not UTF-8"))?;
                crate::identity::IdentityMode::parse(text).map(Some).ok_or_else(|| bad("is not `pairwise` or `real`"))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    fn put_identity_mode(&self, mode: crate::identity::IdentityMode) -> io::Result<()> {
        write_atomic(&self.root_dir().join(IDENTITY_MODE_FILE), format!("{}\n", mode.as_str()).as_bytes())
    }
    fn checkpoint(&self, dest: &Path) -> io::Result<()> {
        // The hold keeps every blob that the copied `state/` may name on disk until the copy ends.
        let _hold = self.begin_reclaim_hold()?;
        // Test hook (restact#551), on the live path only: park after `state/`, before `blobs/`.
        // The offline `checkpoint` and `restore` copies never reach it.
        let before = |p: &Path| {
            if p.file_name().is_none_or(|n| n != object_log::OBJECT_LOG_FILE) {
                return Ok(None);
            }
            // An append may replace a half-written tail; a copy running across it would join both versions.
            let shared = self.index_lock_shared()?;
            #[cfg(test)]
            if let Some(dir) = self.log_copy_pause_dir.lock_safe().take() {
                park_in(&dir);
            }
            Ok(Some(shared))
        };
        let root = open_store_root(self.root_dir())?;
        copy_snapshot_guarded(root, self.root_dir(), self.replay_log.as_deref(), dest, true, before, |p| {
            if p.file_name().is_some_and(|n| n == "state") {
                test_pause("RESTACT_TEST_CHECKPOINT_PAUSE_DIR");
                #[cfg(test)]
                if let Some(dir) = self.checkpoint_pause_dir.lock_safe().take() {
                    park_in(&dir);
                }
            }
        })
    }
}

/// A live checkpoint's reclaim hold (ADR-0151 D7). Dropping it removes the hold file and reclaims what the
/// hold deferred, so a failed copy clears it too.
struct ReclaimHold<'a> {
    store: &'a FsStore,
}

impl Drop for ReclaimHold<'_> {
    fn drop(&mut self) {
        let end = || -> io::Result<Reclaimed> {
            let _guard = self.store.index_lock()?;
            match fs::remove_file(self.store.reclaim_hold_path()) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            self.store.reclaim_deferred_locked()
        };
        if let Err(e) = end() {
            tracing::warn!(target: crate::telemetry::facade::TARGET_STORE, "warning: cannot end the blob reclaim hold: {e}");
        }
    }
}

/// The page-token key file in an `FsStore` root (ADR-0071 A4).
pub(crate) const PAGE_TOKEN_KEY_FILE: &str = "page-token.key";

/// The identity key and its id (ADR-0173 D3). The key is never a store artifact (a snapshot does not carry it) and
/// lives in the data directory beside `store/`; the id is a store artifact, and a store without it is still a store.
pub(crate) const IDENTITY_KEY_FILE: &str = "identity.key";
pub(crate) const IDENTITY_KEY_ID_FILE: &str = "identity.key-id";
/// The identity mode a store was written under: `pairwise` or `real` (ADR-0173 D3).
pub(crate) const IDENTITY_MODE_FILE: &str = "identity.mode";

/// The layout stamp's file name, and the layout this host reads (ADR-0048).
pub(crate) const FORMAT_FILE: &str = "format.json";
pub(crate) const STORE_FORMAT: &str = "restact-fsstore/3";

/// The data-dir subdirectory holding the filesystem store: the only data-dir path an isolation worker opens.
/// Anything only the parent uses (the data-dir lock, the webhook replay log, the identity key) stays beside it (#1512).
pub(crate) const STORE_SUBDIR: &str = "store";

/// The store root of the data directory `data_dir`.
pub(crate) fn fs_store_root(data_dir: &Path) -> PathBuf {
    data_dir.join(STORE_SUBDIR)
}

/// The top-level entries of the layout that kept the store's files directly in the data directory.
const TOP_LEVEL_STORE_ENTRIES: [&str; 5] = [FORMAT_FILE, "deployments.json", "objects.json", "state", "blobs"];

/// The refusal for a data directory holding the store's files at its top level (nothing migrates them),
/// or `None`; a top-level `format.json` already in this format means the data dir was set to `store/`.
pub(crate) fn old_layout_refusal(data_dir: &Path) -> Option<String> {
    let shown = one_line_path(data_dir);
    let stamp_is_current = fs::symlink_metadata(data_dir.join(FORMAT_FILE)).map(|m| m.is_file()).unwrap_or(false)
        && fs::read(data_dir.join(FORMAT_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .is_some_and(|v| v.get("format").and_then(|f| f.as_str()) == Some(STORE_FORMAT));
    if stamp_is_current {
        return Some(format!(
            "{shown} is a store directory ({FORMAT_FILE} naming {STORE_FORMAT} at its top level), not a data directory; set RESTACT_DATA_DIR to its parent, which keeps the store in {STORE_SUBDIR}/"
        ));
    }
    if !TOP_LEVEL_STORE_ENTRIES.iter().any(|n| fs::symlink_metadata(data_dir.join(n)).is_ok()) {
        return None;
    }
    Some(format!(
        "{shown} has the store's files at its top level ({FORMAT_FILE}, deployments.json, objects.json, state/ or blobs/), a data-directory layout this host does not read; it keeps the store in {STORE_SUBDIR}/ and reads {STORE_FORMAT}, and nothing migrates the old files, so start from a new data directory or restore a current snapshot into one"
    ))
}

/// A path that may not exist yet, made absolute and resolved through its deepest existing ancestor
/// (links and `..` included), without creating anything.
pub(crate) fn resolve_loose(path: &Path) -> PathBuf {
    let abs =
        if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(path) };
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = abs.as_path();
    loop {
        if let Ok(c) = fs::canonicalize(cur) {
            let mut out = c;
            for part in rest.iter().rev() {
                if part == ".." {
                    out.pop();
                } else if part != "." {
                    out.push(part);
                }
            }
            return out;
        }
        match (cur.file_name(), cur.parent()) {
            (Some(n), Some(p)) => {
                rest.push(n.to_os_string());
                cur = p;
            }
            _ => return abs,
        }
    }
}

/// Whether the resolved `path` is the store root of `data_dir` or anything inside it: a place an
/// isolation worker is granted, so a snapshot never goes there. Both are canonical; a `store/` that is
/// itself a link counts by its target too.
pub(crate) fn under_store_root(path: &Path, data_dir: &Path) -> bool {
    let root = fs_store_root(data_dir);
    path.starts_with(&root) || fs::canonicalize(&root).is_ok_and(|real| path.starts_with(real))
}

fn one_line_path(p: &Path) -> String {
    crate::datadir_lock::one_line(&p.display().to_string())
}

/// The store artifacts of a filesystem store root, and nothing else: what a snapshot carries, what
/// `wipe_all` empties and what `restactd restore` replaces (ADR-0125 D3). Everything else under the
/// root (`locks/`) is not a store artifact. `page-token.key` is not one either: a snapshot never
/// carries it (ADR-0071 A4) and only a restore moves it aside. The derived `object-counts.json` is
/// left out on purpose: the boot recount rebuilds it from the rows. The webhook replay log is a
/// snapshot artifact too but lives in the data directory, not here ([`WEBHOOK_REPLAY_LOG`]). The identity
/// key id and the identity mode are artifacts (ADR-0173 D3); the key itself is not, so a snapshot never carries it.
pub(crate) const STORE_ARTIFACTS: [&str; 9] = [
    "blobs",
    "state",
    "deployments.json",
    object_log::OBJECT_LOG_FILE,
    "registrations.json",
    "grants.json",
    IDENTITY_KEY_ID_FILE,
    IDENTITY_MODE_FILE,
    FORMAT_FILE,
];

/// Where `wipe_all` renames `state/` before removing it. Not an artifact: no snapshot carries it, and
/// nothing reads its rows.
const WIPED_STATE_DIR: &str = "state.wiped";

/// What a refused wipe tells the operator.
const STATE_DIR_RULE: &str = "the store's state/ must be an ordinary directory inside the store";

/// Make `state/` if it is missing. Beside a set-aside `state.wiped/` it takes that directory's permission bits.
fn ensure_state_dir(state: &Path, aside: &Path) -> io::Result<()> {
    // `state` is looked at first: once a wipe has renamed it away, `aside` stands until `state` is back.
    if !state.is_dir() {
        if let Some(old) = fs::symlink_metadata(aside).ok().filter(fs::Metadata::is_dir) {
            return create_dir_with(state, old.permissions());
        }
    }
    fs::create_dir_all(state)
}

/// Create `dir` under an existing parent with `perms`, never wider in between. An existing `dir` gets them too.
fn create_dir_with(dir: &Path, perms: fs::Permissions) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        // Only a directory counts. Anything else keeps its bits.
        Err(_) if !fs::symlink_metadata(dir)?.is_dir() => {
            return Err(io::Error::other(format!("{} is there and is not a directory", dir.display())));
        }
        _ => {}
    }
    fs::set_permissions(dir, perms)
}

/// Whether the store at `root` still holds what an interrupted wipe set aside.
pub(crate) fn wipe_unfinished(root: &Path) -> io::Result<bool> {
    stands_at(&root.join(WIPED_STATE_DIR))
}

#[cfg(test)]
thread_local! {
    /// Stands for a full disk: while a set-aside directory holds a file, a missing store directory cannot be made.
    pub(crate) static FULL_DISK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The one directory that reads as on another filesystem than the store root.
    pub(crate) static OTHER_DEVICE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Make a directory the store needs. A test can say the disk is full while `aside` holds a file.
fn make_store_dir(aside: &Path, dir: &Path) -> io::Result<()> {
    #[cfg(test)]
    if FULL_DISK.get() && !dir.is_dir() && fs::read_dir(aside).is_ok_and(|mut held| held.next().is_some()) {
        return Err(io::Error::other("test: the disk is full"));
    }
    let _ = aside;
    fs::create_dir_all(dir)
}

/// The device `path` is on. A test can say that one path is on another.
fn device_of(path: &Path, found: &fs::Metadata) -> u64 {
    #[cfg(test)]
    if OTHER_DEVICE.with(|other| other.borrow().as_deref() == Some(path)) {
        return u64::MAX;
    }
    let _ = path;
    std::os::unix::fs::MetadataExt::dev(found)
}

/// An error when `dir`, which holds something, is on another filesystem than the store root it is in: nothing is
/// removed through a mount. An empty one passes, so that it can be removed.
fn refuse_other_filesystem(dir: &Path) -> io::Result<()> {
    let found = match fs::symlink_metadata(dir) {
        Ok(found) if found.is_dir() => found,
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(cannot("read", dir, e)),
    };
    let Some(root) = dir.parent() else { return Ok(()) };
    let of_root = fs::metadata(root).map_err(|e| cannot("read", root, e))?;
    if device_of(dir, &found) == device_of(root, &of_root)
        || fs::read_dir(dir).map_err(|e| cannot("read", dir, e))?.next().is_none()
    {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "{} is on another filesystem than the store; unmount it, or put an ordinary directory in its place",
        dir.display()
    )))
}

/// Both outcomes: an error names everything that failed.
fn both(first: io::Result<()>, then: io::Result<()>) -> io::Result<()> {
    match (first, then) {
        (Err(a), Err(b)) => Err(io::Error::new(a.kind(), format!("{a}; {b}"))),
        (a, b) => a.and(b),
    }
}

/// A reset that failed after it had removed the objects, carried inside an `io::Error` so the caller tells it
/// apart by type, never by message text.
#[derive(Debug)]
struct ObjectsGone(String);

impl std::fmt::Display for ObjectsGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ObjectsGone {}

/// Whether `e` is a failed `wipe_all` that had already removed the objects.
pub(crate) fn objects_are_gone(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<ObjectsGone>())
}

/// A reset's error says whether the objects are still there.
fn reset_error(gone: bool, e: io::Error) -> io::Error {
    match gone {
        true => io::Error::new(e.kind(), ObjectsGone(format!("the objects are removed, but {e}"))),
        false => io::Error::new(e.kind(), format!("not reset: {e}")),
    }
}

/// `e`, saying what could not be done to `path`.
fn cannot(what: &str, path: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("cannot {what} {}: {e}", path.display()))
}

/// Empty the set-aside directory and keep it. Anything else standing at `path` is removed.
fn empty_set_aside(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    refuse_other_filesystem(path)?;
    let emptied = fs::symlink_metadata(path).and_then(|found| {
        if !found.is_dir() {
            return fs::remove_file(path);
        }
        // Every entry is looked at before the first is removed.
        refuse_unremovable(path, found.dev())?;
        for entry in fs::read_dir(path)? {
            fs::remove_file(entry?.path())?;
        }
        Ok(())
    });
    cannot_remove(path, emptied)
}

/// `path` being gone already is done; any other error names it.
fn cannot_remove(path: &Path, result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(cannot("remove", path, e)),
        _ => Ok(()),
    }
}

/// An error when `dir` holds a directory. A store keeps only files there, so no removal ever descends.
fn refuse_directories(dir: &Path) -> io::Result<()> {
    let entries =
        fs::read_dir(dir).map_err(|e| io::Error::new(e.kind(), format!("cannot read {}: {e}", dir.display())))?;
    for entry in entries {
        let entry = entry?;
        // The entry's own type: a link is not followed.
        if entry.file_type()?.is_dir() {
            return Err(io::Error::other(format!(
                "{} is a directory, and a store keeps only files there; unmount it or move it away",
                entry.path().display()
            )));
        }
    }
    Ok(())
}

/// An error when the set-aside `dir` (device `dev`) holds a directory or anything mounted from another filesystem.
fn refuse_unremovable(dir: &Path, dev: u64) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    refuse_directories(dir)?;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        // `DirEntry::metadata` follows no link.
        if entry.metadata()?.dev() != dev {
            return Err(io::Error::other(format!("{} is on another filesystem; unmount it", entry.path().display())));
        }
    }
    Ok(())
}

/// Whether anything, a dangling link included, stands at `path`.
fn stands_at(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// The webhook replay guard's append-only log (ADR-0161 D21), at the data-directory root: only the
/// parent opens it, so it stays out of the store a worker is granted. A reset never unlinks it: the
/// open guard appends to it, and forgetting accepted identities would reopen replay.
pub(crate) const WEBHOOK_REPLAY_LOG: &str = "webhook-replay.log";

/// Whether an artifact is a directory of content files (`blobs/`, `state/`).
pub(crate) fn is_dir_artifact(name: &str) -> bool {
    name == "blobs" || name == "state"
}

/// The artifacts of a store root in the order a live copy takes them: the index files first, then
/// `state/`, then `blobs/`. A writer stores a blob before the record that names it, so a snapshot copied in this
/// order never holds a manifest or object naming a blob it lacks. Pure: it names paths and touches nothing.
pub(crate) fn checkpoint_plan(root: &Path) -> Vec<PathBuf> {
    STORE_ARTIFACTS
        .iter()
        .filter(|n| !is_dir_artifact(n))
        .chain(["state", "blobs"].iter())
        .map(|n| root.join(n))
        .collect()
}

fn not_regular(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "{} is not a regular file or directory (a symlink, FIFO, socket or device); refusing to copy it",
            path.display()
        ),
    )
}

/// Refuse anything under `path` that is not a regular file or directory, without following links
/// or opening anything, so a FIFO cannot hang the copy.
fn ensure_regular_tree(path: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if meta.is_file() {
        return Ok(());
    }
    if !meta.is_dir() {
        return Err(not_regular(path));
    }
    for e in fs::read_dir(path)? {
        ensure_regular_tree(&e?.path())?;
    }
    Ok(())
}

/// Open `name` in the directory `parent` without following a link; `src` is its path for an error. A link that took its
/// place after the tree was checked is refused.
fn open_in(parent: BorrowedFd<'_>, name: &Path, src: &Path, flags: OFlags) -> io::Result<OwnedFd> {
    let flags = flags | OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match rustix::fs::openat(parent, name, flags, Mode::empty()) {
        // A link is `ELOOP`, or `ENOTDIR` where a directory is asked for.
        Err(Errno::LOOP | Errno::NOTDIR) => Err(not_regular(src)),
        opened => Ok(opened?),
    }
}

/// Open one regular file to copy. It is opened without blocking and the descriptor is `fstat`ed, so a file swapped for
/// a FIFO after the tree was checked is refused rather than waited on.
fn open_to_copy(parent: BorrowedFd<'_>, name: &Path, src: &Path) -> io::Result<fs::File> {
    let from = fs::File::from(open_in(parent, name, src, OFlags::NONBLOCK)?);
    if !from.metadata()?.is_file() {
        return Err(not_regular(src));
    }
    Ok(from)
}

/// Copy one file or directory. With `rows_may_go` (`state/` of a live store, where a request can delete a row at any
/// time) a file that is gone when it is opened is left out, as one deleted before the copy is; elsewhere it fails the
/// copy. A write's temp file is never copied: it is renamed or removed at any moment, and holds nothing committed. A
/// copy gets the process's default file mode (`0o666 & !umask`), never the source's bits.
///
/// The entry is `name` in the directory `parent`, and `src` is its path. Every entry is opened from its directory's
/// descriptor, so a directory swapped for a link during the copy is never read through.
fn copy_entry(parent: BorrowedFd<'_>, name: &Path, src: &Path, dst: &Path, rows_may_go: bool) -> io::Result<()> {
    let kind = match rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => FileType::from_raw_mode(st.st_mode),
        Err(Errno::NOENT) => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    #[cfg(test)]
    copy_hook::run(src);
    match kind {
        FileType::RegularFile => {
            let mut from = match open_to_copy(parent, name, src) {
                Err(e) if rows_may_go && e.kind() == io::ErrorKind::NotFound => return Ok(()),
                opened => opened?,
            };
            let mut to = fs::OpenOptions::new().write(true).create_new(true).open(dst)?;
            io::copy(&mut from, &mut to)?;
        }
        FileType::Directory => {
            let dir = open_in(parent, name, src, OFlags::DIRECTORY)?;
            fs::create_dir_all(dst)?;
            for e in rustix::fs::Dir::read_from(&dir)? {
                let e = e?;
                let name = OsStr::from_bytes(e.file_name().to_bytes());
                if name == "." || name == ".." || name.to_str().and_then(parse_temp_file_name).is_some() {
                    continue;
                }
                copy_entry(dir.as_fd(), Path::new(name), &src.join(name), &dst.join(name), rows_may_go)?;
            }
        }
        _ => return Err(not_regular(src)),
    }
    Ok(())
}

/// A per-thread hook between the check of an entry and its open in a snapshot copy, so a test can remove or swap it
/// there.
#[cfg(test)]
pub(crate) mod copy_hook {
    use std::cell::RefCell;
    use std::path::Path;

    type Hook = Box<dyn Fn(&Path)>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(crate) fn set(hook: Option<Hook>) {
        HOOK.with(|h| *h.borrow_mut() = hook);
    }

    pub(super) fn run(src: &Path) {
        HOOK.with(|h| {
            if let Some(hook) = h.borrow().as_ref() {
                hook(src);
            }
        });
    }
}

/// Flush everything written under `dir` to disk: one `syncfs` on the filesystem that holds it.
#[cfg(target_os = "linux")]
pub(crate) fn sync_tree(dir: &Path) -> io::Result<()> {
    let f = fs::File::open(dir)?;
    rustix::fs::syncfs(&f).map_err(io::Error::from)
}

/// Flush everything written under `dir` to disk, file by file where there is no `syncfs`.
#[cfg(not(target_os = "linux"))]
pub(crate) fn sync_tree(dir: &Path) -> io::Result<()> {
    for e in fs::read_dir(dir)? {
        let p = e?.path();
        let m = fs::symlink_metadata(&p)?;
        if m.is_dir() {
            sync_tree(&p)?;
        } else if m.is_file() {
            fs::File::open(&p)?.sync_all()?;
        }
    }
    sync_dir(dir)
}

/// Flush a directory's entries (a rename into it) to disk.
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(test)]
    sync_trace::note(format!("sync {}", dir.display()));
    fs::File::open(dir)?.sync_all()
}

/// A per-thread trace of directory flushes, so a unit test can pin which directories a step flushes
/// and in what order relative to the renames it notes itself.
#[cfg(test)]
pub(crate) mod sync_trace {
    use std::cell::RefCell;

    thread_local! {
        static TRACE: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
    }

    pub(crate) fn note(entry: String) {
        TRACE.with(|t| {
            if let Some(v) = t.borrow_mut().as_mut() {
                v.push(entry);
            }
        });
    }

    pub(crate) fn start() {
        TRACE.with(|t| *t.borrow_mut() = Some(Vec::new()));
    }

    pub(crate) fn take() -> Vec<String> {
        TRACE.with(|t| t.borrow_mut().take().unwrap_or_default())
    }
}

/// Copy a snapshot of the store at `store_root` into `dest` (created), in [`checkpoint_plan`]'s
/// order. The snapshot mirrors the data directory: the artifacts go to `dest/store/` and the webhook
/// replay log (when there is one at `replay_log`) to `dest/webhook-replay.log`, and the list of refused
/// subjects beside it (ADR-0225 D7). Only the known
/// artifacts are enumerated, never a walk of a directory, which may hold the snapshots directory
/// itself. A failure removes a `dest` this call created.
pub(crate) fn copy_snapshot(store_root: &Path, replay_log: Option<&Path>, dest: &Path) -> io::Result<()> {
    copy_snapshot_with(store_root, replay_log, dest, |_| {})
}

/// [`copy_snapshot`] of the snapshot at `from` instead of a data directory. A snapshot's `store/` is never a link, so one
/// swapped in after the caller looked is refused.
pub(crate) fn copy_of_snapshot(from: &Path, dest: &Path) -> io::Result<()> {
    let store = from.join(STORE_SUBDIR);
    let root = open_in(rustix::fs::CWD, &store, &store, OFlags::DIRECTORY)?;
    copy_snapshot_guarded(root, &store, Some(&from.join(WEBHOOK_REPLAY_LOG)), dest, false, |_| Ok(None), |_| {})
}

/// Open a data directory's `store/`, which may be a link to a directory.
fn open_store_root(path: &Path) -> io::Result<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    Ok(rustix::fs::open(path, flags, Mode::empty())?)
}

/// [`copy_snapshot`] calling `after` with each store artifact path once it is copied. The log is copied
/// right after `state/`: a delivery that commits during the copy may be missing from the snapshot, and
/// its identity is copied after its effect, which narrows replay after a restore to a delivery whose
/// commit and identity append straddle the log copy.
pub(crate) fn copy_snapshot_with(
    store_root: &Path,
    replay_log: Option<&Path>,
    dest: &Path,
    after: impl FnMut(&Path),
) -> io::Result<()> {
    let root = open_store_root(store_root)?;
    copy_snapshot_guarded(root, store_root, replay_log, dest, false, |_| Ok(None), after)
}

/// [`copy_snapshot_with`] holding what `before` returns for an artifact while that artifact is copied. `live` says
/// that requests change the store meanwhile. `root` is `store_root` opened, and every artifact is read from it.
fn copy_snapshot_guarded(
    root: OwnedFd,
    store_root: &Path,
    replay_log: Option<&Path>,
    dest: &Path,
    live: bool,
    before: impl Fn(&Path) -> io::Result<Option<fs::File>>,
    mut after: impl FnMut(&Path),
) -> io::Result<()> {
    let existed = dest.exists();
    let r = (|| {
        let plan = checkpoint_plan(store_root);
        let list = replay_log.map(|log| log.with_file_name(crate::refused_subjects::LIST_FILE));
        for src in plan.iter().map(PathBuf::as_path).chain(replay_log).chain(list.as_deref()) {
            ensure_regular_tree(src)?;
        }
        let store_dest = dest.join(STORE_SUBDIR);
        fs::create_dir_all(&store_dest)?;
        for src in &plan {
            let name = src
                .file_name()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "store artifact path has no file name"))?;
            let guard = before(src)?;
            copy_entry(root.as_fd(), Path::new(name), src, &store_dest.join(name), live && name == "state")?;
            drop(guard);
            after(src);
            if let (Some(log), true) = (replay_log, name == "state") {
                copy_entry(rustix::fs::CWD, log, log, &dest.join(WEBHOOK_REPLAY_LOG), false)?;
            }
            if let (Some(list), true) = (list.as_deref(), name == "state") {
                copy_entry(rustix::fs::CWD, list, list, &dest.join(crate::refused_subjects::LIST_FILE), false)?;
            }
        }
        Ok(())
    })();
    if r.is_err() && !existed {
        let _ = fs::remove_dir_all(dest);
    }
    r
}

/// The per-store form of [`test_pause`].
#[cfg(test)]
fn park_in(dir: &Path) {
    let _ = fs::write(dir.join("reached"), b"");
    let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !dir.join("release").exists() && std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Test hook, compiled into debug builds only: when the environment variable `var` names a
/// directory, create `<dir>/reached`, then wait (20 ms polls, at most 60 s) for `<dir>/release`.
/// Unset, it does nothing.
#[cfg(debug_assertions)]
pub(crate) fn test_pause(var: &str) {
    let Some(dir) = std::env::var_os(var).map(PathBuf::from) else { return };
    let _ = fs::write(dir.join("reached"), b"");
    let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !dir.join("release").exists() && std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[cfg(not(debug_assertions))]
pub(crate) fn test_pause(_var: &str) {}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn sha256_of_file(path: &Path) -> io::Result<String> {
    use io::Read;
    let mut f = fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Check a snapshot directory without writing anything: its `store/` is a store root that
/// [`verify_store_root`] accepts. A directory holding the store's files at its top level, not under
/// `store/`, is named as such, and nothing converts it.
pub(crate) fn verify_snapshot(dir: &Path) -> Result<(), String> {
    let store = dir.join(STORE_SUBDIR);
    if !fs::symlink_metadata(&store).map(|m| m.is_dir()).unwrap_or(false) {
        let shown = dir.display();
        return Err(if fs::symlink_metadata(&store).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
            format!("{shown}/{STORE_SUBDIR} is a symbolic link; a snapshot keeps its store in a real {STORE_SUBDIR}/ directory")
        } else if dir.join("memstore.json").is_file() {
            format!("{shown} is an in-memory diagnostic dump (memstore.json), not a filesystem store")
        } else if dir.join(FORMAT_FILE).is_file() {
            format!("{shown} keeps {FORMAT_FILE} at its top level, not under {STORE_SUBDIR}/; this host reads {STORE_FORMAT} snapshots with the store in {STORE_SUBDIR}/ and nothing converts one")
        } else {
            format!("{shown} has no {STORE_SUBDIR}/ directory, so it is not a snapshot")
        });
    }
    verify_store_root(&store)?;
    crate::refused_subjects::file::read(&dir.join(crate::refused_subjects::LIST_FILE)).map(drop)
}

/// Check a store root without writing anything (ADR-0125 D3): `format.json` names a layout this
/// host reads; every JSON artifact parses with the store's own parsers; every blob hashes to its
/// file name; every blob a deployment record or a stored `$blob` reference names is present.
pub(crate) fn verify_store_root(dir: &Path) -> Result<(), String> {
    let at = |what: &str, e: &dyn std::fmt::Display| format!("{}: {what}: {e}", dir.display());
    let stamp = match fs::read(dir.join(FORMAT_FILE)) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(if dir.join("memstore.json").is_file() {
                format!("{} is an in-memory diagnostic dump (memstore.json), not a filesystem store", dir.display())
            } else {
                format!("{} has no {FORMAT_FILE}, so it is not a store root", dir.display())
            });
        }
        Err(e) => return Err(at(FORMAT_FILE, &e)),
    };
    let stamp: serde_json::Value = serde_json::from_slice(&stamp).map_err(|e| at("unparseable format.json", &e))?;
    if stamp.get("format").and_then(|f| f.as_str()) != Some(STORE_FORMAT) {
        return Err(format!(
            "{} declares format {}, this host reads {STORE_FORMAT}",
            dir.display(),
            stamp.get("format").map(|f| f.to_string()).unwrap_or_else(|| "<none>".into())
        ));
    }
    // serde_json reads a value's reserved member name as raw JSON, so a typed read below would not see it.
    for name in ["deployments.json", "registrations.json", "grants.json"] {
        if let Some(detail) = fs::read(dir.join(name)).ok().and_then(|b| crate::strict_json::reserved_name_detail(&b)) {
            return Err(at(name, &detail));
        }
    }
    let deployments = read_manifest_or_refuse::<DeploymentRecord>(&dir.join("deployments.json"), "deployments")
        .map_err(|e| e.to_string())?;
    read_manifest_or_refuse::<RegistrationRecord>(&dir.join("registrations.json"), "registrations")
        .map_err(|e| e.to_string())?;
    read_manifest_or_refuse::<GrantRecord>(&dir.join("grants.json"), "grants").map_err(|e| e.to_string())?;
    // A torn last line verifies, as the server drops it.
    object_log::catch_up(&dir.join(object_log::OBJECT_LOG_FILE), &mut object_log::LogView::default())
        .map_err(|e| e.to_string())?;
    let mut wanted: BTreeSet<String> = BTreeSet::new();
    for d in &deployments {
        wanted.insert(d.sha256.clone());
        wanted.extend(d.source_sha256.clone());
        // The history ring names the blobs a rollback would redeploy (ADR-0089).
        for h in &d.history {
            wanted.insert(h.sha256.clone());
            wanted.extend(h.source_sha256.clone());
        }
    }
    match fs::read_dir(dir.join("state")) {
        Ok(entries) => {
            for e in entries {
                let e = e.map_err(|e| at("state/", &e))?;
                let path = e.path();
                if !e.file_type().map_err(|e| at("state/", &e))?.is_file()
                    || path.extension().and_then(|x| x.to_str()) != Some("json")
                {
                    continue;
                }
                let bytes = fs::read(&path).map_err(|e| at("state file", &e))?;
                if let Some(detail) = crate::strict_json::reserved_name_detail(&bytes) {
                    return Err(format!("{} is not a stored-object record: {detail}", path.display()));
                }
                let attrs: Attrs = serde_json::from_slice(&bytes).map_err(|e| {
                    format!(
                        "{} is not a stored-object record (line {} column {})",
                        path.display(),
                        e.line(),
                        e.column()
                    )
                })?;
                wanted.extend(attrs.str_of("$blob").map(String::from));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(at("state/", &e)),
    }
    let mut present: BTreeSet<String> = BTreeSet::new();
    match fs::read_dir(dir.join("blobs")) {
        Ok(entries) => {
            for e in entries {
                let e = e.map_err(|e| at("blobs/", &e))?;
                let path = e.path();
                let name = e.file_name().to_string_lossy().into_owned();
                let Some(stem) = name.strip_suffix(".wasm") else { continue };
                if !e.file_type().map_err(|e| at("blobs/", &e))?.is_file() {
                    return Err(not_regular(&path).to_string());
                }
                let actual = sha256_of_file(&path).map_err(|e| at("blob", &e))?;
                if actual != stem {
                    return Err(format!("blob {} does not hash to its name (on-disk hash {actual})", path.display()));
                }
                present.insert(stem.to_string());
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(at("blobs/", &e)),
    }
    for sha in &wanted {
        if !is_sha256_hex(sha) {
            return Err(format!("{}: a record names {sha:?}, which is not a SHA-256", dir.display()));
        }
        if !present.contains(sha) {
            return Err(format!("{}: blob {sha} is named by a record but is missing", dir.display()));
        }
    }
    Ok(())
}

impl FsStore {
    fn root_dir(&self) -> &Path {
        self.manifest_path.parent().unwrap_or_else(|| Path::new("."))
    }
}

/// Monotonic per-process counter making each `write_atomic` temp filename unique.
/// Combined with the pid it is unique across every process sharing the data dir
/// (isolation workers, a second host) — the property the rename needs.
static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The name `write_atomic` stages a write to `stem` under. The cleanups below recognise a killed writer's
/// leftover by this shape, so the one format lives here.
pub(crate) fn temp_file_name(stem: &str, pid: u32, seq: u64) -> String {
    format!("{stem}.{pid}.{seq}.tmp")
}

/// Ends the stem of a batch's shadow, which no sweep of a running store may remove.
pub(crate) const SHADOW_STEM: &str = ".shadow";

/// How long after one sweep of `state/` and `blob-refs/` the next killed worker starts another.
const LOCKED_SWEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(600);

/// A hard link to `target` under a temp-shaped sibling name: the old row, kept while a batch replaces it.
/// `None` when `target` does not exist.
fn link_shadow(target: &Path) -> io::Result<Option<PathBuf>> {
    let stem = target.file_name().and_then(|s| s.to_str()).unwrap_or("restact-state");
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = temp_file_name(&format!("{stem}{SHADOW_STEM}"), std::process::id(), seq);
    let shadow = match target.parent() {
        Some(dir) => dir.join(name),
        None => PathBuf::from(name),
    };
    match fs::hard_link(target, &shadow) {
        Ok(()) => Ok(Some(shadow)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// A fault raised before a batch wrote any row. The refusals that already name their cause (an absent blob, a
/// damaged index, a quota) keep their type; any other fault answers as a batch that was put back.
fn refused_before_write(e: io::Error) -> io::Error {
    if is_blob_gone_fault(&e)
        || is_object_index_fault(&e)
        || is_batch_rolled_back(&e)
        || object_quota_refusal(&e).is_some()
    {
        return e;
    }
    io::Error::new(
        e.kind(),
        BatchRolledBack(format!("the filesystem batch was refused before any row was written: {e}")),
    )
}

/// The last attributes written to each path of a batch (`None`: deleted): writes in the order their paths first
/// appear, then deletions, deepest path first.
fn final_rows<'a>(writes: &[(&'a str, Option<&'a Attrs>)]) -> Vec<(&'a str, Option<&'a Attrs>)> {
    let mut at: HashMap<&str, usize> = HashMap::new();
    let mut rows: Vec<(&str, Option<&Attrs>)> = Vec::with_capacity(writes.len());
    for (key, attrs) in writes {
        match at.get(key) {
            Some(i) => rows[*i].1 = *attrs,
            None => {
                at.insert(key, rows.len());
                rows.push((key, *attrs));
            }
        }
    }
    // Deletions go last, deepest first, so a crash part-way never leaves a child whose ancestor is already gone.
    rows.sort_by_key(|(key, attrs)| match attrs {
        Some(_) => (0, std::cmp::Reverse(0)),
        None => (1, std::cmp::Reverse(key.matches('/').count())),
    });
    rows
}

/// The target name and writer pid of a name [`temp_file_name`] produced; `None` for any other name.
pub(crate) fn parse_temp_file_name(name: &str) -> Option<(&str, u32)> {
    let mut fields = name.strip_suffix(".tmp")?.rsplitn(3, '.');
    let (seq, pid, stem) = (fields.next()?, fields.next()?, fields.next()?);
    let digits = |f: &str| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit());
    if stem.is_empty() || !digits(seq) || !digits(pid) {
        return None;
    }
    Some((stem, pid.parse().ok()?))
}

/// Delete a leftover temp file. A failure is a warning: no leftover may stop a boot pass.
fn remove_leftover_temp(path: &Path) -> bool {
    match fs::remove_file(path) {
        Ok(()) => true,
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_STORE,
                    "warning: cannot remove the leftover temp file {}: {e}",
                    path.file_name().and_then(|n| n.to_str()).unwrap_or("?")
                );
            }
            false
        }
    }
}

/// The regular files in `dir` under a temp name that is not a shadow's. A missing `dir` holds none.
fn leftover_temps(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some((stem, _)) = name.to_str().and_then(parse_temp_file_name) else { continue };
        if !stem.ends_with(SHADOW_STEM) && entry.file_type().is_ok_and(|t| t.is_file()) {
            found.push(entry.path());
        }
    }
    Ok(found)
}

/// Remove the regular files in `dir` that a writer of process `pid` staged: the pid field must match whole
/// and `stem_ok` accepts the target's name. Returns the first error after trying every file.
fn remove_writer_temp(dir: &Path, pid: u32, stem_ok: impl Fn(&str) -> bool) -> io::Result<()> {
    let mut first_err = None;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((stem, writer)) = name.to_str().and_then(parse_temp_file_name) else { continue };
        if writer != pid || !stem_ok(stem) || !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        match fs::remove_file(entry.path()) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                first_err.get_or_insert(e);
            }
        }
    }
    first_err.map_or(Ok(()), Err)
}

/// Delete every temp file `write_atomic` left directly in the store root (the index, the tallies, the
/// manifests): a writer killed inside one leaves a copy of the whole file. Boot only, under the data-dir
/// lock. A warning, never an error.
fn remove_root_temp_files(root: &Path) {
    let entries = match fs::read_dir(root) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(target: crate::telemetry::facade::TARGET_STORE, "warning: cannot scan the store root for leftover temp files: {e}");
            return;
        }
    };
    for entry in entries.flatten() {
        let is_temp = entry.file_name().to_str().and_then(parse_temp_file_name).is_some();
        if is_temp && entry.file_type().is_ok_and(|t| t.is_file()) {
            remove_leftover_temp(&entry.path());
        }
    }
}

/// Write `bytes` to `path` atomically (temp file + rename).
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use io::Write;
    // A UNIQUE temp name per call, unconditionally (ADR-0072). This used to be
    // `path.with_extension("tmp")` — ONE deterministic name shared by every writer of
    // the object — which is safe only while a lock serializes all writers. Writers
    // that are NOT serialized (two `RESTACT_ISOLATION=process` workers, or two hosts
    // over one data dir) interleave as:
    //
    //   A: create+write <tmp>       B: create+TRUNCATE the same <tmp>
    //   A: rename <tmp> -> path         (publishes B's short bytes: a TORN file)
    //   B: rename <tmp> -> path         (ENOENT: A already renamed it away)
    //
    // — the measured `trap` / "No such file or directory (os error 2)" 500s, and a torn
    // state file, which for a `$policy`-bearing object degrades OPEN (`get_attrs` Err →
    // `unwrap_or_default()` → no `$owner` and no `$policy`, i.e. public read). A unique
    // name removes the whole class independently of any locking, so it also covers the
    // two-hosts case no in-host lock can reach.
    let stem = path.file_name().and_then(|s| s.to_str()).unwrap_or("restact-state");
    let tmp_name = temp_file_name(stem, std::process::id(), TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    // The temp file stays a sibling of its target: Landlock below ABI 2 refuses a cross-directory rename (#1512).
    let tmp = match path.parent() {
        Some(dir) => dir.join(tmp_name),
        None => PathBuf::from(tmp_name),
    };
    // MIN-4: fsync the temp file's DATA before the rename, so a crash between the
    // write and the rename can't leave the renamed file pointing at unflushed (zero-
    // length / partial) content — which a later read would serve as corruption.
    let staged = (|| -> io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()
    })();
    // A unique name is never reused, so a failed write would LEAK its temp file (the
    // old shared name was simply overwritten by the next writer). Clean up on every
    // error path — best-effort, since the original error is what the caller needs.
    if let Err(e) = staged {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    // fsync the parent directory so the rename (the directory entry) is itself
    // durable. Best-effort: opening/syncing a directory isn't portable to every
    // platform, so a failure here doesn't fail the write.
    if let Some(dir) = path.parent() {
        if let Ok(d) = fs::File::open(dir) {
            let _ = d.sync_all();
        }
    }
    Ok(())
}

#[cfg(test)]
mod rule_read_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::BlobUnbounded;
    use std::sync::Arc;

    /// A reader that panics when read: a reported length over max must refuse without touching the reader.
    struct NeverRead;
    impl io::Read for NeverRead {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            panic!("an oversize blob must be refused unread");
        }
    }

    /// A reader that yields `n` bytes however large the buffer, so a missing take() allocates without bound.
    struct Endless(u64);
    impl io::Read for Endless {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = (buf.len() as u64).min(self.0) as usize;
            buf[..n].fill(1);
            self.0 -= n as u64;
            Ok(n)
        }
    }

    #[test]
    fn a_reported_length_cases() {
        fn a_reported_length_over_max_is_refused_without_a_read() {
            assert!(read_within(NeverRead, 11, 10).unwrap().is_none());
            assert!(read_within(NeverRead, u64::MAX, 10).unwrap().is_none());
        }
        fn a_stale_length_cannot_make_the_read_unbounded() {
            let got = read_within(Endless(1 << 20), 4, 10).unwrap();
            assert!(got.is_none(), "a source that outgrew its reported length is refused at max + 1 bytes");
            assert_eq!(read_within(Endless(10), 10, 10).unwrap().map(|b| b.len()), Some(10));
        }
        fn a_bounded_read_refuses_what_grew_past_the_bound() {
            // The reported length is stale (it says 4), but max + 1 bytes arrive: the read cap catches it.
            let max = 16u64;
            let grown = vec![7u8; max as usize + 1];
            assert!(read_within(&grown[..], 4, max).unwrap().is_none(), "a file that grew after fstat is too large");
            assert!(read_within(&grown[..max as usize], max, max).unwrap().is_some(), "exactly max is served");
            assert!(
                read_within(&grown[..], max + 1, max).unwrap().is_none(),
                "a reported size over max is refused unread"
            );
        }
        fn fs_get_blob_bounded_refuses_oversize_links_and_corruption() {
            let dir = tempfile::tempdir().unwrap();
            let fs = FsStore::open(dir.path()).unwrap();
            let bytes = vec![1u8; 100];
            let sha = sha256_hex(&bytes);
            fs.put_blob(&sha, &bytes).unwrap();
            assert!(matches!(fs.get_blob_bounded(&sha, 100).unwrap(), BlobRead::Found(b) if b == bytes));
            assert!(matches!(fs.get_blob_bounded(&sha, 99).unwrap(), BlobRead::TooLarge { len: 100 }));
            assert!(matches!(fs.get_blob_bounded(&sha256_hex(b"none"), 100).unwrap(), BlobRead::Missing));
            // A link under the blob name is never followed.
            let other = sha256_hex(b"linked");
            std::os::unix::fs::symlink(fs.blob_path(&sha), fs.blob_path(&other)).unwrap();
            assert!(fs.get_blob_bounded(&other, 1000).is_err(), "a symlink is not a blob");
            // Bytes that do not hash to their name are refused.
            std::fs::write(fs.blob_path(&sha), b"tampered").unwrap();
            assert!(fs.get_blob_bounded(&sha, 100).is_err());
        }
        crate::tests::test_support::run_cases!(
            a_reported_length_over_max_is_refused_without_a_read,
            a_stale_length_cannot_make_the_read_unbounded,
            a_bounded_read_refuses_what_grew_past_the_bound,
            fs_get_blob_bounded_refuses_oversize_links_and_corruption,
        );
    }

    #[test]
    fn sha256_hex_matches_cases() {
        /// `sha256_hex` is the CONTENT ADDRESS — the durable on-disk key of every
        /// stored artifact and the `sha256` a `:verb/rollback` names. Every other
        /// test computes it and compares it to itself, so a hash function that
        /// changed output would stay self-consistent, pass the whole suite, and
        /// silently orphan every existing store. Pin it to the FIPS 180-4 vectors
        /// instead, so the digest is checked against something outside this crate.
        fn sha256_hex_matches_the_published_vectors() {
            assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
            assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
            assert_eq!(
                sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
                "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
            );
        }
        fn deployment_record_loads_legacy_single_string_and_array_policy() {
            // Backward-compat contract of `de_string_or_vec` (ADR-0032): a pre-ADR-0032
            // on-disk record stored read/execute/write as bare strings; it must still
            // load (as one-element lists) with no migration step.
            let legacy = r#"{"route":"a:b","kind":"action","sha256":"h","fuel":1,
                "memory_bytes":2,"wall_clock_ms":3,"owner":"anonymous",
                "read":"public","execute":"owner","write":"owner"}"#;
            let rec: DeploymentRecord = serde_json::from_str(legacy).unwrap();
            assert_eq!(rec.read, vec!["public".to_string()]);
            assert_eq!(rec.execute, vec!["owner".to_string()]);
            assert_eq!(rec.write, vec!["owner".to_string()]);

            // The current array form (incl. a multi-matcher OR-list + group:) loads verbatim.
            let modern = r#"{"route":"c:d","kind":"action","sha256":"h2","fuel":1,
                "memory_bytes":2,"wall_clock_ms":3,"owner":"alice","read":["public"],
                "execute":["role:editor","role:admin"],"write":["group:platform"]}"#;
            let rec: DeploymentRecord = serde_json::from_str(modern).unwrap();
            assert_eq!(rec.execute, vec!["role:editor".to_string(), "role:admin".to_string()]);
            assert_eq!(rec.write, vec!["group:platform".to_string()]);

            // Absent policy keys fall back to the public/public/owner defaults.
            let bare = r#"{"route":"e:f","kind":"action","sha256":"h3","fuel":1,
                "memory_bytes":2,"wall_clock_ms":3,"owner":"x"}"#;
            let rec: DeploymentRecord = serde_json::from_str(bare).unwrap();
            assert_eq!(rec.read, vec!["public".to_string()]);
            assert_eq!(rec.execute, vec!["public".to_string()]);
            assert_eq!(rec.write, vec!["owner".to_string()]);

            // A non-string/array shape fails closed (record refused → verb won't load).
            assert!(serde_json::from_str::<DeploymentRecord>(
                r#"{"route":"g:h","kind":"action","sha256":"h4","fuel":1,"memory_bytes":2,
                    "wall_clock_ms":3,"owner":"x","read":5}"#
            )
            .is_err());
        }
        fn sha256_hex_is_deterministic_content_address() {
            // Same bytes → same key (the content-address invariant); different bytes
            // → different key.
            assert_eq!(sha256_hex(b"hello"), sha256_hex(b"hello"));
            assert_ne!(sha256_hex(b"hello"), sha256_hex(b"world"));
            // 32-byte digest rendered as 64 lowercase hex chars.
            let h = sha256_hex(b"hello");
            assert_eq!(h.len(), 64);
            assert!(h.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        }
        fn memstore_blob_round_trip_and_write_once() {
            let s = MemStore::new();
            assert!(s.blob_unbounded("abc").unwrap().is_none());
            s.put_blob("abc", b"first").unwrap();
            assert_eq!(s.blob_unbounded("abc").unwrap().as_deref(), Some(&b"first"[..]));
            // content-addressed: write-once, a second put under the same key is a no-op
            s.put_blob("abc", b"second").unwrap();
            assert_eq!(s.blob_unbounded("abc").unwrap().as_deref(), Some(&b"first"[..]));
        }
        crate::tests::test_support::run_cases!(
            sha256_hex_matches_the_published_vectors,
            deployment_record_loads_legacy_single_string_and_array_policy,
            sha256_hex_is_deterministic_content_address,
            memstore_blob_round_trip_and_write_once,
        );
    }

    // ---- Store::query (the Collections query primitive) ------------------

    fn seed_feed(s: &dyn Store) {
        let put = |path: &str, ts: &str, kind: &str| {
            let mut a = BTreeMap::new();
            a.insert("ts".to_string(), serde_json::Value::from(ts.to_string()));
            a.insert("kind".to_string(), serde_json::Value::from(kind.to_string()));
            s.put_attrs(path, &a).unwrap();
        };
        put("feed/alice/1", "2026-01-03", "note");
        put("feed/alice/2", "2026-01-01", "note");
        put("feed/alice/3", "2026-01-02", "boost");
        put("feed/bob/1", "2026-01-09", "note");
        put("other/x", "2026-01-05", "note");
    }

    fn qpaths(rows: &[QueryRow]) -> Vec<String> {
        rows.iter().map(|r| r.path.clone()).collect()
    }

    #[test]
    fn memstore_attrs_round_trip_cases() {
        fn memstore_attrs_round_trip_per_object() {
            let s = MemStore::new();
            assert!(s.get_attrs("counters/1").unwrap().is_empty());
            let mut a = BTreeMap::new();
            a.insert("count".to_string(), serde_json::Value::from("7".to_string()));
            s.put_attrs("counters/1", &a).unwrap();
            assert_eq!(s.get_attrs("counters/1").unwrap().str_of("count"), Some("7"));
            // distinct object path keeps independent state
            assert!(s.get_attrs("counters/2").unwrap().is_empty());
        }
        fn memstore_list_objects_returns_raw_keys() {
            let s = MemStore::new();
            assert!(s.list_objects().unwrap().is_empty());
            let mut a = BTreeMap::new();
            a.insert("count".to_string(), serde_json::Value::from("1".to_string()));
            s.put_attrs("counters/1", &a).unwrap();
            s.put_attrs("counters/2", &a).unwrap();
            // The store is pure persistence: it returns every key written, including
            // the internal `@shared/<def>` key — the addressability filter is applied
            // by the caller, not the store.
            s.put_attrs("@shared/counters/{id}", &a).unwrap();
            let mut got = s.list_objects().unwrap();
            got.sort();
            assert_eq!(got, vec!["@shared/counters/{id}", "counters/1", "counters/2"]);
        }
        fn query_orders_by_property_within_prefix() {
            let s = MemStore::new();
            seed_feed(&s);
            let q = Query {
                prefix: "feed/alice/".to_string(),
                order_by: Some("ts".to_string()),
                limit: 10,
                ..Default::default()
            };
            let (rows, next) = s.query(&q).unwrap();
            assert!(next.is_none(), "all results fit one page");
            // Ordered by `ts` ascending; bob + other excluded by the prefix.
            assert_eq!(qpaths(&rows), vec!["feed/alice/2", "feed/alice/3", "feed/alice/1"]);

            let q = Query { descending: true, ..q };
            let (rows, _) = s.query(&q).unwrap();
            assert_eq!(qpaths(&rows), vec!["feed/alice/1", "feed/alice/3", "feed/alice/2"]);
        }
        fn query_predicate_and_keyset_pagination() {
            let s = MemStore::new();
            seed_feed(&s);
            // Equality predicate: only notes (drops the `boost` feed/alice/3).
            let q = Query {
                prefix: "feed/alice/".to_string(),
                order_by: Some("ts".to_string()),
                predicate: Some(("kind".to_string(), "note".to_string())),
                limit: 10,
                ..Default::default()
            };
            let (rows, _) = s.query(&q).unwrap();
            assert_eq!(qpaths(&rows), vec!["feed/alice/2", "feed/alice/1"]);

            // Keyset pagination, one row per page, resuming on the cursor.
            let mut seen: Vec<String> = Vec::new();
            let mut cursor = None;
            loop {
                let q = Query {
                    prefix: "feed/alice/".to_string(),
                    order_by: Some("ts".to_string()),
                    limit: 1,
                    cursor: cursor.clone(),
                    ..Default::default()
                };
                let (rows, next) = s.query(&q).unwrap();
                seen.extend(qpaths(&rows));
                match next {
                    Some(c) => cursor = Some(c),
                    None => break,
                }
            }
            assert_eq!(seen, vec!["feed/alice/2", "feed/alice/3", "feed/alice/1"]);
        }
        crate::tests::test_support::run_cases!(
            memstore_attrs_round_trip_per_object,
            memstore_list_objects_returns_raw_keys,
            query_orders_by_property_within_prefix,
            query_predicate_and_keyset_pagination,
        );
    }

    /// Property-ordered paging across every rank (absent and strings, numbers, booleans, arrays,
    /// objects), ties broken by path, both directions, with rows inserted between pages: a row past the
    /// cursor appears, a row before it does not.
    fn property_order_walk(s: &dyn Store) {
        use serde_json::json;
        let put = |path: &str, v: Option<serde_json::Value>| {
            let mut a = BTreeMap::new();
            if let Some(v) = v {
                a.insert("k".to_string(), v);
            }
            s.put_attrs(path, &a).unwrap();
        };
        let seed = [
            ("m/a1", None),
            ("m/a2", None),
            ("m/s1", Some(json!("b"))),
            ("m/s2", Some(json!("b"))),
            ("m/s3", Some(json!("a"))),
            ("m/n1", Some(json!(2))),
            ("m/n2", Some(json!(10))),
            ("m/n3", Some(json!(10))),
            ("m/b1", Some(json!(true))),
            ("m/b2", Some(json!(false))),
            ("m/arr1", Some(json!([3]))),
            ("m/arr2", Some(json!([1]))),
            ("m/o1", Some(json!({}))),
        ];
        for (p, v) in seed {
            put(p, v);
        }
        let page = |descending: bool, cursor: Option<Cursor>| {
            let q = Query {
                prefix: "m/".to_string(),
                order_by: Some("k".to_string()),
                descending,
                limit: 4,
                cursor,
                ..Default::default()
            };
            let (rows, next) = s.query(&q).unwrap();
            (qpaths(&rows), next)
        };

        let (p1, c) = page(false, None);
        assert_eq!(p1, vec!["m/a1", "m/a2", "m/s3", "m/s1"]);
        put("m/s15", Some(json!("b")));
        put("m/a0", None);
        let mut rest = Vec::new();
        let mut cur = c;
        while cur.is_some() {
            let (p, n) = page(false, cur);
            rest.extend(p);
            cur = n;
        }
        assert_eq!(rest, vec!["m/s15", "m/s2", "m/n1", "m/n2", "m/n3", "m/b2", "m/b1", "m/arr1", "m/arr2", "m/o1"]);

        let (d1, c) = page(true, None);
        assert_eq!(d1, vec!["m/o1", "m/arr2", "m/arr1", "m/b1"]);
        put("m/b3", Some(json!(true)));
        put("m/n25", Some(json!(10)));
        let mut rest = Vec::new();
        let mut cur = c;
        while cur.is_some() {
            let (p, n) = page(true, cur);
            rest.extend(p);
            cur = n;
        }
        assert_eq!(
            rest,
            vec!["m/b2", "m/n3", "m/n25", "m/n2", "m/n1", "m/s2", "m/s15", "m/s1", "m/s3", "m/a2", "m/a1", "m/a0"]
        );
    }

    // ---- ADR-0077: the path-ordered resuming range cursor (cost tests) --------

    /// Seed `n` path-ordered rows `"<prefix><i:04>"` under `prefix`, each carrying
    /// an `ord` property too (so a predicate test has something to filter on).
    fn seed_many(s: &dyn Store, prefix: &str, n: usize) {
        for i in 0..n {
            let mut a = BTreeMap::new();
            a.insert("ord".to_string(), serde_json::Value::from(format!("{i:04}")));
            s.put_attrs(&format!("{prefix}{i:04}"), &a).unwrap();
        }
    }

    fn grant_fixture(id: &str) -> GrantRecord {
        GrantRecord {
            id: id.to_string(),
            subject: "alice".to_string(),
            actor: GrantActor::Principal { sub: "bob".to_string() },
            read_only: true,
            snapshot: GrantSnapshot::default(),
            created_at: 100,
            expires_at: 200,
            label: None,
            last_used_at: None,
            secret_hash: None,
            exchanged_at: None,
            pending_code: None,
            superseded_secrets: Vec::new(),
            prefixes: None,
        }
    }

    /// A query copies only its prefix's part of the path index, and answers as the durable store does for
    /// every order, direction and cursor, one that lies outside the prefix included.
    #[test]
    fn memstore_query_copies_only_the_prefix_range() {
        let mem = MemStore::new();
        let dir = tempfile::tempdir().unwrap();
        let fs = FsStore::open(dir.path()).unwrap();
        for s in [&mem as &dyn Store, &fs] {
            seed_feed(s);
            for p in ["feed", "feed-x/1", "feed0", "feee/1", "zz/1"] {
                s.put_attrs(p, &BTreeMap::from([("ts".to_string(), serde_json::json!("2026-01-04"))])).unwrap();
            }
        }
        for s in [&mem as &dyn Store, &fs] {
            for p in ["@replay-floor/feed/1", "@shared/feed"] {
                s.put_attrs(p, &BTreeMap::from([("ts".to_string(), serde_json::json!("2026-01-04"))])).unwrap();
            }
        }
        let copied = || mem.index_copied.load(std::sync::atomic::Ordering::Relaxed);
        let cursors = [None, Some("a"), Some("feed/alice/2"), Some("feed0"), Some("zz/1")];
        for (prefix, under) in [("feed/", 4), ("feed/alice/", 3), ("nothing/", 0), ("", 10), ("@shared/", 1)] {
            for order_by in [None, Some("ts".to_string())] {
                for descending in [false, true] {
                    for cursor in cursors {
                        for limit in [0, 2] {
                            let q = Query {
                                prefix: prefix.to_string(),
                                order_by: order_by.clone(),
                                descending,
                                limit,
                                cursor: cursor.map(|c| Cursor::new(c.to_string(), c.to_string())),
                                ..Default::default()
                            };
                            let what = format!("{prefix:?} {order_by:?} desc={descending} {cursor:?} limit={limit}");
                            let before = copied();
                            let rows = qpaths(&mem.query(&q).unwrap().0);
                            // Only a query of the whole store has the host's own records.
                            let own = if prefix.is_empty() { 2 } else { 0 };
                            assert_eq!(copied() - before, under + own, "query {what}");
                            let keys = |s: &dyn Store| -> Vec<String> {
                                s.page_keys(&q).unwrap().0.into_iter().map(|k| k.path).collect()
                            };
                            let mem_keys = keys(&mem);
                            assert_eq!(copied() - before, 2 * under + own, "page_keys {what}");
                            assert_eq!(rows, qpaths(&fs.query(&q).unwrap().0), "{what}");
                            assert_eq!(mem_keys, keys(&fs), "{what}");
                            if own == 0 {
                                assert_eq!(rows, mem_keys, "{what}");
                            }
                            assert!(rows.iter().all(|p| p.starts_with(prefix)), "{what}: {rows:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn query_identical_across_mem_cases() {
        fn query_identical_across_mem_and_fs_backends() {
            let mem = MemStore::new();
            seed_feed(&mem);
            let dir = tempfile::tempdir().unwrap();
            let fs = FsStore::open(dir.path()).unwrap();
            seed_feed(&fs);
            let q = Query {
                prefix: "feed/".to_string(),
                order_by: Some("ts".to_string()),
                limit: 10,
                ..Default::default()
            };
            let (mrows, _) = mem.query(&q).unwrap();
            let (frows, _) = fs.query(&q).unwrap();
            // Both backends return identical rows + ordering (cross-prefix, ts-interleaved).
            assert_eq!(qpaths(&mrows), qpaths(&frows));
            assert_eq!(qpaths(&mrows), vec!["feed/alice/2", "feed/alice/3", "feed/alice/1", "feed/bob/1"]);
        }
        fn memstore_property_ordered_paging_across_ranks_ties_and_inserts() {
            property_order_walk(&MemStore::new());
        }
        fn fsstore_property_ordered_paging_across_ranks_ties_and_inserts() {
            let dir = tempfile::tempdir().unwrap();
            property_order_walk(&FsStore::open(dir.path()).unwrap());
        }
        /// A stored grant carrying `prefixes` (even `null`, even `[]`) is not live
        /// (ADR-0109 D1), and a stored `null` survives a JSON round-trip
        /// as PRESENT rather than collapsing to absent.
        fn a_stored_grant_with_prefixes_is_not_live_even_when_null() {
            let live = grant_fixture("g1");
            assert!(live.is_live(150));
            assert!(!live.is_live(200), "expiry is exclusive");
            for v in ["null", "[]", "[\"w/\"]"] {
                let mut j = serde_json::to_value(&live).unwrap();
                j["prefixes"] = serde_json::from_str(v).unwrap();
                let r: GrantRecord = serde_json::from_value(j).unwrap();
                assert!(r.prefixes.is_some(), "prefixes {v} must be kept as present");
                assert!(!r.is_live(150), "prefixes {v} must make the grant not live");
                let again: GrantRecord = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
                assert!(!again.is_live(150), "prefixes {v} must survive a round-trip");
            }
        }
        crate::tests::test_support::run_cases!(
            query_identical_across_mem_and_fs_backends,
            memstore_property_ordered_paging_across_ranks_ties_and_inserts,
            fsstore_property_ordered_paging_across_ranks_ties_and_inserts,
            a_stored_grant_with_prefixes_is_not_live_even_when_null,
        );
    }

    /// FsStore keeps grants across a reopen, and a delete is durable too.
    #[test]
    fn fsstore_grants_persist_across_reopen_and_delete_is_durable() {
        let dir = tempfile::tempdir().unwrap();
        {
            let s = FsStore::open(dir.path()).unwrap();
            s.put_grant(&grant_fixture("g1")).unwrap();
            s.put_grant(&grant_fixture("g2")).unwrap();
            s.delete_grant("g1").unwrap();
        }
        let s = FsStore::open(dir.path()).unwrap();
        let ids: Vec<String> = s.grants().unwrap().into_iter().map(|g| g.id).collect();
        assert_eq!(ids, vec!["g2".to_string()]);
    }

    #[test]
    fn fsstore_query_resume_cases() {
        /// THE cost claim ADR-0077 exists to fix: a resumed path-ordered page must not
        /// re-read attrs for rows at-or-before the cursor. Before this ADR, `FsStore`
        /// re-visited the WHOLE prefix slice on every page (P pages over N rows cost
        /// P×N `get_attrs` reads); after it, a resumed page costs O(window). Proven by
        /// `get_attrs` CALL COUNT (exact, not wall-clock timing, which would be flaky).
        fn fsstore_query_resume_does_not_reread_attrs_before_the_cursor() {
            const N: usize = 300;
            const PAGE: usize = 20;
            let dir = tempfile::tempdir().unwrap();
            let s = FsStore::open(dir.path()).unwrap();
            seed_many(&s, "big/", N);

            let q1 = Query { prefix: "big/".to_string(), limit: PAGE, ..Default::default() };
            let before_page1 = s.read_calls();
            let (rows1, cursor) = s.query(&q1).unwrap();
            let page1_reads = s.read_calls() - before_page1;
            assert_eq!(rows1.len(), PAGE);
            assert!(page1_reads <= PAGE + 1, "page 1 read attrs {page1_reads} times for a {PAGE}-row page (N={N})");

            let before_page2 = s.read_calls();
            let q2 = Query { prefix: "big/".to_string(), limit: PAGE, cursor, ..Default::default() };
            let (rows2, _) = s.query(&q2).unwrap();
            let page2_reads = s.read_calls() - before_page2;
            assert_eq!(rows2.len(), PAGE);
            assert_eq!(rows2[0].path, "big/0020", "page 2 resumes right after page 1's last row");
            // THE regression this test exists to catch: pre-ADR-0077, page 2 would have
            // re-read attrs for every row in the WHOLE prefix slice (near N), not just
            // its own window. A small constant slack (+2) covers the "peek one past the
            // limit to know whether a further page exists" row.
            assert!(
                page2_reads <= PAGE + 2,
                "page 2 (resumed) read attrs {page2_reads} times — expected O(window) \
                 (~{PAGE}), not O(collection) (N={N}); a re-scan regressed"
            );
        }
        /// Same claim, `MemStore`'s new ordered index (ADR-0077: "MemStore needs an
        /// ordered index to get the same property").
        fn memstore_query_resume_does_not_reread_attrs_before_the_cursor() {
            const N: usize = 300;
            const PAGE: usize = 20;
            let s = MemStore::new();
            seed_many(&s, "big/", N);

            let q1 = Query { prefix: "big/".to_string(), limit: PAGE, ..Default::default() };
            let before_page1 = s.read_calls();
            let (rows1, cursor) = s.query(&q1).unwrap();
            let page1_reads = s.read_calls() - before_page1;
            assert_eq!(rows1.len(), PAGE);
            assert!(page1_reads <= PAGE + 1, "page 1 read attrs {page1_reads} times (N={N})");

            let before_page2 = s.read_calls();
            let q2 = Query { prefix: "big/".to_string(), limit: PAGE, cursor, ..Default::default() };
            let (rows2, _) = s.query(&q2).unwrap();
            let page2_reads = s.read_calls() - before_page2;
            assert_eq!(rows2.len(), PAGE);
            assert_eq!(rows2[0].path, "big/0020");
            assert!(
                page2_reads <= PAGE + 2,
                "page 2 (resumed) read attrs {page2_reads} times — expected O(window) \
                 (~{PAGE}), not O(collection) (N={N}); a re-scan regressed"
            );
        }
        /// The same resume property in the DESCENDING direction: a resumed descending
        /// page must not re-walk the rows it already returned. (The very first
        /// descending page is NOT specially optimized — see `query_path_ordered_resume`'s
        /// doc comment — so this test starts from page 2.)
        fn fsstore_query_descending_resume_does_not_reread_attrs_past_the_cursor() {
            const N: usize = 300;
            const PAGE: usize = 20;
            let dir = tempfile::tempdir().unwrap();
            let s = FsStore::open(dir.path()).unwrap();
            seed_many(&s, "big/", N);

            let q1 = Query { prefix: "big/".to_string(), descending: true, limit: PAGE, ..Default::default() };
            let (rows1, cursor) = s.query(&q1).unwrap();
            assert_eq!(rows1[0].path, format!("big/{:04}", N - 1));

            let before_page2 = s.read_calls();
            let q2 = Query { prefix: "big/".to_string(), descending: true, limit: PAGE, cursor, ..Default::default() };
            let (rows2, _) = s.query(&q2).unwrap();
            let page2_reads = s.read_calls() - before_page2;
            assert_eq!(rows2[0].path, format!("big/{:04}", N - 1 - PAGE));
            assert!(
                page2_reads <= PAGE + 2,
                "descending page 2 (resumed) read attrs {page2_reads} times — expected \
                 O(window) (~{PAGE}), not O(collection) (N={N})"
            );
        }
        crate::tests::test_support::run_cases!(
            fsstore_query_resume_does_not_reread_attrs_before_the_cursor,
            memstore_query_resume_does_not_reread_attrs_before_the_cursor,
            fsstore_query_descending_resume_does_not_reread_attrs_past_the_cursor,
        );
    }

    #[test]
    fn fsstore_query_cases() {
        /// A cursor that doesn't belong to this prefix (e.g. reused across an unrelated
        /// collection) must never panic and must fall back to the correct — if
        /// unoptimized — full-slice scan, per `cursor_in_scope`'s contract.
        fn fsstore_query_out_of_scope_cursor_falls_back_safely() {
            let dir = tempfile::tempdir().unwrap();
            let s = FsStore::open(dir.path()).unwrap();
            seed_many(&s, "feed/alice/", 5);

            // A cursor path from BEFORE the prefix lexicographically.
            let bogus_low = Cursor::new("0000", "aaa/before");
            let q =
                Query { prefix: "feed/alice/".to_string(), limit: 10, cursor: Some(bogus_low), ..Default::default() };
            let (rows, next) = s.query(&q).unwrap();
            assert_eq!(
                qpaths(&rows),
                vec!["feed/alice/0000", "feed/alice/0001", "feed/alice/0002", "feed/alice/0003", "feed/alice/0004"]
            );
            assert!(next.is_none());

            // A cursor path from AFTER the prefix's block (lexicographically greater
            // than every real row): every real row is filtered out, not a panic.
            let bogus_high = Cursor::new("9999", "feed/alicezzz/after");
            let q =
                Query { prefix: "feed/alice/".to_string(), limit: 10, cursor: Some(bogus_high), ..Default::default() };
            let (rows, next) = s.query(&q).unwrap();
            assert!(rows.is_empty(), "a cursor past every real row yields an empty page: {rows:?}");
            assert!(next.is_none());
        }
        // The generation-stamped object-index cache (ADR-0077): these tests pin BOTH halves of the bargain, the win (a
        // repeated read parses `objects.log` once, not once per call) and the freshness property, including across the
        // isolation-WORKER boundary that a file-metadata fingerprint could not prove.

        /// THE win. `list_objects`/`query` re-read AND re-parsed the whole
        /// `objects.log` on every call — an O(store) charge independent of prefix,
        /// window and cursor (ADR-0077 §"The companion lever"). With nothing mutating
        /// the index, N reads must parse it exactly ONCE.
        fn fsstore_repeated_reads_parse_the_object_index_once() {
            let dir = tempfile::tempdir().unwrap();
            seed_many(&FsStore::open(dir.path()).unwrap(), "big/", 50);
            // A SECOND handle on the same dir, so the cache starts cold and the first
            // read really has to parse (a writer installs the index it already holds,
            // which would otherwise make even the first read free and prove nothing).
            let s = FsStore::open(dir.path()).unwrap();

            let before = s.index_parses();
            for _ in 0..5 {
                assert_eq!(s.list_objects().unwrap().len(), 50);
            }
            for page in 0..5 {
                let q = Query {
                    prefix: "big/".to_string(),
                    limit: 10,
                    cursor: (page > 0).then(|| {
                        let p = format!("big/{:04}", page * 10 - 1);
                        Cursor::new(&p, &p)
                    }),
                    ..Default::default()
                };
                assert_eq!(s.query(&q).unwrap().0.len(), 10);
            }
            assert_eq!(
                s.index_parses() - before,
                1,
                "10 index reads re-parsed objects.log more than once — the O(store) \
                 per-call charge ADR-0077's companion lever exists to remove is back"
            );
        }
        /// Freshness, this process's own writes: a cached parse must never outlive a
        /// `put_attrs` that added a path or a `delete_attrs` that removed one.
        fn fsstore_index_cache_yields_to_this_processs_own_writes() {
            let dir = tempfile::tempdir().unwrap();
            let s = FsStore::open(dir.path()).unwrap();
            let mut a = BTreeMap::new();
            a.insert("k".to_string(), serde_json::Value::from("v".to_string()));

            s.put_attrs("things/1", &a).unwrap();
            assert_eq!(s.list_objects().unwrap(), vec!["things/1".to_string()]); // warms the cache
            s.put_attrs("things/2", &a).unwrap();
            assert_eq!(
                s.list_objects().unwrap(),
                vec!["things/1".to_string(), "things/2".to_string()],
                "a cached index served a listing that predates this process's own put_attrs"
            );
            s.delete_attrs("things/1").unwrap();
            assert_eq!(
                s.list_objects().unwrap(),
                vec!["things/2".to_string()],
                "a cached index served a listing that predates this process's own delete_attrs"
            );
            s.wipe_all().unwrap();
            assert!(
                s.list_objects().unwrap().is_empty(),
                "a cached index survived wipe_all — the store was emptied but still lists objects"
            );
        }
        /// **The exact scenario the first attempt was declined on** (review OPS-1):
        /// under `RESTACT_ISOLATION=process` an isolation WORKER is a separate process
        /// with its own `FsStore` writing the SAME `objects.log`, so a parent that
        /// caches a parse must still see what the worker created. The parent learns
        /// this from the worker's REAP — `Store::note_foreign_write`, which
        /// `ProcessExecutor` calls the moment a worker subprocess exits — not from a
        /// file-metadata fingerprint (mtime/length, which cannot prove a change).
        ///
        /// The middle assertion is the mutation check: it pins that the cache is real
        /// and that the reap hook is what clears it. Delete the `note_foreign_write`
        /// call from `process_exec.rs` and the LAST assertion fails — this test cannot
        /// pass vacuously.
        fn fsstore_index_cache_yields_to_a_reaped_workers_write() {
            let dir = tempfile::tempdir().unwrap();
            let parent = FsStore::open(dir.path()).unwrap();
            let mut a = BTreeMap::new();
            a.insert("k".to_string(), serde_json::Value::from("v".to_string()));
            parent.put_attrs("things/1", &a).unwrap();
            assert_eq!(parent.list_objects().unwrap(), vec!["things/1".to_string()]); // warm

            // A stand-in for the isolation worker: a SECOND `FsStore` over the same
            // data dir, exactly as the re-exec'd subprocess opens it.
            {
                let worker = FsStore::open(dir.path()).unwrap();
                worker.put_attrs("things/2", &a).unwrap();
                assert_eq!(
                    worker.list_objects().unwrap(),
                    vec!["things/1".to_string(), "things/2".to_string()],
                    "the worker's own view of the shared index is wrong"
                );
            } // the worker process exits here

            // Mutation check: until the parent is told the worker finished, its cache
            // is stale — which is precisely why the reap hook below is load-bearing.
            assert_eq!(
                parent.list_objects().unwrap(),
                vec!["things/1".to_string()],
                "expected the parent's cached parse here; if this fails the cache is not \
                 engaged and the freshness assertion below proves nothing"
            );

            parent.note_foreign_write(); // what ProcessExecutor does on worker reap
            assert_eq!(
                parent.list_objects().unwrap(),
                vec!["things/1".to_string(), "things/2".to_string()],
                "the parent served a cached index that predates a REAPED worker's write \
                 — the freshness guarantee (review OPS-1) the first attempt was declined on"
            );
        }
        crate::tests::test_support::run_cases!(
            fsstore_query_out_of_scope_cursor_falls_back_safely,
            fsstore_repeated_reads_parse_the_object_index_once,
            fsstore_index_cache_yields_to_this_processs_own_writes,
            fsstore_index_cache_yields_to_a_reaped_workers_write,
        );
    }

    #[test]
    fn fsstore_index_cache_yields_cases() {
        /// The same, for a worker DELETE: a reaped worker's prune must not be masked
        /// by the parent's cached parse (an object that no longer exists must stop
        /// being listed).
        fn fsstore_index_cache_yields_to_a_reaped_workers_delete() {
            let dir = tempfile::tempdir().unwrap();
            let parent = FsStore::open(dir.path()).unwrap();
            let mut a = BTreeMap::new();
            a.insert("k".to_string(), serde_json::Value::from("v".to_string()));
            parent.put_attrs("things/1", &a).unwrap();
            parent.put_attrs("things/2", &a).unwrap();
            assert_eq!(parent.list_objects().unwrap().len(), 2); // warm

            {
                let worker = FsStore::open(dir.path()).unwrap();
                worker.delete_attrs("things/1").unwrap();
            }
            parent.note_foreign_write();
            assert_eq!(
                parent.list_objects().unwrap(),
                vec!["things/2".to_string()],
                "the parent kept listing an object a reaped worker deleted"
            );
        }
        /// The cache must never change WHAT a read returns — only how often the file
        /// is parsed. Rows and ordering stay byte-identical to a cold store's
        /// (ADR-0077 §"What is NOT asked for").
        fn fsstore_index_cache_returns_the_same_rows_as_a_cold_store() {
            let dir = tempfile::tempdir().unwrap();
            let warm = FsStore::open(dir.path()).unwrap();
            seed_feed(&warm);
            let q =
                Query { prefix: "feed/".to_string(), order_by: Some("ts".to_string()), limit: 3, ..Default::default() };
            let (warm_rows, warm_next) = warm.query(&q).unwrap();
            let (warm_rows2, _) = warm.query(&q).unwrap(); // now served from cache
            let cold = FsStore::open(dir.path()).unwrap();
            let (cold_rows, cold_next) = cold.query(&q).unwrap();
            assert_eq!(qpaths(&warm_rows), qpaths(&cold_rows));
            assert_eq!(qpaths(&warm_rows2), qpaths(&cold_rows));
            assert_eq!(warm_next.map(|c| c.path), cold_next.map(|c| c.path));
            assert_eq!(warm.list_objects().unwrap(), cold.list_objects().unwrap());
        }
        fn memstore_delete_attrs_prunes_data_and_index() {
            let s = MemStore::new();
            let mut a = BTreeMap::new();
            a.insert("k".to_string(), serde_json::Value::from("v".to_string()));
            s.put_attrs("things/1", &a).unwrap();
            s.put_attrs("things/2", &a).unwrap();
            assert_eq!(s.list_objects().unwrap().len(), 2);
            s.delete_attrs("things/1").unwrap();
            // Both the data and the index entry are gone.
            assert!(s.get_attrs("things/1").unwrap().is_empty());
            assert_eq!(s.list_objects().unwrap(), vec!["things/2".to_string()]);
            // Deleting a path that was never written is a silent no-op.
            s.delete_attrs("never/written").unwrap();
            assert_eq!(s.list_objects().unwrap(), vec!["things/2".to_string()]);
        }
        fn fsstore_delete_attrs_prunes_file_index_and_survives_reopen() {
            let dir = tempfile::tempdir().unwrap();
            let mut a = BTreeMap::new();
            a.insert("k".to_string(), serde_json::Value::from("v".to_string()));
            {
                let s = FsStore::open(dir.path()).unwrap();
                s.put_attrs("things/1", &a).unwrap();
                s.put_attrs("things/2", &a).unwrap();
                s.delete_attrs("things/1").unwrap();
                // Data file gone, index pruned (not just the in-process cache).
                assert!(s.get_attrs("things/1").unwrap().is_empty());
                assert_eq!(s.list_objects().unwrap(), vec!["things/2".to_string()]);
                // Deleting a missing path is a no-op.
                s.delete_attrs("things/1").unwrap();
                assert_eq!(s.list_objects().unwrap(), vec!["things/2".to_string()]);
            }
            // Reopen: the prune was written to objects.log on disk, not just cached.
            let s2 = FsStore::open(dir.path()).unwrap();
            assert_eq!(s2.list_objects().unwrap(), vec!["things/2".to_string()]);
        }
        crate::tests::test_support::run_cases!(
            fsstore_index_cache_yields_to_a_reaped_workers_delete,
            fsstore_index_cache_returns_the_same_rows_as_a_cold_store,
            memstore_delete_attrs_prunes_data_and_index,
            fsstore_delete_attrs_prunes_file_index_and_survives_reopen,
        );
    }

    #[test]
    fn fsstore_list_objects_persist_cases() {
        fn fsstore_list_objects_persist_across_reopen() {
            let dir = tempfile::tempdir().unwrap();
            let mut a = BTreeMap::new();
            a.insert("k".to_string(), serde_json::Value::from("v".to_string()));
            {
                let s = FsStore::open(dir.path()).unwrap();
                assert!(s.list_objects().unwrap().is_empty());
                s.put_attrs("docs/intro", &a).unwrap();
                s.put_attrs("counters/1", &a).unwrap();
                // A repeat write to an existing path doesn't duplicate the index entry.
                s.put_attrs("counters/1", &a).unwrap();
                s.put_attrs("@shared/counters/{id}", &a).unwrap();
                // Sorted.
                assert_eq!(s.list_objects().unwrap(), vec!["@shared/counters/{id}", "counters/1", "docs/intro"]);
                // The index lives at objects.log.
                assert!(dir.path().join("objects.log").exists());
            }
            // Reopen: the index is reloaded from objects.log (the state filenames are
            // path hashes, so this is the only way the paths survive a restart).
            let s2 = FsStore::open(dir.path()).unwrap();
            assert_eq!(s2.list_objects().unwrap(), vec!["@shared/counters/{id}", "counters/1", "docs/intro"]);
        }
        /// A corrupt or unreadable `objects.log` is an error, never an empty index. The
        /// store may refuse at `open` or on the first index read/write; what it must not
        /// do is answer as if no object existed, or rewrite the damaged file.
        fn fsstore_corrupt_object_index_fails_closed_and_is_never_overwritten() {
            let dir = tempfile::tempdir().unwrap();
            let mut a = BTreeMap::new();
            a.insert("k".to_string(), serde_json::Value::from("v".to_string()));
            {
                let s = FsStore::open(dir.path()).unwrap();
                s.put_attrs("docs/intro", &a).unwrap();
                s.put_attrs("docs/other", &a).unwrap();
            }
            let garbage: &[u8] = b"{ this is not json";
            fs::write(dir.path().join("objects.log"), garbage).unwrap();
            match FsStore::open(dir.path()) {
                Err(_) => {} // refusing at open is fail-closed
                Ok(s) => {
                    assert!(s.list_objects().is_err(), "a corrupt index must not list as empty");
                    assert!(s.query(&Query::default()).is_err(), "a corrupt index must not query as empty");
                    assert!(s.put_attrs("docs/new", &a).is_err(), "a write needing the index must fail");
                    assert!(s.delete_attrs("docs/intro").is_err(), "a delete needing the index must fail");
                }
            }
            assert_eq!(
                fs::read(dir.path().join("objects.log")).unwrap(),
                garbage,
                "the damaged index must be left for the operator, not rewritten"
            );
        }
        /// The same, when the file is damaged under a running store (another process, a
        /// disk fault): the write path's read-merge-write must not start from empty and
        /// drop every other object.
        fn fsstore_put_after_index_damage_does_not_drop_the_other_objects() {
            let dir = tempfile::tempdir().unwrap();
            let mut a = BTreeMap::new();
            a.insert("k".to_string(), "v".into());
            let s = FsStore::open(dir.path()).unwrap();
            s.put_attrs("docs/intro", &a).unwrap();
            s.put_attrs("docs/other", &a).unwrap();
            let index = dir.path().join("objects.log");
            let garbage: &[u8] = b"\x00\x01 not json";
            fs::write(&index, garbage).unwrap();
            assert!(s.put_attrs("docs/new", &a).is_err(), "a write that must update a damaged index fails");
            assert_eq!(
                fs::read(&index).unwrap(),
                garbage,
                "the put must not replace the damaged index with a one-entry one"
            );
            assert!(s.delete_attrs("docs/other").is_err(), "a delete that must prune a damaged index fails");
            assert_eq!(fs::read(&index).unwrap(), garbage, "the delete must not rewrite the damaged index");
        }
        /// An unreadable index (here a directory in its place) is the same error, while a
        /// MISSING file stays an empty index (a fresh store).
        fn fsstore_unreadable_object_index_fails_closed_but_missing_is_empty() {
            let dir = tempfile::tempdir().unwrap();
            {
                let s = FsStore::open(dir.path()).unwrap();
                assert!(s.list_objects().unwrap().is_empty(), "no objects.log yet: empty, not an error");
            }
            let index = dir.path().join("objects.log");
            fs::create_dir(&index).unwrap();
            let mut a = BTreeMap::new();
            a.insert("k".to_string(), "v".into());
            if let Ok(s) = FsStore::open(dir.path()) {
                assert!(s.list_objects().is_err(), "an unreadable index must not list as empty");
                assert!(s.put_attrs("docs/new", &a).is_err());
            }
            assert!(index.is_dir(), "the unreadable index is left alone");
        }
        crate::tests::test_support::run_cases!(
            fsstore_list_objects_persist_across_reopen,
            fsstore_corrupt_object_index_fails_closed_and_is_never_overwritten,
            fsstore_put_after_index_damage_does_not_drop_the_other_objects,
            fsstore_unreadable_object_index_fails_closed_but_missing_is_empty,
        );
    }

    fn rec(route: &str, sha: &str) -> DeploymentRecord {
        DeploymentRecord {
            call_owners: Default::default(),
            code_written_by: None,
            code_full_authority: false,
            code_written_delegated: false,
            declarations_written_by: None,
            props_written_by: None,
            route: route.to_string(),
            kind: VerbKind::Action,
            sha256: sha.to_string(),
            fuel: 1,
            memory_bytes: 2,
            wall_clock_ms: 3,
            allowed_calls: vec!["x:y".to_string()],
            action_calls: Default::default(),
            imports: vec!["rest-act:plugin/host".to_string()],
            source_media_type: "application/wasm".to_string(),
            created_at_unix: 42,
            owner: "anonymous".to_string(),
            read: vec!["public".to_string()],
            execute: vec!["public".to_string()],
            write: vec!["owner".to_string()],
            granted_compose: true,
            granted_data: true,
            granted_event: true,
            granted_llm: true,
            grants_held: None,
            http: None,
            produces: Some("text/html".to_string()),
            description: None,
            requires: Vec::new(),
            input_schema: None,
            output_schema: None,
            source_sha256: None,
            component: false,
            data_properties: vec![],
            runs_as_owner: false,
            invoker_grant: false,
            invoker_via: Vec::new(),
            paused: false,
            deployed_by: None,
            first_deployed_at_unix: None,
            code_deployed_at_unix: None,
            history: vec![],
            delegation: Default::default(),
        }
    }

    #[test]
    fn deployment_record_without_paused_cases() {
        fn deployment_record_without_paused_loads_unpaused() {
            // ADR-0111 D4: a record written before `paused` existed loads unpaused, and an
            // unpaused record serializes without the member (byte-identical to the old shape).
            let mut v = serde_json::to_value(rec("a:b", "sha")).unwrap();
            assert!(v.get("paused").is_none(), "unpaused record omits the member");
            v.as_object_mut().unwrap().remove("paused");
            let loaded: DeploymentRecord = serde_json::from_value(v).unwrap();
            assert!(!loaded.paused);
            let mut p = loaded;
            p.paused = true;
            let j = serde_json::to_value(&p).unwrap();
            assert_eq!(j["paused"], true);
            assert!(serde_json::from_value::<DeploymentRecord>(j).unwrap().paused);
        }
        /// Only a deployment creates a definition: a code or policy write with no prior record names no writer.
        fn apply_writers_without_a_prior_record_sets_them_only_for_a_deployment() {
            for (authored, want) in
                [(Authored::Deployment, Some("alice")), (Authored::Code, None), (Authored::Nothing, None)]
            {
                let mut r = rec("w:act", "h");
                r.apply_writers(None, authored, Some("alice"), false);
                let want = want.map(str::to_string);
                assert_eq!(
                    (&r.code_written_by, &r.declarations_written_by, &r.props_written_by),
                    (&want, &want, &want),
                    "{authored:?}"
                );
            }
        }
        /// ADR-0196 D3: only the owner's own write sets either mark, a policy write carries them, and a verb whose
        /// owner moved to its writer (or a record with neither mark) reads as another principal's.
        fn code_writer_reads_the_marks_only_for_the_owners_own_write() {
            use crate::registry::CodeWriter::{NotOwner, OwnerDelegated, OwnerFull};
            let mut r = rec("w:act", "h");
            r.owner = "alice".to_string();
            let first = r.clone();
            for (authored, writer, delegated, want) in [
                (Authored::Deployment, "alice", false, OwnerFull),
                (Authored::Deployment, "alice", true, OwnerDelegated),
                (Authored::Code, "alice", false, OwnerFull),
                (Authored::Code, "alice", true, OwnerDelegated),
                (Authored::Code, "bob", false, NotOwner),
                (Authored::Code, "bob", true, NotOwner),
            ] {
                let mut next = r.clone();
                next.apply_writers(Some(&first), authored, Some(writer), delegated);
                assert_eq!(next.code_writer(), want, "{authored:?} by {writer} delegated={delegated}");
                let mut policy = next.clone();
                policy.apply_writers(Some(&next), Authored::Nothing, Some("alice"), false);
                assert_eq!(policy.code_writer(), want, "a policy write carries {want:?}");
                // The verb moves to the principal who wrote its code: that is not the owner having written it.
                let mut moved = next.clone();
                moved.owner = writer.to_string();
                if writer != "alice" {
                    assert_eq!(moved.code_writer(), NotOwner, "reowned to its writer");
                }
            }
            let mut legacy = r.clone();
            legacy.code_written_by = Some("alice".to_string());
            assert_eq!(legacy.code_writer(), NotOwner, "the owner as writer with neither mark fails closed");
        }
        fn fsstore_blob_round_trip_and_write_once() {
            let dir = tempfile::tempdir().unwrap();
            let s = FsStore::open(dir.path()).unwrap();
            assert_eq!(s.label(), "filesystem (durable)");
            assert!(s.blob_unbounded("nope").unwrap().is_none());
            // Use the REAL content address (MIN-1 verifies it on read).
            let first = sha256_hex(b"first");
            s.put_blob(&first, b"first").unwrap();
            assert_eq!(s.blob_unbounded(&first).unwrap().as_deref(), Some(&b"first"[..]));
            // content-addressed: a second put under the same key is a no-op.
            s.put_blob(&first, b"second").unwrap();
            assert_eq!(s.blob_unbounded(&first).unwrap().as_deref(), Some(&b"first"[..]));
            // The blob lives at blobs/<sha>.wasm.
            assert!(dir.path().join(format!("blobs/{first}.wasm")).exists());
        }
        fn fsstore_get_blob_rejects_corrupt_content_address() {
            // MIN-1: a blob whose on-disk bytes don't hash to its key is refused (disk
            // corruption / tampering of the untrusted-code TCB), not served.
            let dir = tempfile::tempdir().unwrap();
            let s = FsStore::open(dir.path()).unwrap();
            let key = sha256_hex(b"good");
            s.put_blob(&key, b"good").unwrap();
            // Corrupt the stored bytes in place.
            fs::write(dir.path().join(format!("blobs/{key}.wasm")), b"tampered").unwrap();
            let err = s.blob_unbounded(&key).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(
                is_blob_integrity_fault(&err),
                "a hash mismatch is an integrity fault (500), not a store error (503)"
            );
        }
        crate::tests::test_support::run_cases!(
            deployment_record_without_paused_loads_unpaused,
            apply_writers_without_a_prior_record_sets_them_only_for_a_deployment,
            code_writer_reads_the_marks_only_for_the_owners_own_write,
            fsstore_blob_round_trip_and_write_once,
            fsstore_get_blob_rejects_corrupt_content_address,
        );
    }

    // ---- F-2 (2026-09-24): a corrupt FS deployment manifest must error, ----
    // ---- never silently load as empty -------------------------------------
    //
    // `FsStore::open` (line ~1361) parses `deployments.json` with
    // `serde_json::from_slice(&data).unwrap_or_default()` — a corrupt-but-
    // PRESENT manifest is swallowed into an empty `HashMap`, unlike:
    //   - the sibling `format.json` stamp two blocks above it in the SAME
    //     function, which refuses to load on an unparseable stamp;
    //   - `FsStore::get_attrs` (line ~1547), fixed under ADR-0100 D10 to
    //     turn a `Category::Data` parse failure into a position-only error
    //     ("invalid stored-object record at line L column C") instead of
    //     echoing the stored bytes;
    //   - the PostgreSQL backend's `deployments()`/`deployment()`
    //     (`pg/store.rs`'s `map_deployment_row_err`), which turns the same
    //     condition into `io::Error::other("invalid deployments record
    //     (schema mismatch)")` — no stored content, no position (`from_value`
    //     has none) — which reaches HTTP as 503 `unavailable` via
    //     `DeployError::Io` (`management.rs`'s deploy/rollback handlers).
    //
    // A sentinel value is planted inside the corrupt JSON's `fuel` field
    // (declared `u64`) so a type-mismatch error that echoes the offending
    // scalar (serde's default `Display`, e.g. `invalid type: string
    // "SENTINEL-…", expected u64`) is caught by these pins.
    const CORRUPT_MANIFEST_SENTINEL: &str = "SENTINEL-FS-MANIFEST-CORRUPT-7f19";

    fn corrupt_manifest_bytes() -> Vec<u8> {
        format!(
            r#"[{{"route":"z:z","kind":"action","sha256":"z","fuel":"{CORRUPT_MANIFEST_SENTINEL}","memory_bytes":1,"wall_clock_ms":1}}]"#
        )
        .into_bytes()
    }

    #[test]
    fn fsstore_deployments_persist_cases() {
        fn fsstore_deployments_persist_across_reopen() {
            let dir = tempfile::tempdir().unwrap();
            {
                let s = FsStore::open(dir.path()).unwrap();
                s.put_deployment(&rec("a:b", "h1")).unwrap();
                s.put_deployment(&rec("c:d", "h2")).unwrap();
                assert_eq!(s.deployments().unwrap().len(), 2);
                s.delete_deployment("a:b").unwrap();
                // Deleting a missing route is a silent no-op.
                s.delete_deployment("missing:route").unwrap();
                assert_eq!(s.deployments().unwrap().len(), 1);
            }
            // Reopen: the manifest is reloaded from deployments.json.
            let s2 = FsStore::open(dir.path()).unwrap();
            let recs = s2.deployments().unwrap();
            assert_eq!(recs.len(), 1);
            assert_eq!(recs[0].route, "c:d");
            assert_eq!(recs[0].produces.as_deref(), Some("text/html"));
        }
        /// Opening a store whose `deployments.json` exists but fails to
        /// parse must error: loading it as zero deployments would be
        /// indistinguishable from "no deployments were ever made".
        fn fsstore_open_errors_on_corrupt_present_deployment_manifest() {
            let dir = tempfile::tempdir().unwrap();
            {
                let s = FsStore::open(dir.path()).unwrap();
                s.put_deployment(&rec("a:b", "h1")).unwrap();
            }
            fs::write(dir.path().join("deployments.json"), corrupt_manifest_bytes()).unwrap();
            let reopened = FsStore::open(dir.path());
            assert!(
                reopened.is_err(),
                "a corrupt-but-present deployments.json must fail to open, not silently load as \
                 empty (got Ok with {:?} deployments)",
                reopened.map(|s| s.deployments().unwrap().len())
            );
        }
        /// A refused `open` must never change the data dir first: an `open` that ran `create_dir_all(blobs/)`/
        /// `create_dir_all(state/)` and wrote a fresh `format.json` BEFORE validating the manifests would, live on a
        /// stampless dir holding only a corrupt `deployments.json`, leave the refusal's own remediation text ("restore
        /// deployments from a backup, or move the file aside to start with no deployments") describing a dir it did not
        /// refuse to open. This pin starts
        /// with a dir holding ONLY a corrupt `deployments.json` (no `format.json`,
        /// no `blobs/`, no `state/` — the exact stampless shape that exposes
        /// it) and asserts the listing is byte-for-byte the same after the
        /// refusal.
        fn fsstore_open_refused_by_a_corrupt_manifest_leaves_the_dir_listing_unchanged() {
            let dir = tempfile::tempdir().unwrap();
            fs::write(dir.path().join("deployments.json"), corrupt_manifest_bytes()).unwrap();
            let before: std::collections::BTreeSet<String> = fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(
                before,
                std::collections::BTreeSet::from(["deployments.json".to_string()]),
                "sanity: the dir must start with ONLY the corrupt manifest"
            );

            assert!(FsStore::open(dir.path()).is_err());

            let after: std::collections::BTreeSet<String> = fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(
                after, before,
                "a refused open() must never create blobs/, state/ or format.json first — the dir \
                 must look exactly as it did before the refused open, matching the refusal's own \
                 remediation text"
            );
        }
        /// Once `open` reports the corruption, its error text must
        /// never echo the manifest's own bytes (mirrors `get_attrs`'s and PG's
        /// `map_deployment_row_err`'s position/kind-only substitution) — a
        /// deployer's own route/policy/subject strings live in this file.
        fn fsstore_open_corrupt_manifest_error_never_echoes_stored_bytes() {
            let dir = tempfile::tempdir().unwrap();
            FsStore::open(dir.path()).unwrap();
            fs::write(dir.path().join("deployments.json"), corrupt_manifest_bytes()).unwrap();
            let err = match FsStore::open(dir.path()) {
                Err(e) => e,
                Ok(_) => panic!(
                    "must error on a corrupt manifest (see \
                     fsstore_open_errors_on_corrupt_present_deployment_manifest)"
                ),
            };
            let text = err.to_string();
            assert!(!text.contains(CORRUPT_MANIFEST_SENTINEL), "error text echoes the stored bytes verbatim: {text:?}");
        }
        crate::tests::test_support::run_cases!(
            fsstore_deployments_persist_across_reopen,
            fsstore_open_errors_on_corrupt_present_deployment_manifest,
            fsstore_open_refused_by_a_corrupt_manifest_leaves_the_dir_listing_unchanged,
            fsstore_open_corrupt_manifest_error_never_echoes_stored_bytes,
        );
    }

    #[test]
    fn fsstore_corrupt_manifest_cases() {
        /// The worst consequence — proved, not assumed. A
        /// corrupt-but-present manifest read as empty at `open` would let the NEXT
        /// deploy blindly serialize that (wrongly empty) in-memory map back over
        /// the file, permanently destroying every pre-corruption deployment
        /// record with no signal. So `open` refuses to load at all: there is
        /// no live store to deploy against and the corrupt bytes are
        /// left completely untouched for forensics/manual recovery.
        fn fsstore_corrupt_manifest_then_deploy_history_loss() {
            let dir = tempfile::tempdir().unwrap();
            {
                let s = FsStore::open(dir.path()).unwrap();
                s.put_deployment(&rec("a:b", "h1")).unwrap();
                s.put_deployment(&rec("c:d", "h2")).unwrap();
            }
            let manifest_path = dir.path().join("deployments.json");
            let corrupt = corrupt_manifest_bytes();
            fs::write(&manifest_path, &corrupt).unwrap();

            match FsStore::open(dir.path()) {
                Err(_) => {
                    // Fixed behavior: refusing to load must not touch the file.
                    let after = fs::read(&manifest_path).unwrap();
                    assert_eq!(
                        after, corrupt,
                        "a refused open must leave the corrupt manifest byte-for-byte untouched"
                    );
                }
                Ok(reopened) => {
                    // Precondition for the defect this test exists to prove.
                    assert_eq!(
                        reopened.deployments().unwrap().len(),
                        0,
                        "defect precondition: a corrupt manifest silently loads as empty"
                    );
                    reopened.put_deployment(&rec("e:f", "h3")).unwrap();
                    let after = fs::read(&manifest_path).unwrap();
                    let routes: Vec<String> = serde_json::from_slice::<Vec<DeploymentRecord>>(&after)
                        .unwrap()
                        .into_iter()
                        .map(|r| r.route)
                        .collect();
                    panic!(
                        "HISTORY LOSS CONFIRMED: after a silent-empty read + one deploy, \
                         deployments.json now contains only {routes:?} — the pre-corruption \
                         records 'a:b' and 'c:d' are permanently gone. FsStore::open must error on \
                         a corrupt-but-present manifest instead of defaulting to empty (see \
                         fsstore_open_errors_on_corrupt_present_deployment_manifest)."
                    );
                }
            }
        }
        /// Even short of a full re-`open`, a LIVE store handle must
        /// never blindly clobber a manifest that was externally corrupted under
        /// it (disk corruption, a manual edit, another process) — "no write path
        /// may overwrite a manifest it failed to parse". `put_deployment`
        /// must read the file first rather than just serialize its in-memory map over
        /// whatever is there, which would silently erase the evidence of corruption.
        fn fsstore_put_deployment_refuses_to_overwrite_externally_corrupted_manifest() {
            let dir = tempfile::tempdir().unwrap();
            let s = FsStore::open(dir.path()).unwrap();
            s.put_deployment(&rec("a:b", "h1")).unwrap();
            let manifest_path = dir.path().join("deployments.json");
            let corrupt = corrupt_manifest_bytes();
            fs::write(&manifest_path, &corrupt).unwrap();

            let result = s.put_deployment(&rec("c:d", "h2"));
            assert!(
                result.is_err(),
                "put_deployment must refuse to write once the on-disk manifest fails to parse, not \
                 silently overwrite it"
            );
            let after = fs::read(&manifest_path).unwrap();
            assert_eq!(after, corrupt, "a refused write must leave the corrupted manifest byte-for-byte untouched");
        }
        /// Both `put_deployment` and `delete_deployment` carry the
        /// read-before-write tripwire — this is `delete_deployment`'s half, mirroring
        /// the `put_deployment` pin above.
        fn fsstore_delete_deployment_refuses_to_overwrite_externally_corrupted_manifest() {
            let dir = tempfile::tempdir().unwrap();
            let s = FsStore::open(dir.path()).unwrap();
            s.put_deployment(&rec("a:b", "h1")).unwrap();
            s.put_deployment(&rec("c:d", "h2")).unwrap();
            let manifest_path = dir.path().join("deployments.json");
            let corrupt = corrupt_manifest_bytes();
            fs::write(&manifest_path, &corrupt).unwrap();

            let result = s.delete_deployment("a:b");
            assert!(
                result.is_err(),
                "delete_deployment must refuse to write once the on-disk manifest fails to parse, \
                 not silently overwrite it"
            );
            let after = fs::read(&manifest_path).unwrap();
            assert_eq!(
                after, corrupt,
                "a refused delete-write must leave the corrupted manifest byte-for-byte untouched"
            );
        }
        /// the on-disk byte-unchanged pins above don't prove
        /// the in-memory CACHE stayed untouched too — `deployments()` reads
        /// `self.manifest` (the cache), never the disk file, so a refusal that
        /// mutated `map` before the tripwire check would still show `after ==
        /// corrupt` on disk while silently drifting the live cache from what a
        /// concurrent reader (or the registry that resolves verbs from it) sees.
        /// This pin — moving the tripwire's placement relative to `map.insert` —
        /// is exactly what a mutation of that ordering would break (see the sibling
        /// test below this one: with the ordering reverted it fails while the
        /// byte-unchanged pins above stay green).
        fn fsstore_put_deployment_refused_write_leaves_the_in_memory_cache_untouched() {
            let dir = tempfile::tempdir().unwrap();
            let s = FsStore::open(dir.path()).unwrap();
            s.put_deployment(&rec("a:b", "h1")).unwrap();
            let manifest_path = dir.path().join("deployments.json");
            let corrupt = corrupt_manifest_bytes();
            fs::write(&manifest_path, &corrupt).unwrap();

            assert!(s.put_deployment(&rec("c:d", "h2")).is_err());
            let cached: Vec<String> = s.deployments().unwrap().into_iter().map(|r| r.route).collect();
            assert_eq!(
                cached,
                vec!["a:b".to_string()],
                "a refused put_deployment must never insert into the in-memory cache — \
                 deployments() must keep showing exactly the pre-attempt content, not 'c:d' too"
            );
        }
        crate::tests::test_support::run_cases!(
            fsstore_corrupt_manifest_then_deploy_history_loss,
            fsstore_put_deployment_refuses_to_overwrite_externally_corrupted_manifest,
            fsstore_delete_deployment_refuses_to_overwrite_externally_corrupted_manifest,
            fsstore_put_deployment_refused_write_leaves_the_in_memory_cache_untouched,
        );
    }

    // ---- F-2 (2026-09-24): `registrations.json` has the IDENTICAL bug -------
    // ---- (state-F2.md's read-site map, line ~1371) — same two rules --------
    //
    // `registrations.json` is parsed by the exact same
    // `serde_json::from_slice(&data).unwrap_or_default()` pattern one block
    // below the deployments manifest in `FsStore::open`, and `put_registration`/
    // `delete_registration` have the identical no-read-before-write gap. These
    // four pins mirror the deployment pins above one-for-one.
    const CORRUPT_REGS_SENTINEL: &str = "SENTINEL-FS-REGS-CORRUPT-9c2e";

    fn corrupt_regs_bytes() -> Vec<u8> {
        format!(
            r#"[{{"id":"z","kind":"schedule","owner":"anonymous","target":"z:z","interval_seconds":"{CORRUPT_REGS_SENTINEL}","created_at_unix":0,"last_fired_unix":0}}]"#
        )
        .into_bytes()
    }

    #[test]
    fn fsstore_delete_deployment_refused_cases() {
        /// The `delete_deployment` half: mirrors the pin above.
        fn fsstore_delete_deployment_refused_write_leaves_the_in_memory_cache_untouched() {
            let dir = tempfile::tempdir().unwrap();
            let s = FsStore::open(dir.path()).unwrap();
            s.put_deployment(&rec("a:b", "h1")).unwrap();
            s.put_deployment(&rec("c:d", "h2")).unwrap();
            let manifest_path = dir.path().join("deployments.json");
            let corrupt = corrupt_manifest_bytes();
            fs::write(&manifest_path, &corrupt).unwrap();

            assert!(s.delete_deployment("a:b").is_err());
            let mut cached: Vec<String> = s.deployments().unwrap().into_iter().map(|r| r.route).collect();
            cached.sort();
            assert_eq!(
                cached,
                vec!["a:b".to_string(), "c:d".to_string()],
                "a refused delete_deployment must never remove from the in-memory cache — \
                 deployments() must keep showing 'a:b' still present, exactly the pre-attempt content"
            );
        }
        /// The `registrations.json` half — mirrors the two pins above.
        fn fsstore_put_registration_refused_write_leaves_the_in_memory_cache_untouched() {
            let dir = tempfile::tempdir().unwrap();
            let s = FsStore::open(dir.path()).unwrap();
            s.put_registration(&sample_registration("sub-1")).unwrap();
            let regs_path = dir.path().join("registrations.json");
            let corrupt = corrupt_regs_bytes();
            fs::write(&regs_path, &corrupt).unwrap();

            assert!(s.put_registration(&sample_registration("sub-2")).is_err());
            let cached: Vec<String> = s.registrations().unwrap().into_iter().map(|r| r.id).collect();
            assert_eq!(
                cached,
                vec!["sub-1".to_string()],
                "a refused put_registration must never insert into the in-memory cache"
            );
        }
        /// The `delete_registration` half.
        fn fsstore_delete_registration_refused_write_leaves_the_in_memory_cache_untouched() {
            let dir = tempfile::tempdir().unwrap();
            let s = FsStore::open(dir.path()).unwrap();
            s.put_registration(&sample_registration("sub-1")).unwrap();
            s.put_registration(&sample_registration("sub-2")).unwrap();
            let regs_path = dir.path().join("registrations.json");
            let corrupt = corrupt_regs_bytes();
            fs::write(&regs_path, &corrupt).unwrap();

            assert!(s.delete_registration("sub-1").is_err());
            let mut cached: Vec<String> = s.registrations().unwrap().into_iter().map(|r| r.id).collect();
            cached.sort();
            assert_eq!(
                cached,
                vec!["sub-1".to_string(), "sub-2".to_string()],
                "a refused delete_registration must never remove from the in-memory cache"
            );
        }
        /// Opening a store whose `registrations.json` exists but fails
        /// to parse must error, not succeed with zero registrations.
        fn fsstore_open_errors_on_corrupt_present_registration_manifest() {
            let dir = tempfile::tempdir().unwrap();
            {
                let s = FsStore::open(dir.path()).unwrap();
                s.put_registration(&sample_registration("sch-1")).unwrap();
            }
            fs::write(dir.path().join("registrations.json"), corrupt_regs_bytes()).unwrap();
            let reopened = FsStore::open(dir.path());
            assert!(
                reopened.is_err(),
                "a corrupt-but-present registrations.json must fail to open, not silently load as \
                 empty (got Ok with {:?} registrations)",
                reopened.map(|s| s.registrations().unwrap().len())
            );
        }
        crate::tests::test_support::run_cases!(
            fsstore_delete_deployment_refused_write_leaves_the_in_memory_cache_untouched,
            fsstore_put_registration_refused_write_leaves_the_in_memory_cache_untouched,
            fsstore_delete_registration_refused_write_leaves_the_in_memory_cache_untouched,
            fsstore_open_errors_on_corrupt_present_registration_manifest,
        );
    }

    #[test]
    fn fsstore_open_corrupt_registration_cases() {
        /// Once `open` reports the corruption, its error text must
        /// never echo the manifest's own bytes.
        fn fsstore_open_corrupt_registration_manifest_error_never_echoes_stored_bytes() {
            let dir = tempfile::tempdir().unwrap();
            FsStore::open(dir.path()).unwrap();
            fs::write(dir.path().join("registrations.json"), corrupt_regs_bytes()).unwrap();
            let err = match FsStore::open(dir.path()) {
                Err(e) => e,
                Ok(_) => panic!(
                    "must error on a corrupt manifest (see \
                     fsstore_open_errors_on_corrupt_present_registration_manifest)"
                ),
            };
            let text = err.to_string();
            assert!(!text.contains(CORRUPT_REGS_SENTINEL), "error text echoes the stored bytes verbatim: {text:?}");
        }
        /// A LIVE store handle must refuse a `put_registration` once
        /// the on-disk file is externally corrupted under it, rather than
        /// blindly clobbering it.
        fn fsstore_put_registration_refuses_to_overwrite_externally_corrupted_manifest() {
            let dir = tempfile::tempdir().unwrap();
            let s = FsStore::open(dir.path()).unwrap();
            s.put_registration(&sample_registration("sch-1")).unwrap();
            let manifest_path = dir.path().join("registrations.json");
            let corrupt = corrupt_regs_bytes();
            fs::write(&manifest_path, &corrupt).unwrap();

            let result = s.put_registration(&sample_registration("sch-2"));
            assert!(
                result.is_err(),
                "put_registration must refuse to write once the on-disk manifest fails to parse, \
                 not silently overwrite it"
            );
            let after = fs::read(&manifest_path).unwrap();
            assert_eq!(after, corrupt, "a refused write must leave the corrupted manifest byte-for-byte untouched");
        }
        /// `delete_registration`'s half of the same tripwire (the identical two rules as
        /// deployments, including the delete path).
        fn fsstore_delete_registration_refuses_to_overwrite_externally_corrupted_manifest() {
            let dir = tempfile::tempdir().unwrap();
            let s = FsStore::open(dir.path()).unwrap();
            s.put_registration(&sample_registration("sch-1")).unwrap();
            s.put_registration(&sample_registration("sch-2")).unwrap();
            let manifest_path = dir.path().join("registrations.json");
            let corrupt = corrupt_regs_bytes();
            fs::write(&manifest_path, &corrupt).unwrap();

            let result = s.delete_registration("sch-1");
            assert!(
                result.is_err(),
                "delete_registration must refuse to write once the on-disk manifest fails to parse, \
                 not silently overwrite it"
            );
            let after = fs::read(&manifest_path).unwrap();
            assert_eq!(
                after, corrupt,
                "a refused delete-write must leave the corrupted manifest byte-for-byte untouched"
            );
        }
        /// GREEN no-change: a MISSING registrations file keeps meaning "no
        /// registrations" — only a PRESENT-but-unparseable file becomes an error.
        fn fsstore_open_with_absent_registration_manifest_still_means_no_registrations() {
            let dir = tempfile::tempdir().unwrap();
            let s = FsStore::open(dir.path()).unwrap();
            assert!(s.registrations().unwrap().is_empty());
        }
        crate::tests::test_support::run_cases!(
            fsstore_open_corrupt_registration_manifest_error_never_echoes_stored_bytes,
            fsstore_put_registration_refuses_to_overwrite_externally_corrupted_manifest,
            fsstore_delete_registration_refuses_to_overwrite_externally_corrupted_manifest,
            fsstore_open_with_absent_registration_manifest_still_means_no_registrations,
        );
    }

    // ---- F-2 GREEN no-change: existing meanings must survive the fix -------

    #[test]
    fn fsstore_open_with_absent_cases() {
        /// GREEN no-change: a MISSING manifest (no file at all) keeps meaning "no
        /// deployments" — only a PRESENT-but-unparseable file becomes an error.
        fn fsstore_open_with_absent_manifest_still_means_no_deployments() {
            let dir = tempfile::tempdir().unwrap();
            let s = FsStore::open(dir.path()).unwrap();
            assert!(s.deployments().unwrap().is_empty());
        }
        /// A fresh key (no prior record at this route): both timestamps are set to
        /// the SAME "now", `deployed_by` is the caller performing this deploy, and
        /// the ring starts empty — there is nothing yet to supersede.
        fn apply_history_fresh_key_sets_matching_stamps_and_empty_ring() {
            let mut r = rec("a:b", "h1");
            r.apply_history(None, Some("alice".to_string()));
            assert!(r.history.is_empty());
            assert!(r.first_deployed_at_unix.is_some());
            assert_eq!(r.first_deployed_at_unix, r.code_deployed_at_unix);
            assert_eq!(r.deployed_by.as_deref(), Some("alice"));
        }
        /// A policy-only rewrite (deploy() re-persists the SAME code) pushes
        /// NOTHING to history and preserves both stamps from the prior record —
        /// even though a different `deployed_by_now` is passed in (the policy
        /// editor is not the code's deployer of record).
        fn apply_history_unchanged_triple_pushes_nothing_and_preserves_both_stamps() {
            let mut prior = rec("a:b", "h1");
            prior.deployed_by = Some("alice".to_string());
            prior.first_deployed_at_unix = Some(100);
            prior.code_deployed_at_unix = Some(100);
            prior.history = vec![DeploymentHistoryEntry {
                sha256: "h0".to_string(),
                source_sha256: None,
                source_media_type: None,
                kind: VerbKind::Action,
                deployed_by: Some("alice".to_string()),
                code_deployed_at_unix: Some(50),
                superseded_at_unix: 100,
                delegation: Default::default(),
            }];

            // Same route, same sha256/source_sha256/source_media_type: a policy
            // rewrite calls deploy() with unchanged code.
            let mut next = rec("a:b", "h1");
            next.apply_history(Some(&prior), Some("bob".to_string()));

            assert!(!next.history.is_empty(), "the existing ring must be carried forward, not wiped");
            assert_eq!(next.history, prior.history);
            assert_eq!(next.first_deployed_at_unix, Some(100));
            assert_eq!(
                next.code_deployed_at_unix,
                Some(100),
                "code_deployed_at_unix must NOT refresh on a no-op-triple rewrite"
            );
            assert_eq!(
                next.deployed_by.as_deref(),
                Some("alice"),
                "deployed_by must stay the CODE's deployer, not the policy editor"
            );
        }
        /// A code change (different sha256) pushes EXACTLY one entry carrying the
        /// superseded triple and honest-absent options, refreshes
        /// `code_deployed_at_unix` and `deployed_by` to the new deploy's identity,
        /// and carries `first_deployed_at_unix` forward verbatim.
        fn apply_history_code_change_pushes_exactly_one_entry() {
            let mut prior = rec("a:b", "h1");
            prior.kind = VerbKind::Function;
            prior.deployed_by = Some("alice".to_string());
            prior.first_deployed_at_unix = Some(100);
            prior.code_deployed_at_unix = Some(100);

            let mut next = rec("a:b", "h2"); // different sha256 = a code change
            next.apply_history(Some(&prior), Some("bob".to_string()));

            assert_eq!(next.history.len(), 1);
            let e = &next.history[0];
            assert_eq!(e.sha256, "h1");
            assert_eq!(e.source_sha256, None);
            assert_eq!(e.source_media_type, None, "a wasm entry never carries a source media type");
            assert_eq!(e.kind, VerbKind::Function);
            assert_eq!(e.deployed_by.as_deref(), Some("alice"));
            assert_eq!(e.code_deployed_at_unix, Some(100));
            assert!(e.superseded_at_unix > 0);

            assert_eq!(next.first_deployed_at_unix, Some(100), "carried forward verbatim");
            assert_eq!(next.deployed_by.as_deref(), Some("bob"), "the NEW deploy's identity");
            assert_ne!(next.code_deployed_at_unix, Some(100), "refreshed to now");
        }
        crate::tests::test_support::run_cases!(
            fsstore_open_with_absent_manifest_still_means_no_deployments,
            apply_history_fresh_key_sets_matching_stamps_and_empty_ring,
            apply_history_unchanged_triple_pushes_nothing_and_preserves_both_stamps,
            apply_history_code_change_pushes_exactly_one_entry,
        );
    }

    #[test]
    fn apply_history_cases() {
        /// A source-language verb's superseded entry carries `source_sha256` AND
        /// `source_media_type` (the paired presence a rollback echo needs).
        fn apply_history_source_verb_entry_carries_source_fields() {
            let mut prior = rec("a:b", "runner-sha");
            prior.source_sha256 = Some("src-1".to_string());
            prior.source_media_type = "text/javascript".to_string();

            let mut next = rec("a:b", "runner-sha");
            next.source_sha256 = Some("src-2".to_string()); // different source = a code change
            next.source_media_type = "text/javascript".to_string();
            next.apply_history(Some(&prior), None);

            assert_eq!(next.history.len(), 1);
            let e = &next.history[0];
            assert_eq!(e.sha256, "runner-sha");
            assert_eq!(e.source_sha256.as_deref(), Some("src-1"));
            assert_eq!(e.source_media_type.as_deref(), Some("text/javascript"));
        }
        /// PR #71 security review item 2 (the runner-upgrade phantom code
        /// change): a source verb's `sha256` names the SHARED RUNNER, not the
        /// verb's own code — so a runner rebuild (the `source_sha256`/
        /// `source_media_type` held IDENTICAL, only the runner `sha256` moving,
        /// exactly what happens on the downstream's normal rev-bump cadence)
        /// MUST NOT register as a code change: no push, `deployed_by` untouched,
        /// `code_deployed_at_unix` untouched. This is what a bare
        /// `PUT :verb/policy` on an existing source verb does after ANY runner
        /// rebuild — `set_policy` re-runs `deploy_source` with the CURRENT
        /// runner resolution, so its `sha256` differs from the stored record's
        /// even though nothing about THIS verb changed.
        fn apply_history_runner_upgrade_alone_is_not_a_code_change() {
            let mut prior = rec("a:b", "runner-sha-OLD");
            prior.source_sha256 = Some("src-1".to_string());
            prior.source_media_type = "text/javascript".to_string();
            prior.deployed_by = Some("alice".to_string());
            prior.code_deployed_at_unix = Some(100);
            prior.first_deployed_at_unix = Some(100);

            // Same source, same media type — ONLY the runner sha256 moved (a
            // rebuild between the original deploy and this policy rewrite).
            let mut next = rec("a:b", "runner-sha-NEW");
            next.source_sha256 = Some("src-1".to_string());
            next.source_media_type = "text/javascript".to_string();
            // The caller here is whoever is doing the (policy) rewrite, NOT the
            // code's original deployer — proving it is correctly IGNORED.
            next.apply_history(Some(&prior), Some("bob".to_string()));

            assert!(next.history.is_empty(), "a runner-sha-only difference must push NOTHING: {:?}", next.history);
            assert_eq!(
                next.deployed_by.as_deref(),
                Some("alice"),
                "deployed_by must stay the actual code's deployer, not whoever rewrote policy \
                 after a runner rebuild"
            );
            assert_eq!(
                next.code_deployed_at_unix,
                Some(100),
                "code_deployed_at_unix must not reset on a runner-only difference"
            );
            assert_eq!(next.first_deployed_at_unix, Some(100));
            // The CURRENT triple's reported sha256 still reflects the actual
            // (new) runner in service — only the HISTORY/attribution bookkeeping
            // treats it as unchanged, not the live record's own `sha256` field.
            assert_eq!(next.sha256, "runner-sha-NEW");
        }
        /// Anonymous deploys record `deployed_by` absent, never fabricated.
        fn apply_history_anonymous_deploy_leaves_deployed_by_absent() {
            let mut r = rec("a:b", "h1");
            r.apply_history(None, None);
            assert_eq!(r.deployed_by, None);
        }
        /// The ring is bounded at HISTORY_LIMIT: pushing an 11th entry drops the
        /// OLDEST (last, since the ring is newest-first).
        fn apply_history_ring_truncates_at_history_limit() {
            let mut prior = rec("a:b", "h-old");
            prior.history = (0..HISTORY_LIMIT)
                .map(|i| DeploymentHistoryEntry {
                    sha256: format!("h{i}"),
                    source_sha256: None,
                    source_media_type: None,
                    kind: VerbKind::Action,
                    deployed_by: None,
                    code_deployed_at_unix: None,
                    superseded_at_unix: i as u64,
                    delegation: Default::default(),
                })
                .collect();
            assert_eq!(prior.history.len(), HISTORY_LIMIT);
            let oldest = prior.history.last().cloned().unwrap();

            let mut next = rec("a:b", "h-new");
            next.apply_history(Some(&prior), None);

            assert_eq!(next.history.len(), HISTORY_LIMIT, "the ring stays bounded, not unbounded");
            assert_eq!(next.history[0].sha256, "h-old", "the just-superseded version is newest-first");
            assert!(
                !next.history.iter().any(|e| e.sha256 == oldest.sha256),
                "the oldest entry is dropped to make room"
            );
        }
        crate::tests::test_support::run_cases!(
            apply_history_source_verb_entry_carries_source_fields,
            apply_history_runner_upgrade_alone_is_not_a_code_change,
            apply_history_anonymous_deploy_leaves_deployed_by_absent,
            apply_history_ring_truncates_at_history_limit,
        );
    }

    #[test]
    fn apply_history_rollback_cases() {
        /// PR #71 security review item 6 (the idempotent-rollback asymmetry): a
        /// multi-hop rollback sequence (roll back past the MOST RECENT superseded
        /// version to an older one) must never leave the ring holding an entry
        /// that duplicates the code identity `apply_history` just made live —
        /// otherwise a client re-echoing that live triple would find it "in the
        /// ring" and silently no-op (204) through the stale residual, instead of
        /// getting the SAME 409 every other "echo names the live state" attempt
        /// gets. Sequence: C is superseded by B, B by A (live=A, history=[B, C]);
        /// roll back PAST B, straight to C.
        fn apply_history_rollback_past_a_ring_entry_dedupes_it_from_the_result() {
            // live = A; history = [B, C] (B is the most recent supersession, C
            // before it) — the shape after two ordinary code changes: C -> B -> A.
            let mut live_a = rec("a:b", "sha-A");
            live_a.history = vec![
                DeploymentHistoryEntry {
                    sha256: "sha-B".to_string(),
                    source_sha256: None,
                    source_media_type: None,
                    kind: VerbKind::Action,
                    deployed_by: None,
                    code_deployed_at_unix: None,
                    superseded_at_unix: 2,
                    delegation: Default::default(),
                },
                DeploymentHistoryEntry {
                    sha256: "sha-C".to_string(),
                    source_sha256: None,
                    source_media_type: None,
                    kind: VerbKind::Action,
                    deployed_by: None,
                    code_deployed_at_unix: None,
                    superseded_at_unix: 1,
                    delegation: Default::default(),
                },
            ];

            // Roll back to C: the caller's rollback() implementation would build
            // a record for C and call apply_history(Some(&live_a), ..) — mirror
            // that here directly (apply_history is exactly what wires the ring).
            let mut rolled_back_to_c = rec("a:b", "sha-C");
            rolled_back_to_c.apply_history(Some(&live_a), None);

            // A (the rolled-back-FROM state) is pushed; the ring must NOT still
            // contain C — C is now LIVE, not a superseded entry.
            assert!(
                !rolled_back_to_c.history.iter().any(|e| e.sha256 == "sha-C"),
                "the ring must never duplicate the record's own live identity: {:?}",
                rolled_back_to_c.history
            );
            assert!(
                rolled_back_to_c.history.iter().any(|e| e.sha256 == "sha-A"),
                "the rolled-back-FROM state (A) IS pushed: {:?}",
                rolled_back_to_c.history
            );
            // B is untouched — still an ordinary (non-live, non-duplicated) entry.
            assert!(rolled_back_to_c.history.iter().any(|e| e.sha256 == "sha-B"));
        }
        /// `DeploymentHistoryEntry`/the new `DeploymentRecord` fields round-trip
        /// through JSON with options honest-absent — no null-fabrication, and a
        /// record predating this ADR (no history/stamps in the JSON at all) still
        /// loads, exactly like every other `#[serde(default)]` field on this record.
        fn deployment_record_history_fields_are_honest_absent_and_load_pre_adr_records() {
            let mut r = rec("a:b", "h1");
            r.apply_history(None, Some("alice".to_string()));
            let v = serde_json::to_value(&r).unwrap();
            assert!(v.get("history").is_none(), "an empty ring is omitted entirely, not `[]`");

            let mut prior = rec("a:b", "h1");
            prior.deployed_by = Some("alice".to_string());
            prior.code_deployed_at_unix = Some(123);
            let mut next = rec("a:b", "h2");
            next.apply_history(Some(&prior), Some("bob".to_string()));
            let v = serde_json::to_value(&next).unwrap();
            let entry = &v["history"][0];
            // The wire key is the plain Rust field name (snake_case) — this record's
            // own established internal-storage convention (unlike the hand-built
            // camelCase HTTP response the management plane serves separately).
            assert!(entry.get("source_sha256").is_none(), "absent, not null-fabricated");
            assert!(entry.get("code_deployed_at_unix").is_some());

            // A pre-ADR record (no deployed_by/first_deployed_at_unix/
            // code_deployed_at_unix/history keys at all) still loads.
            let legacy = r#"{"route":"a:b","kind":"action","sha256":"h","fuel":1,
                "memory_bytes":2,"wall_clock_ms":3,"owner":"anonymous"}"#;
            let rec: DeploymentRecord = serde_json::from_str(legacy).unwrap();
            assert_eq!(rec.deployed_by, None);
            assert_eq!(rec.first_deployed_at_unix, None);
            assert_eq!(rec.code_deployed_at_unix, None);
            assert!(rec.history.is_empty());
        }
        /// The full round trip through BOTH durable-manifest backends: history and
        /// attribution stamps survive a store round trip identically (MemStore in
        /// process, FsStore across a reopen).
        fn deployment_history_round_trips_through_memstore_and_fsstore() {
            let mut prior = rec("a:b", "h1");
            prior.apply_history(None, Some("alice".to_string()));
            let mut next = rec("a:b", "h2");
            next.apply_history(Some(&prior), Some("bob".to_string()));

            let mem = MemStore::new();
            mem.put_deployment(&next).unwrap();
            let back = mem.deployment("a:b").unwrap().unwrap();
            assert_eq!(back.history.len(), 1);
            assert_eq!(back.deployed_by.as_deref(), Some("bob"));
            assert_eq!(back.first_deployed_at_unix, next.first_deployed_at_unix);

            let dir = tempfile::tempdir().unwrap();
            {
                let fs = FsStore::open(dir.path()).unwrap();
                fs.put_deployment(&next).unwrap();
            }
            let reopened = FsStore::open(dir.path()).unwrap();
            let back = reopened.deployment("a:b").unwrap().unwrap();
            assert_eq!(back.history.len(), 1);
            assert_eq!(back.history[0].sha256, "h1");
            assert_eq!(back.deployed_by.as_deref(), Some("bob"));
        }
        fn fsstore_attrs_round_trip_and_corrupt_is_error() {
            let dir = tempfile::tempdir().unwrap();
            let s = FsStore::open(dir.path()).unwrap();
            assert!(s.get_attrs("docs/1").unwrap().is_empty());
            let mut a = BTreeMap::new();
            a.insert("k".to_string(), serde_json::Value::from("v".to_string()));
            s.put_attrs("docs/1", &a).unwrap();
            assert_eq!(s.get_attrs("docs/1").unwrap().str_of("k"), Some("v"));
            // A corrupt/truncated state file is an error, not silently "no data".
            let state_file = dir.path().join("state").join(format!("{}.json", sha256_hex(b"docs/1")));
            fs::write(&state_file, b"{ this is not json").unwrap();
            assert!(s.get_attrs("docs/1").is_err());
        }
        crate::tests::test_support::run_cases!(
            apply_history_rollback_past_a_ring_entry_dedupes_it_from_the_result,
            deployment_record_history_fields_are_honest_absent_and_load_pre_adr_records,
            deployment_history_round_trips_through_memstore_and_fsstore,
            fsstore_attrs_round_trip_and_corrupt_is_error,
        );
    }

    #[test]
    fn property_def_record_round_cases() {
        fn property_def_record_round_trips_through_def() {
            // A record with explicit ACLs survives to_def → from_def unchanged.
            let r = PropertyDefRecord {
                name: "tag".to_string(),
                scope: "shared".to_string(),
                final_: true,
                ty: Some("string".to_string()),
                default: Some(serde_json::json!("d")),
                max_bytes: None,
                inherit: true,
                acl: AclRecord {
                    read: vec!["public".to_string()],
                    write: vec!["owner".to_string(), "role:admin".to_string()],
                },
            };
            let def = r.to_def();
            assert_eq!(def.name, "tag");
            assert!(def.final_);
            assert!(def.inherit);
            let back = PropertyDefRecord::from_def(&def);
            assert_eq!(back.scope, "shared");
            assert!(back.inherit);
            assert_eq!(back.acl.write, vec!["owner".to_string(), "role:admin".to_string()]);

            // An omitted ACL falls back to the world-read / owner-write defaults;
            // `inherit` defaults to false (no value inheritance unless opted in).
            let bare = PropertyDefRecord {
                name: "n".to_string(),
                scope: "instance".to_string(),
                final_: false,
                ty: None,
                default: None,
                max_bytes: None,
                inherit: false,
                acl: AclRecord::default(),
            };
            let bdef = bare.to_def();
            assert!(!bdef.inherit);
            let bdefaults = PropAcl::default_acl();
            assert_eq!(bdef.acl.read.len(), bdefaults.read.len());
            assert_eq!(bdef.acl.write.len(), bdefaults.write.len());
        }
        fn inherit_defaults_false_in_older_manifests() {
            // A serialized record without `inherit` (older manifest) deserializes to
            // false — backward compatible.
            let r: PropertyDefRecord = serde_json::from_str(r#"{"name":"x","scope":"instance"}"#).unwrap();
            assert!(!r.inherit);
        }
        fn a_stored_declaration_loads_leniently() {
            // The request parser is strict; loading a stored record is not.
            let r: PropertyDefRecord =
                serde_json::from_str(r#"{"name":"x","acl":{"read":["owner"]},"later":1}"#).unwrap();
            assert_eq!((r.scope.as_str(), r.acl.read.len(), r.acl.write.len()), ("instance", 1, 0));
        }
        fn object_policy_record_parses_and_fails_closed() {
            // A full, valid policy resolves to its matchers.
            let rec: ObjectPolicyRecord =
                serde_json::from_str(r#"{"read":["owner"],"write":["role:editor"],"delete":["public"]}"#).unwrap();
            let pol = rec.to_policy();
            assert_eq!(pol.read, vec![Subject::Owner]);
            assert_eq!(pol.write, vec![Subject::Role("editor".to_string())]);
            assert_eq!(pol.delete, vec![Subject::Public]);

            // A partial policy leaves an omitted write or delete owner-only.
            let partial: ObjectPolicyRecord = serde_json::from_str(r#"{"read":["owner"]}"#).unwrap();
            let pp = partial.to_policy();
            assert_eq!(pp.read, vec![Subject::Owner]);
            assert_eq!(pp.write, ObjectPolicy::default().write); // unchanged
            assert_eq!(pp.delete, ObjectPolicy::default().delete);

            // A malformed token admits nobody.
            // (`group:admins` is now a valid matcher — ADR-0032 — so use a genuinely
            // unknown prefix here.)
            let bad: ObjectPolicyRecord = serde_json::from_str(r#"{"read":["team:admins"]}"#).unwrap();
            assert!(matches!(bad.to_policy().read.as_slice(), [Subject::Never(_)]));

            // object_policy_from_attrs: absent → by owner; present → parsed.
            let mut attrs: Attrs = BTreeMap::new();
            // Nobody owns it, or `anonymous` does: public to read, and still written only by the owner.
            let unowned = object_policy_from_attrs(&attrs);
            assert_eq!(unowned.read, vec![Subject::Public]);
            assert_eq!((unowned.write, unowned.delete), (vec![Subject::Owner], vec![Subject::Owner]));
            attrs.insert("$owner".to_string(), serde_json::Value::from("anonymous"));
            assert_eq!(object_policy_from_attrs(&attrs).read, vec![Subject::Public]);
            attrs.insert("$owner".to_string(), serde_json::Value::from("alice"));
            assert_eq!(object_policy_from_attrs(&attrs), ObjectPolicy::default());
            assert_eq!(ObjectPolicy::default().read, vec![Subject::Owner]);
            attrs.insert("$policy".to_string(), serde_json::Value::from(r#"{"read":["owner"]}"#.to_string()));
            assert_eq!(object_policy_from_attrs(&attrs).read, vec![Subject::Owner]);
            // Unparseable $policy fails safe to the default (never deny-all).
            attrs.insert("$policy".to_string(), serde_json::Value::from("{not json".to_string()));
            assert_eq!(object_policy_from_attrs(&attrs), ObjectPolicy::default());
        }
        fn inherit_marker_parse_and_round_trip_compat() {
            // ADR-0062: the `inherit` marker parses; an UNMARKED / unparseable / absent
            // policy is not an anchor (fail-safe to non-governance).
            assert!(object_policy_marked_inherit(r#"{"inherit":true,"read":["owner"]}"#));
            assert!(!object_policy_marked_inherit(r#"{"read":["owner"]}"#));
            assert!(!object_policy_marked_inherit(r#"{"inherit":false}"#));
            assert!(!object_policy_marked_inherit("{not json"));

            // restact#221: an unknown top-level member is refused, never silently
            // dropped (a `deny` list, a typo or the `rules` form would otherwise fail
            // open on what the author meant). Known members still parse.
            assert!(!object_policy_parseable(r#"{"inherit":true,"read":["owner"],"extra":"ignored"}"#));
            assert!(!object_policy_parseable(r#"{"read":["public"],"deny":["sub:mallory"]}"#));
            assert!(!object_policy_parseable(r#"{"rules":[{"effect":"allow","subject":"owner","action":"read"}]}"#));
            assert!(object_policy_parseable(r#"{"inherit":true,"read":["owner"],"write":[],"delete":["owner"]}"#));
            let rec: ObjectPolicyRecord = serde_json::from_str(r#"{"inherit":true,"read":["owner"]}"#).unwrap();
            assert_eq!(rec.inherit, Inherit::Folder);
            assert_eq!(rec.read, vec!["owner".to_string()]);

            // An UNMARKED record serializes byte-identically to the pre-ADR-0062 shape
            // (the `inherit:false` marker is omitted), so existing `?meta=policy` output
            // is unchanged when the feature is unused.
            let unmarked = ObjectPolicyRecord { read: vec!["public".to_string()], ..Default::default() };
            let json = serde_json::to_string(&unmarked).unwrap();
            assert!(!json.contains("inherit"), "unmarked policy omits the marker: {json}");
            // A marked record DOES serialize the marker (raw read-back auditability).
            let marked = ObjectPolicyRecord { inherit: Inherit::Folder, ..Default::default() };
            assert!(serde_json::to_string(&marked).unwrap().contains("\"inherit\":true"));
        }
        crate::tests::test_support::run_cases!(
            property_def_record_round_trips_through_def,
            inherit_defaults_false_in_older_manifests,
            a_stored_declaration_loads_leniently,
            object_policy_record_parses_and_fails_closed,
            inherit_marker_parse_and_round_trip_compat,
        );
    }

    fn sample_deployment(route: &str) -> DeploymentRecord {
        serde_json::from_value(serde_json::json!({
            "route": route, "kind": "action", "sha256": "deadbeef",
            "fuel": 1, "memory_bytes": 1, "wall_clock_ms": 1
        }))
        .unwrap()
    }

    fn sample_registration(id: &str) -> RegistrationRecord {
        RegistrationRecord {
            target_owner: None,
            id: id.into(),
            kind: "schedule".into(),
            owner: "anonymous".into(),
            target: "demo:run".into(),
            interval_seconds: Some(60),
            topic: None,
            event: None,
            created_at_unix: 0,
            last_fired_unix: 0,
            grant: None,
            outcome: Default::default(),
        }
    }

    /// An isolation worker uses neither file while no verb was saved under a delegation, so it opens without them; what does ask reads the file first, and
    /// a write never puts an empty list over it.
    #[test]
    fn a_worker_leaves_registrations_and_grants_unread_until_asked() {
        let dir = tempfile::tempdir().unwrap();
        let s = FsStore::open(dir.path()).unwrap();
        s.put_registration(&sample_registration("sch-1")).unwrap();
        s.put_grant(&grant_fixture("g-1")).unwrap();
        let worker = || FsStore::open_for_worker(dir.path(), None, None).unwrap();
        let regs = |s: &FsStore| s.registrations().unwrap().into_iter().map(|r| r.id).collect::<Vec<_>>();
        let grants = |s: &FsStore| s.grants().unwrap().into_iter().map(|g| g.id).collect::<Vec<_>>();

        let w = worker();
        w.put_registration(&sample_registration("sch-2")).unwrap();
        w.put_grant(&grant_fixture("g-2")).unwrap();
        let fresh = FsStore::open(dir.path()).unwrap();
        assert_eq!(
            (regs(&fresh), grants(&fresh)),
            (vec!["sch-1".into(), "sch-2".into()], vec!["g-1".into(), "g-2".into()])
        );
        let w = worker();
        assert_eq!(regs(&w), ["sch-1", "sch-2"]);
        assert_eq!(w.grant("g-1").unwrap().map(|g| g.id).as_deref(), Some("g-1"));
        let w = worker();
        w.delete_registration("sch-2").unwrap();
        w.delete_grant("g-2").unwrap();
        let fresh = FsStore::open(dir.path()).unwrap();
        assert_eq!((regs(&fresh), grants(&fresh)), (vec!["sch-1".to_string()], vec!["g-1".to_string()]));

        for file in ["registrations.json", "grants.json"] {
            let path = dir.path().join(file);
            let good = fs::read(&path).unwrap();
            fs::write(&path, b"[{").unwrap();
            assert!(FsStore::open(dir.path()).is_err(), "{file}: the server opened over a damaged file");
            let w = worker();
            let (reads, writes) = match file {
                "grants.json" => (w.grants().err(), w.put_grant(&grant_fixture("g-3")).err()),
                _ => (w.registrations().err(), w.put_registration(&sample_registration("sch-3")).err()),
            };
            for e in [reads, writes] {
                assert!(e.is_some_and(|e| e.to_string().contains("is corrupt")), "{file}");
            }
            assert_eq!(fs::read(&path).unwrap(), b"[{", "{file}: a damaged file was changed");
            fs::write(&path, good).unwrap();
        }
    }

    /// A verb saved under a delegation is refused, or a hook skipped, by what its grant says, so a worker that cannot
    /// read the grants fails before the call starts.
    #[test]
    fn a_worker_reads_the_grants_at_open_where_a_verb_was_saved_under_one() {
        let dir = tempfile::tempdir().unwrap();
        let s = FsStore::open(dir.path()).unwrap();
        s.put_grant(&grant_fixture("g-1")).unwrap();
        s.put_deployment(&sample_deployment("things:poke")).unwrap();
        let worker = || FsStore::open_for_worker(dir.path(), None, None);
        let path = dir.path().join("grants.json");
        let good = fs::read(&path).unwrap();
        fs::write(&path, b"[{").unwrap();
        worker().expect("no verb needs a grant");

        let mut stamped = sample_deployment("things:sweep");
        let by = DelegatedWrite { grant: "g-1".into(), actor: "bob".into(), subject: "alice".into() };
        stamped.delegation.stamp = Some(by);
        s.put_deployment(&stamped).unwrap();
        let e = worker().err().expect("opened over grants a verb needs");
        assert!(e.to_string().contains("is corrupt"), "{e}");
        fs::write(&path, good).unwrap();
        assert!(worker().unwrap().grant("g-1").unwrap().is_some());
    }

    /// ADR-0047: `wipe_all` returns the store to a freshly-opened state — blobs,
    /// deployments, object state + index, and registrations all gone.
    fn assert_wipe_all(store: &dyn Store) {
        let bytes = b"component bytes";
        store.put_blob(&sha256_hex(bytes), bytes).unwrap();
        store.put_deployment(&sample_deployment("things:poke")).unwrap();
        let mut attrs = BTreeMap::new();
        attrs.insert("name".to_string(), serde_json::Value::from("stray".to_string()));
        store.put_attrs("things/1", &attrs).unwrap();
        store.put_registration(&sample_registration("sch-1")).unwrap();

        store.wipe_all().unwrap();

        assert_eq!(store.blob_unbounded(&sha256_hex(bytes)).unwrap(), None, "blobs wiped");
        assert!(store.deployments().unwrap().is_empty(), "deployments wiped");
        assert!(store.get_attrs("things/1").unwrap().is_empty(), "object state wiped");
        assert!(store.list_objects().unwrap().is_empty(), "object index wiped");
        assert!(store.registrations().unwrap().is_empty(), "registrations wiped");
        // Idempotent: a second wipe over the already-empty store succeeds.
        store.wipe_all().unwrap();
    }

    #[test]
    fn from_policy_round_trips_cases() {
        fn from_policy_round_trips_and_drops_never_on_corrupt_input() {
            // The forward render is the inverse of to_policy for canonical tokens.
            let rec: ObjectPolicyRecord =
                serde_json::from_str(r#"{"read":["public"],"write":["owner","role:editor"],"delete":["owner"]}"#)
                    .unwrap();
            let round = ObjectPolicyRecord::from_policy(&rec.to_policy());
            assert_eq!(round.read, vec!["public".to_string()]);
            assert_eq!(round.write, vec!["owner".to_string(), "role:editor".to_string()]);
            assert_eq!(round.delete, vec!["owner".to_string()]);

            // A corrupt/legacy $policy — valid JSON, unrecognized token — parses each
            // bad token to Subject::Never (only reachable via out-of-band store
            // corruption; every write refuses it). The
            // read-back render must DROP Never, never surface the literal "never"
            // sentinel (which a client could not re-PUT). Here `read` corrupts away to
            // empty while the valid `write`/`delete` survive.
            let mut attrs: Attrs = BTreeMap::new();
            attrs.insert(
                "$policy".to_string(),
                r#"{"read":["legacy-broken"],"write":["owner"],"delete":["owner"]}"#.into(),
            );
            let rendered = ObjectPolicyRecord::from_policy(&object_policy_from_attrs(&attrs));
            assert!(
                !rendered.read.iter().chain(&rendered.write).chain(&rendered.delete).any(|t| t == "never"),
                "corrupt token leaked as the 'never' sentinel: {rendered:?}"
            );
            assert!(rendered.read.is_empty(), "the corrupt read token must be dropped, not rendered");
            assert_eq!(rendered.write, vec!["owner".to_string()]);
        }
        fn mem_store_wipe_all_clears_everything() {
            assert_wipe_all(&MemStore::new());
        }
        fn fs_store_wipe_all_clears_disk_and_a_reopen_sees_nothing() {
            let dir = tempfile::tempdir().unwrap();
            {
                let s = FsStore::open(dir.path()).unwrap();
                assert_wipe_all(&s);
                // Repopulate, wipe again, and verify through a FRESH FsStore: the
                // wipe must hit the DISK (manifest/index/state files), not just the
                // in-memory caches.
                s.put_deployment(&sample_deployment("things:poke")).unwrap();
                let mut attrs = BTreeMap::new();
                attrs.insert("k".to_string(), serde_json::Value::from("v".to_string()));
                s.put_attrs("things/2", &attrs).unwrap();
                s.put_registration(&sample_registration("sub-1")).unwrap();
                s.wipe_all().unwrap();
            }
            let reopened = FsStore::open(dir.path()).unwrap();
            assert!(reopened.deployments().unwrap().is_empty(), "manifest gone on disk");
            assert!(reopened.list_objects().unwrap().is_empty(), "object index gone on disk");
            assert!(reopened.get_attrs("things/2").unwrap().is_empty(), "state file gone on disk");
            assert!(reopened.registrations().unwrap().is_empty(), "registrations gone on disk");
            // ADR-0048: the format stamp identifies the STORE LAYOUT, not the data —
            // a reset empties the world but the root remains a restact store.
            assert!(dir.path().join("format.json").is_file(), "format stamp survives wipe_all");
        }
        fn fsstore_stamps_fresh_root_and_reloads() {
            // ADR-0048: a fresh root gains a self-identifying format.json (the
            // LambdaMOO un-self-identifying-dump lesson), and the store accepts its
            // own stamp on reopen.
            let dir = tempfile::tempdir().unwrap();
            {
                let _s = FsStore::open(dir.path()).unwrap();
            }
            let v: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(dir.path().join("format.json")).unwrap()).unwrap();
            assert_eq!(v["format"], "restact-fsstore/3");
            assert!(v["createdAt"].as_u64().is_some(), "stamp records creation time");
            let _again = FsStore::open(dir.path()).unwrap(); // reload accepts its own stamp
        }
        crate::tests::test_support::run_cases!(
            from_policy_round_trips_and_drops_never_on_corrupt_input,
            mem_store_wipe_all_clears_everything,
            fs_store_wipe_all_clears_disk_and_a_reopen_sees_nothing,
            fsstore_stamps_fresh_root_and_reloads,
        );
    }

    #[test]
    fn fsstore_refuses_foreign_format_cases() {
        fn fsstore_refuses_foreign_format() {
            // A root stamped by some OTHER system must be refused, not silently
            // adopted and overwritten — the whole point of self-identification.
            let dir = tempfile::tempdir().unwrap();
            fs::write(dir.path().join("format.json"), r#"{"format":"something-else/9"}"#).unwrap();
            assert!(FsStore::open(dir.path()).is_err());
            // An unparseable stamp is equally foreign (fail-closed).
            fs::write(dir.path().join("format.json"), "not json").unwrap();
            assert!(FsStore::open(dir.path()).is_err());
        }
        /// The read-only foreign-format check must run
        /// BEFORE the manifest tripwires, so a dir that carries BOTH a foreign
        /// `format.json` AND a corrupt `deployments.json` gets ADR-0048's own
        /// refusal and wording ("declares format … this host reads
        /// restact-fsstore/3") — not the manifest tripwire's, whose remediation
        /// ("restore deployments from a backup, or move the file aside") makes no
        /// sense for a store this host never owned. Side-effect-free either way:
        /// the dir listing must be unchanged (a refused open still changes nothing).
        fn fsstore_open_a_foreign_stamp_plus_a_corrupt_manifest_gives_the_foreign_format_error() {
            let dir = tempfile::tempdir().unwrap();
            fs::write(dir.path().join("format.json"), r#"{"format":"someone-else/3"}"#).unwrap();
            fs::write(dir.path().join("deployments.json"), corrupt_manifest_bytes()).unwrap();
            let before: std::collections::BTreeSet<String> = fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();

            let err = match FsStore::open(dir.path()) {
                Err(e) => e,
                Ok(_) => panic!("must refuse a foreign-format root even with a corrupt manifest"),
            };
            let msg = err.to_string();
            assert!(
                msg.contains("declares format") && msg.contains("restact-fsstore/3"),
                "expected ADR-0048's foreign-format wording, got: {msg}"
            );
            assert!(
                !msg.contains("deployments manifest") && !msg.contains("restore deployments"),
                "the manifest tripwire's own remediation must not leak through for a foreign store: {msg}"
            );

            let after: std::collections::BTreeSet<String> = fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(after, before, "a refused open() must stay side-effect free either way");
        }
        fn fsstore_checkpoint_copies_durable_state() {
            // ADR-0048: a checkpoint of an FsStore is layout-compatible — the
            // snapshot's `store/` IS a valid store root an FsStore can open.
            let dir = tempfile::tempdir().unwrap();
            let s = FsStore::open(dir.path()).unwrap();
            let mut attrs = BTreeMap::new();
            attrs.insert("name".to_string(), serde_json::Value::from("a coin".to_string()));
            s.put_attrs("moo/thing/1", &attrs).unwrap();
            s.put_blob("aa", b"wasm-bytes").ok(); // content-addressed blob rides along
            s.put_deployment(&sample_deployment("things:poke")).unwrap();
            s.put_registration(&sample_registration("sub-1")).unwrap();
            let dest = dir.path().join("snapshots").join("checkpoint-test-1");
            s.checkpoint(&dest).unwrap();
            let restored = FsStore::open(dest.join(STORE_SUBDIR)).unwrap();
            assert_eq!(restored.get_attrs("moo/thing/1").unwrap().str_of("name"), Some("a coin"));
            assert_eq!(restored.deployments().unwrap().len(), 1, "manifest copied");
            assert_eq!(restored.registrations().unwrap().len(), 1, "registrations copied");
            assert_eq!(restored.list_objects().unwrap(), vec!["moo/thing/1".to_string()]);
        }
        fn fsstore_checkpoint_never_recurses_into_snapshots() {
            // The default snapshot dir lives UNDER the store root; a checkpoint must
            // copy only the known artifacts, never recurse into prior snapshots.
            let dir = tempfile::tempdir().unwrap();
            let s = FsStore::open(dir.path()).unwrap();
            let first = dir.path().join("snapshots").join("checkpoint-1");
            s.checkpoint(&first).unwrap();
            let second = dir.path().join("snapshots").join("checkpoint-2");
            s.checkpoint(&second).unwrap();
            assert!(!second.join(STORE_SUBDIR).join("snapshots").exists(), "no nested snapshots dir");
        }
        crate::tests::test_support::run_cases!(
            fsstore_refuses_foreign_format,
            fsstore_open_a_foreign_stamp_plus_a_corrupt_manifest_gives_the_foreign_format_error,
            fsstore_checkpoint_copies_durable_state,
            fsstore_checkpoint_never_recurses_into_snapshots,
        );
    }

    // ── `write_atomic` temp-file collision ──────────────────────────────────
    //
    // `write_atomic` names its temp file `path.with_extension("tmp")` — the SAME
    // name for every writer of a given object. That is safe only while a single
    // process's write lock serializes all writers. Under `RESTACT_ISOLATION=process`
    // it does not (the coordinator's stripes are process-local), and two hosts
    // sharing one data dir are never serialized at all. The interleave:
    //
    //   A: create+write state/<h>.tmp   B: create+TRUNCATE the same state/<h>.tmp
    //   A: rename tmp -> state/<h>.json     (publishes B's truncated bytes)
    //   B: rename tmp -> ...                (ENOENT: A already renamed it away)
    //
    // — which is both the observed `trap` / "No such file or directory (os error 2)"
    // 500s and a torn published file. A unique temp name per call removes the whole
    // class regardless of locking, so these tests do not depend on the coordinator.

    /// The temp path `write_atomic` uses TODAY. The tests below squat on it to
    /// stand in for a concurrent writer; once temp names are unique, squatting on
    /// this legacy name must be inert.
    fn legacy_tmp(path: &Path) -> PathBuf {
        path.with_extension("tmp")
    }

    #[test]
    fn memstore_checkpoint_writes_single_cases() {
        fn memstore_checkpoint_writes_single_file_dump() {
            // MemStore's checkpoint is a one-file JSON dump (testability; restore is
            // an FsStore story — the ADR records the asymmetry).
            let s = MemStore::new();
            let mut attrs = BTreeMap::new();
            attrs.insert("k".to_string(), serde_json::Value::from("v".to_string()));
            s.put_attrs("things/1", &attrs).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join("snap");
            s.checkpoint(&dest).unwrap();
            let v: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(dest.join("memstore.json")).unwrap()).unwrap();
            assert_eq!(v["format"], "restact-memstore-dump/1");
            assert_eq!(v["state"]["things/1"]["k"], "v");
        }
        fn fsstore_adopts_prestamp_store_with_data() {
            // Pre-stamp stores (every deployment before ADR-0048) are adopted, not
            // refused — refusing would brick them. The stamp is written on adoption.
            let dir = tempfile::tempdir().unwrap();
            fs::write(dir.path().join("objects.log"), crate::object_log::encode(&[]).unwrap()).unwrap(); // pre-stamp data
            let _s = FsStore::open(dir.path()).unwrap();
            assert!(dir.path().join("format.json").is_file());
        }
        fn write_atomic_publishes_completely_when_another_writers_temp_file_is_in_the_way() {
            // Deterministic form of the collision: something already occupies the temp
            // name (another writer's in-flight temp file, or a leftover from a crashed
            // one). The write must still publish COMPLETE content. A directory is used
            // because it cannot be silently truncated by `File::create`, making the
            // coupling to the shared name unmistakable rather than timing-dependent.
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("state.json");
            fs::create_dir(legacy_tmp(&path)).unwrap();
            write_atomic(&path, b"complete-payload").expect("another writer's temp artifact must not break this write");
            assert_eq!(fs::read(&path).unwrap(), b"complete-payload");
        }
        fn write_atomic_never_publishes_bytes_a_concurrent_writer_truncated() {
            // The torn-write vector itself, forced rather than hoped for: writer B
            // repeatedly creates+truncates the temp name writer A is using, so A's
            // rename publishes B's short bytes. Reads of the published file must always
            // be one COMPLETE payload.
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("state.json");
            let payload = vec![b'A'; 64 * 1024];
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let s2 = stop.clone();
            let tmp = legacy_tmp(&path);
            let squatter = std::thread::spawn(move || {
                while !s2.load(std::sync::atomic::Ordering::SeqCst) {
                    // A second writer's temp file: created and truncated under the
                    // deterministic shared name.
                    if let Ok(mut f) = fs::OpenOptions::new().create(true).truncate(true).write(true).open(&tmp) {
                        use io::Write;
                        let _ = f.write_all(b"SHORT");
                    }
                }
            });
            let mut errors = Vec::new();
            let mut torn = 0usize;
            for _ in 0..200 {
                match write_atomic(&path, &payload) {
                    Ok(()) => {}
                    Err(e) => errors.push(e.to_string()),
                }
                if let Ok(got) = fs::read(&path) {
                    if got != payload {
                        torn += 1;
                    }
                }
            }
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            squatter.join().unwrap();
            assert!(errors.is_empty(), "write_atomic errored under a concurrent writer: {errors:?}");
            assert_eq!(torn, 0, "published a partial/foreign payload {torn} times (torn write)");
        }
        crate::tests::test_support::run_cases!(
            memstore_checkpoint_writes_single_file_dump,
            fsstore_adopts_prestamp_store_with_data,
            write_atomic_publishes_completely_when_another_writers_temp_file_is_in_the_way,
            write_atomic_never_publishes_bytes_a_concurrent_writer_truncated,
        );
    }

    // ---- restact#254 C4 fix round 2 (I1-residual a): a failed manifest write changes nothing ----

    /// Make `dir` refuse new files for the duration of `f`; `false` when the process can write
    /// anyway (root), so the caller skips rather than pass vacuously.
    fn with_unwritable_dir<T>(dir: &std::path::Path, f: impl FnOnce() -> T) -> Option<T> {
        use std::os::unix::fs::PermissionsExt;
        /// Restores 0755 on drop, so a panicking `f` never leaves a 0555 tempdir behind.
        struct Restore<'a>(&'a std::path::Path);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let _restore = Restore(dir);
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let probe = std::fs::File::create(dir.join("zz-probe"));
        let writable = probe.is_ok();
        let _ = std::fs::remove_file(dir.join("zz-probe"));
        if writable {
            None
        } else {
            Some(f())
        }
    }

    #[test]
    fn write_atomic_survives_many_cases() {
        fn write_atomic_survives_many_concurrent_writers_of_one_path() {
            // The ENOENT regression at its source: N writers of ONE object path. Every
            // call must succeed (the rename must never race another writer's rename off
            // the same temp name) and every published state must be a COMPLETE payload.
            let dir = tempfile::tempdir().unwrap();
            let path = Arc::new(dir.path().join("state.json"));
            let payloads: Arc<Vec<Vec<u8>>> = Arc::new((0..8u8).map(|i| vec![b'a' + i; 48 * 1024]).collect());
            let errors = Arc::new(Mutex::new(Vec::<String>::new()));
            let torn = Arc::new(Mutex::new(Vec::<usize>::new()));
            let mut handles = Vec::new();
            for i in 0..8usize {
                let (p, pl, errs) = (path.clone(), payloads.clone(), errors.clone());
                handles.push(std::thread::spawn(move || {
                    for _ in 0..40 {
                        if let Err(e) = write_atomic(&p, &pl[i]) {
                            errs.lock_safe().push(format!("writer {i}: {e}"));
                        }
                    }
                }));
            }
            // A concurrent reader: whatever is published must always be one of the
            // complete payloads, never a mixture or a truncation.
            let (p, pl, tn) = (path.clone(), payloads.clone(), torn.clone());
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let s2 = stop.clone();
            let reader = std::thread::spawn(move || {
                while !s2.load(std::sync::atomic::Ordering::SeqCst) {
                    if let Ok(got) = fs::read(&*p) {
                        if !pl.contains(&got) {
                            tn.lock_safe().push(got.len());
                        }
                    }
                }
            });
            for h in handles {
                h.join().unwrap();
            }
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            reader.join().unwrap();
            let errs = errors.lock_safe().clone();
            let tn = torn.lock_safe().clone();
            // Report BOTH symptoms before asserting, so one failure does not hide the
            // other in the red output.
            println!("  writes failed: {} of 320; partial/foreign published states observed: {}", errs.len(), tn.len());
            assert!(
                errs.is_empty(),
                "{} of 320 writes failed; first few: {:?}",
                errs.len(),
                &errs[..errs.len().min(5)]
            );
            assert!(
                tn.is_empty(),
                "reader observed {} partial/foreign published states (lengths {:?})",
                tn.len(),
                &tn[..tn.len().min(5)]
            );
        }
        fn concurrent_writes_never_publish_a_policy_that_fails_open() {
            // THE SECURITY CASE. `$policy` (ADR-0031) is stored as the JSON value of a
            // reserved attribute in the very same per-object state file, so an access-
            // control document rides this write path. And the degradation direction is
            // OPEN, not closed: a torn state file makes `get_attrs` fail, every
            // executor read site swallows that with `unwrap_or_default()` (see
            // `wasm_exec/data.rs`'s `read_object` / `object_policy`), and
            // `object_policy_from_attrs` then answers `ObjectPolicy::default()` —
            // public-read. A corrupt policy therefore reads as "world-readable", and a
            // lost policy write is a silently-dropped revoke.
            //
            // So: with a restrictive `$policy` committed, no concurrent write to the
            // same object may ever leave a reader seeing the default policy.
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(FsStore::open(dir.path()).unwrap());
            let restricted = r#"{"read":["role:admin"],"write":["role:admin"],"delete":["role:admin"]}"#;
            let mut attrs = BTreeMap::new();
            attrs.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
            attrs.insert("$policy".to_string(), serde_json::Value::from(restricted.to_string()));
            attrs.insert("body".to_string(), serde_json::Value::from("x".repeat(32 * 1024)));
            store.put_attrs("secrets/1", &attrs).unwrap();

            let bad = Arc::new(Mutex::new(Vec::<String>::new()));
            let errors = Arc::new(Mutex::new(Vec::<String>::new()));
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

            // Writers: each rewrites the object (policy included, as every real
            // read-modify-write does) with a different body.
            let mut handles = Vec::new();
            for i in 0..4usize {
                let (s, errs, base) = (store.clone(), errors.clone(), attrs.clone());
                handles.push(std::thread::spawn(move || {
                    for j in 0..40 {
                        let mut a = base.clone();
                        a.insert("body".to_string(), serde_json::Value::from(format!("{i}-{j}").repeat(4096)));
                        if let Err(e) = s.put_attrs("secrets/1", &a) {
                            errs.lock_safe().push(format!("writer {i}: {e}"));
                        }
                    }
                }));
            }
            // A reader using the exact posture the executor uses (`unwrap_or_default`),
            // which is what turns corruption into a public read.
            let (s, b2, s2) = (store.clone(), bad.clone(), stop.clone());
            let reader = std::thread::spawn(move || {
                let default_read = ObjectPolicy::default().read;
                while !s2.load(std::sync::atomic::Ordering::SeqCst) {
                    let raw = s.get_attrs("secrets/1");
                    let why = match &raw {
                        Ok(a) => format!("state parsed, {} attrs", a.len()),
                        Err(e) => format!("state UNPARSEABLE ({e})"),
                    };
                    let attrs = raw.unwrap_or_default();
                    let pol = object_policy_from_attrs(&attrs);
                    if pol.read == default_read {
                        b2.lock_safe().push(format!("read gate degraded to the PUBLIC default — {why}"));
                    }
                }
            });
            for h in handles {
                h.join().unwrap();
            }
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            reader.join().unwrap();

            let errs = errors.lock_safe().clone();
            let bad = bad.lock_safe().clone();
            println!(
                "  policy-bearing writes failed: {}; reads that degraded to the PUBLIC default: {}",
                errs.len(),
                bad.len()
            );
            // The security assertion first: a read that degraded to the default is the
            // fail-open outcome, and it must be visible even if the writes also errored.
            assert!(
                bad.is_empty(),
                "a restricted object read as PUBLIC {} times during concurrent writes (fail-open): {:?}",
                bad.len(),
                &bad[..bad.len().min(3)]
            );
            // And the committed policy is still restrictive at rest.
            let final_attrs = store.get_attrs("secrets/1").expect("state file must still parse");
            assert_ne!(
                object_policy_from_attrs(&final_attrs).read,
                ObjectPolicy::default().read,
                "the restrictive $policy was lost — a silently-dropped revoke"
            );
            // A failed write of a policy-bearing object is the other half of the same
            // hazard: the writer believes it persisted, and a retry loop that treats the
            // error as fatal leaves the revoke unapplied.
            assert!(errs.is_empty(), "{} policy-bearing writes failed: {:?}", errs.len(), &errs[..errs.len().min(3)]);
        }
        /// `put_deployment` whose manifest write fails must leave every read exactly as it was: the
        /// in-memory cache that serves reads may not run ahead of the disk (as `put_grant` already
        /// guarantees by copy-on-write). Otherwise the caller sees an error while a read returns the
        /// "failed" value, and a retry decides from that phantom state.
        fn fs_put_deployment_write_failure_leaves_reads_unchanged() {
            let dir = tempfile::tempdir().unwrap();
            let store = FsStore::open(dir.path()).unwrap();
            let mut a = sample_deployment("ws/o:v");
            a.owner = "bob".into();
            store.put_deployment(&a).unwrap();
            let mut b = a.clone();
            b.owner = "alice".into();
            let mut fresh = sample_deployment("ws/o:fresh");
            fresh.owner = "alice".into();
            let res = with_unwritable_dir(dir.path(), || (store.put_deployment(&b), store.put_deployment(&fresh)));
            let Some((r1, r2)) = res else {
                eprintln!("  (skip) the data dir is writable despite 0555 (running as root)");
                return;
            };
            assert!(r1.is_err() && r2.is_err(), "precondition: both manifest writes fail");
            assert_eq!(
                store.deployment("ws/o:v").unwrap().unwrap().owner,
                "bob",
                "a failed overwrite leaves the old record readable"
            );
            assert!(store.deployment("ws/o:fresh").unwrap().is_none(), "a failed insert leaves no record readable");
            assert_eq!(store.deployments().unwrap().len(), 1, "the listing is unchanged too");
            // The disk agrees with the reads.
            let reopened = FsStore::open(dir.path()).unwrap();
            assert_eq!(reopened.deployment("ws/o:v").unwrap().unwrap().owner, "bob");
        }
        /// `delete_deployment` whose manifest write fails must leave the record readable.
        fn fs_delete_deployment_write_failure_leaves_reads_unchanged() {
            let dir = tempfile::tempdir().unwrap();
            let store = FsStore::open(dir.path()).unwrap();
            store.put_deployment(&sample_deployment("ws/o:v")).unwrap();
            let Some(r) = with_unwritable_dir(dir.path(), || store.delete_deployment("ws/o:v")) else {
                eprintln!("  (skip) the data dir is writable despite 0555 (running as root)");
                return;
            };
            assert!(r.is_err(), "precondition: the manifest write fails");
            assert!(store.deployment("ws/o:v").unwrap().is_some(), "a failed delete leaves the record readable");
            assert_eq!(store.deployments().unwrap().len(), 1);
            let reopened = FsStore::open(dir.path()).unwrap();
            assert!(reopened.deployment("ws/o:v").unwrap().is_some(), "and the disk still has it");
        }
        crate::tests::test_support::run_cases!(
            write_atomic_survives_many_concurrent_writers_of_one_path,
            concurrent_writes_never_publish_a_policy_that_fails_open,
            fs_put_deployment_write_failure_leaves_reads_unchanged,
            fs_delete_deployment_write_failure_leaves_reads_unchanged,
        );
    }

    // ---- restact#280: registration writes and wipe_all keep the cache honest ----

    // ---- restact#291 / ADR-0071 A4: the page-token key slot --------------------------

    const KEY_FILE: &str = "page-token.key";

    fn key_a() -> [u8; 32] {
        [0xA1; 32]
    }
    fn key_b() -> [u8; 32] {
        [0xB2; 32]
    }

    #[test]
    fn fs_put_registration_write_cases() {
        /// `put_registration` whose manifest write fails must leave reads exactly as they were: a
        /// "failed" (500) registration may not be readable, nor get persisted by the next
        /// successful registration write (where a failed schedule would silently become durable).
        fn fs_put_registration_write_failure_leaves_reads_unchanged() {
            let dir = tempfile::tempdir().unwrap();
            let store = FsStore::open(dir.path()).unwrap();
            store.put_registration(&sample_registration("sch-old")).unwrap();
            let Some(r) =
                with_unwritable_dir(dir.path(), || store.put_registration(&sample_registration("sch-phantom")))
            else {
                eprintln!("  (skip) the data dir is writable despite 0555 (running as root)");
                return;
            };
            assert!(r.is_err(), "precondition: the registration manifest write fails");
            let ids: Vec<String> = store.registrations().unwrap().into_iter().map(|r| r.id).collect();
            assert_eq!(ids, vec!["sch-old".to_string()], "a failed put leaves no phantom registration readable");
            // The next successful write must not smuggle the failed record to disk.
            store.put_registration(&sample_registration("sch-next")).unwrap();
            let reopened = FsStore::open(dir.path()).unwrap();
            let mut disk: Vec<String> = reopened.registrations().unwrap().into_iter().map(|r| r.id).collect();
            disk.sort();
            assert_eq!(
                disk,
                vec!["sch-next".to_string(), "sch-old".to_string()],
                "the failed record was persisted by a later write"
            );
        }
        /// `delete_registration` whose manifest write fails must leave the record readable: a
        /// dropped cache entry would let the next write silently persist the deletion.
        fn fs_delete_registration_write_failure_leaves_reads_unchanged() {
            let dir = tempfile::tempdir().unwrap();
            let store = FsStore::open(dir.path()).unwrap();
            store.put_registration(&sample_registration("sch-1")).unwrap();
            store.put_registration(&sample_registration("sch-2")).unwrap();
            let Some(r) = with_unwritable_dir(dir.path(), || store.delete_registration("sch-1")) else {
                eprintln!("  (skip) the data dir is writable despite 0555 (running as root)");
                return;
            };
            assert!(r.is_err(), "precondition: the registration manifest write fails");
            assert_eq!(store.registrations().unwrap().len(), 2, "a failed delete leaves the record readable");
            // A later successful write must not persist the failed deletion.
            store.put_registration(&sample_registration("sch-3")).unwrap();
            let reopened = FsStore::open(dir.path()).unwrap();
            assert_eq!(reopened.registrations().unwrap().len(), 3, "the failed delete was persisted by a later write");
        }
        /// A `wipe_all` that fails part-way (a blob cannot be removed) must not leave the caches
        /// empty while the disk still holds the data: reads must agree with what a restart would see.
        fn fs_wipe_all_failure_leaves_reads_agreeing_with_disk() {
            let dir = tempfile::tempdir().unwrap();
            let store = FsStore::open(dir.path()).unwrap();
            let bytes = b"component bytes";
            store.put_blob(&sha256_hex(bytes), bytes).unwrap();
            store.put_deployment(&sample_deployment("things:poke")).unwrap();
            store.put_registration(&sample_registration("sch-1")).unwrap();
            store.put_grant(&grant_fixture("g-1")).unwrap();
            let mut attrs = BTreeMap::new();
            attrs.insert("k".to_string(), serde_json::Value::from("v".to_string()));
            store.put_attrs("things/1", &attrs).unwrap();
            let Some(r) = with_unwritable_dir(&dir.path().join("blobs"), || store.wipe_all()) else {
                eprintln!("  (skip) the data dir is writable despite 0555 (running as root)");
                return;
            };
            assert!(r.is_err(), "precondition: removing the blob fails, so wipe_all fails");
            let reopened = FsStore::open(dir.path()).unwrap();
            assert_eq!(
                store.deployments().unwrap().len(),
                reopened.deployments().unwrap().len(),
                "live deployments disagree with the disk after a failed wipe"
            );
            assert_eq!(
                store.registrations().unwrap().len(),
                reopened.registrations().unwrap().len(),
                "live registrations disagree with the disk after a failed wipe"
            );
            assert_eq!(
                store.grants().unwrap().len(),
                reopened.grants().unwrap().len(),
                "live grants disagree with the disk after a failed wipe"
            );
            assert_eq!(
                store.list_objects().unwrap(),
                reopened.list_objects().unwrap(),
                "the live object index disagrees with the disk after a failed wipe"
            );
        }
        fn page_token_key_mem_is_insert_if_absent_and_survives_wipe() {
            let store = MemStore::new();
            assert_eq!(*store.page_token_key(&key_a()).unwrap(), key_a());
            assert_eq!(
                *store.page_token_key(&key_b()).unwrap(),
                key_a(),
                "a later fresh key is ignored: the stored one wins"
            );
            store.wipe_all().unwrap();
            assert_eq!(*store.page_token_key(&key_b()).unwrap(), key_a(), "wipe_all keeps the key");
        }
        crate::tests::test_support::run_cases!(
            fs_put_registration_write_failure_leaves_reads_unchanged,
            fs_delete_registration_write_failure_leaves_reads_unchanged,
            fs_wipe_all_failure_leaves_reads_agreeing_with_disk,
            page_token_key_mem_is_insert_if_absent_and_survives_wipe,
        );
    }

    #[test]
    fn page_token_key_cases() {
        fn page_token_key_fs_is_insert_if_absent_persistent_and_0600() {
            use std::os::unix::fs::MetadataExt;
            let dir = tempfile::tempdir().unwrap();
            let store = FsStore::open(dir.path()).unwrap();
            assert_eq!(*store.page_token_key(&key_a()).unwrap(), key_a());
            assert_eq!(*store.page_token_key(&key_b()).unwrap(), key_a(), "stored key wins");
            let reopened = FsStore::open(dir.path()).unwrap();
            assert_eq!(
                *reopened.page_token_key(&key_b()).unwrap(),
                key_a(),
                "the key survives a reopen of the data dir"
            );
            let path = dir.path().join(KEY_FILE);
            let md = std::fs::metadata(&path).expect("page-token.key exists");
            assert_eq!(md.len(), 32);
            assert_eq!(md.mode() & 0o777, 0o600);
            assert_eq!(std::fs::read(&path).unwrap(), key_a().to_vec());
        }
        fn page_token_key_fs_concurrent_first_boots_agree() {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let barrier = Arc::new(std::sync::Barrier::new(8));
            let handles: Vec<_> = (0..8u8)
                .map(|i| {
                    let root = root.clone();
                    let barrier = barrier.clone();
                    std::thread::spawn(move || {
                        let store = FsStore::open(&root).unwrap();
                        let fresh = [i + 1; 32];
                        barrier.wait();
                        *store.page_token_key(&fresh).unwrap()
                    })
                })
                .collect();
            let keys: Vec<[u8; 32]> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            let on_disk = std::fs::read(root.join(KEY_FILE)).unwrap();
            for k in &keys {
                assert_eq!(k.to_vec(), on_disk, "every racer returns the single stored key");
            }
        }
        fn page_token_key_fs_refuses_a_bad_key_file() {
            use std::os::unix::fs::{symlink, OpenOptionsExt, PermissionsExt};
            let write = |path: &std::path::Path, len: usize, mode: u32| {
                let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(path).unwrap();
                std::io::Write::write_all(&mut f, &vec![0x5Au8; len]).unwrap();
                // create_new honours the umask; force the mode under test.
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            type Setup = Box<dyn Fn(&std::path::Path)>;
            let cases: Vec<(&str, Setup)> = vec![
                ("mode 0644", Box::new(move |d: &std::path::Path| write(&d.join(KEY_FILE), 32, 0o644))),
                ("31 bytes", Box::new(move |d: &std::path::Path| write(&d.join(KEY_FILE), 31, 0o600))),
                (
                    "a symlink to a valid key",
                    Box::new(move |d: &std::path::Path| {
                        write(&d.join("real.key"), 32, 0o600);
                        symlink(d.join("real.key"), d.join(KEY_FILE)).unwrap();
                    }),
                ),
                ("a directory", Box::new(|d: &std::path::Path| std::fs::create_dir(d.join(KEY_FILE)).unwrap())),
            ];
            for (what, setup) in cases {
                let dir = tempfile::tempdir().unwrap();
                let store = FsStore::open(dir.path()).unwrap();
                setup(dir.path());
                assert!(store.page_token_key(&key_a()).is_err(), "{what} must be refused");
                assert!(store.load_page_token_key().is_err(), "{what} must be refused on load too");
            }
        }
        fn page_token_key_is_not_checkpointed_and_not_wiped() {
            let dir = tempfile::tempdir().unwrap();
            let store = FsStore::open(dir.path()).unwrap();
            store.page_token_key(&key_a()).unwrap();
            let mut attrs = std::collections::BTreeMap::new();
            attrs.insert("k".to_string(), serde_json::Value::from("v".to_string()));
            store.put_attrs("things/1", &attrs).unwrap();

            let dest_root = tempfile::tempdir().unwrap();
            let dest = dest_root.path().join("snap");
            store.checkpoint(&dest).unwrap();
            assert!(dest.exists(), "precondition: the checkpoint was written");
            assert!(
                !dest.join(KEY_FILE).exists() && !dest.join(STORE_SUBDIR).join(KEY_FILE).exists(),
                "a checkpoint must not carry the page-token key (a restore regenerates it)"
            );

            store.wipe_all().unwrap();
            assert_eq!(
                std::fs::read(dir.path().join(KEY_FILE)).unwrap(),
                key_a().to_vec(),
                "wipe_all leaves the key file and its bytes unchanged"
            );
        }
        crate::tests::test_support::run_cases!(
            page_token_key_fs_is_insert_if_absent_persistent_and_0600,
            page_token_key_fs_concurrent_first_boots_agree,
            page_token_key_fs_refuses_a_bad_key_file,
            page_token_key_is_not_checkpointed_and_not_wiped,
        );
    }

    // ---- ADR-0173 D3: the identity key slot, its id, and `holds_data` -----------------

    use super::{IDENTITY_KEY_FILE, IDENTITY_KEY_ID_FILE};

    fn some_attrs() -> Attrs {
        let mut a = Attrs::new();
        a.insert("k".to_string(), serde_json::Value::from("v".to_string()));
        a
    }

    #[test]
    fn load_page_token_key_cases() {
        fn load_page_token_key_is_load_only() {
            let mem = MemStore::new();
            assert!(mem.load_page_token_key().unwrap().is_none());
            mem.page_token_key(&key_a()).unwrap();
            assert_eq!(*mem.load_page_token_key().unwrap().expect("present"), key_a());

            let dir = tempfile::tempdir().unwrap();
            let store = FsStore::open(dir.path()).unwrap();
            assert!(store.load_page_token_key().unwrap().is_none(), "absent is Ok(None)");
            let strays: Vec<String> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| n.contains("page-token"))
                .collect();
            assert!(strays.is_empty(), "a load must create nothing, found {strays:?}");
            store.page_token_key(&key_a()).unwrap();
            assert_eq!(*store.load_page_token_key().unwrap().expect("present"), key_a());

            for (what, len, mode) in [("mode 0644", 32usize, 0o644u32), ("31 bytes", 31, 0o600)] {
                use std::os::unix::fs::PermissionsExt;
                let dir = tempfile::tempdir().unwrap();
                let store = FsStore::open(dir.path()).unwrap();
                let p = dir.path().join(KEY_FILE);
                std::fs::write(&p, vec![0x5Au8; len]).unwrap();
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
                assert!(store.load_page_token_key().is_err(), "{what} must be refused");
            }
        }
        fn identity_key_mem_is_insert_if_absent_replaceable_and_survives_wipe() {
            let store = MemStore::new();
            assert!(store.load_identity_key().unwrap().is_none(), "a fresh store holds no key");
            assert_eq!(*store.put_identity_key(&key_a(), false).unwrap(), key_a());
            assert_eq!(*store.put_identity_key(&key_b(), false).unwrap(), key_a(), "the stored key wins");
            assert_eq!(*store.load_identity_key().unwrap().expect("present"), key_a());
            assert_eq!(*store.put_identity_key(&key_b(), true).unwrap(), key_b(), "replace stores the new key");
            assert_eq!(*store.load_identity_key().unwrap().expect("present"), key_b());
            store.wipe_all().unwrap();
            assert_eq!(*store.load_identity_key().unwrap().expect("present"), key_b(), "wipe_all keeps the key");
        }
        fn identity_key_id_mem_round_trips() {
            let store = MemStore::new();
            assert!(store.identity_key_id().unwrap().is_none());
            let id = crate::identity::key_id(&key_a());
            store.put_identity_key_id(&id).unwrap();
            assert_eq!(store.identity_key_id().unwrap(), Some(id));
        }
        fn identity_key_fs_is_insert_if_absent_persistent_and_0600() {
            use std::os::unix::fs::MetadataExt;
            let dir = tempfile::tempdir().unwrap();
            let store = FsStore::open(dir.path()).unwrap();
            assert_eq!(*store.put_identity_key(&key_a(), false).unwrap(), key_a());
            assert_eq!(*store.put_identity_key(&key_b(), false).unwrap(), key_a(), "stored key wins");
            let reopened = FsStore::open(dir.path()).unwrap();
            assert_eq!(*reopened.load_identity_key().unwrap().expect("present"), key_a(), "survives a reopen");
            let path = dir.path().join(IDENTITY_KEY_FILE);
            let md = std::fs::metadata(&path).expect("identity.key exists");
            assert_eq!(md.len(), 32);
            assert_eq!(md.mode() & 0o777, 0o600);
            assert_eq!(std::fs::read(&path).unwrap(), key_a().to_vec());

            assert_eq!(*store.put_identity_key(&key_b(), true).unwrap(), key_b(), "replace stores the new key");
            assert_eq!(std::fs::read(&path).unwrap(), key_b().to_vec());
            assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600, "a replacement is 0600 too");
            assert_eq!(*FsStore::open(dir.path()).unwrap().load_identity_key().unwrap().expect("present"), key_b());
        }
        crate::tests::test_support::run_cases!(
            load_page_token_key_is_load_only,
            identity_key_mem_is_insert_if_absent_replaceable_and_survives_wipe,
            identity_key_id_mem_round_trips,
            identity_key_fs_is_insert_if_absent_persistent_and_0600,
        );
    }

    #[test]
    fn identity_key_cases() {
        fn identity_key_fs_concurrent_first_boots_agree() {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let barrier = Arc::new(std::sync::Barrier::new(8));
            let handles: Vec<_> = (0..8u8)
                .map(|i| {
                    let root = root.clone();
                    let barrier = barrier.clone();
                    std::thread::spawn(move || {
                        let store = FsStore::open(&root).unwrap();
                        let fresh = [i + 1; 32];
                        barrier.wait();
                        *store.put_identity_key(&fresh, false).unwrap()
                    })
                })
                .collect();
            let keys: Vec<[u8; 32]> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            let on_disk = std::fs::read(root.join(IDENTITY_KEY_FILE)).unwrap();
            for k in &keys {
                assert_eq!(k.to_vec(), on_disk, "every racer returns the single stored key");
            }
        }
        fn identity_key_fs_refuses_a_bad_key_file() {
            use std::os::unix::fs::{symlink, OpenOptionsExt, PermissionsExt};
            let write = |path: &std::path::Path, len: usize, mode: u32| {
                let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(path).unwrap();
                std::io::Write::write_all(&mut f, &vec![0x5Au8; len]).unwrap();
                // create_new honours the umask; force the mode under test.
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            type Setup = Box<dyn Fn(&std::path::Path)>;
            let cases: Vec<(&str, Setup)> = vec![
                ("mode 0644", Box::new(move |d: &std::path::Path| write(&d.join(IDENTITY_KEY_FILE), 32, 0o644))),
                ("31 octets", Box::new(move |d: &std::path::Path| write(&d.join(IDENTITY_KEY_FILE), 31, 0o600))),
                (
                    "a symlink to a valid key",
                    Box::new(move |d: &std::path::Path| {
                        write(&d.join("real.key"), 32, 0o600);
                        symlink(d.join("real.key"), d.join(IDENTITY_KEY_FILE)).unwrap();
                    }),
                ),
                (
                    "a directory",
                    Box::new(|d: &std::path::Path| std::fs::create_dir(d.join(IDENTITY_KEY_FILE)).unwrap()),
                ),
            ];
            for (what, setup) in cases {
                let dir = tempfile::tempdir().unwrap();
                let store = FsStore::open(dir.path()).unwrap();
                setup(dir.path());
                assert!(store.put_identity_key(&key_a(), false).is_err(), "{what} must be refused");
                assert!(store.load_identity_key().is_err(), "{what} must be refused on load too");
            }
        }
        fn identity_key_id_fs_refuses_a_bad_id_file() {
            use std::os::unix::fs::symlink;
            let write = |path: &std::path::Path, len: usize| std::fs::write(path, vec![0x5Au8; len]).unwrap();
            type Setup = Box<dyn Fn(&std::path::Path)>;
            let cases: Vec<(&str, Setup)> = vec![
                ("31 octets", Box::new(move |d: &std::path::Path| write(&d.join(IDENTITY_KEY_ID_FILE), 31))),
                ("33 octets", Box::new(move |d: &std::path::Path| write(&d.join(IDENTITY_KEY_ID_FILE), 33))),
                (
                    "a symlink to a valid id",
                    Box::new(move |d: &std::path::Path| {
                        write(&d.join("real.id"), 32);
                        symlink(d.join("real.id"), d.join(IDENTITY_KEY_ID_FILE)).unwrap();
                    }),
                ),
                (
                    "a directory",
                    Box::new(|d: &std::path::Path| std::fs::create_dir(d.join(IDENTITY_KEY_ID_FILE)).unwrap()),
                ),
            ];
            for (what, setup) in cases {
                let dir = tempfile::tempdir().unwrap();
                let store = FsStore::open(dir.path()).unwrap();
                setup(dir.path());
                assert!(store.identity_key_id().is_err(), "{what} must be refused");
            }
            // Control: a 32-octet regular file reads back.
            let dir = tempfile::tempdir().unwrap();
            let store = FsStore::open(dir.path()).unwrap();
            write(&dir.path().join(IDENTITY_KEY_ID_FILE), 32);
            assert_eq!(store.identity_key_id().unwrap(), Some([0x5Au8; 32]));
        }
        fn identity_key_load_creates_nothing() {
            let dir = tempfile::tempdir().unwrap();
            let store = FsStore::open(dir.path()).unwrap();
            assert!(store.load_identity_key().unwrap().is_none(), "absent is Ok(None)");
            assert!(store.identity_key_id().unwrap().is_none(), "an absent id is Ok(None)");
            let strays: Vec<String> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| n.contains("identity"))
                .collect();
            assert!(strays.is_empty(), "a load must create nothing, found {strays:?}");
        }
        crate::tests::test_support::run_cases!(
            identity_key_fs_concurrent_first_boots_agree,
            identity_key_fs_refuses_a_bad_key_file,
            identity_key_id_fs_refuses_a_bad_id_file,
            identity_key_load_creates_nothing,
        );
    }

    // ---- ADR-0173 D3: the recorded identity mode --------------------------------------

    use super::IDENTITY_MODE_FILE;
    use crate::identity::IdentityMode::{Pairwise, Real};

    #[test]
    fn identity_key_id_fs_cases() {
        fn identity_key_id_fs_round_trips_and_survives_wipe_with_the_key() {
            let dir = tempfile::tempdir().unwrap();
            let store = FsStore::open(dir.path()).unwrap();
            store.put_identity_key(&key_a(), false).unwrap();
            let id = crate::identity::key_id(&key_a());
            store.put_identity_key_id(&id).unwrap();
            assert_eq!(FsStore::open(dir.path()).unwrap().identity_key_id().unwrap(), Some(id), "survives a reopen");
            assert!(dir.path().join(IDENTITY_KEY_ID_FILE).exists());

            store.wipe_all().unwrap();
            assert_eq!(
                std::fs::read(dir.path().join(IDENTITY_KEY_FILE)).unwrap(),
                key_a().to_vec(),
                "wipe_all leaves the key"
            );
            assert_eq!(store.identity_key_id().unwrap(), Some(id), "wipe_all keeps the key id beside the key");
        }
        /// A server opens the store root and sets the key directory to the data directory: the key lands beside
        /// `store/`, the id stays a store artifact, and a bare store keeps both in its root.
        fn identity_key_fs_lives_beside_store_and_the_id_in_it() {
            let data = tempfile::tempdir().unwrap();
            let root = fs_store_root(data.path());
            let store = FsStore::open(&root).unwrap().with_identity_key_dir(data.path().to_path_buf());
            assert_eq!(*store.put_identity_key(&key_a(), false).unwrap(), key_a());
            store.put_identity_key_id(&crate::identity::key_id(&key_a())).unwrap();
            assert!(data.path().join(IDENTITY_KEY_FILE).is_file(), "the key is at the data-directory root");
            assert!(!root.join(IDENTITY_KEY_FILE).exists(), "and not under store/");
            assert!(root.join(IDENTITY_KEY_ID_FILE).is_file(), "the id is a store artifact");
            assert_eq!(*store.load_identity_key().unwrap().expect("present"), key_a());
            store.put_identity_key(&key_b(), true).unwrap();
            assert!(!root.join(IDENTITY_KEY_FILE).exists(), "replace keeps it out of store/ too");
            assert_eq!(*store.load_identity_key().unwrap().expect("present"), key_b());

            let bare = tempfile::tempdir().unwrap();
            let bare_store = FsStore::open(bare.path()).unwrap();
            bare_store.put_identity_key(&key_a(), false).unwrap();
            assert!(
                bare.path().join(IDENTITY_KEY_FILE).is_file(),
                "a store with no key directory set keeps the key in its root"
            );
        }
        fn identity_key_checkpoint_carries_the_id_but_not_the_key() {
            let dir = tempfile::tempdir().unwrap();
            let store = FsStore::open(dir.path()).unwrap();
            store.put_identity_key(&key_a(), false).unwrap();
            store.put_identity_key_id(&crate::identity::key_id(&key_a())).unwrap();
            store.put_attrs("things/1", &some_attrs()).unwrap();

            let dest_root = tempfile::tempdir().unwrap();
            let dest = dest_root.path().join("snap");
            store.checkpoint(&dest).unwrap();
            let snap = dest.join(STORE_SUBDIR);
            assert!(snap.join("objects.log").exists(), "precondition: the checkpoint was written");
            assert_eq!(
                std::fs::read(snap.join(IDENTITY_KEY_ID_FILE)).unwrap(),
                std::fs::read(dir.path().join(IDENTITY_KEY_ID_FILE)).unwrap(),
                "the checkpoint carries the key id"
            );
            assert!(
                !snap.join(IDENTITY_KEY_FILE).exists() && !dest.join(IDENTITY_KEY_FILE).exists(),
                "a checkpoint must not carry the identity key"
            );
        }
        fn identity_mode_mem_round_trips_and_upserts() {
            let store = MemStore::new();
            assert!(store.identity_mode().unwrap().is_none(), "a fresh store records no mode");
            store.put_identity_mode(Pairwise).unwrap();
            assert_eq!(store.identity_mode().unwrap(), Some(Pairwise));
            store.put_identity_mode(Real).unwrap();
            assert_eq!(store.identity_mode().unwrap(), Some(Real), "a second put replaces the first");
            store.wipe_all().unwrap();
            assert_eq!(store.identity_mode().unwrap(), Some(Real), "wipe_all keeps the mode beside the key");
        }
        crate::tests::test_support::run_cases!(
            identity_key_id_fs_round_trips_and_survives_wipe_with_the_key,
            identity_key_fs_lives_beside_store_and_the_id_in_it,
            identity_key_checkpoint_carries_the_id_but_not_the_key,
            identity_mode_mem_round_trips_and_upserts,
        );
    }

    #[test]
    fn identity_mode_fs_round_cases() {
        fn identity_mode_fs_round_trips_upserts_and_survives_reopen_and_wipe() {
            let dir = tempfile::tempdir().unwrap();
            let store = FsStore::open(dir.path()).unwrap();
            assert!(store.identity_mode().unwrap().is_none(), "a fresh store records no mode");
            store.put_identity_mode(Pairwise).unwrap();
            assert_eq!(std::fs::read_to_string(dir.path().join(IDENTITY_MODE_FILE)).unwrap().trim(), "pairwise");
            assert_eq!(
                FsStore::open(dir.path()).unwrap().identity_mode().unwrap(),
                Some(Pairwise),
                "survives a reopen"
            );
            store.put_identity_mode(Real).unwrap();
            assert_eq!(std::fs::read_to_string(dir.path().join(IDENTITY_MODE_FILE)).unwrap().trim(), "real");
            assert_eq!(store.identity_mode().unwrap(), Some(Real));

            store.put_attrs("things/1", &some_attrs()).unwrap();
            store.wipe_all().unwrap();
            assert_eq!(
                store.identity_mode().unwrap(),
                Some(Real),
                "wipe_all keeps the mode, as it keeps the key and its id"
            );
        }
        fn identity_mode_fs_refuses_a_malformed_file_and_does_not_read_it_as_absent() {
            for (what, bytes) in
                [("an unknown word", &b"disclosed"[..]), ("empty", &b""[..]), ("binary", &[0xFFu8, 0xFE][..])]
            {
                let dir = tempfile::tempdir().unwrap();
                let store = FsStore::open(dir.path()).unwrap();
                // Control: a well-formed file reads.
                std::fs::write(dir.path().join(IDENTITY_MODE_FILE), b"real").unwrap();
                assert_eq!(store.identity_mode().unwrap(), Some(Real), "control: a good file reads ({what})");
                std::fs::write(dir.path().join(IDENTITY_MODE_FILE), bytes).unwrap();
                assert!(store.identity_mode().is_err(), "{what} must be refused, not read as absent");
            }
        }
        fn claim_identity_mode_records_if_absent_and_returns_the_recorded_mode() {
            let dir = tempfile::tempdir().unwrap();
            let stores: Vec<(&str, Box<dyn Store>)> =
                vec![("mem", Box::new(MemStore::new())), ("fs", Box::new(FsStore::open(dir.path()).unwrap()))];
            for (what, store) in stores {
                assert_eq!(
                    store.claim_identity_mode(Pairwise).unwrap(),
                    Pairwise,
                    "{what}: the first claim records its mode"
                );
                assert_eq!(store.identity_mode().unwrap(), Some(Pairwise), "{what}");
                assert_eq!(
                    store.claim_identity_mode(Real).unwrap(),
                    Pairwise,
                    "{what}: a later claim gets the recorded mode back"
                );
                assert_eq!(store.identity_mode().unwrap(), Some(Pairwise), "{what}: and changes nothing");
            }
        }
        fn identity_mode_fs_names_a_malformed_file_as_invalid_data_and_an_unreadable_one_as_something_else() {
            let dir = tempfile::tempdir().unwrap();
            let store = FsStore::open(dir.path()).unwrap();
            std::fs::write(dir.path().join(IDENTITY_MODE_FILE), b"sideways").unwrap();
            assert_eq!(
                store.identity_mode().unwrap_err().kind(),
                std::io::ErrorKind::InvalidData,
                "a parse failure is InvalidData"
            );
            std::fs::write(dir.path().join(IDENTITY_MODE_FILE), [0xFFu8, 0xFE]).unwrap();
            assert_eq!(store.identity_mode().unwrap_err().kind(), std::io::ErrorKind::InvalidData, "so is non-UTF-8");
            std::fs::remove_file(dir.path().join(IDENTITY_MODE_FILE)).unwrap();
            std::fs::create_dir(dir.path().join(IDENTITY_MODE_FILE)).unwrap();
            let e = store.identity_mode().unwrap_err();
            assert_ne!(e.kind(), std::io::ErrorKind::InvalidData, "a read failure is not a malformed record: {e}");
        }
        crate::tests::test_support::run_cases!(
            identity_mode_fs_round_trips_upserts_and_survives_reopen_and_wipe,
            identity_mode_fs_refuses_a_malformed_file_and_does_not_read_it_as_absent,
            claim_identity_mode_records_if_absent_and_returns_the_recorded_mode,
            identity_mode_fs_names_a_malformed_file_as_invalid_data_and_an_unreadable_one_as_something_else,
        );
    }

    #[test]
    fn identity_mode_checkpoint_carries_cases() {
        fn identity_mode_checkpoint_carries_the_mode() {
            let dir = tempfile::tempdir().unwrap();
            let store = FsStore::open(dir.path()).unwrap();
            store.put_identity_mode(Real).unwrap();
            store.put_attrs("things/1", &some_attrs()).unwrap();

            let dest_root = tempfile::tempdir().unwrap();
            let dest = dest_root.path().join("snap");
            store.checkpoint(&dest).unwrap();
            let snap = dest.join(STORE_SUBDIR);
            assert!(snap.join("objects.log").exists(), "precondition: the checkpoint was written");
            assert_eq!(
                std::fs::read_to_string(snap.join(IDENTITY_MODE_FILE)).expect("the checkpoint carries the mode").trim(),
                "real"
            );
        }
        #[allow(clippy::type_complexity)]
        fn holds_data_is_false_when_empty_and_true_for_an_object_a_deployment_or_a_shared_row() {
            let dir = tempfile::tempdir().unwrap();
            let stores: Vec<(&str, Box<dyn Fn() -> Arc<dyn Store>>)> = vec![
                ("mem", Box::new(|| Arc::new(MemStore::new()) as Arc<dyn Store>)),
                ("fs", {
                    let root = dir.path().to_path_buf();
                    let n = std::sync::atomic::AtomicUsize::new(0);
                    Box::new(move || {
                        let sub = root.join(format!("s{}", n.fetch_add(1, std::sync::atomic::Ordering::SeqCst)));
                        std::fs::create_dir(&sub).unwrap();
                        Arc::new(FsStore::open(&sub).unwrap()) as Arc<dyn Store>
                    })
                }),
            ];
            for (name, fresh) in stores {
                let s = fresh();
                assert!(!s.holds_data().unwrap(), "{name}: an empty store holds no data");
                s.put_attrs("things/1", &some_attrs()).unwrap();
                assert!(s.holds_data().unwrap(), "{name}: one object is data");

                let s = fresh();
                s.put_deployment(&sample_deployment("things/{id}:go")).unwrap();
                assert!(s.holds_data().unwrap(), "{name}: one deployment is data");

                let s = fresh();
                s.put_attrs("@shared/counters/{id}", &some_attrs()).unwrap();
                assert!(s.holds_data().unwrap(), "{name}: one @shared row is data");
            }
        }
        fn holds_data_ignores_registrations_and_blobs_alone() {
            let s = MemStore::new();
            s.put_registration(&sample_registration("r1")).unwrap();
            s.put_blob(&sha256_hex(b"x"), b"x").unwrap();
            assert!(!s.holds_data().unwrap(), "registrations and blobs alone cannot hold pairwise-keyed data");
        }
        crate::tests::test_support::run_cases!(
            identity_mode_checkpoint_carries_the_mode,
            holds_data_is_false_when_empty_and_true_for_an_object_a_deployment_or_a_shared_row,
            holds_data_ignores_registrations_and_blobs_alone,
        );
    }
}

/// Shared scenarios for the per-owner object-count quota (restact#391), run against every store
/// (Mem and Fs here, PostgreSQL from `pg::store`'s tests). Each takes a factory that opens a
/// store with the given cap; paths and owners are namespaced by `tag` so a shared database
/// stays clean, and each scenario deletes what it wrote.
#[cfg(test)]
pub(crate) mod objcount_scenarios {
    use super::*;
    use std::sync::Arc;

    pub(crate) type Open<'a> = &'a dyn Fn(Option<u64>) -> Arc<dyn Store>;
    /// Two handles on ONE underlying store (the parent and a worker, or two nodes).
    pub(crate) type Pair<'a> = &'a dyn Fn(Option<u64>) -> (Arc<dyn Store>, Arc<dyn Store>);

    fn owned(owner: &str) -> Attrs {
        BTreeMap::from([("$owner".to_string(), owner.into()), ("k".to_string(), "v".into())])
    }

    fn ownerless() -> Attrs {
        BTreeMap::from([("k".to_string(), "v".into())])
    }

    fn p(tag: &str, name: &str) -> String {
        format!("{tag}/{name}")
    }

    /// The exact count, derived from the rows themselves (independent of the store's tally).
    fn tally(s: &dyn Store, paths: &[String], owner: &str) -> u64 {
        paths.iter().filter(|path| s.get_attrs(path).unwrap().get("$owner").is_some_and(|o| o == owner)).count() as u64
    }

    fn assert_exact(s: &dyn Store, paths: &[String], owners: &[&str]) {
        for o in owners {
            assert_eq!(
                s.owner_object_count(o).unwrap(),
                tally(s, paths, o),
                "the tally for {o} must equal a recount of the rows"
            );
        }
    }

    #[track_caller]
    fn assert_refused(r: io::Result<()>, what: &str) {
        let e = r.expect_err(what);
        assert!(object_quota_refusal(&e).is_some(), "{what}: expected the typed object-count refusal, got {e:?}");
    }

    fn cleanup(s: &dyn Store, paths: &[String]) {
        for path in paths {
            let _ = s.delete_attrs(path);
        }
    }

    /// S1: a creation counts +1, an update by the same owner 0, a delete credits the ROW's owner,
    /// and deleting an absent path is a no-op.
    pub(crate) fn s1_counts(open: Open, tag: &str) {
        let s = open(None);
        let (alice, bob) = (format!("{tag}-alice"), format!("{tag}-bob"));
        let (a1, a2, b1) = (p(tag, "a1"), p(tag, "a2"), p(tag, "b1"));
        let all = [a1.clone(), a2.clone(), b1.clone()];
        s.put_attrs(&a1, &owned(&alice)).unwrap();
        assert_eq!(s.owner_object_count(&alice).unwrap(), 1, "a creation counts +1");
        s.put_attrs(&a1, &owned(&alice)).unwrap();
        assert_eq!(s.owner_object_count(&alice).unwrap(), 1, "an update by the same owner counts 0");
        s.put_attrs(&a2, &owned(&alice)).unwrap();
        s.put_attrs(&b1, &owned(&bob)).unwrap();
        assert_eq!(s.owner_object_count(&alice).unwrap(), 2);
        assert_eq!(s.owner_object_count(&bob).unwrap(), 1);
        assert_exact(&*s, &all, &[&alice, &bob]);
        // The delete credits the row's owner, whoever asked for it.
        s.delete_attrs(&b1).unwrap();
        assert_eq!(s.owner_object_count(&bob).unwrap(), 0, "a delete credits the row's owner");
        assert_eq!(s.owner_object_count(&alice).unwrap(), 2, "and nobody else");
        s.delete_attrs(&p(tag, "never-written")).unwrap();
        s.delete_attrs(&b1).unwrap();
        assert_eq!(s.owner_object_count(&bob).unwrap(), 0, "an absent path is a no-op");
        assert_eq!(s.owner_object_count(&alice).unwrap(), 2);
        assert_exact(&*s, &all, &[&alice, &bob]);
        cleanup(&*s, &all);
    }

    /// S2: a row without `$owner`, the `@shared/..` and `@events/..` keys are never counted and
    /// never refused, even at the cap.
    pub(crate) fn s2_uncounted_rows(open: Open, tag: &str) {
        let s = open(Some(1));
        let alice = format!("{tag}-alice");
        let (a1, plain) = (p(tag, "a1"), p(tag, "plain"));
        let shared = format!("@shared/{tag}-def");
        let events = format!("@events/{tag}");
        s.put_attrs(&a1, &owned(&alice)).unwrap();
        assert_eq!(s.owner_object_count(&alice).unwrap(), 1);
        for path in [&plain, &shared, &events] {
            s.put_attrs(path, &ownerless()).unwrap();
        }
        assert_eq!(s.owner_object_count(&alice).unwrap(), 1, "ownerless rows are not counted");
        assert_refused(s.put_attrs(&p(tag, "a2"), &owned(&alice)), "alice is at her cap of 1");
        s.delete_attrs(&plain).unwrap();
        s.delete_attrs(&shared).unwrap();
        s.delete_attrs(&events).unwrap();
        assert_eq!(s.owner_object_count(&alice).unwrap(), 1, "deleting an ownerless row credits no one");
        cleanup(&*s, &[a1, plain, shared, events]);
    }

    /// S3: at cap N the N+1th creation is refused with the typed refusal and writes nothing;
    /// another owner is unaffected; an update at the cap succeeds; delete then create succeeds.
    /// `index_file` is the Fs index file, which must be byte-identical across a refusal.
    pub(crate) fn s3_cap(open: Open, tag: &str, index_file: Option<&Path>) {
        let s = open(Some(2));
        let (alice, bob) = (format!("{tag}-alice"), format!("{tag}-bob"));
        let (a1, a2, a3, b1) = (p(tag, "a1"), p(tag, "a2"), p(tag, "a3"), p(tag, "b1"));
        let all = [a1.clone(), a2.clone(), a3.clone(), b1.clone()];
        s.put_attrs(&a1, &owned(&alice)).unwrap();
        s.put_attrs(&a2, &owned(&alice)).unwrap();
        assert_eq!(s.owner_object_count(&alice).unwrap(), 2);
        let index_before = index_file.map(|f| std::fs::read(f).unwrap());
        assert_refused(s.put_attrs(&a3, &owned(&alice)), "the third creation is past the cap of 2");
        assert!(s.get_attrs(&a3).unwrap().is_empty(), "a refused creation writes nothing");
        assert_eq!(s.owner_object_count(&alice).unwrap(), 2, "a refusal leaves the count where it was");
        if let (Some(f), Some(before)) = (index_file, index_before) {
            assert_eq!(std::fs::read(f).unwrap(), before, "a refusal leaves the object index untouched");
        }
        s.put_attrs(&b1, &owned(&bob)).unwrap();
        assert_eq!(s.owner_object_count(&bob).unwrap(), 1, "another owner is unaffected");
        s.put_attrs(&a1, &owned(&alice)).unwrap();
        assert_eq!(s.owner_object_count(&alice).unwrap(), 2, "an update at the cap succeeds");
        s.delete_attrs(&a1).unwrap();
        s.put_attrs(&a3, &owned(&alice)).unwrap();
        assert_eq!(s.owner_object_count(&alice).unwrap(), 2, "delete then create fits again");
        assert_exact(&*s, &all, &[&alice, &bob]);
        cleanup(&*s, &all);
    }

    /// S4: a batch is checked whole, before any row is written.
    pub(crate) fn s4_batch(open: Open, tag: &str) {
        let s = open(Some(2));
        let (alice, bob) = (format!("{tag}-alice"), format!("{tag}-bob"));
        let (a1, a2, a3, b1) = (p(tag, "a1"), p(tag, "a2"), p(tag, "a3"), p(tag, "b1"));
        let all = [a1.clone(), a2.clone(), a3.clone(), b1.clone()];
        s.put_attrs(&a1, &owned(&alice)).unwrap();
        // Two births for alice against one slot left.
        assert_refused(
            s.put_attrs_batch(&[(a2.clone(), owned(&alice)), (a3.clone(), owned(&alice))]),
            "two births with one slot left",
        );
        assert!(
            s.get_attrs(&a2).unwrap().is_empty() && s.get_attrs(&a3).unwrap().is_empty(),
            "no row of a refused batch is written"
        );
        assert_eq!(s.owner_object_count(&alice).unwrap(), 1);
        // Two owners, one of them over: the whole batch is refused, including the innocent row.
        assert_refused(
            s.put_attrs_batch(&[(b1.clone(), owned(&bob)), (a2.clone(), owned(&alice)), (a3.clone(), owned(&alice))]),
            "alice goes over inside a two-owner batch",
        );
        assert!(s.get_attrs(&b1).unwrap().is_empty(), "the other owner's row is not written either");
        assert_eq!(s.owner_object_count(&bob).unwrap(), 0);
        // An update inside a batch is not a birth: one update plus one birth fits.
        s.put_attrs_batch(&[(a1.clone(), owned(&alice)), (a2.clone(), owned(&alice))]).unwrap();
        assert_eq!(s.owner_object_count(&alice).unwrap(), 2, "the batch's one birth counted");
        assert_exact(&*s, &all, &[&alice, &bob]);
        cleanup(&*s, &all);
    }

    /// S5: an owner move (reown) debits the old owner, credits the new one, and is never refused.
    pub(crate) fn s5_owner_move(open: Open, tag: &str) {
        let s = open(Some(1));
        let (alice, bob) = (format!("{tag}-alice"), format!("{tag}-bob"));
        let (x, y) = (p(tag, "x"), p(tag, "y"));
        let all = [x.clone(), y.clone()];
        s.put_attrs(&x, &owned(&alice)).unwrap();
        s.put_attrs(&y, &owned(&bob)).unwrap();
        assert_eq!((s.owner_object_count(&alice).unwrap(), s.owner_object_count(&bob).unwrap()), (1, 1));
        s.put_attrs_owner_move(&x, &owned(&bob)).expect("a reown is not refused over the cap");
        assert_eq!(s.owner_object_count(&alice).unwrap(), 0, "the old owner is debited");
        assert_eq!(s.owner_object_count(&bob).unwrap(), 2, "the new owner is credited past its cap");
        assert_exact(&*s, &all, &[&alice, &bob]);
        cleanup(&*s, &all);
    }

    /// S6: with `cap - pre` slots left, two handles creating different paths at once admit
    /// exactly one, fifty times over (fresh owner each round).
    pub(crate) fn s6_race(pair: Pair, cap: u64, pre: u64, tag: &str) {
        let (h1, h2) = pair(Some(cap));
        for i in 0..50 {
            let owner = format!("{tag}-r{i}");
            let mut paths = Vec::new();
            for j in 0..pre {
                let path = p(tag, &format!("r{i}/pre{j}"));
                h1.put_attrs(&path, &owned(&owner)).unwrap();
                paths.push(path);
            }
            let (x, y) = (p(tag, &format!("r{i}/x")), p(tag, &format!("r{i}/y")));
            let barrier = std::sync::Barrier::new(2);
            let (rx, ry) = std::thread::scope(|sc| {
                let tx = sc.spawn(|| {
                    barrier.wait();
                    h1.put_attrs(&x, &owned(&owner))
                });
                let ty = sc.spawn(|| {
                    barrier.wait();
                    h2.put_attrs(&y, &owned(&owner))
                });
                (tx.join().unwrap(), ty.join().unwrap())
            });
            paths.push(x.clone());
            paths.push(y.clone());
            let oks = [&rx, &ry].iter().filter(|r| r.is_ok()).count();
            assert_eq!(oks, 1, "round {i}: exactly one of two creations fits the last slot ({rx:?} / {ry:?})");
            for r in [rx, ry] {
                if let Err(e) = r {
                    assert!(object_quota_refusal(&e).is_some(), "round {i}: the loser gets the typed refusal: {e:?}");
                }
            }
            assert_eq!(h1.owner_object_count(&owner).unwrap(), cap, "round {i}: the count is exact");
            assert_exact(&*h2, &paths, &[&owner]);
            cleanup(&*h1, &paths);
        }
    }

    /// S8: `wipe_all` resets the counts.
    pub(crate) fn s8_wipe(open: Open, tag: &str) {
        let s = open(Some(2));
        let alice = format!("{tag}-alice");
        let (a1, a2, a3) = (p(tag, "a1"), p(tag, "a2"), p(tag, "a3"));
        s.put_attrs(&a1, &owned(&alice)).unwrap();
        s.put_attrs(&a2, &owned(&alice)).unwrap();
        assert_eq!(s.owner_object_count(&alice).unwrap(), 2);
        s.wipe_all().unwrap();
        assert_eq!(s.owner_object_count(&alice).unwrap(), 0, "a reset clears the counts");
        s.put_attrs(&a1, &owned(&alice)).unwrap();
        s.put_attrs(&a3, &owned(&alice)).unwrap();
        assert_eq!(s.owner_object_count(&alice).unwrap(), 2, "and the cap's room is whole again");
        cleanup(&*s, &[a1, a2, a3]);
    }

    /// S10: a delete racing a create at the cap. Either order is legal (the create is admitted
    /// after the delete, or refused before it); the count is exact afterwards and never past the cap.
    pub(crate) fn s10_delete_race(pair: Pair, tag: &str) {
        let cap = 2u64;
        let (h1, h2) = pair(Some(cap));
        for i in 0..50 {
            let owner = format!("{tag}-r{i}");
            let (a, b, x) = (p(tag, &format!("r{i}/a")), p(tag, &format!("r{i}/b")), p(tag, &format!("r{i}/x")));
            let paths = [a.clone(), b.clone(), x.clone()];
            h1.put_attrs(&a, &owned(&owner)).unwrap();
            h1.put_attrs(&b, &owned(&owner)).unwrap();
            let barrier = std::sync::Barrier::new(2);
            let (rd, rc) = std::thread::scope(|sc| {
                let td = sc.spawn(|| {
                    barrier.wait();
                    h1.delete_attrs(&a)
                });
                let tc = sc.spawn(|| {
                    barrier.wait();
                    h2.put_attrs(&x, &owned(&owner))
                });
                (td.join().unwrap(), tc.join().unwrap())
            });
            rd.unwrap();
            if let Err(e) = &rc {
                assert!(object_quota_refusal(e).is_some(), "round {i}: the create is admitted or typed-refused: {e:?}");
            }
            let n = h1.owner_object_count(&owner).unwrap();
            assert!(n <= cap, "round {i}: the count {n} never passes the cap");
            assert_exact(&*h2, &paths, &[&owner]);
            // Whatever the order, the freed slot is usable once the delete has landed.
            if rc.is_err() {
                h2.put_attrs(&x, &owned(&owner)).unwrap();
                assert_eq!(h1.owner_object_count(&owner).unwrap(), cap);
            }
            cleanup(&*h1, &paths);
            assert_eq!(h1.owner_object_count(&owner).unwrap(), 0, "round {i}: everything credited back");
        }
    }

    /// S11: a batch that repeats a path counts the path once, and the last write's owner wins.
    pub(crate) fn s11_batch_repeat(open: Open, tag: &str) {
        let s = open(Some(2));
        let (alice, bob) = (format!("{tag}-alice"), format!("{tag}-bob"));
        let (a1, a2) = (p(tag, "a1"), p(tag, "a2"));
        let all = [a1.clone(), a2.clone()];
        s.put_attrs_batch(&[(a1.clone(), owned(&alice)), (a1.clone(), owned(&alice)), (a2.clone(), owned(&alice))])
            .expect("two distinct paths fit a cap of 2 though the batch has three writes");
        assert_eq!(s.owner_object_count(&alice).unwrap(), 2, "a repeated path is one object");
        assert_exact(&*s, &all, &[&alice, &bob]);
        s.put_attrs_batch(&[(a1.clone(), owned(&bob)), (a1.clone(), owned(&alice))]).unwrap();
        assert_eq!(s.owner_object_count(&alice).unwrap(), 2, "the last write of a path decides its owner");
        assert_eq!(s.owner_object_count(&bob).unwrap(), 0);
        assert_exact(&*s, &all, &[&alice, &bob]);
        s.put_attrs_batch(&[(a1.clone(), owned(&bob)), (a1.clone(), owned(&bob))]).unwrap();
        assert_eq!(s.owner_object_count(&alice).unwrap(), 1);
        assert_eq!(s.owner_object_count(&bob).unwrap(), 1);
        assert_exact(&*s, &all, &[&alice, &bob]);
        cleanup(&*s, &all);
    }
}

#[cfg(test)]
mod objcount_tests {
    use super::objcount_scenarios as sc;
    use super::*;
    use std::sync::Arc;

    fn mem_open(cap: Option<u64>) -> Arc<dyn Store> {
        Arc::new(MemStore::with_object_cap(cap))
    }

    fn mem_pair(cap: Option<u64>) -> (Arc<dyn Store>, Arc<dyn Store>) {
        let s = mem_open(cap);
        (s.clone(), s)
    }

    fn fs_open(dir: &Path) -> impl Fn(Option<u64>) -> Arc<dyn Store> + '_ {
        move |cap| Arc::new(FsStore::open_with_object_cap(dir, cap).unwrap())
    }

    fn fs_pair(dir: &Path) -> impl Fn(Option<u64>) -> (Arc<dyn Store>, Arc<dyn Store>) + '_ {
        move |cap| {
            (
                Arc::new(FsStore::open_with_object_cap(dir, cap).unwrap()),
                Arc::new(FsStore::open_with_object_cap(dir, cap).unwrap()),
            )
        }
    }

    macro_rules! on_both {
        ($mem:ident, $fs:ident, |$open:ident, $dir:ident| $body:expr) => {
            #[test]
            fn $mem() {
                let $open = &mem_open;
                let $dir: Option<&Path> = None;
                $body
            }
            #[test]
            fn $fs() {
                let tmp = tempfile::tempdir().unwrap();
                let f = fs_open(tmp.path());
                let $open = &f;
                let $dir: Option<&Path> = Some(tmp.path());
                $body
            }
        };
    }

    on_both!(objcount_s1_counts_mem, objcount_s1_counts_fs, |open, _dir| sc::s1_counts(open, "oc1"));
    on_both!(objcount_s2_uncounted_rows_mem, objcount_s2_uncounted_rows_fs, |open, _dir| {
        sc::s2_uncounted_rows(open, "oc2")
    });
    on_both!(objcount_s3_cap_mem, objcount_s3_cap_fs, |open, dir| {
        let index = dir.map(|d| d.join("objects.log"));
        sc::s3_cap(open, "oc3", index.as_deref())
    });
    on_both!(objcount_s4_batch_mem, objcount_s4_batch_fs, |open, _dir| sc::s4_batch(open, "oc4"));
    on_both!(objcount_s5_owner_move_mem, objcount_s5_owner_move_fs, |open, _dir| sc::s5_owner_move(open, "oc5"));
    on_both!(objcount_s8_wipe_mem, objcount_s8_wipe_fs, |open, _dir| sc::s8_wipe(open, "oc8"));

    #[test]
    fn objcount_s6_race_cases() {
        fn objcount_s6_race_last_slot_mem() {
            sc::s6_race(&mem_pair, 5, 4, "oc6a");
        }
        fn objcount_s6_race_new_owner_cap_one_mem() {
            sc::s6_race(&mem_pair, 1, 0, "oc6b");
        }
        fn objcount_s6_race_last_slot_fs_two_handles() {
            let tmp = tempfile::tempdir().unwrap();
            sc::s6_race(&fs_pair(tmp.path()), 5, 4, "oc6a");
        }
        fn objcount_s6_race_new_owner_cap_one_fs_two_handles() {
            let tmp = tempfile::tempdir().unwrap();
            sc::s6_race(&fs_pair(tmp.path()), 1, 0, "oc6b");
        }
        crate::tests::test_support::run_cases!(
            objcount_s6_race_last_slot_mem,
            objcount_s6_race_new_owner_cap_one_mem,
            objcount_s6_race_last_slot_fs_two_handles,
            objcount_s6_race_new_owner_cap_one_fs_two_handles,
        );
    }

    on_both!(objcount_s11_batch_repeat_mem, objcount_s11_batch_repeat_fs, |open, _dir| {
        sc::s11_batch_repeat(open, "oc11")
    });
    #[test]
    fn objcount_s10_delete_race_cases() {
        fn objcount_s10_delete_race_mem() {
            sc::s10_delete_race(&mem_pair, "oc10");
        }
        fn objcount_s10_delete_race_fs_two_handles() {
            let tmp = tempfile::tempdir().unwrap();
            sc::s10_delete_race(&fs_pair(tmp.path()), "oc10");
        }
        /// The Fs batch fast path (no count moves) must not skip the object index for a key the index
        /// cache has not seen: an unowned, brand-new key written through a batch is listed afterwards.
        fn objcount_batch_of_a_new_unowned_key_is_indexed() {
            let tmp = tempfile::tempdir().unwrap();
            let s = FsStore::open_with_object_cap(tmp.path(), Some(5)).unwrap();
            let unowned = Attrs::from([("k".to_string(), "v".into())]);
            s.put_attrs_batch(&[("oc13/new".to_string(), unowned.clone())]).unwrap();
            assert!(
                s.list_objects().unwrap().contains(&"oc13/new".to_string()),
                "the new key is listed after the batch"
            );
            // A reopen reads the index from disk: it was written, not only cached.
            let again = FsStore::open_with_object_cap(tmp.path(), Some(5)).unwrap();
            assert!(again.list_objects().unwrap().contains(&"oc13/new".to_string()), "and it survives a reopen");
            // Control: a key already indexed takes the fast path and stays listed once.
            s.put_attrs_batch(&[("oc13/new".to_string(), unowned)]).unwrap();
            assert_eq!(s.list_objects().unwrap().iter().filter(|p| *p == "oc13/new").count(), 1);
        }
        /// A failed index write after the state file landed leaves the row stored, so its owner stays
        /// charged: the count equals the stored rows, never fewer.
        fn objcount_index_write_failure_keeps_the_charge() {
            let tmp = tempfile::tempdir().unwrap();
            let s = FsStore::open_with_object_cap(tmp.path(), Some(5)).unwrap();
            let owned = |o: &str| Attrs::from([("$owner".to_string(), o.into())]);
            s.put_attrs("oc12/a1", &owned("alice")).unwrap();
            // The index READ succeeds but the index WRITE fails (test fault flag).
            s.fail_index_write.store(true, std::sync::atomic::Ordering::Relaxed);
            assert!(s.put_attrs("oc12/a2", &owned("alice")).is_err(), "the index write fails");
            let stored = ["oc12/a1", "oc12/a2"].iter().filter(|p| !s.get_attrs(p).unwrap().is_empty()).count() as u64;
            assert_eq!(stored, 2, "the state file landed before the index write failed");
            assert_eq!(s.owner_object_count("alice").unwrap(), stored, "the count never undercounts a stored row");
            // The same through a batch.
            assert!(s.put_attrs_batch(&[("oc12/a3".to_string(), owned("alice"))]).is_err());
            let stored =
                ["oc12/a1", "oc12/a2", "oc12/a3"].iter().filter(|p| !s.get_attrs(p).unwrap().is_empty()).count() as u64;
            assert_eq!(s.owner_object_count("alice").unwrap(), stored);
        }
        crate::tests::test_support::run_cases!(
            objcount_s10_delete_race_mem,
            objcount_s10_delete_race_fs_two_handles,
            objcount_batch_of_a_new_unowned_key_is_indexed,
            objcount_index_write_failure_keeps_the_charge,
        );
    }

    /// Owner increments are written before the state file and decrements after it, so a write with
    /// no decrement needs one counts write and an owner move needs two.
    #[test]
    fn objcount_a_plain_create_writes_the_counts_once() {
        fn fresh() -> (tempfile::TempDir, FsStore) {
            let tmp = tempfile::tempdir().unwrap();
            let s = FsStore::open_with_object_cap(tmp.path(), Some(5)).unwrap();
            (tmp, s)
        }
        fn owned(o: &str) -> Attrs {
            Attrs::from([("$owner".to_string(), o.into())])
        }
        fn single_create() {
            let (_tmp, s) = fresh();
            let before = s.counts_writes();
            s.put_attrs("oc14/a1", &owned("alice")).unwrap();
            assert_eq!(s.counts_writes() - before, 1, "a single create writes the counts once");
            assert_eq!(s.owner_object_count("alice").unwrap(), 1);
        }
        fn batch_create() {
            let (_tmp, s) = fresh();
            let before = s.counts_writes();
            s.put_attrs_batch(&[("oc14/a1".to_string(), owned("alice")), ("oc14/a2".to_string(), owned("alice"))])
                .unwrap();
            assert_eq!(s.counts_writes() - before, 1, "a batch of creates writes the counts once");
            assert_eq!(s.owner_object_count("alice").unwrap(), 2);
        }
        fn owner_move() {
            let (_tmp, s) = fresh();
            s.put_attrs("oc14/a1", &owned("alice")).unwrap();
            let before = s.counts_writes();
            s.put_attrs("oc14/a1", &owned("bob")).unwrap();
            assert_eq!(s.counts_writes() - before, 2, "an owner move writes the rise, then the fall");
            assert_eq!(s.owner_object_count("alice").unwrap(), 0);
            assert_eq!(s.owner_object_count("bob").unwrap(), 1);
        }
        crate::tests::test_support::run_cases!(single_create, batch_create, owner_move);
    }

    // ---- S7: the Fs recount ----

    fn fs_with_rows(dir: &Path) -> FsStore {
        let s = FsStore::open_with_object_cap(dir, Some(10)).unwrap();
        let owned = |o: &str| Attrs::from([("$owner".to_string(), o.into()), ("k".to_string(), "v".into())]);
        for n in ["a1", "a2", "a3"] {
            s.put_attrs(&format!("oc7/{n}"), &owned("alice")).unwrap();
        }
        s.put_attrs("oc7/b1", &owned("bob")).unwrap();
        s.put_attrs("oc7/plain", &Attrs::from([("k".to_string(), "v".into())])).unwrap();
        assert_eq!(s.owner_object_count("alice").unwrap(), 3, "the rows were counted as written");
        s
    }

    fn assert_recounted(s: &FsStore) {
        s.recount_owner_objects().unwrap();
        assert_eq!(s.owner_object_count("alice").unwrap(), 3);
        assert_eq!(s.owner_object_count("bob").unwrap(), 1);
        assert_eq!(s.owner_object_count("carol").unwrap(), 0);
    }

    #[test]
    fn objcount_damaged_index_refuses_cases() {
        /// Ruling A: a damaged index refuses a write of a NEW path before anything is written: no
        /// state file, no count change, through `put_attrs` and `put_attrs_batch`.
        fn objcount_damaged_index_refuses_a_new_path_before_any_write() {
            let tmp = tempfile::tempdir().unwrap();
            let s = FsStore::open_with_object_cap(tmp.path(), Some(5)).unwrap();
            let owned = |o: &str| Attrs::from([("$owner".to_string(), o.into())]);
            s.put_attrs("oc13/a1", &owned("alice")).unwrap();
            assert_eq!(s.owner_object_count("alice").unwrap(), 1);
            let garbage: &[u8] = b"{ not json";
            std::fs::write(tmp.path().join("objects.log"), garbage).unwrap();
            assert!(s.put_attrs("oc13/a2", &owned("alice")).is_err(), "the put is refused");
            assert!(s.get_attrs("oc13/a2").unwrap().is_empty(), "no state file landed for the refused path");
            assert_eq!(s.owner_object_count("alice").unwrap(), 1, "the refused put left the owner count alone");
            assert!(s.put_attrs_batch(&[("oc13/a3".to_string(), owned("alice"))]).is_err(), "the batch is refused");
            assert!(s.get_attrs("oc13/a3").unwrap().is_empty(), "no state file landed for the refused batch path");
            assert_eq!(s.owner_object_count("alice").unwrap(), 1, "the refused batch left the owner count alone");
            assert_eq!(std::fs::read(tmp.path().join("objects.log")).unwrap(), garbage);
        }
        /// I2: a stale per-process write hint must not skip an index add. Two handles on one
        /// directory: h2's hint still holds P after h1 deleted it, so h2's re-creation of P has to
        /// re-add it to `objects.log` from the fresh index it read under the lock.
        fn objcount_stale_hint_in_a_second_handle_still_indexes_a_recreated_path() {
            let tmp = tempfile::tempdir().unwrap();
            let owned = |o: &str| Attrs::from([("$owner".to_string(), o.into())]);
            let h1 = FsStore::open_with_object_cap(tmp.path(), Some(5)).unwrap();
            h1.put_attrs("oc14/p", &owned("alice")).unwrap();
            let h2 = FsStore::open_with_object_cap(tmp.path(), Some(5)).unwrap(); // its hint holds oc14/p
            h1.delete_attrs("oc14/p").unwrap();
            assert!(!h1.list_objects().unwrap().contains(&"oc14/p".to_string()), "control: deleted");
            h2.put_attrs("oc14/p", &owned("alice")).unwrap();
            let mut on_disk = crate::object_log::LogView::default();
            crate::object_log::catch_up(&tmp.path().join("objects.log"), &mut on_disk).unwrap();
            let on_disk = on_disk.paths;
            assert!(on_disk.contains("oc14/p"), "objects.log must list the re-created path: {on_disk:?}");
            let h3 = FsStore::open_with_object_cap(tmp.path(), Some(5)).unwrap();
            assert_eq!(h3.list_objects().unwrap(), vec!["oc14/p".to_string()], "a fresh handle lists it");
            assert_eq!(h3.owner_object_count("alice").unwrap(), 1, "one stored row, one charge");
        }
        fn objcount_s7_recount_rebuilds_a_missing_counts_file() {
            let tmp = tempfile::tempdir().unwrap();
            let s = fs_with_rows(tmp.path());
            std::fs::remove_file(tmp.path().join(OBJECT_COUNTS_FILE)).expect("the counts file exists after writes");
            assert_recounted(&s);
            // A fresh handle (a restart) sees the same.
            let again = FsStore::open_with_object_cap(tmp.path(), Some(10)).unwrap();
            assert_eq!(again.owner_object_count("alice").unwrap(), 3);
        }
        fn objcount_s7_recount_corrects_wrong_numbers() {
            let tmp = tempfile::tempdir().unwrap();
            let s = fs_with_rows(tmp.path());
            std::fs::write(
                tmp.path().join(OBJECT_COUNTS_FILE),
                br#"{"alice":{"n":99,"bytes":0},"bob":{"n":0,"bytes":0},"ghost":{"n":7,"bytes":0}}"#,
            )
            .unwrap();
            assert_recounted(&s);
            assert_eq!(s.owner_object_count("ghost").unwrap(), 0, "an owner with no rows ends at zero");
        }
        crate::tests::test_support::run_cases!(
            objcount_damaged_index_refuses_a_new_path_before_any_write,
            objcount_stale_hint_in_a_second_handle_still_indexes_a_recreated_path,
            objcount_s7_recount_rebuilds_a_missing_counts_file,
            objcount_s7_recount_corrects_wrong_numbers,
        );
    }

    #[test]
    fn objcount_s7_recount_cases() {
        fn objcount_s7_recount_drops_a_torn_creation() {
            let tmp = tempfile::tempdir().unwrap();
            let s = fs_with_rows(tmp.path());
            // A creation that incremented the count and died before the state file was written.
            std::fs::write(
                tmp.path().join(OBJECT_COUNTS_FILE),
                br#"{"alice":{"n":4,"bytes":0},"bob":{"n":1,"bytes":0}}"#,
            )
            .unwrap();
            assert_recounted(&s);
        }
        fn objcount_s7_recount_counts_an_unindexed_state_file() {
            let tmp = tempfile::tempdir().unwrap();
            let s = fs_with_rows(tmp.path());
            // A state file the index never learned of (a crash between the two writes).
            let data = serde_json::to_vec(&BTreeMap::from([("$owner", "carol")])).unwrap();
            write_atomic(&s.state_path("oc7/stray"), &data).unwrap();
            s.recount_owner_objects().unwrap();
            assert_eq!(s.owner_object_count("carol").unwrap(), 1, "state files, not objects.log, are the truth");
            assert_eq!(s.owner_object_count("alice").unwrap(), 3);
        }
        crate::tests::test_support::run_cases!(
            objcount_s7_recount_drops_a_torn_creation,
            objcount_s7_recount_counts_an_unindexed_state_file,
        );
    }
}

/// Shared scenarios for the per-owner storage quota (restactd#183, ADR-0152), run against every store
/// (Mem and Fs here, PostgreSQL from `pg::store`'s tests). Rows are written the way the host writes a
/// binary object: stage the blob (`put_data_blob`), then the row naming it. Paths, owners and blobs are
/// namespaced by `tag`, and each scenario deletes what it wrote. The ids (S1..S14) name the cells of
/// ADR-0152's test matrix.
#[cfg(test)]
pub(crate) mod ownerbytes_scenarios {
    use super::*;
    use crate::tests::blob_gc_tests::sc as gc;
    use std::sync::Arc;

    /// Opens a store with the given (object cap, storage cap).
    pub(crate) type Open<'a> = &'a dyn Fn(Option<u64>, Option<u64>) -> Arc<dyn Store>;
    /// Two handles on ONE underlying store (the parent and a worker, or two nodes).
    pub(crate) type Pair<'a> = &'a dyn Fn(Option<u64>, Option<u64>) -> (Arc<dyn Store>, Arc<dyn Store>);

    pub(crate) fn p(tag: &str, name: &str) -> String {
        format!("{tag}/{name}")
    }

    /// A binary row naming blob `blob` with an explicit `$blob-size` (a JSON value, so a test can
    /// store a string size) and an optional `$owner`.
    pub(crate) fn brow(tag: &str, blob: &str, owner: Option<&str>, size: serde_json::Value) -> Attrs {
        let mut a = gc::row(&gc::blob(tag, blob));
        a.insert("$blob-size".to_string(), size);
        if let Some(o) = owner {
            a.insert("$owner".to_string(), o.into());
        }
        a
    }

    /// Stage the blob `name` (pinned), as the data plane does before it commits a row.
    pub(crate) fn stage(s: &dyn Store, tag: &str, name: &str) {
        let b = gc::blob(tag, name);
        s.put_data_blob(&b.sha, &b.bytes, &gc::pin(tag, "t")).unwrap();
    }

    /// Stage `blob`, then write `path` as an owned binary row of `size` bytes.
    pub(crate) fn put(s: &dyn Store, tag: &str, path: &str, blob: &str, owner: &str, size: u64) -> io::Result<()> {
        stage(s, tag, blob);
        s.put_attrs(path, &brow(tag, blob, Some(owner), size.into()))
    }

    #[track_caller]
    pub(crate) fn assert_bytes(s: &dyn Store, owner: &str, want: u64, what: &str) {
        assert_eq!(s.owner_stored_bytes(owner).unwrap(), want, "{what}: stored bytes of {owner}");
    }

    #[track_caller]
    pub(crate) fn assert_storage_refusal(r: io::Result<()>, owner: &str, what: &str) {
        let e = r.expect_err(what);
        let refusal =
            object_quota_refusal(&e).unwrap_or_else(|| panic!("{what}: expected the typed refusal, got {e:?}"));
        assert_eq!(refusal.dimension, QuotaDimension::Storage, "{what}: the dimension");
        assert_eq!(refusal.owner, owner, "{what}: the owner named");
    }

    /// S1: the charge rule as data. `(attrs, expected charge)`; the PostgreSQL expression must agree
    /// on every row, so the vectors avoid JSON floats (a literal is stored differently by `jsonb`).
    pub(crate) fn charge_vectors() -> Vec<(serde_json::Value, u64)> {
        use serde_json::json;
        let ok = |size: serde_json::Value| json!({"$owner": "o", "$blob": "h", "$blob-size": size});
        vec![
            (ok(json!(100)), 100),
            (ok(json!("100")), 100),
            (ok(json!(0)), 0),
            (ok(json!("010")), 10),
            (ok(json!(" 10")), 0),
            (ok(json!("10 ")), 0),
            (ok(json!("-1")), 0),
            (ok(json!(-1)), 0),
            (ok(json!("1e3")), 0),
            (ok(json!("")), 0),
            (ok(json!(true)), 0),
            (ok(json!(null)), 0),
            (ok(json!("999999999999999999")), 999_999_999_999_999_999),
            (ok(json!(999_999_999_999_999_999u64)), 999_999_999_999_999_999),
            (ok(json!("1234567890123456789")), 0),
            (ok(json!(1_234_567_890_123_456_789u64)), 0),
            (json!({"$owner": "o", "$blob-size": 100}), 0),
            (json!({"$owner": "o", "$blob": 5, "$blob-size": 100}), 0),
            (json!({"$owner": "o", "$blob": "h"}), 0),
            (json!({"$blob": "h", "$blob-size": 100}), 0),
            (json!({"$owner": 7, "$blob": "h", "$blob-size": 100}), 0),
            (json!({"$owner": null, "$blob": "h", "$blob-size": 100}), 0),
            (json!({"k": "v"}), 0),
        ]
    }

    /// S2: a binary row charges `$blob-size` to its owner; a JSON row, an ownerless blob row, and a
    /// row whose size is not a plain decimal charge nothing, and none of them is ever refused.
    pub(crate) fn s2_what_is_charged(open: Open, tag: &str) {
        let s = open(None, Some(100));
        let alice = format!("{tag}-alice");
        let paths: Vec<String> = (1..=5).map(|i| p(tag, &format!("p{i}"))).collect();
        put(&*s, tag, &paths[0], "b1", &alice, 100).unwrap();
        assert_bytes(&*s, &alice, 100, "a binary create charges its size (exactly the cap is admitted)");
        s.put_attrs(
            &paths[1],
            &Attrs::from([("$owner".to_string(), alice.clone().into()), ("k".to_string(), "v".into())]),
        )
        .unwrap();
        assert_bytes(&*s, &alice, 100, "a JSON row charges no bytes");
        stage(&*s, tag, "b3");
        s.put_attrs(&paths[2], &brow(tag, "b3", None, 500.into())).expect("an ownerless blob row is never refused");
        assert_bytes(&*s, &alice, 100, "an ownerless blob row charges nobody");
        stage(&*s, tag, "b4");
        s.put_attrs(&paths[3], &brow(tag, "b4", Some(&alice), "abc".into()))
            .expect("a non-numeric size is not refused");
        assert_bytes(&*s, &alice, 100, "a size that is not a decimal charges nothing");
        let mut no_blob = brow(tag, "b4", Some(&alice), 90.into());
        no_blob.remove("$blob");
        s.put_attrs(&paths[4], &no_blob).expect("a row naming no blob is not refused");
        assert_bytes(&*s, &alice, 100, "a size without a blob charges nothing");
        assert_eq!(s.owner_object_count(&alice).unwrap(), 4, "the object count is independent of the bytes");
        gc::finish(&*s, tag, &paths);
        assert_bytes(&*s, &alice, 0, "everything credited back");
    }

    /// S3: an overwrite moves the delta, the same size moves nothing, a write that keeps the blob
    /// fields keeps the charge, and one that drops them credits it. The tallies are kept with no cap.
    pub(crate) fn s3_overwrite_moves_the_delta(open: Open, tag: &str) {
        let s = open(None, None);
        let alice = format!("{tag}-alice");
        let path = p(tag, "p");
        put(&*s, tag, &path, "b1", &alice, 100).unwrap();
        assert_bytes(&*s, &alice, 100, "create (no cap set: the tally is kept anyway)");
        put(&*s, tag, &path, "b2", &alice, 130).unwrap();
        assert_bytes(&*s, &alice, 130, "a larger overwrite adds the difference, not the new size");
        put(&*s, tag, &path, "b3", &alice, 130).unwrap();
        assert_bytes(&*s, &alice, 130, "a same-size overwrite moves nothing");
        put(&*s, tag, &path, "b4", &alice, 20).unwrap();
        assert_bytes(&*s, &alice, 20, "a smaller overwrite credits the difference");
        let mut json_write = brow(tag, "b4", Some(&alice), 20.into());
        json_write.insert("k".to_string(), "v".into());
        s.put_attrs(&path, &json_write).unwrap();
        assert_bytes(&*s, &alice, 20, "a JSON write that keeps the blob fields keeps the charge");
        s.put_attrs(&path, &Attrs::from([("$owner".to_string(), alice.clone().into())])).unwrap();
        assert_bytes(&*s, &alice, 0, "a row that no longer names a blob credits its bytes");
        gc::finish(&*s, tag, &[path]);
    }

    /// S4: a delete credits the row's owner and nobody else; an absent path is a no-op.
    pub(crate) fn s4_delete_credits(open: Open, tag: &str) {
        let s = open(None, None);
        let (alice, bob) = (format!("{tag}-alice"), format!("{tag}-bob"));
        let (a1, b1) = (p(tag, "a1"), p(tag, "b1"));
        put(&*s, tag, &a1, "b1", &alice, 70).unwrap();
        put(&*s, tag, &b1, "b2", &bob, 30).unwrap();
        s.delete_attrs(&b1).unwrap();
        assert_bytes(&*s, &bob, 0, "a delete credits the row's owner");
        assert_bytes(&*s, &alice, 70, "and nobody else");
        s.delete_attrs(&b1).unwrap();
        s.delete_attrs(&p(tag, "never-written")).unwrap();
        assert_bytes(&*s, &bob, 0, "an absent path is a no-op");
        assert_bytes(&*s, &alice, 70, "an absent path is a no-op");
        gc::finish(&*s, tag, &[a1, b1]);
        assert_bytes(&*s, &alice, 0, "credited back");
    }

    /// S5: a blob named by several rows counts once per row, against each row's owner.
    pub(crate) fn s5_dedup_does_not_hide_bytes(open: Open, tag: &str) {
        let s = open(None, None);
        let (alice, bob) = (format!("{tag}-alice"), format!("{tag}-bob"));
        let (a1, a2, b1) = (p(tag, "a1"), p(tag, "a2"), p(tag, "b1"));
        put(&*s, tag, &a1, "shared", &alice, 40).unwrap();
        put(&*s, tag, &b1, "shared", &bob, 40).unwrap();
        assert_bytes(&*s, &alice, 40, "two owners naming one blob");
        assert_bytes(&*s, &bob, 40, "each pay for it");
        put(&*s, tag, &a2, "shared", &alice, 40).unwrap();
        assert_bytes(&*s, &alice, 80, "one owner naming one blob at two paths pays twice");
        s.delete_attrs(&a1).unwrap();
        assert_bytes(&*s, &alice, 40, "a delete credits one row's worth");
        assert_bytes(&*s, &bob, 40, "and not the other owner's");
        gc::finish(&*s, tag, &[a1, a2, b1]);
    }

    /// S6: past the cap the write is refused with the typed `storage` refusal and nothing moves (the
    /// row, the blob's reference, both tallies); exactly at the cap is admitted; an owner over its cap
    /// may always shrink, rewrite at the same size, and delete, but not grow.
    pub(crate) fn s6_cap(open: Open, tag: &str) {
        let s = open(None, Some(100));
        assert_eq!(s.storage_cap(), Some(100), "the store reports the cap it enforces");
        let (alice, bob) = (format!("{tag}-alice"), format!("{tag}-bob"));
        let (p1, p2, p3) = (p(tag, "p1"), p(tag, "p2"), p(tag, "p3"));
        put(&*s, tag, &p1, "b1", &alice, 60).unwrap();
        assert_storage_refusal(put(&*s, tag, &p2, "b2", &alice, 60), &alice, "60 + 60 > 100");
        assert!(s.get_attrs(&p2).unwrap().is_empty(), "a refused write leaves no row");
        assert_bytes(&*s, &alice, 60, "or a charge");
        assert_eq!(s.owner_object_count(&alice).unwrap(), 1, "or a count");
        gc::release(&*s, tag, None);
        gc::assert_gone(&*s, &gc::blob(tag, "b2"), "a refused row holds no reference on its blob");
        gc::assert_kept(&*s, &gc::blob(tag, "b1"), "the admitted row's blob");
        put(&*s, tag, &p2, "b3", &alice, 40).expect("exactly at the cap is admitted");
        assert_bytes(&*s, &alice, 100, "at the cap");
        assert_storage_refusal(put(&*s, tag, &p1, "b5", &alice, 61), &alice, "a one-byte rise past the cap");
        assert_eq!(
            s.get_attrs(&p1).unwrap().get("$blob-size"),
            Some(&60.into()),
            "the refused overwrite changed nothing"
        );
        assert_bytes(&*s, &alice, 100, "still at the cap");
        put(&*s, tag, &p1, "b6", &alice, 60).expect("a same-size overwrite at the cap is admitted");
        // Bring alice over her cap by reown, then she may shrink and delete but not grow.
        put(&*s, tag, &p3, "b4", &bob, 80).unwrap();
        s.put_attrs_owner_move(&p3, &brow(tag, "b4", Some(&alice), 80.into())).unwrap();
        assert_bytes(&*s, &alice, 180, "over the cap by reown");
        put(&*s, tag, &p3, "b7", &alice, 50).expect("a shrinking write by an owner over its cap is admitted");
        assert_bytes(&*s, &alice, 150, "still over the cap");
        put(&*s, tag, &p3, "b8", &alice, 50).expect("a same-size write by an owner over its cap is admitted");
        assert_storage_refusal(put(&*s, tag, &p3, "b9", &alice, 51), &alice, "growing while over the cap");
        assert_bytes(&*s, &alice, 150, "the refused growth changed nothing");
        s.delete_attrs(&p3).unwrap();
        assert_bytes(&*s, &alice, 100, "a delete is never refused");
        gc::finish(&*s, tag, &[p1, p2, p3]);
        assert_bytes(&*s, &alice, 0, "credited back");
    }

    /// S7: a batch nets each owner's change (a path may repeat, signs mix), is refused whole, and
    /// names owners in ascending order with `objects` before `storage` for one owner.
    pub(crate) fn s7_batch(open: Open, tag: &str) {
        let s = open(None, Some(100));
        let (alice, bob) = (format!("{tag}-alice"), format!("{tag}-bob"));
        let (a1, a2, b1) = (p(tag, "a1"), p(tag, "a2"), p(tag, "b1"));
        for b in ["x1", "x2", "x3", "x4"] {
            stage(&*s, tag, b);
        }
        let two = [
            (a1.clone(), brow(tag, "x1", Some(&alice), 60.into())),
            (a2.clone(), brow(tag, "x2", Some(&alice), 60.into())),
        ];
        assert_storage_refusal(s.put_attrs_batch(&two), &alice, "the batch sums per owner: 120 > 100");
        assert!(s.get_attrs(&a1).unwrap().is_empty() && s.get_attrs(&a2).unwrap().is_empty(), "nothing was written");
        assert_bytes(&*s, &alice, 0, "and nothing charged");
        // A repeated path counts its last write only.
        s.put_attrs_batch(&[
            (a1.clone(), brow(tag, "x1", Some(&alice), 60.into())),
            (a1.clone(), brow(tag, "x3", Some(&alice), 90.into())),
        ])
        .expect("the repeated path nets to 90");
        assert_bytes(&*s, &alice, 90, "the last write of a path decides its charge");
        // Mixed signs: shrink one path, grow another; only the net counts.
        s.put_attrs_batch(&[
            (a1.clone(), brow(tag, "x1", Some(&alice), 20.into())),
            (a2.clone(), brow(tag, "x2", Some(&alice), 78.into())),
        ])
        .expect("-70 + 78 nets to +8: 98 <= 100");
        assert_bytes(&*s, &alice, 98, "mixed signs net");
        assert_storage_refusal(
            s.put_attrs_batch(&[
                (a1.clone(), brow(tag, "x1", Some(&alice), 10.into())),
                (b1.clone(), brow(tag, "x4", Some(&bob), 50.into())),
                (a2.clone(), brow(tag, "x2", Some(&alice), 91.into())),
            ]),
            &alice,
            "alice nets +3 past the cap",
        );
        assert!(s.get_attrs(&b1).unwrap().is_empty(), "bob's row, which alone fits, was not written either");
        assert_bytes(&*s, &bob, 0, "the whole batch is refused");
        assert_bytes(&*s, &alice, 98, "and alice is unchanged");
        gc::finish(&*s, tag, &[a1.clone(), a2.clone(), b1.clone()]);

        // One owner over both caps is told `objects`; of two owners the lower name is told first.
        let s = open(Some(1), Some(10));
        let (oa, ob) = (format!("{tag}-a"), format!("{tag}-b"));
        let (q1, q2, q3) = (p(tag, "q1"), p(tag, "q2"), p(tag, "q3"));
        put(&*s, tag, &q1, "y1", &ob, 1).unwrap();
        stage(&*s, tag, "y2");
        stage(&*s, tag, "y3");
        let e = s
            .put_attrs_batch(&[(q2.clone(), brow(tag, "y2", Some(&ob), 20.into()))])
            .expect_err("both caps are exceeded");
        let r = object_quota_refusal(&e).expect("typed");
        assert_eq!(
            (r.owner.as_str(), r.dimension),
            (ob.as_str(), QuotaDimension::Objects),
            "objects is judged before storage"
        );
        let e = s
            .put_attrs_batch(&[
                (q3.clone(), brow(tag, "y3", Some(&oa), 20.into())),
                (q2.clone(), brow(tag, "y2", Some(&ob), 1.into())),
            ])
            .expect_err("a is over the byte cap, b over the object cap");
        let r = object_quota_refusal(&e).expect("typed");
        assert_eq!(
            (r.owner.as_str(), r.dimension),
            (oa.as_str(), QuotaDimension::Storage),
            "owners are judged in ascending order"
        );
        gc::finish(&*s, tag, &[q1, q2, q3]);
    }

    /// S8: reown moves the bytes with the row and is never refused.
    pub(crate) fn s8_owner_move(open: Open, tag: &str) {
        let s = open(None, Some(100));
        let (alice, bob) = (format!("{tag}-alice"), format!("{tag}-bob"));
        let (a1, b1) = (p(tag, "a1"), p(tag, "b1"));
        put(&*s, tag, &a1, "b1", &alice, 100).unwrap();
        put(&*s, tag, &b1, "b2", &bob, 50).unwrap();
        s.put_attrs_owner_move(&b1, &brow(tag, "b2", Some(&alice), 50.into())).expect("reown ignores the cap");
        assert_bytes(&*s, &alice, 150, "the bytes follow the row to its new owner");
        assert_bytes(&*s, &bob, 0, "and leave the old one");
        gc::finish(&*s, tag, &[a1, b1]);
    }

    /// S9: two writers on separate handles, two paths, one owner, room for one: exactly one is
    /// admitted and the tally is exact, round after round.
    pub(crate) fn s9_race(pair: Pair, rounds: usize, tag: &str) {
        let (h1, h2) = pair(None, Some(100));
        for i in 0..rounds {
            let owner = format!("{tag}-r{i}");
            let (pre, x, y) = (p(tag, &format!("r{i}/pre")), p(tag, &format!("r{i}/x")), p(tag, &format!("r{i}/y")));
            put(&*h1, tag, &pre, &format!("r{i}pre"), &owner, 50).unwrap();
            stage(&*h1, tag, &format!("r{i}x"));
            stage(&*h2, tag, &format!("r{i}y"));
            let barrier = std::sync::Barrier::new(2);
            let (rx, ry) = std::thread::scope(|sc| {
                let tx = sc.spawn(|| {
                    barrier.wait();
                    h1.put_attrs(&x, &brow(tag, &format!("r{i}x"), Some(&owner), 40.into()))
                });
                let ty = sc.spawn(|| {
                    barrier.wait();
                    h2.put_attrs(&y, &brow(tag, &format!("r{i}y"), Some(&owner), 40.into()))
                });
                (tx.join().unwrap(), ty.join().unwrap())
            });
            let oks = [&rx, &ry].iter().filter(|r| r.is_ok()).count();
            assert_eq!(oks, 1, "round {i}: exactly one of two 40-byte writes fits ({rx:?} / {ry:?})");
            for r in [rx, ry] {
                if let Err(e) = r {
                    assert_eq!(
                        object_quota_refusal(&e).map(|r| r.dimension),
                        Some(QuotaDimension::Storage),
                        "round {i}: {e:?}"
                    );
                }
            }
            assert_bytes(&*h2, &owner, 90, &format!("round {i}"));
            gc::finish(&*h1, tag, &[pre, x, y]);
            assert_bytes(&*h1, &owner, 0, &format!("round {i}: credited back"));
        }
    }

    /// S10 (all stores): a `$blob-size` stored as a decimal STRING is charged, and rewriting it moves
    /// the bytes. The Fs `RowKey` once read the size with `as_u64`, charged a string 0, and so let a
    /// string-sized overwrite take the shared-lock fast path without moving a byte.
    pub(crate) fn s10_string_sizes(open: Open, tag: &str) {
        let s = open(None, Some(100));
        let alice = format!("{tag}-alice");
        let path = p(tag, "p");
        stage(&*s, tag, "b1");
        s.put_attrs(&path, &brow(tag, "b1", Some(&alice), "5".into())).unwrap();
        assert_bytes(&*s, &alice, 5, "a string size is charged");
        stage(&*s, tag, "b2");
        s.put_attrs(&path, &brow(tag, "b2", Some(&alice), "9".into())).unwrap();
        assert_bytes(&*s, &alice, 9, "a string-sized overwrite moves the bytes");
        stage(&*s, tag, "b3");
        s.put_attrs(&path, &brow(tag, "b3", Some(&alice), 4.into())).unwrap();
        assert_bytes(&*s, &alice, 4, "string to number, same row");
        stage(&*s, tag, "b4");
        s.put_attrs(&path, &brow(tag, "b4", Some(&alice), "010".into())).unwrap();
        assert_bytes(&*s, &alice, 10, "the rule is the text: a leading zero is a decimal");
        stage(&*s, tag, "b5");
        assert_storage_refusal(
            s.put_attrs(&path, &brow(tag, "b5", Some(&alice), "101".into())),
            &alice,
            "a string size counts against the cap",
        );
        gc::finish(&*s, tag, &[path]);
    }

    /// S13: concurrent writers over shared paths and two owners, with size-changing overwrites
    /// (the same-owner binary overwrite included), batches in opposite orders, owner changes by
    /// overwrite and deletes. No writer fails (no deadlock victim), and each owner's tally ends
    /// equal to the charge of the rows left.
    pub(crate) fn s13_stress(handles: Vec<Arc<dyn Store>>, threads: usize, iters: usize, tag: &str) {
        let owners = [format!("{tag}-alice"), format!("{tag}-bob")];
        let paths: Arc<Vec<String>> = Arc::new((0..4).map(|i| p(tag, &format!("o{i}"))).collect());
        stage(&*handles[0], tag, "shared");
        let failures = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        std::thread::scope(|sc| {
            for t in 0..threads {
                let (s, paths, failures, owners) =
                    (handles[t % handles.len()].clone(), paths.clone(), failures.clone(), &owners);
                sc.spawn(move || {
                    let mut x = 0x9E37_79B9_7F4A_7C15u64 ^ ((t as u64 + 1) * 0x1_0000_0001);
                    let mut next = move || {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        x
                    };
                    for _ in 0..iters {
                        let row = |n: &mut dyn FnMut() -> u64| {
                            brow(tag, "shared", Some(&owners[(n() % 2) as usize]), (1 + n() % 64).into())
                        };
                        let r = match next() % 10 {
                            0..=5 => {
                                let path = &paths[(next() % 4) as usize];
                                s.put_attrs(path, &row(&mut next))
                            }
                            6..=7 => {
                                let i = (next() % 4) as usize;
                                let (a, b) = (&paths[i], &paths[(i + 1) % 4]);
                                let (ra, rb) = (row(&mut next), row(&mut next));
                                if next() % 2 == 0 {
                                    s.put_attrs_batch(&[(a.clone(), ra), (b.clone(), rb)])
                                } else {
                                    s.put_attrs_batch(&[(b.clone(), rb), (a.clone(), ra)])
                                }
                            }
                            _ => s.delete_attrs(&paths[(next() % 4) as usize]),
                        };
                        if let Err(e) = r {
                            let mut f = failures.lock().unwrap();
                            if f.len() < 10 {
                                f.push(format!("{e}"));
                            }
                        }
                    }
                });
            }
        });
        let failures = failures.lock().unwrap().clone();
        assert!(failures.is_empty(), "stress failures (a deadlock victim is one): {failures:#?}");
        let s = &handles[0];
        for o in &owners {
            let rows: Vec<Attrs> = paths.iter().map(|path| s.get_attrs(path).unwrap()).collect();
            let want: u64 =
                rows.iter().filter(|a| a.get("$owner").is_some_and(|v| v == o.as_str())).map(row_charge).sum();
            assert_bytes(&**s, o, want, "the tally equals a recount of the rows");
        }
        gc::finish(&**s, tag, &paths);
        for o in &owners {
            assert_bytes(&**s, o, 0, "everything credited back");
        }
    }

    /// S14: a reset clears the bytes and gives the cap's room back.
    pub(crate) fn s14_wipe(open: Open, tag: &str) {
        let s = open(None, Some(100));
        let alice = format!("{tag}-alice");
        let (a1, a2) = (p(tag, "a1"), p(tag, "a2"));
        put(&*s, tag, &a1, "b1", &alice, 100).unwrap();
        assert_bytes(&*s, &alice, 100, "before the reset");
        s.wipe_all().unwrap();
        assert_bytes(&*s, &alice, 0, "a reset clears the bytes");
        put(&*s, tag, &a2, "b2", &alice, 100).expect("and the cap's room is whole again");
        gc::finish(&*s, tag, &[a1, a2]);
    }
}

#[cfg(test)]
mod ownerbytes_tests {
    use super::ownerbytes_scenarios as sc;
    use super::*;
    use std::sync::Arc;

    fn mem_open(objects: Option<u64>, storage: Option<u64>) -> Arc<dyn Store> {
        Arc::new(MemStore::with_caps(objects, storage))
    }

    fn mem_pair(objects: Option<u64>, storage: Option<u64>) -> (Arc<dyn Store>, Arc<dyn Store>) {
        let s = mem_open(objects, storage);
        (s.clone(), s)
    }

    fn fs_open(dir: &Path) -> impl Fn(Option<u64>, Option<u64>) -> Arc<dyn Store> + '_ {
        move |o, b| Arc::new(FsStore::open_with_caps(dir, o, b).unwrap())
    }

    #[allow(clippy::type_complexity)]
    fn fs_pair(dir: &Path) -> impl Fn(Option<u64>, Option<u64>) -> (Arc<dyn Store>, Arc<dyn Store>) + '_ {
        move |o, b| {
            (
                Arc::new(FsStore::open_with_caps(dir, o, b).unwrap()),
                Arc::new(FsStore::open_with_caps(dir, o, b).unwrap()),
            )
        }
    }

    macro_rules! on_both {
        ($mem:ident, $fs:ident, $scenario:ident, $tag:literal) => {
            #[test]
            fn $mem() {
                sc::$scenario(&mem_open, $tag);
            }
            #[test]
            fn $fs() {
                let tmp = tempfile::tempdir().unwrap();
                sc::$scenario(&fs_open(tmp.path()), $tag);
            }
        };
    }

    #[test]
    fn ownerbytes_s1_row_charge_vectors() {
        for (attrs, want) in sc::charge_vectors() {
            let a: Attrs = serde_json::from_value(attrs.clone()).unwrap();
            assert_eq!(row_charge(&a), want, "row_charge of {attrs}");
        }
    }

    on_both!(ownerbytes_s2_what_is_charged_mem, ownerbytes_s2_what_is_charged_fs, s2_what_is_charged, "ob2");
    on_both!(ownerbytes_s3_overwrite_mem, ownerbytes_s3_overwrite_fs, s3_overwrite_moves_the_delta, "ob3");
    on_both!(ownerbytes_s4_delete_mem, ownerbytes_s4_delete_fs, s4_delete_credits, "ob4");
    on_both!(ownerbytes_s5_dedup_mem, ownerbytes_s5_dedup_fs, s5_dedup_does_not_hide_bytes, "ob5");
    on_both!(ownerbytes_s6_cap_mem, ownerbytes_s6_cap_fs, s6_cap, "ob6");
    on_both!(ownerbytes_s7_batch_mem, ownerbytes_s7_batch_fs, s7_batch, "ob7");
    on_both!(ownerbytes_s8_owner_move_mem, ownerbytes_s8_owner_move_fs, s8_owner_move, "ob8");
    on_both!(ownerbytes_s10_string_sizes_mem, ownerbytes_s10_string_sizes_fs, s10_string_sizes, "ob10");
    on_both!(ownerbytes_s14_wipe_mem, ownerbytes_s14_wipe_fs, s14_wipe, "ob14");

    #[test]
    fn ownerbytes_s9_race_mem_cases() {
        fn ownerbytes_s9_race_mem() {
            sc::s9_race(&mem_pair, 50, "ob9");
        }
        fn ownerbytes_s9_race_fs_two_handles() {
            let tmp = tempfile::tempdir().unwrap();
            sc::s9_race(&fs_pair(tmp.path()), 50, "ob9");
        }
        fn ownerbytes_s13_stress_mem() {
            let (a, b) = mem_pair(None, None);
            sc::s13_stress(vec![a, b], 4, 200, "ob13");
        }
        fn ownerbytes_s13_stress_fs_two_handles() {
            let tmp = tempfile::tempdir().unwrap();
            let (a, b) = fs_pair(tmp.path())(None, None);
            sc::s13_stress(vec![a, b], 4, 200, "ob13");
        }
        crate::tests::test_support::run_cases!(
            ownerbytes_s9_race_mem,
            ownerbytes_s9_race_fs_two_handles,
            ownerbytes_s13_stress_mem,
            ownerbytes_s13_stress_fs_two_handles,
        );
    }

    // ---- S10 (Fs): the counts file ----

    fn fs_with_rows(dir: &Path) -> FsStore {
        let s = FsStore::open_with_caps(dir, None, Some(1000)).unwrap();
        sc::put(&s, "ob10f", "ob10f/a1", "b1", "alice", 60).unwrap();
        sc::put(&s, "ob10f", "ob10f/b1", "b2", "bob", 7).unwrap();
        s.put_attrs("ob10f/plain", &Attrs::from([("$owner".to_string(), "alice".into())])).unwrap();
        assert_eq!(s.owner_stored_bytes("alice").unwrap(), 60, "the rows were charged as written");
        s
    }

    fn assert_rebuilt(s: &FsStore) {
        assert_eq!(s.owner_stored_bytes("alice").unwrap(), 60);
        assert_eq!(s.owner_stored_bytes("bob").unwrap(), 7);
        assert_eq!(s.owner_stored_bytes("ghost").unwrap(), 0, "an owner with no rows ends at zero");
        assert_eq!(s.owner_object_count("alice").unwrap(), 2, "the object count is rebuilt with it");
        assert_eq!(s.owner_object_count("bob").unwrap(), 1);
    }

    #[test]
    fn ownerbytes_s10_cases() {
        fn ownerbytes_s10_a_missing_counts_file_is_rebuilt_with_bytes() {
            let tmp = tempfile::tempdir().unwrap();
            drop(fs_with_rows(tmp.path()));
            std::fs::remove_file(tmp.path().join(OBJECT_COUNTS_FILE)).expect("the counts file exists after writes");
            assert_rebuilt(&FsStore::open_with_caps(tmp.path(), None, Some(1000)).unwrap());
        }
        /// The older-format file is `{owner: n}`. Reading it must rebuild, not charge zero bytes.
        fn ownerbytes_s10_an_old_format_counts_file_is_rebuilt_with_bytes() {
            let tmp = tempfile::tempdir().unwrap();
            drop(fs_with_rows(tmp.path()));
            std::fs::write(tmp.path().join(OBJECT_COUNTS_FILE), br#"{"alice":2,"bob":1}"#).unwrap();
            assert_rebuilt(&FsStore::open_with_caps(tmp.path(), None, Some(1000)).unwrap());
        }
        fn ownerbytes_s10_a_tampered_counts_file_is_repaired_by_a_recount() {
            let tmp = tempfile::tempdir().unwrap();
            let s = fs_with_rows(tmp.path());
            std::fs::write(
                tmp.path().join(OBJECT_COUNTS_FILE),
                br#"{"alice":{"n":99,"bytes":9999},"ghost":{"n":3,"bytes":500}}"#,
            )
            .unwrap();
            s.recount_owner_objects().unwrap();
            assert_rebuilt(&s);
            assert_rebuilt(&FsStore::open_with_caps(tmp.path(), None, Some(1000)).unwrap());
        }
        crate::tests::test_support::run_cases!(
            ownerbytes_s10_a_missing_counts_file_is_rebuilt_with_bytes,
            ownerbytes_s10_an_old_format_counts_file_is_rebuilt_with_bytes,
            ownerbytes_s10_a_tampered_counts_file_is_repaired_by_a_recount,
        );
    }

    #[test]
    fn ownerbytes_s10_a_failed_cases() {
        /// A state-file write that fails after the tallies rose restores them: nothing was stored.
        fn ownerbytes_s10_a_failed_state_write_restores_the_tallies() {
            let tmp = tempfile::tempdir().unwrap();
            let s = fs_with_rows(tmp.path());
            s.set_fail_state_write(true);
            let e = sc::put(&s, "ob10f", "ob10f/a2", "b3", "alice", 40).expect_err("the injected failure surfaces");
            assert!(object_quota_refusal(&e).is_none(), "an I/O failure is not a quota refusal: {e:?}");
            s.set_fail_state_write(false);
            assert!(s.get_attrs("ob10f/a2").unwrap().is_empty(), "nothing was stored");
            assert_eq!(s.owner_stored_bytes("alice").unwrap(), 60, "the bytes are restored");
            assert_eq!(s.owner_object_count("alice").unwrap(), 2, "and the count");
            assert_eq!(
                FsStore::open_with_caps(tmp.path(), None, Some(1000)).unwrap().owner_stored_bytes("alice").unwrap(),
                60,
                "and the file on disk agrees"
            );
            sc::put(&s, "ob10f", "ob10f/a2", "b3", "alice", 40).unwrap();
            assert_eq!(s.owner_stored_bytes("alice").unwrap(), 100, "the retry charges once");
        }
        /// S14: a restart under a lowered cap keeps the holdings, which can still be deleted.
        fn ownerbytes_s14_a_restart_keeps_the_tally_under_a_new_cap() {
            let tmp = tempfile::tempdir().unwrap();
            drop(fs_with_rows(tmp.path()));
            let lowered = FsStore::open_with_caps(tmp.path(), None, Some(10)).unwrap();
            assert_eq!(lowered.storage_cap(), Some(10));
            assert_eq!(lowered.owner_stored_bytes("alice").unwrap(), 60, "holdings survive a lowered cap");
            lowered.delete_attrs("ob10f/a1").unwrap();
            assert_eq!(lowered.owner_stored_bytes("alice").unwrap(), 0, "and can still be deleted");
        }
        crate::tests::test_support::run_cases!(
            ownerbytes_s10_a_failed_state_write_restores_the_tallies,
            ownerbytes_s14_a_restart_keeps_the_tally_under_a_new_cap,
        );
    }

    /// A counts file that cannot be written after the row landed is a warning: the write is in place, and
    /// the count stays too high until a recount. Before the row lands it still refuses.
    #[test]
    fn ownerbytes_s10_a_failed_counts_write_cases() {
        fn a_landed_overwrite_succeeds() {
            let tmp = tempfile::tempdir().unwrap();
            let s = fs_with_rows(tmp.path());
            s.set_fail_counts_write(true);
            sc::put(&s, "ob10f", "ob10f/a1", "b4", "alice", 20).expect("the row is stored, so the write succeeded");
            s.set_fail_counts_write(false);
            assert_eq!(
                s.get_attrs("ob10f/a1").unwrap(),
                sc::brow("ob10f", "b4", Some("alice"), 20.into()),
                "the new row is stored"
            );
            assert_eq!(s.owner_stored_bytes("alice").unwrap(), 60, "the count stays high, never low");
            s.recount_owner_objects().unwrap();
            assert_eq!(s.owner_stored_bytes("alice").unwrap(), 20, "and a recount repairs it");
        }
        fn a_landed_delete_succeeds_and_unlists_the_path() {
            let tmp = tempfile::tempdir().unwrap();
            let s = fs_with_rows(tmp.path());
            s.set_fail_counts_write(true);
            let r = s.delete_attrs("ob10f/a1");
            s.set_fail_counts_write(false);
            assert!(!s.list_objects().unwrap().iter().any(|p| p == "ob10f/a1"), "the deleted path is not listed");
            r.expect("the row is gone, so the delete succeeded");
            assert!(s.get_attrs("ob10f/a1").unwrap().is_empty(), "the row is gone");
            assert_eq!(s.owner_object_count("alice").unwrap(), 2, "the count stays high, never low");
            s.recount_owner_objects().unwrap();
            assert_eq!(s.owner_object_count("alice").unwrap(), 1, "and a recount repairs it");
        }
        fn a_delete_without_readable_counts_succeeds() {
            let tmp = tempfile::tempdir().unwrap();
            let s = fs_with_rows(tmp.path());
            std::fs::remove_file(tmp.path().join(OBJECT_COUNTS_FILE)).unwrap();
            s.set_fail_counts_write(true);
            let r = s.delete_attrs("ob10f/a1");
            s.set_fail_counts_write(false);
            r.expect("the counts can be neither read nor rebuilt, and the delete still goes on");
            assert!(s.get_attrs("ob10f/a1").unwrap().is_empty(), "the row is gone");
            assert_eq!(s.owner_object_count("alice").unwrap(), 1, "the next rebuild counts what is left");
        }
        fn a_creation_that_cannot_be_counted_is_refused() {
            let tmp = tempfile::tempdir().unwrap();
            let s = fs_with_rows(tmp.path());
            s.set_fail_counts_write(true);
            sc::put(&s, "ob10f", "ob10f/a2", "b5", "alice", 40).expect_err("nothing landed, so the write fails");
            s.set_fail_counts_write(false);
            assert!(s.get_attrs("ob10f/a2").unwrap().is_empty(), "nothing was stored");
            assert_eq!(s.owner_object_count("alice").unwrap(), 2, "and nothing was charged");
        }
        crate::tests::test_support::run_cases!(
            a_landed_overwrite_succeeds,
            a_landed_delete_succeeds_and_unlists_the_path,
            a_delete_without_readable_counts_succeeds,
            a_creation_that_cannot_be_counted_is_refused,
        );
    }

    /// The rebuild of a lost counts file must not already leave out the row whose fall is applied to it.
    #[test]
    fn ownerbytes_s10_a_lost_counts_file_credits_a_write_once() {
        for damage in ["missing", "torn"] {
            for write in ["delete", "overwrite"] {
                let tmp = tempfile::tempdir().unwrap();
                let s = fs_with_rows(tmp.path());
                let counts = tmp.path().join(OBJECT_COUNTS_FILE);
                match damage {
                    "missing" => std::fs::remove_file(&counts).unwrap(),
                    _ => std::fs::write(&counts, b"{").unwrap(),
                }
                let want = match write {
                    "delete" => {
                        s.delete_attrs("ob10f/plain").unwrap();
                        (1, 60)
                    }
                    _ => {
                        sc::put(&s, "ob10f", "ob10f/a1", "b4", "alice", 20).unwrap();
                        (2, 20)
                    }
                };
                let got = (s.owner_object_count("alice").unwrap(), s.owner_stored_bytes("alice").unwrap());
                assert_eq!(got, want, "{damage} counts file, {write}: alice's objects and bytes");
                assert_eq!(s.owner_object_count("bob").unwrap(), 1, "{damage}, {write}: bob is untouched");
            }
        }
    }
}

/// The deadline is checked before EVERY row read of a scan, not once before the loop: the read in
/// hand sleeps past a deadline set just ahead, and the next read must not happen.
#[cfg(test)]
mod scan_deadline_tests {
    use super::*;
    use std::cell::Cell;
    use std::time::{Duration, Instant};

    const HELD: usize = 3;

    type Scanned = io::Result<(Vec<QueryRow>, Option<Cursor>)>;

    fn index() -> PathSet {
        (0..10).map(|i| format!("s/r{i:02}")).collect()
    }

    /// Run `scan` with a `get_attrs` whose `HELD`th call sleeps past the query's deadline. Returns the
    /// scan's result and how many reads it made.
    fn run_held(
        q: Query,
        scan: impl FnOnce(&PathSet, &Query, &mut dyn FnMut(&str) -> io::Result<Record>) -> Scanned,
    ) -> (Scanned, usize) {
        let deadline = Instant::now() + Duration::from_millis(300);
        let q = Query { deadline: Some(deadline), ..q };
        let reads = Cell::new(0usize);
        let mut get = |_: &str| -> io::Result<Record> {
            reads.set(reads.get() + 1);
            if reads.get() == HELD {
                std::thread::sleep(deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(50));
            }
            Ok(Attrs::new().into())
        };
        let r = scan(&index(), &q, &mut get);
        (r, reads.get())
    }

    fn assert_stops(what: &str, out: (Scanned, usize)) {
        let (r, reads) = out;
        assert!(
            reads >= HELD,
            "{what}: the scan never reached read {HELD} ({reads} reads), so the deadline was never held"
        );
        assert_eq!(
            r.as_ref().err().map(io::Error::kind),
            Some(io::ErrorKind::TimedOut),
            "{what}: want TimedOut, got {:?}",
            r.as_ref().map(|p| p.0.len())
        );
        assert_eq!(reads, HELD, "{what}: a read followed the one that passed the deadline");
    }

    // No row matches, so the check must sit above the predicate's `continue`, not beside the push.
    fn base() -> Query {
        Query {
            prefix: "s/".to_string(),
            limit: 20,
            predicate: Some(("v".into(), "none".into())),
            ..Default::default()
        }
    }

    #[test]
    fn store_query_deadline_cases() {
        fn store_query_deadline_full_scan_checks_every_read() {
            let q = Query { order_by: Some("v".into()), ..base() };
            assert_stops("full prefix scan", run_held(q, |i, q, g| query_full_prefix_scan(i, q, g)));
        }
        fn store_query_deadline_ascending_resume_checks_every_read() {
            let q = Query { cursor: Some(Cursor::with_rank("s/r00", "s/r00", 1)), ..base() };
            assert_stops("ascending resume", run_held(q, |i, q, g| query_path_ordered_resume(i, q, g)));
        }
        fn store_query_deadline_descending_resume_checks_every_read() {
            let q = Query { descending: true, cursor: Some(Cursor::with_rank("s/r09", "s/r09", 1)), ..base() };
            assert_stops("descending resume", run_held(q, |i, q, g| query_path_ordered_resume(i, q, g)));
        }
        crate::tests::test_support::run_cases!(
            store_query_deadline_full_scan_checks_every_read,
            store_query_deadline_ascending_resume_checks_every_read,
            store_query_deadline_descending_resume_checks_every_read,
        );
    }
}

#[cfg(test)]
mod page_key_tests {
    use super::*;

    /// A listed row whose record changed before it could be compared leaves the list; the rest keep their order,
    /// and the page still says that rows follow.
    #[test]
    fn a_listed_row_that_changed_mid_scan_is_left_out() {
        let long = |t: &str| format!("{}{t}", "s".repeat(ORDER_KEY_PREFIX_BYTES));
        let value = |p: &str| match p {
            "p/a" => long("1"),
            "p/b" => long("3"),
            _ => long("2"),
        };
        let index: PathSet = ["p/a", "p/b", "p/c"].iter().map(|p| p.to_string()).collect();
        for (limit, listed, more) in [(3, vec!["p/a", "p/c"], false), (1, vec!["p/a"], true)] {
            let q = Query {
                prefix: "p/".into(),
                order_by: Some("k".into()),
                descending: false,
                predicate: None,
                limit,
                cursor: None,
                deadline: None,
            };
            let mut b_reads = 0;
            let (keys, next) = keys_over_index(&index, &q, |p| {
                b_reads += usize::from(p == "p/b");
                let v = if p == "p/b" && b_reads > 1 { "z".to_string() } else { value(p) };
                Ok(Attrs::from([("k".to_string(), v.into())]).into())
            })
            .expect("keys");
            assert_eq!(b_reads, 2, "read once by the pass and once to compare");
            assert_eq!(keys.iter().map(|k| k.path.as_str()).collect::<Vec<_>>(), listed);
            assert_eq!(next.map(|c| c.order_value), more.then(|| long("1")));
        }
    }
}
