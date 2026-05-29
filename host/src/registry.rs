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

use crate::wasm_exec::{Limits, VerbKind};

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
    pub component: Component,
    pub sha256: String,
    /// Invocation taxonomy: a function (GET) or an action (POST).
    pub kind: VerbKind,
    pub limits: Limits,
    /// Verb ids this verb is permitted to invoke via `compose.invoke`.
    pub allowed_calls: HashSet<String>,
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

    /// `(route, sha256)` pairs for the discovery manifest.
    pub fn list(&self) -> Vec<(String, String)> {
        let mut v: Vec<_> = self
            .inner
            .read()
            .unwrap()
            .iter()
            .map(|e| (render_route(&e.path, &e.verb), e.dv.sha256.clone()))
            .collect();
        v.sort();
        v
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
    let segs: Vec<String> = path
        .iter()
        .map(|s| match s {
            Seg::Lit(l) => l.clone(),
            Seg::Wild => "{id}".to_string(),
        })
        .collect();
    format!("{}:{}", segs.join("/"), verb)
}
