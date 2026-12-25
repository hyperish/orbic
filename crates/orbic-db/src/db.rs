//! `Db`: a connection pool on PostgreSQL or SQLite, and transactions.

use std::fmt;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use hyve_api::BoxFuture;
use hyve_core::{Ctx, HyveError, HyveResult};
use sqlx::postgres::{PgConnectOptions, PgPool, Postgres};
use sqlx::sqlite::{Sqlite, SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use tokio::sync::Mutex;

use crate::driver::{self, Text, Want};
use crate::migrate::Migrations;
use crate::pool::{DEFAULT_ACQUIRE_TIMEOUT, PoolConfig, STARTUP_WAIT};
use crate::sql::Bind;
use crate::table::Table;
use crate::value::DbValue;

/// The SQL dialects orbic supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Dialect {
    /// PostgreSQL.
    Postgres,
    /// SQLite (and LibSQL).
    Sqlite,
}

impl Dialect {
    /// `postgres` or `sqlite`, as in `hyve.toml` and the `sql!` cache.
    pub const fn name(self) -> &'static str {
        match self {
            Dialect::Postgres => "postgres",
            Dialect::Sqlite => "sqlite",
        }
    }

    /// Parses [`name`](Self::name).
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "postgres" => Some(Dialect::Postgres),
            "sqlite" => Some(Dialect::Sqlite),
            _ => None,
        }
    }
}

#[derive(Clone)]
enum Pool {
    Sqlite(SqlitePool),
    Postgres(PgPool),
}

/// A database: a pool of connections. Cheap to clone; provide it to the app
/// (`.provide(db)`) and take it as `Ctx<Db>`.
#[derive(Clone)]
pub struct Db {
    pool: Pool,
    ping: Ping,
}

type Ping = Arc<dyn Fn() -> BoxFuture<'static, HyveResult<()>> + Send + Sync>;

/// [`Db::ping`] for `pool`, made where the pool is opened.
///
/// sqlx's generic code is compiled into the crate that runs it, which for an
/// app's queries is the app. This and its two callers are generic or
/// `#[inline]` so that the ping lands there too. As an `async fn` called from
/// `orbic` (for `/health/ready`) it compiled a second copy of both drivers:
/// 0.8 MB of a stripped release server.
fn ping_through<DB>(pool: &sqlx::Pool<DB>, sql: &'static str) -> Ping
where
    DB: sqlx::Database,
    for<'p> &'p sqlx::Pool<DB>: sqlx::Executor<'p, Database = DB>,
{
    let pool = pool.clone();
    Arc::new(move || {
        let pool = pool.clone();
        Box::pin(async move {
            sqlx::Executor::execute(&pool, sql)
                .await
                .map(drop)
                .map_err(driver::error)
        })
    })
}

#[inline]
fn postgres(pool: PgPool) -> Db {
    Db {
        ping: ping_through(&pool, "SELECT 1"),
        pool: Pool::Postgres(pool),
    }
}

/// Reads a table, so that the file is read, not only the worker reached.
#[inline]
fn sqlite(pool: SqlitePool) -> Db {
    Db {
        ping: ping_through(&pool, "SELECT 1 FROM sqlite_schema LIMIT 1"),
        pool: Pool::Sqlite(pool),
    }
}

impl fmt::Debug for Db {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Db({})", self.dialect().name())
    }
}

/// The PostgreSQL advisory lock key [`Db::migrate`] holds while it applies
/// a migration (`pg_advisory_xact_lock`): the 64-bit FNV-1a hash of
/// `_orbic_migrations`, as a signed integer. Advisory locks belong to one
/// database, so other databases on the server do not wait on it. In
/// `pg_locks` it shows as `classid` 4016831570, `objid` 2671494365 and `objsubid` 1.
pub const MIGRATION_LOCK_KEY: i64 = -1_194_583_844_347_722_531;

// Let the SQLite worker run ahead during batched reads without an unbounded row queue.
const SQLITE_ROW_BUFFER: usize = 256;

static MEMORY: AtomicU64 = AtomicU64::new(0);

/// Turns off SQLite's allocation statistics, once, before SQLite starts.
///
/// With them on (`SQLITE_DEFAULT_MEMSTATUS=1`, the bundled build's default),
/// every `sqlite3_malloc` and `sqlite3_free` in the process takes one global
/// mutex to update the counters. sqlx copies each column of each row on its
/// connection threads (`sqlite3_value_dup`) and frees the copies on whichever
/// tokio thread drops the row, so concurrent reads queue on that lock: a
/// 100-row list served about 9k requests a second on 1 connection and 7.5k
/// on 64, with most thread time spent waiting on it (49k on 64 without it).
/// orbic reads none of the statistics (`sqlite3_memory_used`,
/// `sqlite3_status64`, heap limits). The setting covers the whole process, so
/// other SQLite users in it lose them too.
///
/// `sqlite3_config` only works before SQLite initializes and must not race
/// other SQLite calls; every SQLite connection orbic opens comes through here
/// first. If something else in the process started SQLite earlier the call
/// is refused (`SQLITE_MISUSE`) and SQLite keeps its default. The result is
/// not reported: orbic-db has no logger, and a refusal changes nothing.
///
/// `Once` does not stop another library (`rusqlite`, plain sqlx) from
/// starting SQLite on another thread at the same moment. In the bundled build
/// the only effect of that race is miscounted statistics and heap-limit
/// counters: both branches of SQLite's malloc, realloc and free call the same
/// `xMalloc`, `xRealloc` and `xFree`.
// The one FFI call: sqlx has no safe way to set this.
#[allow(unsafe_code)]
fn sqlite_setup() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let off: std::ffi::c_int = 0;
        // SAFETY: a documented `sqlite3_config` option taking one `int`;
        // `Once` keeps orbic's own SQLite calls from running alongside it.
        // It does not exclude another library starting SQLite on another
        // thread at the same moment. In the bundled build that race only
        // miscounts the statistics and heap-limit counters: both branches
        // call the same `xMalloc`, `xRealloc` and `xFree`, so memory is not
        // at risk.
        unsafe {
            libsqlite3_sys::sqlite3_config(libsqlite3_sys::SQLITE_CONFIG_MEMSTATUS, off);
        }
    });
}

/// Whether sqlx opens this `sqlite:` URL in memory (its options do not say).
fn sqlite_in_memory(url: &str) -> bool {
    let rest = url
        .trim_start_matches("sqlite://")
        .trim_start_matches("sqlite:");
    let (database, params) = rest.split_once('?').unwrap_or((rest, ""));
    database == ":memory:" || params.split('&').any(|p| p == "mode=memory")
}

/// Opens a pool and its first connection. sqlx retries a refused connection
/// only within one acquire, so a database that is still starting is waited for
/// here, past the acquire timeout that later queries get.
async fn open<DB: sqlx::Database>(
    config: &PoolConfig,
    options: <DB::Connection as sqlx::Connection>::Options,
) -> HyveResult<sqlx::Pool<DB>> {
    let pool = sqlx::pool::PoolOptions::<DB>::new()
        .max_connections(config.max_connections)
        .min_connections(config.min_connections)
        .acquire_timeout(config.acquire_timeout)
        .idle_timeout(config.idle_timeout)
        .max_lifetime(config.max_lifetime)
        .connect_lazy_with(options);
    let started = std::time::Instant::now();
    loop {
        match pool.acquire().await {
            Ok(_) => return Ok(pool),
            Err(sqlx::Error::PoolTimedOut) if started.elapsed() < STARTUP_WAIT => {}
            Err(e) => return Err(driver::error(e)),
        }
    }
}

impl Db {
    /// Connects to `url` (`postgres://...` or `sqlite:...`) with the default
    /// [`PoolConfig`].
    ///
    /// For a `sqlite:` URL: the first SQLite `Db` turns off SQLite's memory
    /// statistics and heap limits (`soft_heap_limit`/`hard_heap_limit`
    /// pragmas) for the whole process.
    pub async fn connect(url: &str) -> HyveResult<Db> {
        Self::connect_with(url, PoolConfig::default()).await
    }

    /// [`connect`](Self::connect) with another pool size or time limits.
    /// Fails on settings that cannot work, before connecting. A database that
    /// refuses connections or is still starting gets 30 s (or the acquire
    /// timeout, if longer) to come up.
    ///
    /// A SQLite database in memory lives as long as a connection to it, so
    /// for one the idle timeout and lifetime do not apply and one connection
    /// always stays open.
    pub async fn connect_with(url: &str, config: PoolConfig) -> HyveResult<Db> {
        config.check()?;
        if url.starts_with("postgres://") || url.starts_with("postgresql://") {
            let opts: PgConnectOptions = url.parse().map_err(driver::error)?;
            Ok(postgres(open(&config, opts).await?))
        } else if url.starts_with("sqlite:") {
            sqlite_setup();
            let opts: SqliteConnectOptions = url
                .parse()
                .map_err(|e| HyveError::internal(format!("invalid SQLite URL `{url}`: {e}")))?;
            let config = if sqlite_in_memory(url) {
                let min = config.min_connections.max(1);
                config
                    .min_connections(min)
                    .idle_timeout(None)
                    .max_lifetime(None)
            } else {
                config
            };
            Ok(sqlite(
                open(&config, opts.row_buffer_size(SQLITE_ROW_BUFFER)).await?,
            ))
        } else {
            Err(HyveError::internal(format!(
                "unsupported database URL `{url}`; use `postgres://...` or `sqlite:...`"
            )))
        }
    }

    /// A fresh SQLite database in memory, separate from every other one, with
    /// the workspace's migrations applied (the `migrations/` directory next to
    /// the nearest `hyve.toml` at or above the working directory, if any).
    ///
    /// The first SQLite `Db` turns off SQLite's memory statistics and heap
    /// limits (`soft_heap_limit`/`hard_heap_limit` pragmas) for the whole process.
    ///
    /// # Panics
    ///
    /// If the database cannot be created or a migration fails: this is a test
    /// and development helper.
    pub async fn in_memory() -> Db {
        let db = Self::empty_in_memory().await;
        let migrations = std::env::current_dir()
            .ok()
            .map(|dir| crate::migrate::of_workspace(&dir))
            .transpose()
            .unwrap_or_else(|e| panic!("Db::in_memory: {e}"))
            .flatten();
        if let Some(migrations) = migrations {
            db.migrate(&migrations)
                .await
                .unwrap_or_else(|e| panic!("Db::in_memory: {e}"));
        }
        db
    }

    /// A fresh, empty SQLite database in memory.
    ///
    /// The first SQLite `Db` turns off SQLite's memory statistics and heap
    /// limits (`soft_heap_limit`/`hard_heap_limit` pragmas) for the whole process.
    pub async fn empty_in_memory() -> Db {
        sqlite_setup();
        let name = format!(
            "file:orbic-memory-{}-{}",
            std::process::id(),
            MEMORY.fetch_add(1, Ordering::Relaxed)
        );
        let opts = SqliteConnectOptions::new()
            .filename(&name)
            .in_memory(true)
            .shared_cache(true);
        // The database lives while a connection is open: keep one forever.
        let pool = SqlitePoolOptions::new()
            .min_connections(1)
            .max_connections(4)
            .acquire_timeout(DEFAULT_ACQUIRE_TIMEOUT)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(opts.row_buffer_size(SQLITE_ROW_BUFFER))
            .await
            .expect("Db::in_memory: SQLite in memory");
        sqlite(pool)
    }

    /// The dialect.
    pub fn dialect(&self) -> Dialect {
        match self.pool {
            Pool::Sqlite(_) => Dialect::Sqlite,
            Pool::Postgres(_) => Dialect::Postgres,
        }
    }

    /// Applies migrations that have not been applied yet.
    pub async fn migrate(&self, migrations: &Migrations) -> HyveResult<()> {
        crate::migrate::apply(self, migrations).await
    }

    /// Runs `f` in a transaction: committed if it returns `Ok`, rolled back if
    /// it returns `Err` or is cancelled (dropped) before finishing. Using the
    /// handle after the transaction ended fails.
    pub async fn tx<T, F, Fut>(&self, f: F) -> HyveResult<T>
    where
        F: FnOnce(Tx) -> Fut,
        Fut: Future<Output = HyveResult<T>>,
    {
        self.run_tx(false, f).await
    }

    /// [`tx`](Self::tx) holding the migration lock until it commits or rolls
    /// back: on PostgreSQL the transaction-level advisory lock
    /// [`MIGRATION_LOCK_KEY`], on SQLite the database's write lock (`BEGIN
    /// IMMEDIATE`). Servers starting at once take turns; the lock goes with
    /// the transaction, so a cancelled or failed migration cannot leave it
    /// held on a pooled connection.
    pub(crate) async fn migration_tx<T, F, Fut>(&self, f: F) -> HyveResult<T>
    where
        F: FnOnce(Tx) -> Fut,
        Fut: Future<Output = HyveResult<T>>,
    {
        self.run_tx(true, f).await
    }

    async fn run_tx<T, F, Fut>(&self, migration_lock: bool, f: F) -> HyveResult<T>
    where
        F: FnOnce(Tx) -> Fut,
        Fut: Future<Output = HyveResult<T>>,
    {
        let conn = match &self.pool {
            Pool::Sqlite(p) if migration_lock => TxConn::Sqlite(
                p.begin_with(sqlx::AssertSqlSafe("BEGIN IMMEDIATE"))
                    .await
                    .map_err(driver::error)?,
            ),
            Pool::Sqlite(p) => TxConn::Sqlite(p.begin().await.map_err(driver::error)?),
            Pool::Postgres(p) => {
                let mut tx = if migration_lock {
                    p.begin_with(sqlx::AssertSqlSafe("BEGIN ISOLATION LEVEL READ COMMITTED"))
                        .await
                } else {
                    p.begin().await
                }
                .map_err(driver::error)?;
                if migration_lock {
                    sqlx::query("SELECT pg_advisory_xact_lock($1)")
                        .bind(MIGRATION_LOCK_KEY)
                        .execute(&mut *tx)
                        .await
                        .map_err(driver::error)?;
                }
                TxConn::Postgres(tx)
            }
        };
        let tx = Tx {
            inner: Arc::new(Mutex::new(Some(conn))),
            dialect: self.dialect(),
        };
        let out = f(tx.clone()).await;
        let conn = tx.inner.lock().await.take();
        let Some(conn) = conn else {
            return Err(HyveError::internal(
                "the transaction ended while it was in use",
            ));
        };
        match (&out, conn) {
            (Ok(_), TxConn::Sqlite(t)) => t.commit().await.map_err(driver::error)?,
            (Ok(_), TxConn::Postgres(t)) => t.commit().await.map_err(driver::error)?,
            (Err(_), TxConn::Sqlite(t)) => t.rollback().await.map_err(driver::error)?,
            (Err(_), TxConn::Postgres(t)) => t.rollback().await.map_err(driver::error)?,
        }
        out
    }

    /// Runs raw SQL without binds (several statements allowed); for migrations
    /// and test setup.
    pub async fn execute_script(&self, sql: &str) -> HyveResult<()> {
        let sql = sqlx::AssertSqlSafe(sql.to_owned());
        match &self.pool {
            Pool::Sqlite(p) => sqlx::raw_sql(sql).execute(p).await.map(drop),
            Pool::Postgres(p) => sqlx::raw_sql(sql).execute(p).await.map(drop),
        }
        .map_err(driver::error)
    }

    #[cfg_attr(not(feature = "codegen"), allow(dead_code))]
    pub(crate) fn sqlite_pool(&self) -> Option<&SqlitePool> {
        match &self.pool {
            Pool::Sqlite(p) => Some(p),
            Pool::Postgres(_) => None,
        }
    }

    #[cfg_attr(not(feature = "codegen"), allow(dead_code))]
    pub(crate) fn pg_pool(&self) -> Option<&PgPool> {
        match &self.pool {
            Pool::Postgres(p) => Some(p),
            Pool::Sqlite(_) => None,
        }
    }

    /// Whether the database answers now: takes a connection like any query
    /// and reads through it (on SQLite, from the file). Waits up to the
    /// acquire timeout, so give it a deadline of its own.
    pub async fn ping(&self) -> HyveResult<()> {
        (self.ping)().await
    }

    /// Whether two handles share one pool.
    pub fn ptr_eq(&self, other: &Db) -> bool {
        match (&self.pool, &other.pool) {
            // The options live in the shared pool.
            (Pool::Sqlite(a), Pool::Sqlite(b)) => std::ptr::eq(a.options(), b.options()),
            (Pool::Postgres(a), Pool::Postgres(b)) => std::ptr::eq(a.options(), b.options()),
            _ => false,
        }
    }

    /// Closes the pool.
    pub async fn close(&self) {
        match &self.pool {
            Pool::Sqlite(p) => p.close().await,
            Pool::Postgres(p) => p.close().await,
        }
    }
}

enum TxConn {
    Sqlite(sqlx::Transaction<'static, Sqlite>),
    Postgres(sqlx::Transaction<'static, Postgres>),
}

/// A transaction handle from [`Db::tx`]. Clones share the transaction.
#[derive(Clone)]
pub struct Tx {
    inner: Arc<Mutex<Option<TxConn>>>,
    dialect: Dialect,
}

impl fmt::Debug for Tx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Tx({})", self.dialect.name())
    }
}

/// Where a query runs: a [`Db`] (any pooled connection) or a [`Tx`].
pub trait Target {
    #[doc(hidden)]
    fn exec(self) -> Exec;
}

#[doc(hidden)]
pub enum Exec {
    Db(Db),
    Tx(Tx),
}

impl Target for Db {
    fn exec(self) -> Exec {
        Exec::Db(self)
    }
}

impl Target for &Db {
    fn exec(self) -> Exec {
        Exec::Db(self.clone())
    }
}

impl Target for Ctx<Db> {
    fn exec(self) -> Exec {
        Exec::Db((*self).clone())
    }
}

impl Target for &Ctx<Db> {
    fn exec(self) -> Exec {
        Exec::Db((**self).clone())
    }
}

impl Target for Tx {
    fn exec(self) -> Exec {
        Exec::Tx(self)
    }
}

impl Target for &Tx {
    fn exec(self) -> Exec {
        Exec::Tx(self.clone())
    }
}

fn ended() -> HyveError {
    HyveError::internal("this transaction already ended; use the handle only inside `db.tx(...)`")
}

impl Exec {
    pub(crate) fn dialect(&self) -> Dialect {
        match self {
            Exec::Db(db) => db.dialect(),
            Exec::Tx(tx) => tx.dialect,
        }
    }

    /// Rows decoded into `M` (columns matched by name).
    pub(crate) async fn fetch<M: Table>(&self, sql: Text, binds: &[Bind]) -> HyveResult<Vec<M>> {
        let want: Vec<Want<'_>> = M::COLUMNS
            .iter()
            .zip(M::TYPES)
            .map(|(name, (ty, _))| Want { name, ty: *ty })
            .collect();
        self.rows_with(sql, binds, &want, M::from_row).await
    }

    /// Rows as values in `want` order.
    pub(crate) async fn rows(
        &self,
        sql: Text,
        binds: &[Bind],
        want: &[Want<'_>],
    ) -> HyveResult<Vec<Vec<DbValue>>> {
        self.rows_with(sql, binds, want, |fields| fields.collect())
            .await
    }

    async fn rows_with<M>(
        &self,
        sql: Text,
        binds: &[Bind],
        want: &[Want<'_>],
        map: impl Fn(&mut dyn Iterator<Item = HyveResult<DbValue>>) -> HyveResult<M>,
    ) -> HyveResult<Vec<M>> {
        match self {
            Exec::Db(db) => match &db.pool {
                Pool::Sqlite(p) => {
                    let rows = driver::sqlite::query(&sql, binds)
                        .fetch_all(p)
                        .await
                        .map_err(driver::error)?;
                    driver::decode_rows(&rows, want, driver::sqlite::field, map)
                }
                Pool::Postgres(p) => {
                    let rows = driver::pg::query(&sql, binds)
                        .fetch_all(p)
                        .await
                        .map_err(driver::error)?;
                    driver::decode_rows(&rows, want, driver::pg::field, map)
                }
            },
            Exec::Tx(tx) => {
                let mut g = tx.inner.lock().await;
                match g.as_mut().ok_or_else(ended)? {
                    TxConn::Sqlite(t) => {
                        let rows = driver::sqlite::query(&sql, binds)
                            .fetch_all(&mut **t)
                            .await
                            .map_err(driver::error)?;
                        driver::decode_rows(&rows, want, driver::sqlite::field, map)
                    }
                    TxConn::Postgres(t) => {
                        let rows = driver::pg::query(&sql, binds)
                            .fetch_all(&mut **t)
                            .await
                            .map_err(driver::error)?;
                        driver::decode_rows(&rows, want, driver::pg::field, map)
                    }
                }
            }
        }
    }

    /// Raw SQL without binds (several statements allowed).
    pub(crate) async fn script(&self, sql: &str) -> HyveResult<()> {
        match self {
            Exec::Db(db) => db.execute_script(sql).await,
            Exec::Tx(tx) => {
                let sql = sqlx::AssertSqlSafe(sql.to_owned());
                let mut g = tx.inner.lock().await;
                match g.as_mut().ok_or_else(ended)? {
                    TxConn::Sqlite(t) => sqlx::raw_sql(sql).execute(&mut **t).await.map(drop),
                    TxConn::Postgres(t) => sqlx::raw_sql(sql).execute(&mut **t).await.map(drop),
                }
                .map_err(driver::error)
            }
        }
    }

    /// Rows affected.
    pub(crate) async fn execute(&self, sql: Text, binds: &[Bind]) -> HyveResult<u64> {
        let done = match self {
            Exec::Db(db) => match &db.pool {
                Pool::Sqlite(p) => driver::sqlite::query(&sql, binds)
                    .execute(p)
                    .await
                    .map(|r| r.rows_affected()),
                Pool::Postgres(p) => driver::pg::query(&sql, binds)
                    .execute(p)
                    .await
                    .map(|r| r.rows_affected()),
            },
            Exec::Tx(tx) => {
                let mut g = tx.inner.lock().await;
                match g.as_mut().ok_or_else(ended)? {
                    TxConn::Sqlite(t) => driver::sqlite::query(&sql, binds)
                        .execute(&mut **t)
                        .await
                        .map(|r| r.rows_affected()),
                    TxConn::Postgres(t) => driver::pg::query(&sql, binds)
                        .execute(&mut **t)
                        .await
                        .map(|r| r.rows_affected()),
                }
            }
        };
        done.map_err(driver::error)
    }
}

/// The nearest directory at or above `start` holding `hyve.toml`.
pub(crate) fn find_workspace(start: &Path) -> Option<std::path::PathBuf> {
    start
        .ancestors()
        .find(|d| d.join("hyve.toml").is_file())
        .map(Path::to_path_buf)
}

#[cfg(test)]
mod sqlite_setup_tests {
    use super::*;

    #[tokio::test]
    #[allow(unsafe_code)]
    async fn sqlite_keeps_no_allocation_statistics() {
        let db = Db::empty_in_memory().await;
        db.execute_script("CREATE TABLE t (x TEXT); INSERT INTO t VALUES ('a'), ('b');")
            .await
            .unwrap();
        let rows = db
            .exec()
            .rows(
                Text::Static("SELECT x FROM t"),
                &[],
                &[Want {
                    name: "x",
                    ty: crate::value::SqlType::Text,
                }],
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        // SAFETY: reads one counter; no arguments, no pointers.
        let used = unsafe { libsqlite3_sys::sqlite3_memory_used() };
        // With the statistics on, this reads about 140 KB.
        assert_eq!(used, 0, "SQLite still counts allocations");
    }
}

#[cfg(test)]
mod row_tests {
    use super::*;

    #[tokio::test]
    async fn decoded_projection_follows_names_and_keeps_the_first_duplicate() {
        crate::projection!(Sample, "samples", id: i32, label: String, missing: Option<i32>);
        let exec = Db::empty_in_memory().await.exec();
        let sql = Text::Static(
            "SELECT NULL AS missing, 'one' AS label, 7 AS id, 9 AS id UNION ALL SELECT 3, 'two', 8, 10",
        );
        let rows = exec.fetch::<Sample>(sql, &[]).await.unwrap();
        assert_eq!(
            rows.iter()
                .map(|r| (r.id, r.label.as_str(), r.missing))
                .collect::<Vec<_>>(),
            [(7, "one", None), (8, "two", Some(3))]
        );
        let error = exec
            .fetch::<Sample>(Text::Static("SELECT 1 AS id, NULL AS missing"), &[])
            .await
            .err()
            .unwrap();
        assert!(
            error
                .message()
                .contains("column `label`: not in the result")
        );
    }
}
