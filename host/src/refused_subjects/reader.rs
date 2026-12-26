//! The server's reader of the list (ADR-0225 D3): once before it listens, then every two seconds, on a thread of
//! its own so that request load cannot delay a refusal. Only the server process runs it.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use super::{file, Refused};

const EVERY: Duration = Duration::from_secs(2);
const ERROR_EVERY: Duration = Duration::from_secs(30);

/// Where this server's list is.
pub(crate) enum Source {
    File(PathBuf),
    #[cfg(feature = "postgres")]
    Postgres(String),
}

/// The list's place for a server on these settings; `None` for an in-memory host, which has no list.
pub(crate) fn source(pg_url: Option<&str>, data_dir: Option<&str>) -> Option<Source> {
    match (pg_url, data_dir) {
        #[cfg(feature = "postgres")]
        (Some(url), _) => Some(Source::Postgres(url.to_string())),
        (_, Some(dir)) => Some(Source::File(file::path(Path::new(dir)))),
        _ => None,
    }
}

enum Reader {
    File {
        path: PathBuf,
        /// The bytes of the last good read; `None` while no file has been seen.
        last: Option<Vec<u8>>,
    },
    #[cfg(feature = "postgres")]
    Postgres { table: Box<crate::pg::refused::Reader>, runtime: tokio::runtime::Runtime },
}

impl Reader {
    fn open(source: Source) -> Result<Self, String> {
        match source {
            Source::File(path) => Ok(Self::File { path, last: None }),
            #[cfg(feature = "postgres")]
            Source::Postgres(url) => {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("cannot read the refused_subjects table: {e}"))?;
                Ok(Self::Postgres { table: Box::new(crate::pg::refused::Reader::new(&url)?), runtime })
            }
        }
    }

    /// The names now; `None` when they are those of the last read. An error changes nothing.
    fn read(&mut self) -> Result<Option<Refused>, String> {
        match self {
            Self::File { path, last } => read_file(path, last),
            #[cfg(feature = "postgres")]
            Self::Postgres { table, runtime } => {
                runtime.block_on(table.read()).map(|names| Some(Refused::from_names(names)))
            }
        }
    }
}

/// A file that was there and is gone is a failed read; one that was never there refuses nobody.
fn read_file(path: &Path, last: &mut Option<Vec<u8>>) -> Result<Option<Refused>, String> {
    match file::read_bytes(path)? {
        None if last.is_some() => Err(format!("{} has disappeared", path.display())),
        None => Ok(Some(Refused::default())),
        Some(bytes) if last.as_ref() == Some(&bytes) => Ok(None),
        Some(bytes) => {
            let list = file::parse(path, &bytes)?;
            *last = Some(bytes);
            Ok(Some(list.snapshot()))
        }
    }
}

/// Stops the reader when dropped.
pub(crate) struct Watching {
    _stop: mpsc::Sender<()>,
}

/// Read the list, then keep reading it. The error is a list that cannot be read at start, and names it.
pub(crate) async fn start(source: Source) -> Result<Watching, String> {
    let (first_sender, first) = oneshot::channel();
    let (stop, stopped) = mpsc::channel();
    std::thread::Builder::new()
        .name("restact-refused".to_string())
        .spawn(move || run(source, first_sender, &stopped))
        .map_err(|e| format!("cannot start the reader of the refused subjects: {e}"))?;
    first.await.map_err(|_| "the reader of the refused subjects ended before its first read".to_string())??;
    Ok(Watching { _stop: stop })
}

/// Says that no further change to the list is read, when the reader's thread ends by a panic.
struct Ended;

impl Drop for Ended {
    fn drop(&mut self) {
        if std::thread::panicking() {
            tracing::error!(
                target: crate::telemetry::facade::TARGET_AUTH,
                "the reader of the refused subjects stopped, so the last list read stays until a restart"
            );
        }
    }
}

fn run(source: Source, first: oneshot::Sender<Result<(), String>>, stopped: &mpsc::Receiver<()>) {
    let _ended = Ended;
    let read_once = Reader::open(source).and_then(|mut reader| reader.read().map(|names| (reader, names)));
    let mut reader = match read_once {
        Ok((reader, names)) => {
            if let Some(names) = names {
                apply(names);
            }
            // A receiver that is gone means the boot was abandoned; the closed stop channel then ends the loop.
            let _ = first.send(Ok(()));
            reader
        }
        Err(e) => {
            let _ = first.send(Err(e));
            return;
        }
    };
    let mut said = None;
    while let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(EVERY) {
        match reader.read() {
            Ok(Some(names)) => apply(names),
            Ok(None) => {}
            Err(e) => {
                if due(&mut said, Instant::now()) {
                    tracing::error!(
                        target: crate::telemetry::facade::TARGET_AUTH,
                        "cannot read the list of refused subjects, so the last one read stays: {e}"
                    );
                }
            }
        }
    }
}

/// Numbers only, never the names.
fn apply(names: Refused) {
    let (added, removed) = super::publish(names);
    if added > 0 || removed > 0 {
        tracing::info!(
            target: crate::telemetry::facade::TARGET_AUTH,
            "refused subjects: {added} added, {removed} removed"
        );
    }
}

/// The first failure is logged at once, then at most one every 30 seconds.
fn due(said: &mut Option<Instant>, now: Instant) -> bool {
    let due = said.is_none_or(|then| now.duration_since(then) >= ERROR_EVERY);
    if due {
        *said = Some(now);
    }
    due
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refused_subjects::List;

    fn listing(name: &str) -> Vec<u8> {
        let mut list = List::default();
        list.refuse(name, None, 1).unwrap();
        list.to_bytes().unwrap()
    }

    #[test]
    fn a_failed_read_keeps_the_last_list() {
        let dir = tempfile::tempdir().unwrap();
        let path = file::path(dir.path());
        let mut last = None;
        assert_eq!(read_file(&path, &mut last), Ok(Some(Refused::default())), "no file yet");
        std::fs::write(&path, listing("sam")).unwrap();
        assert!(read_file(&path, &mut last).unwrap().unwrap().contains("sam"));
        assert_eq!(read_file(&path, &mut last), Ok(None), "unchanged");
        std::fs::write(&path, b"{").unwrap();
        assert!(read_file(&path, &mut last).is_err(), "damaged");
        std::fs::remove_file(&path).unwrap();
        assert!(read_file(&path, &mut last).is_err(), "disappeared");
        std::fs::write(&path, listing("sam")).unwrap();
        assert_eq!(read_file(&path, &mut last), Ok(None), "back as it was");
    }

    #[test]
    fn an_error_is_said_at_once_and_then_every_30_seconds() {
        let start = Instant::now();
        let mut said = None;
        assert!(due(&mut said, start));
        assert!(!due(&mut said, start + Duration::from_secs(29)));
        assert!(due(&mut said, start + Duration::from_secs(30)));
        assert!(!due(&mut said, start + Duration::from_secs(31)));
    }
}
