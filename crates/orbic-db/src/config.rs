//! `[orbic]` in `hyve.toml` (`docs/01-dx-and-dsl.md` §4, 설정과 위치): one
//! schema for the app, `hyve-orbic codegen` and `hyve-orbic dev`, since
//! the loader refuses keys a table's schema does not have. Each field can
//! also come from `HYPERISH_ORBIC_<FIELD>` (and `.env`), which wins over
//! `hyve.toml`.

use std::time::Duration;

use hyve::config::Loader;
use hyve::prelude::*;

use crate::db::Db;
use crate::pool::{PoolConfig, invalid};

/// The variable for `database_url`. `hyve-orbic dev` sets it to its
/// local database for the servers it runs.
pub const DATABASE_URL_ENV: &str = "HYPERISH_ORBIC_DATABASE_URL";

/// `[orbic]` in `hyve.toml`.
#[model]
#[derive(Debug, Clone, Default)]
pub struct OrbicConfig {
    /// The operational dialect: `postgres` or `sqlite`.
    pub dialect: Option<String>,
    /// Paths (relative to the workspace root) whose sources `codegen` does
    /// not scan, e.g. compile-fail tests.
    pub codegen_exclude: Vec<String>,
    /// The database the app connects to (`postgres://...` or `sqlite:...`),
    /// read by [`Db::from_config`].
    pub database_url: Option<String>,
    /// [`PoolConfig::max_connections`].
    pub database_max_connections: Option<u32>,
    /// [`PoolConfig::min_connections`].
    pub database_min_connections: Option<u32>,
    /// [`PoolConfig::acquire_timeout`], e.g. `5s`.
    pub database_acquire_timeout: Option<String>,
    /// [`PoolConfig::idle_timeout`], e.g. `10m`, or `off`.
    pub database_idle_timeout: Option<String>,
    /// [`PoolConfig::max_lifetime`], e.g. `30m`, or `off`.
    pub database_max_lifetime: Option<String>,
}

impl OrbicConfig {
    /// Loads `[orbic]` from the nearest `hyve.toml` at or above the working
    /// directory, the `.env` next to it, and the environment.
    pub fn load() -> HyveResult<OrbicConfig> {
        Self::load_with(Loader::new())
    }

    /// Loads `[orbic]` through `loader` (another directory or environment).
    /// Command-line arguments are not read: `--set` is for `[app]`.
    pub fn load_with(loader: Loader) -> HyveResult<OrbicConfig> {
        Ok(loader
            .args(Vec::<String>::new())
            .section("orbic")
            .load::<OrbicConfig>()?
            .into_inner())
    }

    /// The pool settings: the `database_*` keys over the defaults.
    pub fn pool(&self) -> HyveResult<PoolConfig> {
        let mut pool = PoolConfig::default();
        let mut problems = Vec::new();
        let mut duration = |key: &str, text: &Option<String>| -> Option<Duration> {
            let text = text.as_deref()?;
            hyve::parser::parse_duration(text)
                .map_err(|_| {
                    problems.push(format!(
                        "{key} is `{text}`, not a duration such as `30s` or `1h30m`"
                    ));
                })
                .ok()
        };
        if let Some(timeout) = duration("database_acquire_timeout", &self.database_acquire_timeout)
        {
            pool.acquire_timeout = timeout;
        }
        for (key, text, limit) in [
            (
                "database_idle_timeout",
                &self.database_idle_timeout,
                &mut pool.idle_timeout,
            ),
            (
                "database_max_lifetime",
                &self.database_max_lifetime,
                &mut pool.max_lifetime,
            ),
        ] {
            if text.as_deref() == Some("off") {
                *limit = None;
            } else if let Some(value) = duration(key, text) {
                *limit = Some(value);
            }
        }
        invalid(problems)?;
        pool.max_connections = self
            .database_max_connections
            .unwrap_or(pool.max_connections);
        pool.min_connections = self
            .database_min_connections
            .unwrap_or(pool.min_connections);
        Ok(pool)
    }

    /// Connects to `database_url` with the [`pool`](Self::pool) settings.
    pub async fn connect(&self) -> HyveResult<Db> {
        match self.database_url.as_deref() {
            Some(url) => Db::connect_with(url, self.pool()?).await,
            None => Err(HyveError::internal(format!(
                "no database configured: set `[orbic] database_url` in hyve.toml or {DATABASE_URL_ENV} (`hyve dev` sets it to a local database)"
            ))),
        }
    }
}

impl Db {
    /// Connects to the configured database: `[orbic] database_url`, or
    /// `HYPERISH_ORBIC_DATABASE_URL`, which `hyve dev` sets to a local
    /// database with the workspace's migrations applied. The pool's size and
    /// time limits come from the other `database_*` keys, or the variables of
    /// the same names (`HYPERISH_ORBIC_DATABASE_MAX_CONNECTIONS`).
    pub async fn from_config() -> HyveResult<Db> {
        OrbicConfig::load()?.connect().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(toml: &str) -> std::path::PathBuf {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "orbic-config-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("hyve.toml"), toml).unwrap();
        dir
    }

    #[test]
    fn the_environment_wins_over_hyve_toml() {
        let dir =
            workspace("[orbic]\ndialect = \"sqlite\"\ndatabase_url = \"postgres://decoy/prod\"\n");
        let from_file =
            OrbicConfig::load_with(Loader::new().dir(&dir).env(Vec::<(String, String)>::new()))
                .unwrap();
        assert_eq!(
            from_file.database_url.as_deref(),
            Some("postgres://decoy/prod")
        );
        assert_eq!(from_file.dialect.as_deref(), Some("sqlite"));
        let local = OrbicConfig::load_with(
            Loader::new()
                .dir(&dir)
                .env([(DATABASE_URL_ENV, "sqlite::memory:")]),
        )
        .unwrap();
        assert_eq!(local.database_url.as_deref(), Some("sqlite::memory:"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pool_settings_come_from_hyve_toml_and_the_environment() {
        let dir = workspace(
            "[orbic]\ndatabase_max_connections = 20\ndatabase_acquire_timeout = \"2s\"\ndatabase_idle_timeout = \"off\"\n",
        );
        let load = |env: &[(&str, &str)]| {
            OrbicConfig::load_with(Loader::new().dir(&dir).env(env.iter().copied())).unwrap()
        };
        assert_eq!(
            load(&[]).pool().unwrap(),
            PoolConfig::default()
                .max_connections(20)
                .acquire_timeout(Duration::from_secs(2))
                .idle_timeout(None)
        );
        assert_eq!(
            load(&[
                ("HYPERISH_ORBIC_DATABASE_MAX_CONNECTIONS", "40"),
                ("HYPERISH_ORBIC_DATABASE_MIN_CONNECTIONS", "4"),
                ("HYPERISH_ORBIC_DATABASE_IDLE_TIMEOUT", "90s"),
                ("HYPERISH_ORBIC_DATABASE_MAX_LIFETIME", "1h30m"),
            ])
            .pool()
            .unwrap(),
            PoolConfig::default()
                .max_connections(40)
                .min_connections(4)
                .acquire_timeout(Duration::from_secs(2))
                .idle_timeout(Some(Duration::from_secs(90)))
                .max_lifetime(Some(Duration::from_secs(90 * 60)))
        );
        let e = load(&[
            ("HYPERISH_ORBIC_DATABASE_ACQUIRE_TIMEOUT", "5"),
            ("HYPERISH_ORBIC_DATABASE_MAX_LIFETIME", "never"),
        ])
        .pool()
        .unwrap_err();
        for part in [
            "database_acquire_timeout is `5`",
            "database_max_lifetime is `never`",
        ] {
            assert!(e.message().contains(part), "{}", e.message());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_keys_in_orbic_are_errors() {
        let dir = workspace("[orbic]\ndatabse_url = \"sqlite::memory:\"\n");
        let e = OrbicConfig::load_with(Loader::new().dir(&dir).env(Vec::<(String, String)>::new()))
            .unwrap_err();
        assert!(e.message().contains("databse_url"), "{}", e.message());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn connect_needs_a_url_and_says_where_it_comes_from() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let e = rt.block_on(OrbicConfig::default().connect()).unwrap_err();
        assert!(e.message().contains(DATABASE_URL_ENV), "{}", e.message());
        let db = rt
            .block_on(
                OrbicConfig {
                    database_url: Some("sqlite::memory:".into()),
                    ..OrbicConfig::default()
                }
                .connect(),
            )
            .unwrap();
        assert_eq!(db.dialect(), crate::Dialect::Sqlite);
    }
}
