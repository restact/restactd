//! In-memory verb registry (Phase 1 spike, hardened in Phase 4 Milestone A).
//!
//! A verb is DEFINED on an object-path (e.g. `docs/{id}`) under a verb name
//! (e.g. `wordCount`). Resolution walks up the path hierarchy per the draft
//! §Verb Resolution: invoking `docs/123:wordCount` searches `docs/123`, then
//! `docs`, then the root, and uses the first definition found. A definition
//! path segment may be a wildcard (`{id}`) that matches any single concrete
//! segment, giving bound-verb pattern matching.

use std::collections::HashSet;
use std::sync::{Arc, RwLock};

use wasmtime::component::Component;
use wasmtime::Module;

use crate::policy::{Policy, PropertyDef};
use crate::wasm_exec::{Limits, VerbKind};

/// A verb's executable form. The host runs two shapes of wasm:
///   * `Component` — a wasip2 component implementing the `plugin`/`plugin-compose`
///     world (the native form; `cargo-component` guests, composition-capable);
///   * `Module` — a plain core module implementing the tiny `restact` byte ABI
///     (e.g. browser-compiled AssemblyScript; leaf-only, no composition).
/// Both run under the same Store-level fuel/epoch/memory limits.
pub enum VerbCode {
    Component(Component),
    Module(Module),
}

/// One segment of a verb's definition path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Seg {
    /// A literal object-name segment.
    Lit(String),
    /// A `{id}` wildcard matching any single concrete segment.
    Wild,
}

/// A deployed verb.
pub struct DeployedVerb {
    pub code: VerbCode,
    /// Content hash: the InstancePre cache key (and the content-addressed
    /// store key). Identical components share one InstancePre.
    pub sha256: String,
    /// Invocation taxonomy: a function (GET) or an action (POST).
    pub kind: VerbKind,
    pub limits: Limits,
    /// Interface ids the component imports (the capability manifest).
    pub imports: Vec<String>,
    /// Verb ids this verb is permitted to invoke via `compose.invoke`.
    pub allowed_calls: HashSet<String>,
    /// Authorization policy (MOO subset; ADR-0017).
    pub policy: Policy,
    /// Whether the host GRANTS the compose capability (⊆ declared; E-3).
    pub granted_compose: bool,
    /// The source language the verb was authored in (MIME; ADR-0010), e.g.
    /// `application/wasm` or `text/x-assemblyscript`. Surfaced in discovery.
    pub source_media_type: String,
    /// Declared data properties on this verb's object (ADR-0020). Empty = none.
    pub data_properties: Vec<PropertyDef>,
}

/// What a verb binds to (draft addressing forms), derived from its definition
/// path: a single `entity` (path ends in a `{id}` wildcard), a `collection`
/// (a literal object-path), or `unbound` (the service root).
#[derive(Clone, Copy, Debug)]
pub enum Binding {
    Entity,
    Collection,
    Unbound,
}

impl Binding {
    pub fn as_str(self) -> &'static str {
        match self {
            Binding::Entity => "entity",
            Binding::Collection => "collection",
            Binding::Unbound => "unbound",
        }
    }
}

/// A read-only view of a deployed verb, for the discovery document.
pub struct VerbInfo {
    pub route: String,
    pub name: String,
    pub kind: VerbKind,
    pub binding: Binding,
    pub imports: Vec<String>,
    pub allowed_calls: Vec<String>,
    pub limits: Limits,
    pub source_media_type: String,
    pub data_properties: Vec<PropertyDef>,
}

struct Entry {
    /// The object-path the verb is DEFINED on, as a segment pattern.
    path: Vec<Seg>,
    verb: String,
    dv: Arc<DeployedVerb>,
}

/// Thread-safe registry of verb definitions.
#[derive(Default)]
pub struct Registry {
    inner: RwLock<Vec<Entry>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Deploy `verb` defined on object-path `object_path` (e.g. `docs/{id}`,
    /// `demo`, or `""` for an unbound verb at the service root). Replaces an
    /// existing identical `(path, verb)` definition.
    pub fn insert(&self, object_path: &str, verb: &str, dv: DeployedVerb) {
        let path = parse_pattern(object_path);
        let verb = verb.to_string();
        let mut w = self.inner.write().unwrap();
        w.retain(|e| !(e.verb == verb && e.path == path));
        w.push(Entry { path, verb, dv: Arc::new(dv) });
    }

    /// Resolve a verb invoked on the CONCRETE object-path `object_path`, walking
    /// up the hierarchy (target object → ancestors → root); first match wins.
    /// `object_path` is `""` for an unbound verb, which resolves only at root.
    pub fn resolve(&self, object_path: &str, verb: &str) -> Option<Arc<DeployedVerb>> {
        let concrete = split_segments(object_path);
        let r = self.inner.read().unwrap();
        // Most specific (full path) first, down to the root (empty prefix).
        for anc_len in (0..=concrete.len()).rev() {
            let anc = &concrete[..anc_len];
            for e in r.iter() {
                if e.verb == verb && pattern_matches(&e.path, anc) {
                    return Some(e.dv.clone());
                }
            }
        }
        None
    }

    /// Like `resolve`, but also returns the DEFINITION path the verb matched on
    /// (the pattern, e.g. `counters/{id}` or `site`). This is the object a
    /// `shared` data property's single value is stored against (ADR-0020).
    pub fn resolve_def(&self, object_path: &str, verb: &str) -> Option<(Arc<DeployedVerb>, String)> {
        let concrete = split_segments(object_path);
        let r = self.inner.read().unwrap();
        for anc_len in (0..=concrete.len()).rev() {
            let anc = &concrete[..anc_len];
            for e in r.iter() {
                if e.verb == verb && pattern_matches(&e.path, anc) {
                    return Some((e.dv.clone(), render_path(&e.path)));
                }
            }
        }
        None
    }

    /// Remove the EXACT `(object-path, verb)` definition (no ancestor walk).
    /// Returns true if an entry was removed. The object-path is matched
    /// literally (a concrete path becomes a literal pattern).
    pub fn remove_exact(&self, object_path: &str, verb: &str) -> bool {
        let path = parse_pattern(object_path);
        let mut w = self.inner.write().unwrap();
        let before = w.len();
        w.retain(|e| !(e.verb == verb && e.path == path));
        w.len() != before
    }

    /// Build a descriptor for a single resolved verb (for the `meta` property).
    pub fn info(&self, object_path: &str, verb: &str) -> Option<VerbInfo> {
        let concrete = split_segments(object_path);
        let r = self.inner.read().unwrap();
        for anc_len in (0..=concrete.len()).rev() {
            let anc = &concrete[..anc_len];
            for e in r.iter() {
                if e.verb == verb && pattern_matches(&e.path, anc) {
                    let mut calls: Vec<String> = e.dv.allowed_calls.iter().cloned().collect();
                    calls.sort();
                    return Some(VerbInfo {
                        route: render_route(&e.path, &e.verb),
                        name: e.verb.clone(),
                        kind: e.dv.kind,
                        binding: binding_of(&e.path),
                        imports: e.dv.imports.clone(),
                        allowed_calls: calls,
                        limits: e.dv.limits,
                        source_media_type: e.dv.source_media_type.clone(),
                        data_properties: e.dv.data_properties.clone(),
                    });
                }
            }
        }
        None
    }

    /// Verb descriptors for the discovery document, sorted by route.
    pub fn descriptors(&self) -> Vec<VerbInfo> {
        let mut v: Vec<VerbInfo> = self
            .inner
            .read()
            .unwrap()
            .iter()
            .map(|e| {
                let mut calls: Vec<String> = e.dv.allowed_calls.iter().cloned().collect();
                calls.sort();
                VerbInfo {
                    route: render_route(&e.path, &e.verb),
                    name: e.verb.clone(),
                    kind: e.dv.kind,
                    binding: binding_of(&e.path),
                    imports: e.dv.imports.clone(),
                    allowed_calls: calls,
                    limits: e.dv.limits,
                    source_media_type: e.dv.source_media_type.clone(),
                    data_properties: e.dv.data_properties.clone(),
                }
            })
            .collect();
        v.sort_by(|a, b| a.route.cmp(&b.route));
        v
    }
}

fn binding_of(path: &[Seg]) -> Binding {
    match path.last() {
        None => Binding::Unbound,
        Some(Seg::Wild) => Binding::Entity,
        Some(Seg::Lit(_)) => Binding::Collection,
    }
}

/// Split an object-path into non-empty segments. `""` → no segments (root).
fn split_segments(path: &str) -> Vec<&str> {
    path.split('/').filter(|s| !s.is_empty()).collect()
}

fn parse_pattern(path: &str) -> Vec<Seg> {
    split_segments(path)
        .into_iter()
        .map(|s| {
            if s.starts_with('{') && s.ends_with('}') {
                Seg::Wild
            } else {
                Seg::Lit(s.to_string())
            }
        })
        .collect()
}

fn pattern_matches(pattern: &[Seg], concrete: &[&str]) -> bool {
    pattern.len() == concrete.len()
        && pattern.iter().zip(concrete).all(|(p, c)| match p {
            Seg::Lit(l) => l == c,
            Seg::Wild => true,
        })
}

fn render_route(path: &[Seg], verb: &str) -> String {
    format!("{}:{}", render_path(path), verb)
}

/// Render just the object-path of a definition pattern (`{id}` for wildcards).
fn render_path(path: &[Seg]) -> String {
    let segs: Vec<String> = path
        .iter()
        .map(|s| match s {
            Seg::Lit(l) => l.clone(),
            Seg::Wild => "{id}".to_string(),
        })
        .collect();
    segs.join("/")
}
