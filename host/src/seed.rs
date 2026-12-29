//! Startup seeding from operator directories (ADR-0193, restactd#2000). `RESTACT_SEED_DIRS` lists directories,
//! each with a `restact-seed.json` manifest naming verbs and objects to write at boot, as the anonymous owner.
//!
//! The plan parses and confines every manifest and file, checks every entry through the shared write rules, and
//! writes nothing. The apply then reads each file once more, checks it against the plan's hash and writes it through
//! the same paths an HTTP deploy and a data-plane `PUT` take. Reading the environment makes this file server-only
//! (`SERVER_ONLY_SOURCES`): the variable is the serving parent's, never a worker's.

use crate::ancestry_guard::CreateOrigin;
use crate::auth::Principal;
use crate::management::GateDecision;
use crate::policy::{Policy, Subject};
use crate::store::{self, Attrs};
use crate::wasm_exec::{DeployError, DeployOptions, VerbKind};
use crate::write_rules::{
    canonical_call_entry, check_description_len, check_members, check_presentation_kind, check_produces_len,
    check_produces_media, Refusal, WriteRules,
};
use crate::AppState;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};

pub(crate) const SEED_DIRS_VAR: &str = "RESTACT_SEED_DIRS";
const MANIFEST_NAME: &str = "restact-seed.json";
const MANIFEST_VERSION: u64 = 1;
const MAX_MANIFEST_BYTES: usize = 1 << 20;
const MAX_ENTRIES: usize = 4096;
const MAX_REL_PATH_BYTES: usize = 1024;
/// The longest `exec` matcher token, as the policy plane bounds one.
const MAX_MATCHER_BYTES: usize = 512;

/// Fields a seed entry may never set: each one hands an owner, a delegation or an HTTP surface to a file.
const REFUSED_FIELDS: &[&str] = &["runs_as", "invoker", "input_schema", "output_schema", "requires", "http", "owner"];
const VERB_FIELDS: &[&str] = &[
    "verb",
    "module",
    "kind",
    "exec",
    "calls",
    "compose",
    "event",
    "llm",
    "produces",
    "fuel",
    "mem_mb",
    "wall_ms",
    "description",
];
const OBJECT_FIELDS: &[&str] = &["members", "text"];

// ---- errors ------------------------------------------------------------------------------------

/// A refused seed, already escaped for a log line: it names the directory, the entry's index and its route or path.
#[derive(Debug)]
pub(crate) struct SeedError(String);

impl fmt::Display for SeedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SeedError {}

fn field(s: &str) -> std::borrow::Cow<'_, str> {
    crate::egress::escape_field(s)
}

fn prose(s: &str) -> std::borrow::Cow<'_, str> {
    crate::egress::escape_for_audit(s)
}

impl SeedError {
    fn list(reason: &str) -> Self {
        SeedError(format!("seed: {SEED_DIRS_VAR}: {}", prose(reason)))
    }

    fn dir(dir: &Path, reason: &str) -> Self {
        SeedError(format!("seed: {}: {}", field(&dir.display().to_string()), prose(reason)))
    }

    pub(crate) fn entry(dir: &Path, index: usize, label: &str, reason: &str) -> Self {
        SeedError(format!(
            "seed: {}: entry {index} ({}): {}",
            field(&dir.display().to_string()),
            field(label),
            prose(reason)
        ))
    }
}

// ---- the directory list ------------------------------------------------------------------------

/// The directories `RESTACT_SEED_DIRS` names, canonical and in order; none when it is unset or empty.
pub(crate) fn dirs_from_env() -> Result<Vec<PathBuf>, SeedError> {
    match std::env::var_os(SEED_DIRS_VAR) {
        Some(raw) => parse_dirs(&raw),
        None => Ok(Vec::new()),
    }
}

/// A `PATH`-style list (ADR-0193 D1). An empty element, a missing or non-directory element and a directory listed twice
/// (after canonicalisation) are refused, so a typo never seeds less than the operator meant.
pub(crate) fn parse_dirs(raw: &OsStr) -> Result<Vec<PathBuf>, SeedError> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let mut out: Vec<PathBuf> = Vec::new();
    for (i, p) in std::env::split_paths(raw).enumerate() {
        if p.as_os_str().is_empty() {
            return Err(SeedError::list(&format!("element {i} is empty")));
        }
        let canonical = std::fs::canonicalize(&p).map_err(|e| SeedError::dir(&p, &format!("cannot be used: {e}")))?;
        if !canonical.is_dir() {
            return Err(SeedError::dir(&p, "is not a directory"));
        }
        if out.contains(&canonical) {
            return Err(SeedError::dir(&p, "is listed twice"));
        }
        out.push(canonical);
    }
    Ok(out)
}

// ---- confined reads ----------------------------------------------------------------------------

/// How a read stays inside its root. `Beneath` is the kernel's resolution (Linux `openat2`); `Canonical` canonicalises
/// and then opens, which leaves a window for a swap between the two steps (ADR-0193 D3, residual risk).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Confine {
    Beneath,
    /// What a kernel without `openat2` falls back to; tests select it directly to pin that path.
    #[cfg_attr(not(test), allow(dead_code))]
    Canonical,
}

/// Why a confined read gave nothing.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReadFailure {
    Missing,
    TooLarge(usize),
    Refused(String),
}

impl fmt::Display for ReadFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReadFailure::Missing => f.write_str("not found"),
            ReadFailure::TooLarge(cap) => write!(f, "is larger than {cap} bytes"),
            ReadFailure::Refused(why) => f.write_str(why),
        }
    }
}

/// One seed directory, opened once: every file a manifest names is read through it and may not leave it.
pub(crate) struct Root {
    path: PathBuf,
    #[cfg(target_os = "linux")]
    dir: std::fs::File,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    confine: Confine,
    /// Whether the weaker open has been announced for this directory.
    warned: std::sync::atomic::AtomicBool,
}

impl Root {
    pub(crate) fn open(path: &Path) -> std::io::Result<Self> {
        Self::open_with(path, Confine::Beneath)
    }

    pub(crate) fn open_with(path: &Path, confine: Confine) -> std::io::Result<Self> {
        let path = std::fs::canonicalize(path)?;
        #[cfg(target_os = "linux")]
        let dir = std::fs::File::open(&path)?;
        Ok(Root {
            path,
            #[cfg(target_os = "linux")]
            dir,
            confine,
            warned: std::sync::atomic::AtomicBool::new(false),
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Read `rel` (a relative path of normal components) in full, at most `cap` bytes. The open never blocks, and only a
    /// regular file is read.
    pub(crate) fn read(&self, rel: &str, cap: usize) -> Result<Vec<u8>, ReadFailure> {
        check_relative(rel).map_err(ReadFailure::Refused)?;
        let file = self.open_file(rel)?;
        let meta = file.metadata().map_err(|e| ReadFailure::Refused(format!("cannot be inspected: {e}")))?;
        if !meta.is_file() {
            return Err(ReadFailure::Refused("is not a regular file".into()));
        }
        let mut buf = Vec::new();
        (&file)
            .take(cap as u64 + 1)
            .read_to_end(&mut buf)
            .map_err(|e| ReadFailure::Refused(format!("cannot be read: {e}")))?;
        if buf.len() > cap {
            return Err(ReadFailure::TooLarge(cap));
        }
        Ok(buf)
    }

    fn open_file(&self, rel: &str) -> Result<std::fs::File, ReadFailure> {
        #[cfg(target_os = "linux")]
        if self.confine == Confine::Beneath {
            use rustix::fs::{openat2, Mode, OFlags, ResolveFlags};
            use rustix::io::Errno;
            let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
            match openat2(&self.dir, rel, flags, Mode::empty(), ResolveFlags::BENEATH | ResolveFlags::NO_MAGICLINKS) {
                Ok(fd) => return Ok(std::fs::File::from(fd)),
                // A kernel (or a seccomp profile) without openat2 gets the canonicalising read.
                Err(e @ (Errno::NOSYS | Errno::PERM)) => {
                    if !self.warned.swap(true, std::sync::atomic::Ordering::Relaxed) {
                        tracing::warn!(
                            target: crate::telemetry::facade::TARGET_BOOT,
                            "warning: seed: {}: openat2 is unavailable ({}); files are confined by canonicalising, which a swap between the check and the open can defeat",
                            field(&self.path.display().to_string()),
                            std::io::Error::from(e)
                        );
                    }
                }
                Err(Errno::NOENT) => return Err(ReadFailure::Missing),
                Err(Errno::XDEV | Errno::LOOP) => return Err(ReadFailure::Refused("leaves its directory".into())),
                Err(e) => return Err(ReadFailure::Refused(format!("cannot be opened: {}", std::io::Error::from(e)))),
            }
        }
        let canonical = match std::fs::canonicalize(self.path.join(rel)) {
            Ok(p) => p,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(ReadFailure::Missing),
            Err(e) => return Err(ReadFailure::Refused(format!("cannot be resolved: {e}"))),
        };
        if !canonical.starts_with(&self.path) {
            return Err(ReadFailure::Refused("leaves its directory".into()));
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
        }
        opts.open(&canonical).map_err(|e| ReadFailure::Refused(format!("cannot be opened: {e}")))
    }
}

/// A manifest path: relative, normal components only (no `.`, `..`, empty or rooted component), no NUL, within bound.
fn check_relative(rel: &str) -> Result<(), String> {
    if rel.is_empty() {
        return Err("path is empty".into());
    }
    if rel.len() > MAX_REL_PATH_BYTES {
        return Err(format!("path is longer than {MAX_REL_PATH_BYTES} bytes"));
    }
    if rel.contains('\0') {
        return Err("path contains NUL".into());
    }
    if rel.starts_with('/') {
        return Err("path must be relative".into());
    }
    if rel.split('/').any(|c| c.is_empty() || c == "." || c == "..") {
        return Err("path may not have an empty, '.' or '..' component".into());
    }
    Ok(())
}

// ---- the plan ----------------------------------------------------------------------------------

/// Everything the manifests ask for, checked and ready to apply. It holds hashes, not file contents.
pub(crate) struct SeedPlan {
    pub(crate) dirs: Vec<DirPlan>,
}

pub(crate) struct DirPlan {
    pub(crate) root: PathBuf,
    pub(crate) entries: Vec<EntryPlan>,
}

pub(crate) struct EntryPlan {
    pub(crate) index: usize,
    pub(crate) optional: bool,
    /// The route or object path, as written.
    pub(crate) label: String,
    pub(crate) body: Body,
}

pub(crate) enum Body {
    Verb(Box<VerbSeed>),
    Object(ObjectSeed),
    /// An optional entry whose file is absent: nothing to write.
    Skipped(String),
}

pub(crate) struct VerbSeed {
    pub(crate) route: String,
    /// `registry::canonical_route` of `route`: the key a duplicate and a stored record are compared by.
    pub(crate) canonical: String,
    /// The module's path relative to its directory.
    pub(crate) file: String,
    /// `application/wasm`, or the language of the script the shared runner interprets.
    pub(crate) media: &'static str,
    pub(crate) sha256: String,
    pub(crate) opts: DeployOptions,
}

pub(crate) struct ObjectSeed {
    pub(crate) path: String,
    /// The members as the data plane would store them (`$policy` canonical, values normalised).
    pub(crate) members: Attrs,
    pub(crate) text: Vec<TextMember>,
}

pub(crate) struct TextMember {
    pub(crate) name: String,
    pub(crate) file: String,
    pub(crate) sha256: String,
}

impl SeedPlan {
    #[cfg(test)]
    pub(crate) fn entry_count(&self) -> usize {
        self.dirs.iter().map(|d| d.entries.len()).sum()
    }
}

/// The plan for this process's `RESTACT_SEED_DIRS` under the running server's write rules; `None` when no directory is
/// named. Nothing is written.
pub(crate) fn plan_from_env(state: &AppState) -> Result<Option<SeedPlan>, SeedError> {
    let dirs = dirs_from_env()?;
    if dirs.is_empty() {
        return Ok(None);
    }
    let plan = plan(&WriteRules::from_state(state), &dirs)?;
    warn_order(&plan, state.policy_inheritance);
    Ok(Some(plan))
}

/// The planned objects listed before the container whose `$policy` will cover them, as `(object, container)`: the
/// nearest planned ancestor the store's walk would stop at (ADR-0062).
fn listed_before_container(plan: &SeedPlan) -> Vec<(&str, &str)> {
    let objects: Vec<&ObjectSeed> = plan
        .dirs
        .iter()
        .flat_map(|d| &d.entries)
        .filter_map(|e| match &e.body {
            Body::Object(o) => Some(o),
            _ => None,
        })
        .collect();
    let containers: HashMap<&str, usize> = objects
        .iter()
        .enumerate()
        .filter(|(_, o)| crate::wasm_exec::governs_descendants(&o.members))
        .map(|(at, o)| (o.path.as_str(), at))
        .collect();
    objects
        .iter()
        .enumerate()
        .filter(|(_, o)| !o.members.contains_key("$policy"))
        .filter_map(|(at, o)| {
            let above = crate::wasm_exec::ancestor_paths(&o.path);
            let (container, listed) = above.iter().find_map(|a| containers.get_key_value(a.as_str()))?;
            (*listed > at).then_some((o.path.as_str(), *container))
        })
        .collect()
}

/// Warn for each [`listed_before_container`] pair. With inheritance off no `$policy` covers another object.
pub(crate) fn warn_order(plan: &SeedPlan, inherits: bool) {
    if !inherits {
        return;
    }
    for (object, container) in listed_before_container(plan) {
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_BOOT,
            "warning: seed: '{}' is listed before '{}', whose $policy covers it; during a reset the object can be \
             visible without that policy until the container is written; list the container first",
            field(object),
            field(container),
        );
    }
}

/// Plan every directory in order. Nothing is written; the first problem refuses the whole list.
pub(crate) fn plan(rules: &WriteRules, dirs: &[PathBuf]) -> Result<SeedPlan, SeedError> {
    let mut seen = Seen::default();
    let mut out = Vec::with_capacity(dirs.len());
    for dir in dirs {
        let root = Root::open(dir).map_err(|e| SeedError::dir(dir, &format!("cannot be opened: {e}")))?;
        out.push(plan_dir(rules, &root, &mut seen)?);
    }
    Ok(SeedPlan { dirs: out })
}

/// The routes and object paths declared so far, across every directory.
#[derive(Default)]
struct Seen {
    routes: HashSet<String>,
    objects: HashSet<String>,
}

fn plan_dir(rules: &WriteRules, root: &Root, seen: &mut Seen) -> Result<DirPlan, SeedError> {
    let dir = root.path();
    let bytes = root.read(MANIFEST_NAME, MAX_MANIFEST_BYTES).map_err(|e| match e {
        ReadFailure::Missing => SeedError::dir(dir, &format!("has no {MANIFEST_NAME}")),
        ReadFailure::TooLarge(cap) => SeedError::dir(dir, &format!("{MANIFEST_NAME} is larger than {cap} bytes")),
        ReadFailure::Refused(why) => SeedError::dir(dir, &format!("{MANIFEST_NAME} {why}")),
    })?;
    let doc = crate::strict_json::from_slice(&bytes)
        .map_err(|e| SeedError::dir(dir, &format!("{MANIFEST_NAME} is not valid JSON: {e}")))?;
    let top = doc.as_object().ok_or_else(|| SeedError::dir(dir, &format!("{MANIFEST_NAME} must be a JSON object")))?;
    if let Some(k) = top.keys().find(|k| !matches!(k.as_str(), "restact_seed" | "entries")) {
        return Err(SeedError::dir(dir, &format!("{MANIFEST_NAME} has an unknown field '{}'", field(k))));
    }
    if top.get("restact_seed").and_then(Value::as_u64) != Some(MANIFEST_VERSION) {
        return Err(SeedError::dir(dir, &format!("{MANIFEST_NAME} must declare \"restact_seed\": {MANIFEST_VERSION}")));
    }
    let entries = top
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| SeedError::dir(dir, &format!("{MANIFEST_NAME} must have an \"entries\" array")))?;
    if entries.len() > MAX_ENTRIES {
        return Err(SeedError::dir(
            dir,
            &format!("{MANIFEST_NAME} has {} entries; the limit is {MAX_ENTRIES}", entries.len()),
        ));
    }
    let mut planned = Vec::with_capacity(entries.len());
    for (index, raw) in entries.iter().enumerate() {
        let mut label = format!("#{index}");
        let (optional, body) =
            plan_entry(rules, root, raw, seen, &mut label).map_err(|why| SeedError::entry(dir, index, &label, &why))?;
        planned.push(EntryPlan { index, optional, label, body });
    }
    Ok(DirPlan { root: dir.to_path_buf(), entries: planned })
}

fn refusal(r: Refusal) -> String {
    r.detail
}

/// The typed reads of one entry's fields. A field present as `null` is an error, never an absence.
struct Fields<'a>(&'a Map<String, Value>);

impl<'a> Fields<'a> {
    fn get(&self, k: &str) -> Result<Option<&'a Value>, String> {
        match self.0.get(k) {
            Some(Value::Null) => Err(format!("'{k}' must not be null")),
            v => Ok(v),
        }
    }

    fn str(&self, k: &str) -> Result<Option<&'a str>, String> {
        match self.get(k)? {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s)),
            Some(_) => Err(format!("'{k}' must be a string")),
        }
    }

    fn u64(&self, k: &str) -> Result<Option<u64>, String> {
        match self.get(k)? {
            None => Ok(None),
            Some(v) => v.as_u64().map(Some).ok_or_else(|| format!("'{k}' must be a non-negative integer")),
        }
    }

    fn bool(&self, k: &str) -> Result<bool, String> {
        match self.get(k)? {
            None => Ok(false),
            Some(Value::Bool(b)) => Ok(*b),
            Some(_) => Err(format!("'{k}' must be true or false")),
        }
    }

    fn object(&self, k: &str) -> Result<Option<&'a Map<String, Value>>, String> {
        match self.get(k)? {
            None => Ok(None),
            Some(Value::Object(m)) => Ok(Some(m)),
            Some(_) => Err(format!("'{k}' must be an object")),
        }
    }

    fn strings(&self, k: &str) -> Result<Option<Vec<&'a str>>, String> {
        match self.get(k)? {
            None => Ok(None),
            Some(Value::Array(a)) => a
                .iter()
                .map(|v| v.as_str().ok_or_else(|| format!("'{k}' must be an array of strings")))
                .collect::<Result<_, _>>()
                .map(Some),
            Some(_) => Err(format!("'{k}' must be an array of strings")),
        }
    }
}

/// One entry. `label` is set to the route or path as soon as it is known, so a later refusal names it.
fn plan_entry(
    rules: &WriteRules,
    root: &Root,
    raw: &Value,
    seen: &mut Seen,
    label: &mut String,
) -> Result<(bool, Body), String> {
    let map = raw.as_object().ok_or("an entry must be an object")?;
    for k in map.keys() {
        if REFUSED_FIELDS.contains(&k.as_str()) {
            return Err(format!("field '{}' cannot be set by a seed", field(k)));
        }
        if !(k == "optional"
            || k == "object"
            || VERB_FIELDS.contains(&k.as_str())
            || OBJECT_FIELDS.contains(&k.as_str()))
        {
            return Err(format!("unknown field '{}'", field(k)));
        }
    }
    let f = Fields(map);
    let optional = f.bool("optional")?;
    if map.contains_key("verb") {
        if let Some(k) = OBJECT_FIELDS.iter().find(|k| map.contains_key(**k)) {
            return Err(format!("'{k}' belongs to an object entry, not a verb entry"));
        }
        plan_verb(rules, root, &f, optional, seen, label)
    } else if map.contains_key("object") {
        if let Some(k) = VERB_FIELDS.iter().find(|k| map.contains_key(**k)) {
            return Err(format!("'{k}' belongs to a verb entry, not an object entry"));
        }
        plan_object(rules, root, &f, optional, seen, label)
    } else {
        Err("an entry needs a 'verb' or an 'object'".into())
    }
}

/// The media type a module's extension names, and the cap on its size.
fn module_media(file: &str) -> Result<(&'static str, usize), String> {
    match file.rsplit_once('.').map(|(_, e)| e) {
        Some("wasm") => Ok(("application/wasm", crate::MAX_MODULE_BYTES)),
        Some("js") => Ok(("text/javascript", crate::wasm_exec::MAX_SOURCE_BYTES)),
        Some("py") => Ok(("text/x-python", crate::wasm_exec::MAX_SOURCE_BYTES)),
        _ => Err("'module' must end in .wasm, .js or .py".into()),
    }
}

fn plan_verb(
    rules: &WriteRules,
    root: &Root,
    f: &Fields,
    optional: bool,
    seen: &mut Seen,
    label: &mut String,
) -> Result<(bool, Body), String> {
    let route = f.str("verb")?.ok_or("'verb' must be a string")?;
    *label = route.to_string();
    // Said first, so the reserved name is the reason given whatever else the route breaks.
    if crate::registry::is_reserved_name(rules.secrets_mount.is_some(), crate::wasm_exec::split_route(route).1) {
        return Err(crate::management::native_conflict_detail(crate::registry::NativeConflict::Reserved).into());
    }
    rules.check_seed_route(route).map_err(refusal)?;
    let canonical = crate::registry::canonical_route(route);
    if !seen.routes.insert(canonical.clone()) {
        return Err("route is declared twice".into());
    }
    let file = f.str("module")?.ok_or("a verb entry needs a 'module'")?;
    check_relative(file).map_err(|e| format!("'module' {e}"))?;
    let (media, cap) = module_media(file)?;

    let kind = match f.str("kind")? {
        None => VerbKind::Action,
        Some(token) => VerbKind::parse(token).ok_or("'kind' must be 'function' or 'action'")?,
    };
    let mut policy = Policy::default_for("anonymous");
    if let Some(token) = f.str("exec")? {
        // `prop:` needs an instance's attributes, which a verb policy has none of; PUT :policy refuses it too.
        let subject = (token.len() <= MAX_MATCHER_BYTES)
            .then(|| Subject::try_parse_verb(token))
            .flatten()
            .filter(|s| !matches!(s, Subject::Prop(_)));
        policy.execute = vec![subject.ok_or(
            "'exec' must be one subject matcher (public, owner, sub:, role:, group:, scope:, claim:, readers:)",
        )?];
    }
    let calls = f.strings("calls")?.unwrap_or_default();
    if calls.iter().any(|c| c.trim().is_empty()) {
        return Err("'calls' may not hold an empty entry".into());
    }
    let calls: Vec<String> = calls.iter().map(|c| c.trim().to_string()).collect();
    rules.check_calls(&calls, route).map_err(refusal)?;
    if let Some(c) = calls.iter().find(|c| !c.contains(':')) {
        return Err(format!("'calls' entry '{}' is not a route ('<object path>:<verb>')", field(c)));
    }
    let grant = |k: &str| -> Result<String, String> { Ok(f.str(k)?.unwrap_or("deny").to_string()) };
    // A manifest states every grant (an absent member is `deny`), so there is no stored grant to keep.
    let mut grants = rules
        .grants(
            Some(&grant("compose")?),
            Some(&grant("object")?),
            Some(&grant("event")?),
            Some(&grant("llm")?),
            None,
            route,
        )
        .map_err(refusal)?
        .resolve(None);
    // A script verb is granted `llm` only on a host that offers `llm-connector`.
    grants.llm = grants.llm && (media == "application/wasm" || rules.llm_offered());
    let produces = f.str("produces")?;
    if let Some(p) = produces {
        check_produces_len(Some(p), route).map_err(refusal)?;
        check_produces_media(p, route).map_err(refusal)?;
    }
    check_presentation_kind(kind, produces, &[], route).map_err(refusal)?;
    let description = f.str("description")?;
    if let Some(d) = description {
        check_description_len(d, route).map_err(refusal)?;
    }
    let mem_mb = f.u64("mem_mb")?.map(|m| usize::try_from(m).unwrap_or(usize::MAX));
    let limits = rules.limits(f.u64("fuel")?, mem_mb, f.u64("wall_ms")?, route).map_err(refusal)?;

    let bytes = match root.read(file, cap) {
        Ok(b) => b,
        Err(ReadFailure::Missing) if optional => {
            return Ok((optional, Body::Skipped(format!("module '{}' is absent", field(file)))))
        }
        Err(e) => return Err(format!("module '{}' {e}", field(file))),
    };
    let opts = DeployOptions {
        http: None,
        kind,
        limits,
        allowed_calls: calls.iter().map(|c| canonical_call_entry(c)).collect(),
        source_media_type: media.to_string(),
        policy,
        grant_compose: grants.compose,
        grant_data: grants.data,
        grant_event: grants.event,
        grant_llm: grants.llm,
        produces: produces.map(String::from),
        description: description.map(String::from),
        requires: Vec::new(),
        schemas: Default::default(),
        runs_as_owner: false,
        invoker_grant: false,
        paused: false,
        // ADR-0089: a seed is host-owned and not attributable to a caller.
        deployed_by: None,
        stamp: Default::default(),
    };
    Ok((
        optional,
        Body::Verb(Box::new(VerbSeed {
            route: route.to_string(),
            canonical,
            file: file.to_string(),
            media,
            sha256: store::sha256_hex(&bytes),
            opts,
        })),
    ))
}

fn plan_object(
    rules: &WriteRules,
    root: &Root,
    f: &Fields,
    optional: bool,
    seen: &mut Seen,
    label: &mut String,
) -> Result<(bool, Body), String> {
    let path = f.str("object")?.ok_or("'object' must be a string")?;
    *label = path.to_string();
    rules.check_seed_object_path(path).map_err(refusal)?;
    if !seen.objects.insert(path.to_string()) {
        return Err("object path is declared twice".into());
    }
    let empty = Map::new();
    let raw_members = f.object("members")?.unwrap_or(&empty);
    // Ownership is fixed to the anonymous owner; the data plane's restatement rule has no place in a seed.
    if raw_members.contains_key("$owner") {
        return Err("'$owner' cannot be set by a seed".into());
    }
    let members = check_members(raw_members, path, rules.folder_rules).map_err(refusal)?;
    if let Some(name) = members.removals.iter().next() {
        return Err(format!("member '{}' is null; a seed sets members and never removes one", field(name)));
    }
    let mut text = Vec::new();
    // The executor's cap counts member names, the owner a create stamps and the key count. A seed the executor would
    // refuse for size is refused here, before anything is written; other write refusals (ACL, creation gate) only show at apply.
    let owner = crate::auth::Principal::anonymous().label().to_string();
    let mut sized = members.incoming.clone();
    check_size(&sized, &owner)?;
    // Text members alone already past the cap end the loop early, so the files held here stay within one object's cap.
    let mut text_bytes = 0usize;
    for (name, v) in f.object("text")?.unwrap_or(&empty) {
        let file = v.as_str().ok_or_else(|| format!("text member '{}' must name a file", field(name)))?;
        if name.is_empty() || crate::wasm_exec::props::is_reserved_property(name) {
            return Err(format!("text member '{}' is not a valid member name", field(name)));
        }
        if raw_members.contains_key(name) {
            return Err(format!("member '{}' is in both 'members' and 'text'", field(name)));
        }
        check_relative(file).map_err(|e| format!("text member '{}': {e}", field(name)))?;
        let bytes = match root.read(file, crate::wasm_exec::MAX_OBJECT_BYTES) {
            Ok(b) => b,
            Err(ReadFailure::Missing) if optional => {
                return Ok((optional, Body::Skipped(format!("file '{}' is absent", field(file)))))
            }
            Err(e) => return Err(format!("text file '{}' {e}", field(file))),
        };
        let content = String::from_utf8(bytes).map_err(|_| format!("text file '{}' is not UTF-8", field(file)))?;
        if content.contains('\0') {
            return Err(format!("text file '{}' contains NUL", field(file)));
        }
        text_bytes += name.len() + content.len();
        if text_bytes > crate::wasm_exec::MAX_OBJECT_BYTES {
            return Err(format!(
                "the object would hold more than it may: text members are {text_bytes} bytes; limit is {}",
                crate::wasm_exec::MAX_OBJECT_BYTES
            ));
        }
        text.push(TextMember {
            name: name.clone(),
            file: file.to_string(),
            sha256: store::sha256_hex(content.as_bytes()),
        });
        sized.insert(name.clone(), Value::String(content));
    }
    // The executor's own count, once, over members and text together.
    check_size(&sized, &owner)?;
    Ok((optional, Body::Object(ObjectSeed { path: path.to_string(), members: members.incoming, text })))
}

fn check_size(attrs: &Attrs, owner: &str) -> Result<(), String> {
    crate::wasm_exec::check_object_size_stamped(attrs, None, Some(owner)).map_err(|e| match e {
        crate::wasm_exec::InvokeError::TooLarge(m) => format!("the object would hold more than it may: {m}"),
        other => other.to_string(),
    })
}

// ---- the audit's view --------------------------------------------------------------------------

/// What the plan would write, in the shape the ancestry audit compares a store with (ADR-0193 D7).
pub(crate) struct Seeds {
    /// Object path to the members it is written with, text members resolved; in a coupled binding mode also the
    /// anchors a verb's backing object is created at, with no members.
    pub(crate) objects: BTreeMap<String, Attrs>,
    /// Canonical route to the seed's options and file hash.
    pub(crate) verbs: BTreeMap<String, SeedVerb>,
    /// Objects a seeded action verb is bound to by one `{id}` segment directly below them, with the canonical routes of
    /// those verbs: a caller's own `<anchor>/<id>` is an instance of that binding.
    pub(crate) instances: BTreeMap<String, Vec<String>>,
}

pub(crate) struct SeedVerb {
    pub(crate) opts: DeployOptions,
    pub(crate) media: &'static str,
    pub(crate) sha256: String,
}

impl Seeds {
    /// The expectations of a host that seeds nothing.
    pub(crate) fn empty() -> Self {
        Seeds { objects: BTreeMap::new(), verbs: BTreeMap::new(), instances: BTreeMap::new() }
    }
}

/// The audit's expectations from this process's `RESTACT_SEED_DIRS`: the server's own plan under rules read from the
/// same environment, never applied. A refused plan is the refusal the server would boot with.
pub(crate) fn seeds_from_env(binding: crate::ObjectBinding) -> Result<Seeds, String> {
    let dirs = dirs_from_env().map_err(|e| e.to_string())?;
    if dirs.is_empty() {
        return Ok(Seeds::empty());
    }
    let rules = WriteRules::from_env(binding)?;
    Ok(plan(&rules, &dirs).map_err(|e| e.to_string())?.seeds(binding))
}

impl SeedVerb {
    /// Is `rec` exactly the record this seed's deploy writes? Everything the options and the file decide is compared:
    /// kind, limits, code hash and media type, allowed calls, the policy (owner and the three ACLs), the effective grants
    /// (the record keeps the declared grants, so each is the option itself), produces, no HTTP declaration, description,
    /// the declared schemas, runs-as-owner, invoker, paused, deployer and delegation state, and no declared data property.
    /// The times, the provenance of the version and the history ring are not compared.
    pub(crate) fn matches_record(&self, rec: &store::DeploymentRecord) -> bool {
        use crate::policy::render_subjects;
        // Exhaustive on purpose: a new record field must be classed compared or excluded here.
        // Excluded: `imports` and `component` (derived from the component or runner), the runner `sha256` of a source
        // verb (shared by every script verb, derived by the host), `grants_held` (derived from the imports), `action_calls`, `call_owners`, the three times and the history ring.
        let store::DeploymentRecord {
            route: _,
            kind,
            sha256,
            fuel,
            memory_bytes,
            wall_clock_ms,
            allowed_calls,
            action_calls: _,
            call_owners: _,
            imports: _,
            source_media_type,
            created_at_unix: _,
            owner,
            read,
            execute,
            write,
            granted_compose,
            granted_data,
            granted_event,
            granted_llm,
            grants_held: _,
            http,
            produces,
            description,
            requires,
            input_schema,
            output_schema,
            source_sha256,
            component: _,
            data_properties,
            runs_as_owner,
            invoker_grant,
            invoker_via,
            paused,
            deployed_by,
            first_deployed_at_unix: _,
            code_deployed_at_unix: _,
            history: _,
            delegation,
            code_written_by,
            code_full_authority,
            code_written_delegated,
            declarations_written_by,
            props_written_by,
        } = rec;
        let o = &self.opts;
        let source = self.media != "application/wasm";
        let code = if source {
            source_sha256.as_deref() == Some(self.sha256.as_str())
        } else {
            *sha256 == self.sha256 && source_sha256.is_none()
        };
        let mut calls: Vec<String> = o.allowed_calls.iter().cloned().collect();
        calls.sort();
        code && http.is_none()
            && *kind == o.kind
            && (*fuel, *memory_bytes, *wall_clock_ms) == (o.limits.fuel, o.limits.memory_bytes, o.limits.wall_clock_ms)
            && *allowed_calls == calls
            && *source_media_type == o.source_media_type
            && *owner == o.policy.owner
            && *read == render_subjects(&o.policy.read)
            && *execute == render_subjects(&o.policy.execute)
            && *write == render_subjects(&o.policy.write)
            && *granted_compose == o.grant_compose
            && *granted_data == o.grant_data
            && *granted_event == o.grant_event
            // A script verb's stored `llm` reflects the connector at the last boot, not this (possibly offline) audit's
            // environment, and a narrower grant can do less.
            && (*granted_llm == o.grant_llm || (source && !*granted_llm))
            && *produces == o.produces
            && *description == o.description
            && *requires == o.requires
            && input_schema.as_ref() == o.schemas.input.as_deref()
            && output_schema.as_ref() == o.schemas.output.as_deref()
            && *runs_as_owner == o.runs_as_owner
            && *invoker_grant == o.invoker_grant
            && invoker_via.is_empty()
            && *paused == o.paused
            && *deployed_by == o.deployed_by
            && [code_written_by, declarations_written_by, props_written_by].into_iter().all(|w| *w == o.deployed_by)
            && !*code_full_authority
            && !*code_written_delegated
            && data_properties.is_empty()
            && delegation.is_empty()
    }
}

impl SeedPlan {
    /// The audit's expectations. A text file that has changed or cannot be read since the plan leaves its object out, so
    /// the object stays unmatched.
    pub(crate) fn seeds(&self, binding: crate::ObjectBinding) -> Seeds {
        let mut seeds = Seeds::empty();
        for dir in &self.dirs {
            let Ok(root) = Root::open(&dir.root) else { continue };
            for e in &dir.entries {
                match &e.body {
                    Body::Skipped(_) => {}
                    Body::Verb(v) => {
                        if let Some(anchor) = crate::registry::concrete_ancestor(&v.route) {
                            let bound_by_id = v.opts.kind == VerbKind::Action
                                && v.route
                                    .strip_prefix(anchor.as_str())
                                    .is_some_and(|r| r.starts_with("/{") && r.matches('/').count() == 1);
                            if bound_by_id {
                                seeds.instances.entry(anchor.clone()).or_default().push(v.canonical.clone());
                            }
                            if binding.is_coupled() {
                                seeds.objects.entry(anchor).or_default();
                            }
                        }
                        seeds.verbs.insert(
                            v.canonical.clone(),
                            SeedVerb { opts: v.opts.clone(), media: v.media, sha256: v.sha256.clone() },
                        );
                    }
                    Body::Object(o) => {
                        if let Some(attrs) = resolve_object(&root, o) {
                            seeds.objects.insert(o.path.clone(), attrs);
                        }
                    }
                }
            }
        }
        seeds
    }
}

/// The object's members with each text member read again and checked against the plan's hash.
fn resolve_object(root: &Root, o: &ObjectSeed) -> Option<Attrs> {
    let mut attrs = o.members.clone();
    for t in &o.text {
        let bytes = root.read(&t.file, crate::wasm_exec::MAX_OBJECT_BYTES).ok()?;
        let text = String::from_utf8(bytes).ok()?;
        if store::sha256_hex(text.as_bytes()) != t.sha256 {
            return None;
        }
        attrs.insert(t.name.clone(), Value::String(text));
    }
    Some(attrs)
}

// ---- the apply ---------------------------------------------------------------------------------

/// Why an entry did not apply. `guest` marks text derived from the guest's own content (a compile or validation
/// error echoes its identifiers), which rides the never-exported guest boot target (ADR-0100 rule 8, ADR-0193 D8).
struct Failure {
    reason: String,
    guest: bool,
}

impl Failure {
    fn new(reason: impl Into<String>) -> Self {
        Failure { reason: reason.into(), guest: false }
    }
}

enum Done {
    Verb,
    Object,
    Skip(String),
}

/// What one directory's pass did, for its summary line.
#[derive(Default)]
struct Summary {
    verbs: Vec<String>,
    objects: usize,
    skipped: usize,
    failed: usize,
}

/// Apply the plan in order. A required entry's failure refuses; an optional one warns and the rest go on.
pub(crate) fn apply(state: &AppState, plan: &SeedPlan) -> Result<(), SeedError> {
    for dir in &plan.dirs {
        let dir_text = dir.root.display().to_string();
        let root = Root::open(&dir.root).map_err(|e| e.to_string());
        let mut summary = Summary::default();
        for e in &dir.entries {
            let applied = match (&e.body, &root) {
                (Body::Skipped(why), _) => Ok(Done::Skip(why.clone())),
                (_, Err(why)) => Err(Failure::new(format!("the directory cannot be opened: {why}"))),
                (Body::Verb(v), Ok(root)) => apply_verb(state, root, e, v),
                (Body::Object(o), Ok(root)) => apply_object(state, root, o),
            };
            match applied {
                Ok(Done::Verb) => summary.verbs.push(e.label.clone()),
                Ok(Done::Object) => summary.objects += 1,
                Ok(Done::Skip(why)) => {
                    summary.skipped += 1;
                    warn_entry(dir, e, &why, false);
                }
                Err(f) => {
                    if f.guest {
                        warn_entry(dir, e, &f.reason, true);
                    }
                    if !e.optional {
                        let reason = if f.guest {
                            "its module was refused; the reason is on the restact.guest.boot log"
                        } else {
                            &f.reason
                        };
                        return Err(SeedError::entry(&dir.root, e.index, &e.label, reason));
                    }
                    summary.failed += 1;
                    if !f.guest {
                        warn_entry(dir, e, &f.reason, false);
                    }
                }
            }
        }
        let verbs = if summary.verbs.is_empty() {
            "none".to_string()
        } else {
            summary.verbs.iter().map(|r| field(r).into_owned()).collect::<Vec<_>>().join(", ")
        };
        println!(
            "seed: {}: verbs {}; objects {}; skipped {}; failed {}",
            field(&dir_text),
            verbs,
            summary.objects,
            summary.skipped,
            summary.failed
        );
    }
    Ok(())
}

fn warn_entry(dir: &DirPlan, e: &EntryPlan, reason: &str, guest: bool) {
    let dir_text = dir.root.display().to_string();
    let (d, label, why) = (field(&dir_text), field(&e.label), prose(reason));
    if guest {
        tracing::warn!(target: crate::telemetry::facade::TARGET_GUEST_BOOT, "warning: seed: {d}: entry {} ({label}): {why}", e.index);
    } else {
        tracing::warn!(target: crate::telemetry::facade::TARGET_BOOT, "warning: seed: {d}: entry {} ({label}): {why}", e.index);
    }
}

/// The file's bytes, read again and held to the hash the plan took: what is hashed is what is deployed or written.
fn read_planned(root: &Root, file: &str, cap: usize, sha256: &str) -> Result<Vec<u8>, Failure> {
    let bytes =
        root.read(file, cap).map_err(|e| Failure::new(format!("'{}' changed during seeding: {e}", field(file))))?;
    if store::sha256_hex(&bytes) != sha256 {
        return Err(Failure::new(format!("'{}' changed during seeding", field(file))));
    }
    Ok(bytes)
}

/// A route is the seed's to write only when it is absent or the anonymous owner's, and no principal has written its
/// code (ADR-0193 D4): a verb a tenant deployed, or whose code a tenant replaced, is the tenant's. A store fault while
/// reading the record refuses the entry; it is never read as "no other writer".
fn check_owner(state: &AppState, route: &str) -> Result<(), Failure> {
    let anonymous = Principal::anonymous();
    let Some(reg) = state.exec.verb_registration_at(route) else { return Ok(()) };
    let record = state
        .store
        .deployment(&crate::registry::canonical_route(route))
        .map_err(|_| Failure::new("the deployment record could not be read (store unavailable)"))?;
    let written_by_other = record.and_then(|r| r.deployed_by).is_some_and(|by| by != anonymous.label());
    if reg.policy.owner != anonymous.label() || written_by_other {
        return Err(Failure::new("route held by another owner"));
    }
    Ok(())
}

fn apply_verb(state: &AppState, root: &Root, e: &EntryPlan, v: &VerbSeed) -> Result<Done, Failure> {
    let cap = module_media(&v.file).map_err(Failure::new)?.1;
    let bytes = read_planned(root, &v.file, cap, &v.sha256)?;
    // The same refusal an HTTP deploy gets (ADR-0052): a record stored at a native's key would never be served, and one
    // that wins over a shadow-denying native would hide it. The registry is fixed at boot, so once is enough.
    if let Some(conflict) = state.exec.native_write_conflict(&v.route, crate::registry::NativeWrite::Define) {
        return Err(Failure::new(crate::management::native_conflict_detail(conflict)));
    }
    // Before any compile is paid for, and again under the section's lock.
    check_owner(state, &v.route)?;
    let prepared = if v.media == "application/wasm" {
        state.exec.prepare_deploy(&v.route, &bytes, true, &v.opts)
    } else {
        state.exec.prepare_source_trusted(&v.route, &bytes, &v.opts)
    };
    let prepared = match prepared {
        Ok(p) => p,
        Err(DeployError::UnsupportedLanguage(_)) if e.optional => {
            return Ok(Done::Skip(format!("no runtime is registered for {}", v.media)))
        }
        Err(DeployError::UnsupportedLanguage(_)) => {
            return Err(Failure::new(format!("no runtime is registered for {}", v.media)))
        }
        Err(err) => {
            let guest = matches!(
                err,
                DeployError::InvalidComponent(_)
                    | DeployError::DisallowedImport(_)
                    | DeployError::InvalidSource(_)
                    | DeployError::FunctionEffectfulImport(_)
            );
            return Err(Failure { reason: err.to_string(), guest });
        }
    };
    // After a successful prepare, so a refused module leaves no empty anchor behind. Outside the section: it holds the
    // anchor's lock and the create takes the same one.
    crate::bootstrap::ensure_backing_object(state, &v.route);
    let binding = state.object_binding;
    let anchor = crate::registry::concrete_ancestor(&v.route).filter(|_| binding.is_coupled());
    // The same section and gate an HTTP deploy takes (management.rs): the commit decides on the latest stored state.
    crate::management::verb_section(
        &*state.coordinator,
        Some((&*state.exec, &crate::executors::no_repair)),
        anchor.as_deref().as_slice(),
        &v.route,
        || {
            check_owner(state, &v.route)?;
            match crate::management::object_binding_gate(binding, &*state.exec, &Principal::anonymous(), &v.route, true)
            {
                GateDecision::Proceed => {}
                GateDecision::Reject { code: "unavailable", .. } => {
                    return Err(Failure::new("the object store is unavailable"))
                }
                GateDecision::Reject { .. } | GateDecision::Hidden { .. } => {
                    return Err(Failure::new("anchor held by another owner, or not writable"))
                }
            }
            state
                .exec
                .commit_deploy(&v.route, &bytes, prepared, v.opts.clone())
                .map(|_| Done::Verb)
                .map_err(|err| Failure::new(err.to_string()))
        },
    )
    .map_err(|err| Failure::new(err.to_string()))?
}

fn apply_object(state: &AppState, root: &Root, o: &ObjectSeed) -> Result<Done, Failure> {
    let attrs = resolve_object(root, o).ok_or_else(|| Failure::new("a text file changed during seeding"))?;
    state
        .exec
        .object_put_origin(&o.path, &Principal::anonymous(), attrs, Default::default(), None, CreateOrigin::Seed)
        .map(|_| Done::Object)
        .map_err(|err| Failure::new(err.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ObjectBinding;
    use serde_json::json;

    fn rules() -> WriteRules {
        WriteRules::for_tests(ObjectBinding::Implicit, None)
    }

    fn dir_with(manifest: &str, files: &[(&str, &[u8])]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join(MANIFEST_NAME), manifest).unwrap();
        for (name, bytes) in files {
            let p = d.path().join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, bytes).unwrap();
        }
        d
    }

    fn manifest(entries: Vec<Value>) -> String {
        json!({ "restact_seed": 1, "entries": entries }).to_string()
    }

    fn plan_of(d: &tempfile::TempDir) -> Result<SeedPlan, SeedError> {
        plan(&rules(), &[std::fs::canonicalize(d.path()).unwrap()])
    }

    fn refused(manifest_text: &str, files: &[(&str, &[u8])]) -> String {
        let d = dir_with(manifest_text, files);
        match plan_of(&d) {
            Ok(_) => panic!("planned: {manifest_text}"),
            Err(e) => e.to_string(),
        }
    }

    fn entry_plans(e: Value) -> bool {
        let d = dir_with(&manifest(vec![e]), &[("ok.js", b"function invoke(i){ return 1; }"), ("t.txt", b"text")]);
        plan_of(&d).is_ok()
    }

    fn refused_entry(e: Value) -> String {
        refused(&manifest(vec![e]), &[("ok.js", b"function invoke(i){ return 1; }"), ("t.txt", b"text")])
    }

    #[test]
    fn a_store_fault_reading_the_record_refuses_the_route_rather_than_reading_as_no_other_writer() {
        use crate::tests::fault_store_tests::FaultStore;
        let route = "own/v:run";
        let fault = FaultStore::new(std::sync::Arc::new(crate::store::MemStore::new()));
        let exec = std::sync::Arc::new(crate::wasm_exec::WasmtimeExecutor::new(fault.clone()).expect("executor"));
        let st = crate::tests::http_tests::mk_state_bound(exec, None, Default::default(), ObjectBinding::Implicit);
        let mut st = std::sync::Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = fault.clone();
        st.exec
            .deploy(
                route,
                &crate::tests::compile_deploy_tests::wat_unique(7001),
                crate::tests::wasi_wall_tests::wait_opts(),
            )
            .expect("an anonymous-owned verb");
        check_owner(&st, route).map_err(|f| f.reason).expect("the anonymous owner's route is the seed's");
        fault.fail_deployment_read(&crate::registry::canonical_route(route));
        let refused = check_owner(&st, route).expect_err("a fault refuses");
        assert!(refused.reason.contains("could not be read"), "{}", refused.reason);
    }

    #[test]
    fn a_directory_list_is_canonical_ordered_and_strict() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        assert!(parse_dirs(OsStr::new("")).unwrap().is_empty());
        let joined = std::env::join_paths([a.path(), b.path()]).unwrap();
        let got = parse_dirs(&joined).unwrap();
        assert_eq!(got, vec![std::fs::canonicalize(a.path()).unwrap(), std::fs::canonicalize(b.path()).unwrap()]);
        let sep = |parts: &[&str]| std::ffi::OsString::from(parts.join(":"));
        let (pa, pb) = (a.path().to_str().unwrap(), b.path().to_str().unwrap());
        for (what, raw) in [
            ("empty element", sep(&[pa, "", pb])),
            ("leading empty element", sep(&["", pa])),
            ("trailing empty element", sep(&[pa, ""])),
            ("duplicate", sep(&[pa, pa])),
            ("missing", sep(&[pa, "/no/such/seed/dir"])),
        ] {
            assert!(parse_dirs(&raw).is_err(), "{what}");
        }
        let f = a.path().join("f");
        std::fs::write(&f, "x").unwrap();
        assert!(parse_dirs(f.as_os_str()).unwrap_err().to_string().contains("not a directory"));
        let link = b.path().join("alias");
        std::os::unix::fs::symlink(a.path(), &link).unwrap();
        assert!(parse_dirs(&sep(&[pa, link.to_str().unwrap()])).unwrap_err().to_string().contains("listed twice"));
    }

    #[test]
    fn a_seed_policy_that_is_an_array_is_refused() {
        for policy in [json!([]), json!([["sub:alice"]])] {
            let m = manifest(vec![json!({ "object": "plano/o", "members": { "$policy": policy } })]);
            let Err(refused) = plan_of(&dir_with(&m, &[])) else { panic!("{policy} was planned") };
            assert!(refused.to_string().contains("'$policy' must be an object"), "{refused}");
        }
    }

    #[test]
    fn a_seed_policy_with_a_faulty_list_is_refused() {
        let mut failed = Vec::new();
        for (case, policy, member) in crate::tests::policy_list_tests::faults() {
            let m = manifest(vec![json!({ "object": "plano/o", "members": { "$policy": policy } })]);
            match plan_of(&dir_with(&m, &[])) {
                Ok(_) => failed.push(format!("{case}: planned")),
                Err(e) if !e.to_string().contains(member) => failed.push(format!("{case}: {e}")),
                Err(_) => {}
            }
        }
        assert!(failed.is_empty(), "{}", failed.join("\n"));
    }

    #[test]
    fn a_valid_bundle_plans_with_the_documented_defaults() {
        let m = manifest(vec![
            json!({ "verb": "plan:a", "module": "ok.js" }),
            json!({ "verb": "plan:b", "module": "ok.js", "kind": "function", "exec": "role:editor", "object": "allow", "calls": ["plan:a"], "produces": "text/plain", "description": "d" }),
            json!({ "object": "plano/o", "members": { "k": 1, "$policy": { "read": ["public"] } }, "text": { "body": "t.txt" } }),
        ]);
        let d = dir_with(&m, &[("ok.js", b"function invoke(i){ return 1; }"), ("t.txt", b"text")]);
        let p = plan_of(&d).unwrap();
        assert_eq!(p.entry_count(), 3);
        let Body::Verb(a) = &p.dirs[0].entries[0].body else { panic!("verb") };
        assert_eq!(a.media, "text/javascript");
        assert_eq!(a.opts.policy.owner, "anonymous");
        assert_eq!(a.opts.policy.execute, vec![Subject::Public]);
        assert!(
            !a.opts.grant_compose && !a.opts.grant_data && !a.opts.grant_event && !a.opts.grant_llm,
            "every grant defaults to deny"
        );
        assert_eq!(a.opts.kind, VerbKind::Action);
        assert_eq!(a.opts.produces, None, "a script entry that names none stores no declaration");
        assert!(a.opts.deployed_by.is_none());
        let Body::Verb(b) = &p.dirs[0].entries[1].body else { panic!("verb") };
        assert_eq!(b.opts.policy.execute, vec![Subject::Role("editor".into())]);
        assert!(b.opts.grant_data && !b.opts.grant_event);
        assert!(b.opts.allowed_calls.contains("plan:a"));
        assert_eq!(b.opts.produces.as_deref(), Some("text/plain"));
        let Body::Object(o) = &p.dirs[0].entries[2].body else { panic!("object") };
        assert_eq!(o.members["k"], json!(1));
        assert!(o.members["$policy"].is_string(), "`$policy` is stored canonical, as the data plane stores it");
        assert_eq!(o.text[0].sha256, store::sha256_hex(b"text"));
        let seeds = p.seeds(ObjectBinding::Implicit);
        assert_eq!(seeds.objects["plano/o"]["body"], json!("text"));
        assert!(seeds.verbs.contains_key("plan:a"));
        assert!(!seeds.objects.contains_key("plan"), "no backing anchor outside a coupled mode");
        assert!(p.seeds(ObjectBinding::Strict).objects.contains_key("plan"));
    }

    // ---- SeedVerb::matches_record ---------------------------------------------------------------

    /// The seed of a script verb with an id-bound route, and the record its deploy writes.
    fn seed_verb(entry: Value) -> SeedVerb {
        let d = dir_with(&manifest(vec![entry]), &[("ok.js", b"function invoke(i){ return 1; }")]);
        plan_of(&d).unwrap().seeds(ObjectBinding::Implicit).verbs.into_values().next().expect("one verb")
    }

    fn stored_like(v: &SeedVerb) -> store::DeploymentRecord {
        let o = &v.opts;
        let mut calls: Vec<String> = o.allowed_calls.iter().cloned().collect();
        calls.sort();
        let (sha, source_sha) =
            if v.media == "application/wasm" { (v.sha256.as_str(), None) } else { ("runner", Some(v.sha256.as_str())) };
        serde_json::from_value(json!({
            "route": "x:y", "kind": o.kind.as_str(), "sha256": sha, "source_sha256": source_sha,
            "fuel": o.limits.fuel, "memory_bytes": o.limits.memory_bytes, "wall_clock_ms": o.limits.wall_clock_ms,
            "allowed_calls": calls, "source_media_type": v.media, "owner": "anonymous",
            "granted_compose": o.grant_compose, "granted_data": o.grant_data, "granted_event": o.grant_event, "granted_llm": o.grant_llm,
            "produces": o.produces, "description": o.description,
        }))
        .unwrap()
    }

    fn mutated(rec: &store::DeploymentRecord, f: impl FnOnce(&mut Value)) -> store::DeploymentRecord {
        let mut j = serde_json::to_value(rec).unwrap();
        f(&mut j);
        serde_json::from_value(j).unwrap()
    }

    #[test]
    fn matches_record_is_exact_on_what_the_deploy_writes() {
        let v = seed_verb(
            json!({ "verb": "mr/{id}:go", "module": "ok.js", "object": "allow", "calls": ["mr:other"], "produces": "text/plain", "description": "d" }),
        );
        let rec = stored_like(&v);
        assert!(v.matches_record(&rec), "control: the record the seed deploy writes");
        let mut other = v.sha256.clone();
        other.replace_range(0..1, if other.starts_with('0') { "1" } else { "0" });
        assert!(!v.matches_record(&mutated(&rec, |j| j["source_sha256"] = json!(other))), "other source bytes");
        for (what, key, val) in [
            ("allowed calls", "allowed_calls", json!(["mr:other", "mr:more"])),
            ("runs as owner", "runs_as_owner", json!(true)),
            ("invoker grant", "invoker_grant", json!(true)),
            ("invoker via", "invoker_via", json!(["sub:x"])),
            ("paused", "paused", json!(true)),
            ("owner", "owner", json!("alice")),
            ("read ACL", "read", json!(["alice"])),
            ("execute ACL", "execute", json!(["alice"])),
            ("write ACL", "write", json!(["alice"])),
            ("produces", "produces", json!("text/html")),
            ("description", "description", json!("other")),
            ("input schema", "input_schema", json!(true)),
            ("output schema", "output_schema", json!(true)),
            ("deployer", "deployed_by", json!("alice")),
            ("limits", "fuel", json!(1)),
            ("kind", "kind", json!("function")),
            ("compose grant", "granted_compose", json!(true)),
            ("data grant", "granted_data", json!(false)),
            ("event grant", "granted_event", json!(true)),
            ("a declared data property", "data_properties", json!([{"name": "x"}])),
            ("an elevated-code stamp", "delegation", json!({"stamp": {"grant": "g", "actor": "a", "subject": "s"}})),
            ("a principal's code write", "code_written_by", json!("alice")),
            ("a full-authority code write", "code_full_authority", json!(true)),
            ("a delegated code write", "code_written_delegated", json!(true)),
            ("a principal's declarations write", "declarations_written_by", json!("alice")),
            ("a principal's props write", "props_written_by", json!("alice")),
        ] {
            assert!(!v.matches_record(&mutated(&rec, |j| j[key] = val)), "{what}");
        }
        let mut r = rec.clone();
        r.http = Some(crate::http_verb::HttpDecl::default());
        assert!(!v.matches_record(&r), "a route someone redeclared as an HTTP verb is not the seed's");
        let mut r = rec;
        r.created_at_unix = 7;
        r.first_deployed_at_unix = Some(7);
        assert!(v.matches_record(&r), "times are not compared");
    }

    /// A script verb's stored `llm` may be narrower than the declared grant (the connector was absent at that boot);
    /// a wasm verb's must match exactly.
    #[test]
    fn matches_record_tolerates_a_withheld_llm_only_for_a_script_verb() {
        // The unit-test rules offer no connector, so the declared grant is set as an offline audit's rules would.
        let mut v = seed_verb(json!({ "verb": "ml:go", "module": "ok.js", "llm": "allow" }));
        v.opts.grant_llm = true;
        let with_llm = |granted: bool| mutated(&stored_like(&v), |j| j["granted_llm"] = json!(granted));
        assert!(v.matches_record(&with_llm(true)), "script, granted");
        assert!(v.matches_record(&with_llm(false)), "script, withheld");
        let mut w = v;
        w.media = "application/wasm";
        w.opts.source_media_type = "application/wasm".into();
        let rec = mutated(&stored_like(&w), |j| j["granted_llm"] = json!(false));
        assert!(!w.matches_record(&rec), "a wasm verb stored without the llm it should hold");
    }

    #[test]
    fn instances_are_the_objects_an_action_is_bound_to_by_id() {
        let m = manifest(vec![
            json!({ "verb": "ctr/{id}:go", "module": "ok.js" }),
            json!({ "verb": "ctr2/{id}:read", "module": "ok.js", "kind": "function" }),
        ]);
        let d = dir_with(&m, &[("ok.js", b"x")]);
        let seeds = plan_of(&d).unwrap().seeds(ObjectBinding::Strict);
        assert_eq!(seeds.instances.get("ctr"), Some(&vec!["ctr/{id}:go".to_string()]));
        assert!(!seeds.instances.contains_key("ctr2"), "a function binds no instance");
    }

    #[test]
    fn a_refused_entry_names_its_directory_index_and_route() {
        let e = refused_entry(json!({ "verb": "named:x", "module": "absent.js" }));
        assert!(e.contains("entry 0") && e.contains("named:x") && e.contains("absent.js"), "{e}");
    }

    /// restact#279: only a function may answer with the presentation media type, and a verb entry with no `kind`
    /// is an action.
    #[test]
    fn a_ui_producing_action_is_refused_naming_produces() {
        for ui in ["application/vnd.restact.ui+json", "Application/Vnd.Restact.UI+JSON; charset=utf-8"] {
            for e in [
                json!({ "verb": "p:v", "module": "ok.js", "produces": ui }),
                json!({ "verb": "p:v", "module": "ok.js", "kind": "action", "produces": ui }),
            ] {
                let got = refused_entry(e.clone());
                assert!(got.contains("produces") && got.contains("kind=function"), "{e}: {got}");
            }
            assert!(
                entry_plans(json!({ "verb": "p:v", "module": "ok.js", "kind": "function", "produces": ui })),
                "{ui}"
            );
        }
    }

    /// A `{…}` segment in `calls` names the object called that, so it is no fault.
    #[test]
    fn a_placeholder_calls_entry_is_planned() {
        assert!(entry_plans(json!({ "verb": "p:v", "module": "ok.js", "calls": ["p/{id}:go"] })));
    }

    #[test]
    fn entry_fields_are_strict() {
        for (what, e) in [
            ("unknown field", json!({ "verb": "p:a", "module": "ok.js", "bogus": 1 })),
            ("runs_as", json!({ "verb": "p:a", "module": "ok.js", "runs_as": "owner" })),
            ("owner", json!({ "verb": "p:a", "module": "ok.js", "owner": "alice" })),
            ("members on a verb", json!({ "verb": "p:a", "module": "ok.js", "members": {} })),
            ("module on an object", json!({ "object": "p/o", "module": "ok.js" })),
            ("neither", json!({ "members": {} })),
            ("null grant", json!({ "verb": "p:a", "module": "ok.js", "compose": null })),
            ("bool grant", json!({ "verb": "p:a", "module": "ok.js", "event": true })),
            ("bad grant", json!({ "verb": "p:a", "module": "ok.js", "llm": "ALLOW" })),
            ("bad kind", json!({ "verb": "p:a", "module": "ok.js", "kind": "native" })),
            ("a zero wall_ms", json!({ "verb": "p:a", "module": "ok.js", "wall_ms": 0 })),
            ("a zero fuel", json!({ "verb": "p:a", "module": "ok.js", "fuel": 0 })),
            ("a zero mem_mb", json!({ "verb": "p:a", "module": "ok.js", "mem_mb": 0 })),
            ("empty exec", json!({ "verb": "p:a", "module": "ok.js", "exec": "" })),
            ("bad exec", json!({ "verb": "p:a", "module": "ok.js", "exec": "bogus:x" })),
            ("bad extension", json!({ "verb": "p:a", "module": "t.txt" })),
            ("root scope", json!({ "verb": ":x", "module": "ok.js" })),
            ("wildcard root scope", json!({ "verb": "{id}:x", "module": "ok.js" })),
            ("leading wildcard", json!({ "verb": "{id}/a:go", "module": "ok.js" })),
            ("colon in the anchor", json!({ "verb": "a:b:c", "module": "ok.js" })),
            ("prop exec", json!({ "verb": "p:a", "module": "ok.js", "exec": "prop:owner" })),
            ("no verb name", json!({ "verb": "a/b", "module": "ok.js" })),
            ("non-canonical route", json!({ "verb": "a//b:go", "module": "ok.js" })),
            ("bad calls entry", json!({ "verb": "p:a", "module": "ok.js", "calls": ["!!"] })),
            ("dotdot calls entry", json!({ "verb": "p:a", "module": "ok.js", "calls": ["p/../q:x"] })),
            ("bad verb name in calls", json!({ "verb": "p:a", "module": "ok.js", "calls": ["p:Bad-name"] })),
            ("empty calls entry", json!({ "verb": "p:a", "module": "ok.js", "calls": [""] })),
            ("bad produces", json!({ "verb": "p:a", "module": "ok.js", "produces": "not a media type" })),
            ("owner member", json!({ "object": "p/o", "members": { "$owner": "alice" } })),
            ("reserved member", json!({ "object": "p/o", "members": { "$provenance": {} } })),
            ("null member", json!({ "object": "p/o", "members": { "k": null } })),
            ("member in both", json!({ "object": "p/o", "members": { "t": 1 }, "text": { "t": "t.txt" } })),
            ("reserved text member", json!({ "object": "p/o", "text": { "$x": "t.txt" } })),
            ("@ path", json!({ "object": "@shared/x" })),
            ("colon path", json!({ "object": "p/a:b" })),
            ("control path", json!({ "object": "p/a\u{7}b" })),
            ("root path", json!({ "object": "" })),
            ("absolute module", json!({ "verb": "p:a", "module": "/etc/hostname" })),
            ("dotdot module", json!({ "verb": "p:a", "module": "../ok.js" })),
            ("directory module", json!({ "verb": "p:a", "module": "." })),
        ] {
            assert!(!entry_plans(e), "{what} must be refused");
        }
    }

    /// `exec` holds what a verb policy write over HTTP accepts (`PUT :policy`), which refuses `prop:`: a verb policy has
    /// no instance to resolve it against.
    #[test]
    fn exec_refuses_a_prop_matcher_as_a_verb_policy_write_does() {
        let e = refused_entry(json!({ "verb": "p:a", "module": "ok.js", "exec": "prop:owner" }));
        assert!(e.contains("exec"), "{e}");
    }

    #[test]
    fn text_members_are_bounded_together_not_only_one_by_one() {
        let half = vec![b'x'; crate::wasm_exec::MAX_OBJECT_BYTES / 2 + 1];
        let e = refused(
            &manifest(vec![json!({ "object": "tot/o", "text": { "a": "a.txt", "b": "b.txt" } })]),
            &[("a.txt", &half), ("b.txt", &half)],
        );
        assert!(e.contains("would hold"), "{e}");
        let small = vec![b'x'; crate::wasm_exec::MAX_OBJECT_BYTES / 4];
        let d = dir_with(
            &manifest(vec![json!({ "object": "tot/o", "text": { "a": "a.txt", "b": "b.txt" } })]),
            &[("a.txt", &small), ("b.txt", &small)],
        );
        assert!(plan_of(&d).is_ok());
    }

    #[test]
    fn manifest_shape_is_strict() {
        for (what, text) in [
            ("invalid JSON", "{ not json".to_string()),
            ("duplicate key", r#"{"restact_seed":1,"restact_seed":1,"entries":[]}"#.to_string()),
            ("unknown top-level field", r#"{"restact_seed":1,"entries":[],"x":1}"#.to_string()),
            ("version 2", r#"{"restact_seed":2,"entries":[]}"#.to_string()),
            ("version as a string", r#"{"restact_seed":"1","entries":[]}"#.to_string()),
            ("no version", r#"{"entries":[]}"#.to_string()),
            ("not an object", "[]".to_string()),
            (
                "too many entries",
                manifest((0..=MAX_ENTRIES).map(|i| json!({ "object": format!("many/o{i}") })).collect()),
            ),
            (
                "integer past 2^53",
                r#"{"restact_seed":1,"entries":[{"object":"p/o","members":{"n":9007199254740993}}]}"#.to_string(),
            ),
            (
                "RawValue key",
                r#"{"restact_seed":1,"entries":[{"object":"p/o","members":{"$serde_json::private::RawValue":"x"}}]}"#
                    .to_string(),
            ),
            ("over 1 MiB", format!(r#"{{"restact_seed":1,"entries":[],"pad":"{}"}}"#, "x".repeat(MAX_MANIFEST_BYTES))),
        ] {
            let d = dir_with(&text, &[]);
            assert!(plan_of(&d).is_err(), "{what} must be refused");
        }
        let d = tempfile::tempdir().unwrap();
        assert!(plan_of(&d).err().unwrap().to_string().contains("no restact-seed.json"));
    }

    #[test]
    fn duplicates_are_refused_across_directories() {
        let a = dir_with(
            &manifest(vec![json!({ "verb": "d/{id}:x", "module": "ok.js" }), json!({ "object": "d/o" })]),
            &[("ok.js", b"x")],
        );
        let b = dir_with(&manifest(vec![json!({ "verb": "d/{name}:x", "module": "ok.js" })]), &[("ok.js", b"x")]);
        let c = dir_with(&manifest(vec![json!({ "object": "d/o" })]), &[]);
        let canon = |d: &tempfile::TempDir| std::fs::canonicalize(d.path()).unwrap();
        let e = plan(&rules(), &[canon(&a), canon(&b)]).err().unwrap().to_string();
        assert!(e.contains("declared twice"), "a route in another spelling is the same route: {e}");
        let e = plan(&rules(), &[canon(&a), canon(&c)]).err().unwrap().to_string();
        assert!(e.contains("declared twice"), "{e}");
    }

    #[test]
    fn the_secrets_mount_is_refused_for_objects_and_anchors() {
        let r = WriteRules::for_tests(ObjectBinding::Implicit, Some("vault/{name}"));
        for (e, want) in [
            (json!({ "object": "vault/a", "members": { "value": "x" } }), "secrets mount"),
            (json!({ "object": "vault/a/child" }), "secrets mount"),
            (json!({ "verb": "vault/a:go", "module": "ok.js" }), "secrets mount"),
        ] {
            let d = dir_with(&manifest(vec![e]), &[("ok.js", b"x")]);
            let err = plan(&r, &[std::fs::canonicalize(d.path()).unwrap()]).err().unwrap().to_string();
            assert!(err.contains(want), "{err}");
        }
        let d = dir_with(&manifest(vec![json!({ "object": "novault/a" }), json!({ "object": "vault" })]), &[]);
        assert!(
            plan(&r, &[std::fs::canonicalize(d.path()).unwrap()]).is_ok(),
            "outside the mount, and the mount's parent, are fine"
        );
    }

    #[test]
    fn size_caps_are_per_media_type() {
        let big_js = vec![b'x'; crate::wasm_exec::MAX_SOURCE_BYTES + 1];
        let e = refused(&manifest(vec![json!({ "verb": "cap:a", "module": "big.js" })]), &[("big.js", &big_js)]);
        assert!(e.contains("larger than"), "{e}");
        let at_cap = vec![b'x'; crate::wasm_exec::MAX_SOURCE_BYTES];
        let d = dir_with(&manifest(vec![json!({ "verb": "cap:a", "module": "big.js" })]), &[("big.js", &at_cap)]);
        assert!(plan_of(&d).is_ok());
        let big_text = vec![b'x'; crate::wasm_exec::MAX_OBJECT_BYTES + 1];
        let e = refused(
            &manifest(vec![json!({ "object": "cap/o", "text": { "b": "big.txt" } })]),
            &[("big.txt", &big_text)],
        );
        assert!(e.contains("larger than"), "{e}");
    }

    #[test]
    fn an_optional_entry_with_an_absent_file_is_skipped_but_a_malformed_one_is_not() {
        let m = manifest(vec![
            json!({ "verb": "opt:a", "module": "nope.js", "optional": true }),
            json!({ "object": "opt/o", "text": { "b": "nope.txt" }, "optional": true }),
            json!({ "object": "opt/ok" }),
        ]);
        let d = dir_with(&m, &[]);
        let p = plan_of(&d).unwrap();
        assert!(matches!(p.dirs[0].entries[0].body, Body::Skipped(_)));
        assert!(matches!(p.dirs[0].entries[1].body, Body::Skipped(_)));
        assert!(matches!(p.dirs[0].entries[2].body, Body::Object(_)));
        assert!(p.seeds(ObjectBinding::Implicit).verbs.is_empty());
        let m = manifest(vec![json!({ "verb": "opt:a", "module": "nope.js", "optional": true, "kind": "widget" })]);
        assert!(plan_of(&dir_with(&m, &[])).is_err());
        let m = manifest(vec![json!({ "verb": "opt:a", "module": "../nope.js", "optional": true })]);
        assert!(plan_of(&dir_with(&m, &[])).is_err());
        let m = manifest(vec![json!({ "object": "opt/o", "text": { "b": "." }, "optional": true })]);
        assert!(plan_of(&dir_with(&m, &[])).is_err(), "a path that is never a file is no absence");
    }

    fn each_confine(check: impl Fn(Confine)) {
        check(Confine::Beneath);
        check(Confine::Canonical);
    }

    #[test]
    fn symlinks_inside_the_root_resolve_and_those_leaving_it_do_not() {
        each_confine(|confine| {
            let outside = tempfile::tempdir().unwrap();
            std::fs::write(outside.path().join("secret"), "s").unwrap();
            let d = dir_with("{}", &[("real/body.txt", b"inside"), ("..2026_x/cm.txt", b"configmap")]);
            let p = d.path();
            std::os::unix::fs::symlink("real/body.txt", p.join("link.txt")).unwrap();
            std::os::unix::fs::symlink("..2026_x", p.join("..data")).unwrap();
            std::os::unix::fs::symlink("..data/cm.txt", p.join("cm.txt")).unwrap();
            std::os::unix::fs::symlink(outside.path().join("secret"), p.join("abs")).unwrap();
            std::os::unix::fs::symlink("../", p.join("up")).unwrap();
            std::os::unix::fs::symlink("/etc/hostname", p.join("etc")).unwrap();
            let root = Root::open_with(p, confine).unwrap();
            assert_eq!(root.read("link.txt", 100).unwrap(), b"inside", "{confine:?}");
            assert_eq!(root.read("cm.txt", 100).unwrap(), b"configmap", "{confine:?}");
            for esc in ["abs", "etc", "up/secret"] {
                assert!(
                    matches!(root.read(esc, 100), Err(ReadFailure::Refused(_)) | Err(ReadFailure::Missing)),
                    "{confine:?} {esc}"
                );
            }
            assert!(root.read("abs", 100).is_err(), "{confine:?}");
            // A '..' symlink to a file that exists outside the root: refused, not merely absent.
            let via_parent = format!("up/{}/secret", outside.path().file_name().unwrap().to_string_lossy());
            assert!(matches!(root.read(&via_parent, 100), Err(ReadFailure::Refused(_))), "{confine:?} {via_parent}");
            assert_eq!(root.read("absent", 100), Err(ReadFailure::Missing), "{confine:?}");
            assert_eq!(root.read("real/body.txt", 3), Err(ReadFailure::TooLarge(3)), "{confine:?}");
            assert!(
                matches!(root.read("real", 100), Err(ReadFailure::Refused(_))),
                "a directory is not read, {confine:?}"
            );
            assert!(matches!(root.read("../x", 100), Err(ReadFailure::Refused(_))), "{confine:?}");
        });
    }

    #[test]
    fn a_fifo_is_refused_without_blocking() {
        each_confine(|confine| {
            let d = dir_with("{}", &[]);
            let fifo = d.path().join("pipe");
            assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
            let root = Root::open_with(d.path(), confine).unwrap();
            let t0 = std::time::Instant::now();
            assert!(matches!(root.read("pipe", 100), Err(ReadFailure::Refused(_))), "{confine:?}");
            assert!(t0.elapsed() < std::time::Duration::from_secs(5), "{confine:?}");
        });
    }
}
