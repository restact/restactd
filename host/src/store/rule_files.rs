//! The rules read last from state files, so that many reads below one folder do not each parse its whole record. A rule
//! is used again only while the path still names the file it was read from. The entry keeps that file open, so its
//! inode cannot name another file, and every write of a state file puts a new file in its place (`write_atomic`).

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Mutex;

use super::Attrs;
use crate::sync::LockExt;

/// Each entry holds an open file.
pub(super) const MAX_HELD: usize = 64;
/// A longer rule, one that names a long member list, is read each time.
const MAX_RULE_BYTES: usize = 64 * 1024;

#[derive(Default)]
pub(super) struct RuleFiles(Mutex<Held>);

#[derive(Default)]
struct Held {
    uses: u64,
    /// By object path.
    entries: HashMap<String, Entry>,
}

struct Entry {
    /// Only held open.
    _file: fs::File,
    stamp: Stamp,
    rule: Attrs,
    used: u64,
}

/// The file, and what a change in place would move.
#[derive(PartialEq, Eq, Clone, Copy)]
struct Stamp {
    file: (u64, u64),
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Stamp {
    fn of(m: &fs::Metadata) -> Self {
        Self {
            file: (m.dev(), m.ino()),
            len: m.len(),
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
        }
    }
}

impl RuleFiles {
    /// The rule in `state`, the state file of the object at `path`; empty where there is no file. `parse` reads it
    /// from the file's bytes, and its error is never held.
    pub(super) fn read(
        &self,
        path: &str,
        state: &Path,
        parse: impl FnOnce(&[u8]) -> io::Result<Attrs>,
    ) -> io::Result<Attrs> {
        let stamp = match fs::metadata(state) {
            Ok(m) => Stamp::of(&m),
            Err(e) => return self.absent(path, e),
        };
        if let Some(rule) = self.held(path, stamp) {
            return Ok(rule);
        }
        let mut file = match fs::File::open(state) {
            Ok(file) => file,
            Err(e) => return self.absent(path, e),
        };
        let stamp = Stamp::of(&file.metadata()?);
        let mut data = Vec::with_capacity(usize::try_from(stamp.len).unwrap_or(0));
        file.read_to_end(&mut data)?;
        let rule = parse(&data)?;
        if Stamp::of(&file.metadata()?) == stamp && super::row_parsed_size(&rule) <= MAX_RULE_BYTES {
            self.keep(path, Entry { _file: file, stamp, rule: rule.clone(), used: 0 });
        } else {
            self.forget(path);
        }
        Ok(rule)
    }

    fn absent(&self, path: &str, e: io::Error) -> io::Result<Attrs> {
        self.forget(path);
        if e.kind() == io::ErrorKind::NotFound {
            Ok(Attrs::new())
        } else {
            Err(e)
        }
    }

    fn held(&self, path: &str, stamp: Stamp) -> Option<Attrs> {
        let mut held = self.0.lock_safe();
        held.uses += 1;
        let now = held.uses;
        let entry = held.entries.get_mut(path).filter(|e| e.stamp == stamp)?;
        entry.used = now;
        Some(entry.rule.clone())
    }

    fn keep(&self, path: &str, mut entry: Entry) {
        let mut held = self.0.lock_safe();
        held.uses += 1;
        entry.used = held.uses;
        if held.entries.len() >= MAX_HELD && !held.entries.contains_key(path) {
            let oldest = held.entries.iter().min_by_key(|(_, e)| e.used).map(|(p, _)| p.clone());
            if let Some(oldest) = oldest {
                held.entries.remove(&oldest);
            }
        }
        held.entries.insert(path.to_string(), entry);
    }

    fn forget(&self, path: &str) {
        self.0.lock_safe().entries.remove(path);
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.0.lock_safe().entries.len()
    }
}
