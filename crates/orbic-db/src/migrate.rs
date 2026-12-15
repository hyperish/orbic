//! Migrations: `.sql` files in the workspace's `migrations/`, applied in name
//! order, each once (`docs/01-dx-and-dsl.md` §4, 설정과 위치).
//!
//! `0001_projects.sql` applies on every dialect; `0002_x.postgres.sql` and
//! `0002_x.sqlite.sql` apply only on that dialect, for DDL the two engines
//! spell differently. Applied migrations are recorded in `_orbic_migrations`
//! with a checksum; editing one after it was applied is an error.
//!
//! Each migration runs in its own transaction under the migration lock
//! ([`Db::migrate`]), so replicas starting at once apply it once. Migrations
//! only go forward: there are no down migrations (`docs/01-dx-and-dsl.md`
//! §4, 2026-12-08).

use std::path::{Path, PathBuf};

use hyve_core::{HyveError, HyveResult};
use hyve_serde::fnv1a;

use crate::db::{Db, Dialect};

/// One migration file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Migration {
    /// The file name.
    pub name: String,
    /// The only dialect it applies to, if any.
    pub dialect: Option<Dialect>,
    /// The SQL (several statements allowed).
    pub sql: String,
}

impl Migration {
    fn checksum(&self) -> String {
        format!("{:016x}", fnv1a(self.sql.as_bytes()))
    }
}

/// Migrations in application order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Migrations(Vec<Migration>);

impl Migrations {
    /// The `.sql` files of `dir` in name order. `dir` must exist; it may be
    /// empty. A server started where its migrations are not (a container
    /// image without them, another working directory) fails here instead of
    /// running on a database without its tables.
    pub fn from_dir(dir: &Path) -> HyveResult<Self> {
        let unreadable = |e: std::io::Error| {
            let at = std::path::absolute(dir).unwrap_or_else(|_| dir.to_owned());
            HyveError::internal(if e.kind() == std::io::ErrorKind::NotFound {
                format!(
                    "no migrations directory at {}: start the server where its migrations/ is, or create it (it may be empty)",
                    at.display()
                )
            } else {
                format!("cannot read the migrations directory {}: {e}", at.display())
            })
        };
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
            .map_err(unreadable)?
            .map(|e| e.map(|e| e.path()).map_err(unreadable))
            .collect::<HyveResult<Vec<_>>>()?
            .into_iter()
            .filter(|p| p.extension().is_some_and(|x| x == "sql"))
            .collect();
        files.sort();
        files
            .into_iter()
            .map(|p| {
                let name = p
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let sql = std::fs::read_to_string(&p).map_err(|e| {
                    HyveError::internal(format!("cannot read migration {}: {e}", p.display()))
                })?;
                let stem = name.trim_end_matches(".sql");
                let dialect = stem.rsplit_once('.').and_then(|(_, d)| Dialect::parse(d));
                Ok(Migration { name, dialect, sql })
            })
            .collect::<HyveResult<_>>()
            .map(Migrations)
    }

    /// Migrations from `(name, sql)` pairs, in the given order.
    pub fn new(list: impl IntoIterator<Item = (String, String)>) -> Self {
        Migrations(
            list.into_iter()
                .map(|(name, sql)| {
                    let dialect = name
                        .trim_end_matches(".sql")
                        .rsplit_once('.')
                        .and_then(|(_, d)| Dialect::parse(d));
                    Migration { name, dialect, sql }
                })
                .collect(),
        )
    }

    /// The migrations that apply to `dialect`.
    pub fn for_dialect(&self, dialect: Dialect) -> impl Iterator<Item = &Migration> {
        self.0
            .iter()
            .filter(move |m| m.dialect.is_none_or(|d| d == dialect))
    }
}

/// The nearest directory at or above `start` holding `hyve.toml`.
pub fn workspace_root(start: &Path) -> Option<PathBuf> {
    crate::db::find_workspace(start)
}

/// The migrations of the workspace at or above `start`, for test and
/// development databases: `None` outside a workspace, none when the
/// workspace has no `migrations/` (a server's own startup uses
/// [`Migrations::from_dir`], which requires it).
pub(crate) fn of_workspace(start: &Path) -> HyveResult<Option<Migrations>> {
    let Some(root) = workspace_root(start) else {
        return Ok(None);
    };
    let dir = root.join("migrations");
    if dir.is_dir() {
        Migrations::from_dir(&dir).map(Some)
    } else {
        Ok(Some(Migrations::default()))
    }
}

const TABLE: &str = "CREATE TABLE IF NOT EXISTS _orbic_migrations (name TEXT PRIMARY KEY NOT NULL, checksum TEXT NOT NULL)";

fn changed(name: &str) -> HyveError {
    HyveError::internal(format!(
        "migration `{name}` changed after it was applied; add a new migration instead"
    ))
}

/// Applies what is missing. A database that is up to date costs one read
/// and no lock, so a restarting server does not wait for another's long
/// migration. Each missing migration is looked up again under the lock,
/// since another server may have applied it meanwhile.
pub(crate) async fn apply(db: &Db, migrations: &Migrations) -> HyveResult<()> {
    let applied = match crate::query::applied_migrations(db).await {
        Ok(applied) => applied,
        // No table yet. Created under the lock: two `CREATE TABLE IF NOT
        // EXISTS` at the same moment can collide on PostgreSQL's catalog.
        Err(_) => {
            db.migration_tx(|tx| async move { tx.execute_script(TABLE).await })
                .await?;
            crate::query::applied_migrations(db).await?
        }
    };
    for m in migrations.for_dialect(db.dialect()) {
        let sum = m.checksum();
        match applied.iter().find(|(n, _)| *n == m.name) {
            Some((_, s)) if *s == sum => continue,
            Some(_) => return Err(changed(&m.name)),
            None => {}
        }
        let (name, sql) = (m.name.clone(), m.sql.clone());
        db.migration_tx(|tx| async move {
            match crate::query::migration_checksum(&tx, &name).await? {
                Some(s) if s == sum => return Ok(()),
                Some(_) => return Err(changed(&name)),
                None => {}
            }
            tx.execute_script(&sql).await.map_err(|e| {
                HyveError::internal(format!("migration `{name}` failed: {}", e.message()))
            })?;
            crate::query::record_migration(&tx, &name, &sum).await
        })
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "orbic-migrate-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_missing_directory_is_an_error_that_names_it() {
        let dir = temp_dir("missing").join("migrations");
        let e = Migrations::from_dir(&dir).unwrap_err();
        assert!(
            e.message().contains("no migrations directory at"),
            "{}",
            e.message()
        );
        assert!(
            e.message().contains(&*dir.to_string_lossy()),
            "{}",
            e.message()
        );
        // A relative path is shown from the working directory.
        let e = Migrations::from_dir(Path::new("no-such-dir/migrations")).unwrap_err();
        let cwd = std::env::current_dir().unwrap();
        assert!(
            e.message().contains(&*cwd.to_string_lossy()),
            "{}",
            e.message()
        );
    }

    #[test]
    fn an_empty_directory_has_no_migrations() {
        let dir = temp_dir("empty");
        assert_eq!(Migrations::from_dir(&dir).unwrap(), Migrations::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_in_place_of_the_directory_is_an_error() {
        let dir = temp_dir("file");
        let file = dir.join("migrations");
        std::fs::write(&file, "").unwrap();
        let e = Migrations::from_dir(&file).unwrap_err();
        assert!(
            e.message().contains("cannot read the migrations directory"),
            "{}",
            e.message()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_workspace_without_migrations_gives_test_databases_none() {
        let root = temp_dir("workspace");
        std::fs::write(root.join("hyve.toml"), "").unwrap();
        let inside = root.join("apps").join("api");
        std::fs::create_dir_all(&inside).unwrap();
        assert_eq!(of_workspace(&inside).unwrap(), Some(Migrations::default()));

        std::fs::create_dir(root.join("migrations")).unwrap();
        std::fs::write(
            root.join("migrations").join("0001_a.sql"),
            "CREATE TABLE a (id INTEGER)",
        )
        .unwrap();
        std::fs::write(root.join("migrations").join("README.md"), "not SQL").unwrap();
        let found = of_workspace(&inside).unwrap().unwrap();
        assert_eq!(
            found.0.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["0001_a.sql"]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `Db::in_memory()`'s migrations, from a workspace with none, no longer
    /// panic now that `from_dir` requires its directory.
    #[tokio::test]
    async fn an_in_memory_database_in_a_workspace_without_migrations() {
        let root = temp_dir("in-memory");
        std::fs::write(root.join("hyve.toml"), "").unwrap();
        let db = Db::empty_in_memory().await;
        db.migrate(&of_workspace(&root).unwrap().unwrap())
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }
}
