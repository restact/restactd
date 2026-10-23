//! A verb's deployment history (`GET ROUTE:VERB/history`, feature `verb-history`) and the
//! `rollback --to` target resolver.
//!
//! The document is the server's, so every hash is checked before it can reach a rollback body.

use serde_json::{json, Value};

#[derive(Debug)]
pub enum HistoryError {
    Malformed(String),
}

/// Why a `--to` names no single older version.
#[derive(Debug, PartialEq, Eq)]
pub enum TargetError {
    /// A row number outside the list.
    OutOfRange,
    /// A hash prefix that fits more than one version.
    Ambiguous,
    /// Neither a row number nor a prefix of any listed hash.
    Unknown,
    /// The current version, which is already live.
    Current,
}

/// One superseded deployment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub sha256: String,
    pub source_sha256: Option<String>,
    pub source_media_type: Option<String>,
    pub kind: Option<String>,
    pub deployed_by: Option<String>,
    pub superseded_at_unix: Option<u64>,
}

impl Entry {
    /// The hash a user sees and types: the source hash when the version has one, else its sha256.
    pub fn display_hash(&self) -> &str {
        self.source_sha256.as_deref().unwrap_or(&self.sha256)
    }

    /// The `POST .../rollback` body: the full hash triple and nothing else.
    pub fn rollback_body(&self) -> Value {
        let mut b = serde_json::Map::new();
        b.insert("sha256".into(), json!(self.sha256));
        if let Some(s) = &self.source_sha256 {
            b.insert("sourceSha256".into(), json!(s));
        }
        if let Some(m) = &self.source_media_type {
            b.insert("sourceMediaType".into(), json!(m));
        }
        Value::Object(b)
    }
}

/// The current version and the superseded ones, newest first.
#[derive(Debug, Clone)]
pub struct History {
    pub current_sha256: String,
    pub current_source_sha256: Option<String>,
    pub current_kind: Option<String>,
    pub current_deployed_by: Option<String>,
    pub current_deployed_at_unix: Option<u64>,
    pub entries: Vec<Entry>,
}

fn malformed(m: impl Into<String>) -> HistoryError {
    HistoryError::Malformed(m.into())
}

fn hash(v: &Value, key: &str, required: bool) -> Result<Option<String>, HistoryError> {
    match v.get(key) {
        None | Some(Value::Null) if !required => Ok(None),
        Some(Value::String(s)) if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Ok(Some(s.clone()))
        }
        _ => Err(malformed(format!("{key} is not a 64-digit hex hash"))),
    }
}

/// Free-text fields longer than this are cut with an ellipsis; only hashes are checked strictly.
const MAX_TEXT: usize = 256;

fn text(v: &Value, key: &str) -> Result<Option<String>, HistoryError> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.chars().count() <= MAX_TEXT => Ok(Some(s.clone())),
        Some(Value::String(s)) => {
            let mut t: String = s.chars().take(MAX_TEXT - 1).collect();
            t.push('\u{2026}');
            Ok(Some(t))
        }
        _ => Err(malformed(format!("{key} is not a string"))),
    }
}

fn unix(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(Value::as_u64)
}

impl History {
    pub fn parse(body: &[u8]) -> Result<History, HistoryError> {
        let v: Value = serde_json::from_slice(body).map_err(|_| malformed("not JSON"))?;
        if !v.is_object() {
            return Err(malformed("not a JSON object"));
        }
        let current_sha256 = hash(&v, "sha256", true)?.unwrap_or_default();
        let list = match v.get("history") {
            None | Some(Value::Null) => &[][..],
            Some(Value::Array(a)) => a.as_slice(),
            _ => return Err(malformed("history is not an array")),
        };
        let mut entries = Vec::with_capacity(list.len());
        for e in list {
            if !e.is_object() {
                return Err(malformed("a history entry is not an object"));
            }
            // Sent back in the rollback body, so never truncated.
            if e.get("sourceMediaType")
                .and_then(Value::as_str)
                .is_some_and(|m| m.chars().count() > MAX_TEXT)
            {
                return Err(malformed("sourceMediaType is not a short string"));
            }
            let source_media_type = match text(e, "sourceMediaType")? {
                Some(m) if m.chars().any(char::is_control) => {
                    return Err(malformed("sourceMediaType holds a control character"))
                }
                m => m,
            };
            entries.push(Entry {
                sha256: hash(e, "sha256", true)?.unwrap_or_default(),
                source_sha256: hash(e, "sourceSha256", false)?,
                source_media_type,
                kind: text(e, "kind")?,
                deployed_by: text(e, "deployedBy")?,
                superseded_at_unix: unix(e, "supersededAtUnix"),
            });
        }
        Ok(History {
            current_sha256,
            current_source_sha256: hash(&v, "sourceSha256", false)?,
            current_kind: text(&v, "kind")?,
            current_deployed_by: text(&v, "deployedBy")?,
            current_deployed_at_unix: unix(&v, "codeDeployedAtUnix"),
            entries,
        })
    }

    /// The hash shown for the current version.
    pub fn current_display_hash(&self) -> &str {
        self.current_source_sha256
            .as_deref()
            .unwrap_or(&self.current_sha256)
    }

    /// Resolve `--to`: 1-3 digits is a 1-based row of [`History::entries`]; anything else is a hex
    /// prefix (at least 4 characters, case-insensitive) of a displayed hash.
    pub fn resolve(&self, to: &str) -> Result<&Entry, TargetError> {
        if (1..=3).contains(&to.len()) && to.bytes().all(|b| b.is_ascii_digit()) {
            let n: usize = to.parse().map_err(|_| TargetError::OutOfRange)?;
            return n
                .checked_sub(1)
                .and_then(|i| self.entries.get(i))
                .ok_or(TargetError::OutOfRange);
        }
        if to.len() < 4 || !to.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(TargetError::Unknown);
        }
        let p = to.to_ascii_lowercase();
        let starts = |h: &str| h.to_ascii_lowercase().starts_with(&p);
        let hits: Vec<&Entry> = self
            .entries
            .iter()
            .filter(|e| starts(e.display_hash()))
            .collect();
        let current = starts(self.current_display_hash());
        match (hits.len(), current) {
            (0, false) => Err(TargetError::Unknown),
            (0, true) => Err(TargetError::Current),
            (1, false) => Ok(hits[0]),
            _ => Err(TargetError::Ambiguous),
        }
    }
}
