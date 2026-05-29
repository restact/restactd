//! In-memory verb registry (Phase 1 spike).
//!
//! Maps a REST/ACT route id (e.g. `demo:run`) to its deployed verb: the
//! compiled component, its content hash, resource limits, and the declared set
//! of other verbs it may call (the deny-by-default composition call graph).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use wasmtime::component::Component;

use crate::wasm_exec::Limits;

/// A deployed verb.
pub struct DeployedVerb {
    pub component: Component,
    pub sha256: String,
    pub limits: Limits,
    /// Verb ids this verb is permitted to invoke via `compose.invoke`.
    pub allowed_calls: HashSet<String>,
}

/// Thread-safe registry of `verb id -> deployed verb`.
#[derive(Default)]
pub struct Registry {
    inner: RwLock<HashMap<String, Arc<DeployedVerb>>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, verb: impl Into<String>, dv: DeployedVerb) {
        self.inner.write().unwrap().insert(verb.into(), Arc::new(dv));
    }

    pub fn get(&self, verb: &str) -> Option<Arc<DeployedVerb>> {
        self.inner.read().unwrap().get(verb).cloned()
    }

    /// `(verb, sha256)` pairs for the discovery manifest.
    pub fn list(&self) -> Vec<(String, String)> {
        let mut v: Vec<_> = self
            .inner
            .read()
            .unwrap()
            .iter()
            .map(|(k, dv)| (k.clone(), dv.sha256.clone()))
            .collect();
        v.sort();
        v
    }
}
