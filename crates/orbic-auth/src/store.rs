//! Sessions in the app's database (`docs/03-adapters-and-pipeline.md` §2,
//! DB 세션 저장소).

use std::time::Duration;

use hyve::api::BoxFuture;
use hyve::{HyveError, HyveResult};
use orbic_cache::{SessionBackend, SessionWrite, StoredSession};
use orbic_db::{Bind, Db, Dialect, Sql, Tx, bind};

/// Sessions in PostgreSQL or SQLite, which outlive the server and are shared
/// by the servers on one database:
///
/// ```ignore
/// let cache = Cache::in_memory().with_sessions(DbSessions::new(&db).await?);
/// ```
///
/// Every request behind an `AuthGuard` reads its session from the database,
/// so a revocation applies to the next request on every server. Idempotency
/// keys and `RateLimit` stay in the [`Cache`](orbic_cache::Cache) itself, so
/// this alone does not make an app ready for several replicas.
///
/// Sign in, refresh and sign out after a [`Db::tx`] of the handler has ended,
/// not inside it: they use a connection of their own, so they do not roll back
/// with it, and SQLite, which has one writer, makes them wait for the handler
/// that is waiting for them until they fail.
#[derive(Clone)]
pub struct DbSessions {
    db: Db,
    sql: &'static Statements,
}

impl std::fmt::Debug for DbSessions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DbSessions({:?})", self.db)
    }
}

orbic_db::projection!(Row, "orbic_sessions", value: Vec<u8>, family: String, left_millis: i64);
orbic_db::projection!(Probe, "orbic_sessions", key: String, family: String, value: Vec<u8>, expires_at: i64);

/// Servers starting at once create the table one after another.
const DDL_LOCK: i64 = 0x6f72_6269_635f_7365;

const PROBE: &str = "SELECT key, family, value, expires_at FROM orbic_sessions WHERE 1 = 0";

struct Statements {
    create: &'static str,
    read: &'static str,
    put: &'static str,
    /// Replaces one record if it is live and still holds the expected bytes.
    swap: &'static str,
    renew: &'static str,
    /// Revokes the family of a live record.
    revoke_replayed: &'static str,
    /// Removes expired rows. Each sign-in runs it and adds two rows at most,
    /// so they do not pile up.
    sweep: &'static str,
}

/// The two databases differ in the type of bytes and in reading their clock,
/// which decides what has expired: servers' clocks may disagree.
/// `$skip_locked` keeps sweeps from waiting for each other.
macro_rules! statements {
    ($bytes:literal, $now:literal, $skip_locked:literal) => {
        Statements {
            create: concat!(
                "CREATE TABLE IF NOT EXISTS orbic_sessions (key TEXT PRIMARY KEY,
                 family TEXT NOT NULL, value ", $bytes, " NOT NULL, expires_at BIGINT NOT NULL);
                 CREATE INDEX IF NOT EXISTS orbic_sessions_family ON orbic_sessions (family);
                 CREATE INDEX IF NOT EXISTS orbic_sessions_expires_at ON orbic_sessions (expires_at);"
            ),
            read: concat!(
                "SELECT value, family, expires_at - ", $now, " AS left_millis FROM orbic_sessions
                 WHERE key = $1 AND expires_at > ", $now
            ),
            put: concat!(
                "INSERT INTO orbic_sessions (key, family, value, expires_at)
                 VALUES ($1, $2, $3, ", $now, " + $4)
                 ON CONFLICT (key) DO UPDATE SET family = excluded.family,
                 value = excluded.value, expires_at = excluded.expires_at"
            ),
            swap: concat!(
                "UPDATE orbic_sessions SET value = $1, expires_at = ", $now, " + $2
                 WHERE key = $3 AND family = $4 AND value = $5 AND expires_at > ", $now
            ),
            renew: concat!(
                "UPDATE orbic_sessions SET expires_at = ", $now, " + $1
                 WHERE key = $2 AND family = $3 AND expires_at > ", $now
            ),
            revoke_replayed: concat!(
                "DELETE FROM orbic_sessions WHERE family = $1 AND EXISTS
                 (SELECT 1 FROM orbic_sessions WHERE key = $2 AND family = $1
                  AND expires_at > ", $now, ")"
            ),
            sweep: concat!(
                "DELETE FROM orbic_sessions WHERE key IN
                 (SELECT key FROM orbic_sessions WHERE expires_at <= ", $now,
                " ORDER BY expires_at LIMIT 100", $skip_locked, ")"
            ),
        }
    };
}

// `statement_timestamp()` rather than `clock_timestamp()`: it is stable, so
// the sweep can use the index.
static POSTGRES: Statements = statements!(
    "BYTEA",
    "CAST(FLOOR(EXTRACT(EPOCH FROM statement_timestamp()) * 1000) AS BIGINT)",
    " FOR UPDATE SKIP LOCKED"
);
static SQLITE: Statements = statements!("BLOB", "CAST(unixepoch('subsec') * 1000 AS INTEGER)", "");

const REVOKE: &str = "DELETE FROM orbic_sessions WHERE family = $1";

fn query<M>(sql: &'static str, binds: Vec<Bind>) -> Sql<M> {
    Sql::new(sql, &["sqlite", "postgres"], &[], binds)
}

fn millis(ttl: Duration) -> i64 {
    // A century is as good as forever, and cannot overflow the column.
    const MAX: u128 = 100 * 365 * 24 * 60 * 60 * 1000;
    ttl.as_millis().min(MAX) as i64
}

impl DbSessions {
    /// Keeps sessions in `db`, in the table `orbic_sessions`. Creates it when
    /// it is missing; when it is there, no privilege to create is needed.
    pub async fn new(db: &Db) -> HyveResult<Self> {
        let sql = match db.dialect() {
            Dialect::Postgres => &POSTGRES,
            Dialect::Sqlite => &SQLITE,
        };
        let probe = || query::<Probe>(PROBE, vec![]).fetch_all(db);
        if probe().await.is_err() {
            db.tx(|tx| async move {
                lock(db, &tx, DDL_LOCK).await?;
                tx.execute_script(sql.create).await
            })
            .await?;
            probe().await?;
        }
        Ok(DbSessions {
            db: db.clone(),
            sql,
        })
    }

    async fn put(&self, tx: &Tx, family: &str, record: &SessionWrite) -> HyveResult<()> {
        let binds = vec![
            bind(&record.key),
            bind(&family.to_owned()),
            bind(&record.value),
            bind(&millis(record.ttl)),
        ];
        query::<()>(self.sql.put, binds).execute(tx).await.map(drop)
    }

    /// A sign-in.
    async fn create(&self, family: &str, records: &[SessionWrite]) -> HyveResult<()> {
        self.db
            .tx(|tx| async move {
                for record in records {
                    self.put(&tx, family, record).await?;
                }
                Ok(())
            })
            .await?;
        // The user is signed in whether or not this works.
        let swept = query::<()>(self.sql.sweep, vec![]).execute(&self.db).await;
        if let Err(e) = swept {
            eprintln!("orbic: expired sessions were not removed: {}", e.message());
        }
        Ok(())
    }

    /// A refresh: `key` must still hold `expected`.
    async fn rotate(
        &self,
        family: &str,
        records: &[SessionWrite],
        key: &str,
        expected: &[u8],
    ) -> HyveResult<bool> {
        let Some(used) = records.iter().find(|r| r.key == key) else {
            return Err(HyveError::internal(
                "a rotation replaces the record it checks",
            ));
        };
        self.db
            .tx(|tx| async move {
                self.lock_family(&tx, family).await?;
                // First, so that SQLite takes its write lock before it reads.
                let binds = vec![
                    bind(&used.value),
                    bind(&millis(used.ttl)),
                    bind(&used.key),
                    bind(&family.to_owned()),
                    bind(&expected.to_vec()),
                ];
                if query::<()>(self.sql.swap, binds).execute(&tx).await? == 0 {
                    // Gone, or used by someone else: a stolen copy.
                    let binds = vec![bind(&family.to_owned()), bind(&used.key)];
                    let revoke = query::<()>(self.sql.revoke_replayed, binds);
                    revoke.execute(&tx).await?;
                    return Ok(false);
                }
                for record in records.iter().filter(|r| r.key != key) {
                    self.put(&tx, family, record).await?;
                }
                Ok(true)
            })
            .await
    }

    /// One change of a family at a time. Without it, revoking a family would
    /// miss the records that a rotation running at the same moment has not
    /// committed.
    async fn lock_family(&self, tx: &Tx, family: &str) -> HyveResult<()> {
        let key = hyve::serde::fnv1a(family.as_bytes()) as i64;
        lock(&self.db, tx, key).await
    }
}

/// Holds `key` until the transaction ends. The isolation level is set for
/// what follows to see what the last holder committed, whatever the
/// database's default. SQLite has one writer at a time as it is.
async fn lock(db: &Db, tx: &Tx, key: i64) -> HyveResult<()> {
    if db.dialect() != Dialect::Postgres {
        return Ok(());
    }
    tx.execute_script(&format!(
        "SET TRANSACTION ISOLATION LEVEL READ COMMITTED; SELECT pg_advisory_xact_lock({key})"
    ))
    .await
}

// `#[inline]` compiles these, and the sqlx code under them, into the app that
// calls `with_sessions`, where its own queries already need that code. Without
// it every server carried a second copy, 0.5 MB, whether it used this or not.
impl SessionBackend for DbSessions {
    #[inline]
    fn write<'a>(
        &'a self,
        family: &'a str,
        records: &'a [SessionWrite],
        expected: Option<(&'a str, &'a [u8])>,
    ) -> BoxFuture<'a, HyveResult<bool>> {
        Box::pin(async move {
            match expected {
                Some((key, bytes)) => self.rotate(family, records, key, bytes).await,
                None => self.create(family, records).await.map(|()| true),
            }
        })
    }

    #[inline]
    fn read<'a>(&'a self, key: &'a str) -> BoxFuture<'a, HyveResult<Option<StoredSession>>> {
        Box::pin(async move {
            let row = query::<Row>(self.sql.read, vec![bind(&key.to_owned())])
                .fetch_optional(&self.db)
                .await?;
            Ok(row.map(|row| StoredSession {
                value: row.value,
                family: row.family,
                expires_in: Some(Duration::from_millis(
                    u64::try_from(row.left_millis).unwrap_or(0),
                )),
            }))
        })
    }

    #[inline]
    fn renew<'a>(
        &'a self,
        key: &'a str,
        family: &'a str,
        ttl: Duration,
    ) -> BoxFuture<'a, HyveResult<bool>> {
        Box::pin(async move {
            let binds = vec![
                bind(&millis(ttl)),
                bind(&key.to_owned()),
                bind(&family.to_owned()),
            ];
            let renewed = query::<()>(self.sql.renew, binds).execute(&self.db).await?;
            Ok(renewed > 0)
        })
    }

    #[inline]
    fn revoke<'a>(&'a self, family: &'a str) -> BoxFuture<'a, HyveResult<()>> {
        Box::pin(async move {
            self.db
                .tx(|tx| async move {
                    self.lock_family(&tx, family).await?;
                    query::<()>(REVOKE, vec![bind(&family.to_owned())])
                        .execute(&tx)
                        .await
                        .map(drop)
                })
                .await
        })
    }
}
