//! Pool settings on both engines (`docs/01-dx-and-dsl.md` §4, 커넥션 풀).
//! PostgreSQL needs `HYPERISH_TEST_POSTGRES_URL`; without it these fail.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use hyve::HyveResult;
use orbic_db::testing::TempPostgres;
use orbic_db::{Db, Migrations, PoolConfig, Sql, projection};
use tokio::net::{TcpListener, TcpStream};

projection!(Count, "pg_stat_activity", n: i64);

const SECOND: Duration = Duration::from_secs(1);

async fn postgres() -> TempPostgres {
    TempPostgres::with_migrations(&Migrations::default())
        .await
        .unwrap()
}

/// A new SQLite file, removed with its directory.
struct File(std::path::PathBuf);

impl File {
    fn new() -> File {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "orbic-pool-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        File(dir)
    }
    fn url(&self) -> String {
        format!("sqlite:{}?mode=rwc", self.0.join("db.sqlite").display())
    }
}

impl Drop for File {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn count(db: &Db, sql: &'static str) -> i64 {
    Sql::<Count>::new(sql, &["sqlite", "postgres"], &[], vec![])
        .fetch_one(db)
        .await
        .unwrap()
        .n
}

/// Connections the pool under test holds (it names itself).
const HELD: &str = "SELECT COUNT(*) AS n FROM pg_stat_activity
    WHERE datname = current_database() AND application_name = 'under-test'";

#[tokio::test]
async fn impossible_values_fail_together_before_connecting() {
    // Nothing listens there; an attempt would wait for the server to come up.
    let refuse = async |config: PoolConfig| {
        let started = Instant::now();
        let e = Db::connect_with("postgres://127.0.0.1:1/none", config)
            .await
            .unwrap_err();
        assert!(started.elapsed() < SECOND, "it tried to connect");
        e.message().to_owned()
    };
    let e = refuse(
        PoolConfig::default()
            .max_connections(0)
            .acquire_timeout(Duration::ZERO)
            .idle_timeout(Some(Duration::from_millis(1)))
            .max_lifetime(Some(Duration::MAX)),
    )
    .await;
    for part in [
        "max_connections is 0",
        "acquire_timeout is 0",
        "idle_timeout is 1ms",
        "max_lifetime is longer than 365 days",
    ] {
        assert!(e.contains(part), "{part}: {e}");
    }
    let e = refuse(PoolConfig::default().max_connections(u32::MAX)).await;
    assert!(e.contains("max_connections is 4294967295"), "{e}");
    let e = refuse(PoolConfig::default().max_connections(2).min_connections(3)).await;
    assert!(
        e.contains("min_connections is 3, more than max_connections (2)"),
        "{e}"
    );
}

/// Six transactions at once on a pool of two: never more than two run, and an
/// acquire that takes too long is a retryable error that leaves the pool fine.
async fn size_and_acquire_timeout(url: &str) {
    let config = PoolConfig::default().max_connections(2);
    let db = Db::connect_with(url, config.clone()).await.unwrap();
    let (running, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let work = || {
        db.tx(|_| async {
            most.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(50)).await;
            running.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        })
    };
    let all = tokio::join!(work(), work(), work(), work(), work(), work());
    for r in [all.0, all.1, all.2, all.3, all.4, all.5] {
        r.unwrap();
    }
    assert_eq!(most.load(Ordering::SeqCst), 2);
    db.close().await;

    let quick = config
        .max_connections(1)
        .acquire_timeout(Duration::from_millis(200));
    let db = Db::connect_with(url, quick).await.unwrap();
    db.tx(|_| async {
        let started = Instant::now();
        let e = db.tx(|_| async { Ok(()) }).await.unwrap_err();
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_millis(200) && waited < 5 * SECOND,
            "{waited:?}"
        );
        assert_eq!(e.code(), "service_unavailable");
        assert!(e.is_retryable());
        HyveResult::Ok(())
    })
    .await
    .unwrap();
    db.tx(|_| async { Ok(()) }).await.expect("free again");
    db.close().await;
}

#[tokio::test]
async fn postgres_pools_keep_their_size_and_acquire_timeout() {
    size_and_acquire_timeout(&postgres().await.url()).await;
}

#[tokio::test]
async fn sqlite_pools_keep_their_size_and_acquire_timeout() {
    size_and_acquire_timeout(&File::new().url()).await;
}

#[tokio::test]
async fn idle_connections_close_down_to_the_minimum() {
    let server = postgres().await;
    let db = Db::connect_with(
        &format!("{}?application_name=under-test", server.url()),
        PoolConfig::default()
            .max_connections(4)
            .min_connections(1)
            .idle_timeout(Some(SECOND)),
    )
    .await
    .unwrap();
    let busy = || {
        db.tx(|_| async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            Ok(())
        })
    };
    let _ = tokio::join!(busy(), busy(), busy(), busy());
    assert_eq!(count(server.db(), HELD).await, 4);
    let started = Instant::now();
    while count(server.db(), HELD).await > 1 {
        assert!(started.elapsed() < 20 * SECOND, "idle connections stay");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Several more sweeps: the minimum is kept.
    tokio::time::sleep(3 * SECOND).await;
    assert_eq!(count(server.db(), HELD).await, 1);
}

#[tokio::test]
async fn a_connection_past_its_lifetime_is_replaced() {
    let server = postgres().await;
    let db = Db::connect_with(
        &server.url(),
        PoolConfig::default()
            .max_connections(1)
            .idle_timeout(None)
            .max_lifetime(Some(SECOND)),
    )
    .await
    .unwrap();
    const PID: &str = "SELECT pg_backend_pid()::int8 AS n";
    let first = count(&db, PID).await;
    let started = Instant::now();
    while count(&db, PID).await == first {
        assert!(started.elapsed() < 20 * SECOND, "the connection stays");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The database lives in its connections, so the pool must not close the last.
#[tokio::test]
async fn sqlite_in_memory_outlives_the_idle_timeout_and_lifetime() {
    for url in [
        "sqlite::memory:",
        "sqlite:file:kept?mode=memory&cache=shared",
    ] {
        let db = Db::connect_with(
            url,
            PoolConfig::default()
                .idle_timeout(Some(SECOND))
                .max_lifetime(Some(SECOND)),
        )
        .await
        .unwrap();
        db.execute_script("CREATE TABLE t (x INTEGER); INSERT INTO t VALUES (1), (2);")
            .await
            .unwrap();
        tokio::time::sleep(3 * SECOND).await;
        assert_eq!(count(&db, "SELECT COUNT(*) AS n FROM t").await, 2, "{url}");
    }
}

/// The wait for a starting database is not the acquire timeout.
#[tokio::test]
async fn connecting_waits_for_a_database_that_comes_up_late() {
    let server = postgres().await;
    let url = server.url();
    let upstream = url
        .split_once('@')
        .and_then(|(_, rest)| rest.split_once('/'))
        .map(|(host, _)| host.to_owned())
        .expect("user@host:port/name");
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let late = url.replacen(&upstream, &format!("127.0.0.1:{port}"), 1);
    tokio::spawn(async move {
        tokio::time::sleep(SECOND).await;
        let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
        loop {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut server = TcpStream::connect(&upstream).await.unwrap();
            tokio::spawn(async move {
                let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
            });
        }
    });
    let config = PoolConfig::default().acquire_timeout(Duration::from_millis(200));
    let db = Db::connect_with(&late, config).await.unwrap();
    assert_eq!(count(&db, "SELECT 1::int8 AS n").await, 1);
}
