//! The replay guard's append-only log on a filesystem store (ADR-0161 D21). One file at the
//! data-directory root (beside `store/`, which an isolation worker opens) of fixed-size records, one
//! per accepted identity; a pending claim is never written, so a restart forgets it. Only the parent's
//! `SharedState` build loads, compacts or cleans up the log, never `FsStore::open`, so a worker
//! opening the store leaves it alone.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::webhook_replay::{OwnerTag, ReplayId, ReplayTable};

pub(crate) use crate::store::WEBHOOK_REPLAY_LOG as LOG_FILE;

const RECORD: usize = 32 + 16 + 8 + 1;
const ACCEPTED: u8 = 1;
/// A log shorter than this is never worth rewriting.
const COMPACT_FLOOR: usize = 64;
/// The longest retention: `github`'s 72 hours plus the execution slack.
const MAX_RETENTION_SECS: u64 = 80 * 3600;

pub(crate) struct ReplayLog {
    dir: PathBuf,
    path: PathBuf,
    tmp: PathBuf,
    /// `None` until the first accept: a host that never accepts a webhook never creates the file.
    file: Option<File>,
    /// Records in the file, live or dead.
    records: usize,
    /// An append failed part-way; the next accept rewrites the file before trusting it again.
    dirty: bool,
    /// The last rewrite failed, so the file may lack accepted identities; no new claim is admitted.
    broken: bool,
    /// Makes every write fail, for a test of the blocked state.
    #[cfg(test)]
    pub(crate) fault: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

fn encode(id: &ReplayId, owner: &OwnerTag, retain_until: u64) -> [u8; RECORD] {
    let mut r = [0u8; RECORD];
    r[..32].copy_from_slice(id);
    r[32..48].copy_from_slice(owner);
    r[48..56].copy_from_slice(&retain_until.to_le_bytes());
    r[56] = ACCEPTED;
    r
}

impl ReplayLog {
    /// Remove a leftover `.tmp`, load the unexpired accepted records into `table` and rewrite the file
    /// to hold exactly those. A short last record (a crash mid-append) is ignored.
    pub(crate) fn open(root: &Path, table: &mut ReplayTable, now: u64) -> io::Result<Self> {
        let path = root.join(LOG_FILE);
        let tmp = root.join(format!("{LOG_FILE}.tmp"));
        match std::fs::remove_file(&tmp) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        for rec in bytes.as_chunks::<RECORD>().0 {
            if rec[56] != ACCEPTED {
                continue;
            }
            let retain_until = u64::from_le_bytes(rec[48..56].try_into().map_err(|_| io::Error::other("record"))?);
            // No real identity is kept past the longest retention; a corrupt later value would hold a slot for good.
            if retain_until < now || retain_until > now.saturating_add(MAX_RETENTION_SECS) {
                continue;
            }
            let mut id = [0u8; 32];
            id.copy_from_slice(&rec[..32]);
            let mut owner = [0u8; 16];
            owner.copy_from_slice(&rec[32..48]);
            table.load_accepted(id, owner, retain_until);
        }
        let live = table.accepted_records(now);
        if bytes.is_empty() && live.is_empty() {
            return Ok(Self {
                dir: root.to_path_buf(),
                path,
                tmp,
                file: None,
                records: 0,
                dirty: true,
                broken: false,
                #[cfg(test)]
                fault: Default::default(),
            });
        }
        let file = Some(rewrite(root, &path, &tmp, &live)?);
        Ok(Self {
            dir: root.to_path_buf(),
            path,
            tmp,
            file,
            records: live.len(),
            dirty: false,
            broken: false,
            #[cfg(test)]
            fault: Default::default(),
        })
    }

    /// Append the accepted identity and `fdatasync` before returning; compact when the file is twice its live size.
    pub(crate) fn append_accepted(&mut self, table: &mut ReplayTable, now: u64, id: &ReplayId) -> io::Result<()> {
        let Some((owner, retain_until)) = table.accepted_record(id) else {
            return Ok(());
        };
        #[cfg(test)]
        let injected = self.fault.load(std::sync::atomic::Ordering::SeqCst);
        #[cfg(not(test))]
        let injected = false;
        if let (false, Some(file)) = (self.dirty, self.file.as_mut()) {
            let wrote = if injected {
                Err(io::Error::other("injected write fault"))
            } else {
                file.write_all(&encode(id, &owner, retain_until)).and_then(|()| file.sync_data())
            };
            match wrote {
                Ok(()) => self.records += 1,
                Err(e) => {
                    tracing::error!(target: crate::telemetry::facade::TARGET_STORE, "webhook replay guard: appending to {} failed: {e}", self.path.display());
                    self.dirty = true;
                }
            }
        }
        // A failed append leaves the file untrustworthy; the rewrite holds every live identity, this one included.
        if self.dirty || (self.records >= COMPACT_FLOOR && self.records >= 2 * table.accepted_len(now)) {
            self.compact(table, now)?;
        }
        Ok(())
    }

    /// Whether new claims may be admitted: a log whose last rewrite failed is rewritten first.
    pub(crate) fn recover(&mut self, table: &mut ReplayTable, now: u64) -> bool {
        if !self.broken {
            return true;
        }
        match self.compact(table, now) {
            Ok(()) => true,
            Err(e) => {
                tracing::error!(
                    target: crate::telemetry::facade::TARGET_STORE,
                    "webhook replay guard: {} still cannot be written: {e}; new deliveries are refused",
                    self.path.display()
                );
                false
            }
        }
    }

    fn compact(&mut self, table: &mut ReplayTable, now: u64) -> io::Result<()> {
        let live = table.accepted_records(now);
        #[cfg(test)]
        let result = if self.fault.load(std::sync::atomic::Ordering::SeqCst) {
            Err(io::Error::other("injected write fault"))
        } else {
            rewrite(&self.dir, &self.path, &self.tmp, &live)
        };
        #[cfg(not(test))]
        let result = rewrite(&self.dir, &self.path, &self.tmp, &live);
        match result {
            Ok(f) => {
                self.file = Some(f);
                self.records = live.len();
                self.dirty = false;
                self.broken = false;
                Ok(())
            }
            Err(e) => {
                self.dirty = true;
                self.broken = true;
                Err(e)
            }
        }
    }
}

/// Write `live` to `tmp`, rename it over `path`, fsync the directory, and open the result for append.
fn rewrite(dir: &Path, path: &Path, tmp: &Path, live: &[(ReplayId, OwnerTag, u64)]) -> io::Result<File> {
    let mut buf = Vec::with_capacity(live.len() * RECORD);
    for (id, owner, at) in live {
        buf.extend_from_slice(&encode(id, owner, *at));
    }
    {
        let mut f = File::create(tmp)?;
        f.write_all(&buf)?;
        f.sync_all()?;
    }
    std::fs::rename(tmp, path)?;
    crate::store::sync_dir(dir)?;
    OpenOptions::new().append(true).open(path)
}
