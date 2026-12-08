//! Migrations from servers starting at once (`docs/01-dx-and-dsl.md` §4,
//! 2026-12-08): each "replica" is a pool of its own on the same database,
//! and every migration is applied exactly once.
//!
//! PostgreSQL tests need `HYPERISH_TEST_POSTGRES_URL`.

use futures_util::future::join_all;
use orbic_db::testing::TempPostgres;
use orbic_db::{Db, Dialect, Migrations};

const REPLICAS: usize = 4;

/// Fails unless `condition` (SQL) holds.
async fn check(db: &Db, condition: &str) {
    let sql = match db.dialect() {
        Dialect::Postgres => format!(
            "DO $$ BEGIN IF NOT ({condition}) THEN RAISE EXCEPTION 'false: {}'; END IF; END $$",
            condition.replace('\'', "''")
        ),
        // SQLite has no RAISE outside triggers; overflowing `abs` errors.
        Dialect::Sqlite => {
            format!("SELECT CASE WHEN {condition} THEN 0 ELSE abs(-9223372036854775807 - 1) END")
        }
    };
    db.execute_script(&sql)
        .await
        .unwrap_or_else(|e| panic!("{condition}: {}", e.message()));
}

/// Not idempotent: a second run fails (`once` exists) or counts twice.
fn migrations(slow: &str) -> Migrations {
    Migrations::new([
        (
            "0001_once.sql".to_owned(),
            format!("{slow}CREATE TABLE once (n INTEGER NOT NULL); INSERT INTO once VALUES (1);"),
        ),
        (
            "0002_more.sql".to_owned(),
            "INSERT INTO once VALUES (2);".to_owned(),
        ),
    ])
}

/// Runs `migrate` from `REPLICAS` pools at the same moment.
async fn race(url: &str, migrations: &Migrations) -> Vec<Result<(), String>> {
    let mut replicas = Vec::new();
    for _ in 0..REPLICAS {
        replicas.push(Db::connect(url).await.unwrap());
    }
    let runs = replicas.iter().map(|db| async move {
        db.migrate(migrations)
            .await
            .map_err(|e| e.message().to_owned())
    });
    let results = join_all(runs).await;
    for db in &replicas {
        db.close().await;
    }
    results
}

#[tokio::test]
async fn postgres_replicas_starting_at_once_apply_each_migration_once() {
    let pg = TempPostgres::with_migrations(&Migrations::default())
        .await
        .unwrap();
    // The sleep holds the first migration open while the others arrive.
    let migrations = migrations("SELECT pg_sleep(0.3); ");
    for (i, r) in race(&pg.url(), &migrations).await.into_iter().enumerate() {
        r.unwrap_or_else(|e| panic!("replica {i}: {e}"));
    }
    check(pg.db(), "(SELECT count(*) FROM once) = 2").await;
    check(pg.db(), "(SELECT count(*) FROM _orbic_migrations) = 2").await;

    // Later starts find everything applied.
    pg.db().migrate(&migrations).await.unwrap();
    check(pg.db(), "(SELECT count(*) FROM once) = 2").await;
    pg.close().await;
}

/// The re-check under the lock must see what the holder committed, so
/// the migration transaction is READ COMMITTED whatever the database's
/// default. Under REPEATABLE READ its snapshot is taken before the lock
/// wait, and a waiting replica would run the migration again.
#[tokio::test]
async fn the_lock_works_under_a_repeatable_read_default() {
    let pg = TempPostgres::with_migrations(&Migrations::default())
        .await
        .unwrap();
    pg.db()
        .execute_script(
            "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET default_transaction_isolation = %L', current_database(), 'repeatable read'); END $$",
        )
        .await
        .unwrap();
    let migrations = migrations("SELECT pg_sleep(0.3); ");
    for (i, r) in race(&pg.url(), &migrations).await.into_iter().enumerate() {
        r.unwrap_or_else(|e| panic!("replica {i}: {e}"));
    }
    check(pg.db(), "(SELECT count(*) FROM once) = 2").await;
    check(pg.db(), "(SELECT count(*) FROM _orbic_migrations) = 2").await;
    pg.close().await;
}

/// A server that is up to date starts without the lock; one with a
/// migration to apply waits for it.
#[tokio::test]
async fn only_servers_with_migrations_to_apply_wait_for_the_lock() {
    let pg = TempPostgres::with_migrations(&Migrations::default())
        .await
        .unwrap();
    let applied = migrations("");
    pg.db().migrate(&applied).await.unwrap();

    // Another server holds the lock, as during a long migration.
    let holder = Db::connect(&pg.url()).await.unwrap();
    let (locked, is_locked) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let held = tokio::spawn(async move {
        holder
            .tx(|tx| async move {
                tx.execute_script(&format!(
                    "SELECT pg_advisory_xact_lock({})",
                    orbic_db::MIGRATION_LOCK_KEY
                ))
                .await?;
                let _ = locked.send(());
                let _ = released.await;
                Ok(())
            })
            .await
            .unwrap();
        holder.close().await;
    });
    is_locked.await.unwrap();

    let replica = Db::connect(&pg.url()).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), replica.migrate(&applied))
        .await
        .expect("an up-to-date server waited for the lock")
        .unwrap();

    let newer = Migrations::new(
        migrations("")
            .for_dialect(Dialect::Postgres)
            .map(|m| (m.name.clone(), m.sql.clone()))
            .chain([(
                "0003_third.sql".to_owned(),
                "INSERT INTO once VALUES (3);".to_owned(),
            )]),
    );
    let waiting = tokio::spawn({
        let replica = replica.clone();
        async move { replica.migrate(&newer).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!waiting.is_finished(), "a pending migration did not wait");
    release.send(()).unwrap();
    held.await.unwrap();
    waiting.await.unwrap().unwrap();
    check(pg.db(), "(SELECT count(*) FROM once) = 3").await;
    replica.close().await;
    pg.close().await;
}

#[tokio::test]
async fn sqlite_processes_sharing_a_file_apply_each_migration_once() {
    let dir = std::env::temp_dir().join(format!("orbic-migrate-race-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("db.sqlite");
    let _ = std::fs::remove_file(&file);
    std::fs::File::create(&file).unwrap();
    let url = format!("sqlite:{}", file.display());

    // A slow read before the first write: without the write lock taken up
    // front, two transactions that both read "not applied" deadlock or
    // apply it twice.
    let migrations = migrations(
        "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 1000000) SELECT count(*) FROM c; ",
    );
    for (i, r) in race(&url, &migrations).await.into_iter().enumerate() {
        r.unwrap_or_else(|e| panic!("replica {i}: {e}"));
    }
    let db = Db::connect(&url).await.unwrap();
    check(&db, "(SELECT count(*) FROM once) = 2").await;
    check(&db, "(SELECT count(*) FROM _orbic_migrations) = 2").await;
    db.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_migration_edited_after_it_was_applied_is_refused() {
    let db = Db::empty_in_memory().await;
    db.migrate(&migrations("")).await.unwrap();
    let edited = Migrations::new([(
        "0001_once.sql".to_owned(),
        "CREATE TABLE once (n BIGINT NOT NULL);".to_owned(),
    )]);
    let e = db.migrate(&edited).await.unwrap_err();
    assert!(
        e.message()
            .contains("`0001_once.sql` changed after it was applied"),
        "{}",
        e.message()
    );
}
