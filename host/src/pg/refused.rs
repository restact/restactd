//! The `refused_subjects` table (ADR-0225 D2): `restactd subject` writes it and the server reads it. The command
//! migrates nothing.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use sqlx::postgres::{PgConnectOptions, PgConnection};
use sqlx::Connection;

use super::{connect_options, to_io, PgBackend, PgStore};
use crate::refused_subjects::{Entry, List, MAX_NAMES};
use crate::store::{sha256_hex, Store};

/// The longest one read of the server takes before its connection is given up.
const READ_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub(crate) enum CommandError {
    /// A URL the server's rules refuse, or a database without the table.
    Config(String),
    /// Another command held the table for the whole wait.
    Busy,
    Full,
    Failed(String),
}

/// What `restactd subject` works on: one lazy connection per pool, and no migrations.
pub(crate) struct Table {
    backend: Arc<PgBackend>,
    url: String,
}

/// Every text returned has the URL's credentials removed.
fn clean(url: &str, e: &dyn std::fmt::Display) -> String {
    crate::telemetry::redact_url_in(&e.to_string(), url).into_owned()
}

pub(crate) fn open(url: &str) -> Result<Table, CommandError> {
    connect_options(url).map_err(|e| CommandError::Config(clean(url, &e)))?;
    let backend = PgBackend::connect_worker(url).map_err(|e| CommandError::Failed(clean(url, &e)))?;
    let table = Table { backend, url: url.to_string() };
    let pool = table.backend.pool();
    let present: bool = table.run(async move {
        sqlx::query_scalar("SELECT to_regclass('refused_subjects') IS NOT NULL").fetch_one(&pool).await.map_err(to_io)
    })?;
    if !present {
        return Err(CommandError::Config(
            "the database has no refused_subjects table; start this version of the server first".to_string(),
        ));
    }
    Ok(table)
}

/// A transaction that holds the table against other writers while readers go on; `None` when another writer kept
/// it for the whole wait.
async fn begin_locked(pool: &sqlx::PgPool) -> io::Result<Option<sqlx::Transaction<'static, sqlx::Postgres>>> {
    let mut tx = pool.begin().await.map_err(to_io)?;
    sqlx::query("SET LOCAL lock_timeout = '10s'").execute(&mut *tx).await.map_err(to_io)?;
    let locked = sqlx::query("LOCK TABLE refused_subjects IN EXCLUSIVE MODE").execute(&mut *tx).await;
    match locked {
        Ok(_) => Ok(Some(tx)),
        // lock_not_available
        Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("55P03") => Ok(None),
        Err(e) => Err(to_io(e)),
    }
}

enum Written {
    Done,
    Busy,
    Full,
}

impl Table {
    fn run<T: Send + 'static>(
        &self,
        work: impl std::future::Future<Output = io::Result<T>> + Send + 'static,
    ) -> Result<T, CommandError> {
        self.backend.block(work).map_err(|e| CommandError::Failed(clean(&self.url, &e)))
    }

    /// The store of the same database, to count what a name owns.
    pub(crate) fn store(&self) -> Arc<dyn Store> {
        Arc::new(PgStore::from_backend_with_object_cap(self.backend.clone(), None))
    }

    pub(crate) fn list(&self) -> Result<List, CommandError> {
        let pool = self.backend.pool();
        let rows: Vec<(String, i64, Option<String>)> = self.run(async move {
            sqlx::query_as("SELECT name, refused_at, note FROM refused_subjects").fetch_all(&pool).await.map_err(to_io)
        })?;
        Ok(List::from_entries(rows.into_iter().map(|(name, since, note)| Entry {
            name,
            since: u64::try_from(since).unwrap_or(0),
            note,
        })))
    }

    /// As [`List::refuse`].
    pub(crate) fn refuse(&self, name: &str, note: Option<&str>, now: u64) -> Result<(), CommandError> {
        let pool = self.backend.pool();
        let (key, name, note) = (sha256_hex(name.as_bytes()), name.to_string(), note.map(str::to_string));
        let now = i64::try_from(now).unwrap_or(i64::MAX);
        let written = self.run(async move {
            let Some(mut tx) = begin_locked(&pool).await? else { return Ok::<_, io::Error>(Written::Busy) };
            let (listed, count): (bool, i64) = sqlx::query_as(
                "SELECT EXISTS (SELECT 1 FROM refused_subjects WHERE name_sha256 = $1), \
                 (SELECT count(*) FROM refused_subjects)",
            )
            .bind(&key)
            .fetch_one(&mut *tx)
            .await
            .map_err(to_io)?;
            if !listed && usize::try_from(count).unwrap_or(usize::MAX) >= MAX_NAMES {
                return Ok(Written::Full);
            }
            sqlx::query(
                "INSERT INTO refused_subjects (name_sha256, name, refused_at, note) \
                 VALUES ($1, $2, $3, NULLIF($4::text, '')) \
                 ON CONFLICT (name_sha256) DO UPDATE SET note = \
                 CASE WHEN $4::text IS NULL THEN refused_subjects.note ELSE EXCLUDED.note END",
            )
            .bind(&key)
            .bind(&name)
            .bind(now)
            .bind(&note)
            .execute(&mut *tx)
            .await
            .map_err(to_io)?;
            tx.commit().await.map_err(to_io)?;
            Ok(Written::Done)
        })?;
        match written {
            Written::Done => Ok(()),
            Written::Busy => Err(CommandError::Busy),
            Written::Full => Err(CommandError::Full),
        }
    }

    /// `false` when the name was not listed.
    pub(crate) fn allow(&self, name: &str) -> Result<bool, CommandError> {
        let pool = self.backend.pool();
        let key = sha256_hex(name.as_bytes());
        let removed = self.run(async move {
            let Some(mut tx) = begin_locked(&pool).await? else { return Ok(None) };
            let done = sqlx::query("DELETE FROM refused_subjects WHERE name_sha256 = $1")
                .bind(&key)
                .execute(&mut *tx)
                .await
                .map_err(to_io)?;
            tx.commit().await.map_err(to_io)?;
            Ok::<_, io::Error>(Some(done.rows_affected() > 0))
        })?;
        removed.ok_or(CommandError::Busy)
    }
}

/// The server's own connection, outside the pools, so that no load on them delays a read. A failed read drops it
/// and the next one connects again.
pub(crate) struct Reader {
    options: PgConnectOptions,
    url: String,
    connection: Option<PgConnection>,
}

impl Reader {
    pub(crate) fn new(url: &str) -> Result<Self, String> {
        let options =
            connect_options(url).map_err(|e| format!("cannot read the refused_subjects table: {}", clean(url, &e)))?;
        Ok(Self { options, url: url.to_string(), connection: None })
    }

    pub(crate) async fn read(&mut self) -> Result<Vec<String>, String> {
        let why = match tokio::time::timeout(READ_WAIT, self.fetch()).await {
            Ok(Ok(names)) => return Ok(names),
            Ok(Err(e)) => clean(&self.url, &e),
            Err(_) => format!("no answer within {} seconds", READ_WAIT.as_secs()),
        };
        Err(format!("cannot read the refused_subjects table: {why}"))
    }

    async fn fetch(&mut self) -> Result<Vec<String>, sqlx::Error> {
        let mut connection = match self.connection.take() {
            Some(c) => c,
            None => PgConnection::connect_with(&self.options).await?,
        };
        let names: Vec<String> =
            sqlx::query_scalar("SELECT name FROM refused_subjects").fetch_all(&mut connection).await?;
        self.connection = Some(connection);
        Ok(names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pg::identity_key_tests::{node, with_scratch};

    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_full_list_takes_no_new_name_and_the_reset_keeps_it() {
        with_scratch("pg_a_full_list_takes_no_new_name_and_the_reset_keeps_it", |u| {
            let store = node(&u);
            let table = open(&u).expect("a migrated database has the table");
            for i in 0..MAX_NAMES {
                table.refuse(&format!("n{i}"), Some("first"), 1).unwrap();
            }
            assert!(matches!(table.refuse("one-too-many", None, 2), Err(CommandError::Full)));
            table.refuse("n0", None, 2).unwrap();
            table.refuse("n1", Some(""), 2).unwrap();
            let list = table.list().unwrap();
            let first = list.get("n0").unwrap();
            assert_eq!((first.since, first.note.as_deref()), (1, Some("first")));
            assert_eq!(list.get("n1").unwrap().note, None);
            assert!(table.allow("n0").unwrap());
            assert!(!table.allow("n0").unwrap());
            table.refuse("one-too-many", None, 3).unwrap();
            store.wipe_all().unwrap();
            assert_eq!(table.list().unwrap().entries().count(), MAX_NAMES, "a reset keeps the list");
        })
        .await;
    }
}
