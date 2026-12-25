//! How a [`Db`](crate::Db) pools its connections (`docs/01-dx-and-dsl.md`
//! §4, 커넥션 풀).

use std::time::Duration;

use hyve_core::{HyveError, HyveResult};

/// [`PoolConfig::max_connections`] unless set.
pub const DEFAULT_MAX_CONNECTIONS: u32 = 10;

/// [`PoolConfig::acquire_timeout`] unless set: 5 s, well under the HTTP
/// adapter's 30 s request timeout, so a request that finds the pool exhausted
/// gets a retryable `503 service_unavailable`, not `503 timeout`.
pub const DEFAULT_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);

/// [`PoolConfig::idle_timeout`] unless set.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// [`PoolConfig::max_lifetime`] unless set.
pub const DEFAULT_MAX_LIFETIME: Duration = Duration::from_secs(30 * 60);

/// How long connecting waits for a database that is still starting, unless
/// the acquire timeout is longer.
pub(crate) const STARTUP_WAIT: Duration = Duration::from_secs(30);

/// The most PostgreSQL itself accepts as `max_connections`. sqlx allocates a
/// queue of the pool's size up front.
const MOST_CONNECTIONS: u32 = 262_143;

/// sqlx sweeps idle connections at this interval. With a tiny one it never
/// rests, and every query finds its connection closed and opens a new one.
const SHORTEST_SWEEP: Duration = Duration::from_secs(1);

/// Far below where adding to the current time overflows.
const LONGEST: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// Pool size and time limits, for [`Db::connect_with`](crate::Db::connect_with);
/// [`Db::from_config`](crate::Db::from_config) reads them from `[orbic]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolConfig {
    pub(crate) max_connections: u32,
    pub(crate) min_connections: u32,
    pub(crate) acquire_timeout: Duration,
    pub(crate) idle_timeout: Option<Duration>,
    pub(crate) max_lifetime: Option<Duration>,
}

impl Default for PoolConfig {
    fn default() -> Self {
        PoolConfig {
            max_connections: DEFAULT_MAX_CONNECTIONS,
            min_connections: 0,
            acquire_timeout: DEFAULT_ACQUIRE_TIMEOUT,
            idle_timeout: Some(DEFAULT_IDLE_TIMEOUT),
            max_lifetime: Some(DEFAULT_MAX_LIFETIME),
        }
    }
}

impl PoolConfig {
    /// The most connections this process opens at once. On PostgreSQL, all
    /// replicas together must stay under the server's `max_connections`.
    /// [`DEFAULT_MAX_CONNECTIONS`] unless set.
    pub fn max_connections(mut self, limit: u32) -> Self {
        self.max_connections = limit;
        self
    }

    /// How many connections stay open while unused (0 unless set).
    pub fn min_connections(mut self, count: u32) -> Self {
        self.min_connections = count;
        self
    }

    /// How long a query or transaction waits for a free connection before it
    /// fails with a retryable `service_unavailable`. Keep it under the HTTP
    /// request timeout. [`DEFAULT_ACQUIRE_TIMEOUT`] unless set.
    pub fn acquire_timeout(mut self, timeout: Duration) -> Self {
        self.acquire_timeout = timeout;
        self
    }

    /// Closes a connection unused for this long; `None` keeps it open.
    /// [`DEFAULT_IDLE_TIMEOUT`] unless set.
    pub fn idle_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.idle_timeout = timeout;
        self
    }

    /// Replaces a connection this old once it is free; `None` sets no limit.
    /// [`DEFAULT_MAX_LIFETIME`] unless set.
    pub fn max_lifetime(mut self, lifetime: Option<Duration>) -> Self {
        self.max_lifetime = lifetime;
        self
    }

    /// Refuses values that cannot work, all of them in one error. sqlx would
    /// panic (0 connections, times that overflow), allocate gigabytes, or
    /// quietly change them.
    pub(crate) fn check(&self) -> HyveResult<()> {
        let mut problems = Vec::new();
        let (max, min) = (self.max_connections, self.min_connections);
        if !(1..=MOST_CONNECTIONS).contains(&max) {
            problems.push(format!(
                "max_connections is {max}; use 1 to {MOST_CONNECTIONS}"
            ));
        } else if min > max {
            problems.push(format!(
                "min_connections is {min}, more than max_connections ({max})"
            ));
        }
        if self.acquire_timeout.is_zero() {
            problems.push("acquire_timeout is 0; no query could get a connection".into());
        }
        for (name, value) in [
            ("idle_timeout", self.idle_timeout),
            ("max_lifetime", self.max_lifetime),
        ] {
            if let Some(value) = value.filter(|v| *v < SHORTEST_SWEEP) {
                problems.push(format!(
                    "{name} is {value:?}; use {SHORTEST_SWEEP:?} or more, or turn it off"
                ));
            }
        }
        for (name, value) in [
            ("acquire_timeout", Some(self.acquire_timeout)),
            ("idle_timeout", self.idle_timeout),
            ("max_lifetime", self.max_lifetime),
        ] {
            if value.is_some_and(|v| v > LONGEST) {
                problems.push(format!("{name} is longer than 365 days"));
            }
        }
        invalid(problems)
    }
}

/// `Err` listing `problems`, if there are any.
pub(crate) fn invalid(problems: Vec<String>) -> HyveResult<()> {
    if problems.is_empty() {
        return Ok(());
    }
    Err(HyveError::internal(format!(
        "invalid database pool settings:\n  - {}",
        problems.join("\n  - ")
    )))
}
