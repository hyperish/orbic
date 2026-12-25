//! `/health/ready`: whether what the server depends on answers
//! (`docs/03-adapters-and-pipeline.md` §1, 준비 상태).

use std::time::{Duration, Instant};

use hyve::HyveError;
use hyve::api::BoxFuture;
use tokio::sync::Mutex;

/// How long an answer is reused. The path is open to anyone, so this bounds
/// what probes cost the database.
const REUSE: Duration = Duration::from_secs(1);

type Check = Box<dyn Fn() -> BoxFuture<'static, Result<(), HyveError>> + Send + Sync>;

pub(crate) struct Readiness {
    checks: Vec<(&'static str, Check)>,
    timeout: Duration,
    /// When the checks last ran, and which one failed. Held while they run,
    /// so that probes arriving meanwhile share the result.
    last: Mutex<Option<(Instant, Option<&'static str>)>>,
}

impl Readiness {
    pub(crate) fn new(timeout: Duration) -> Self {
        Readiness {
            checks: Vec::new(),
            timeout,
            last: Mutex::new(None),
        }
    }

    pub(crate) fn add(&mut self, name: &'static str, check: Check) {
        self.checks.push((name, check));
    }

    /// The first dependency that does not answer, or `None` if all do.
    pub(crate) async fn check(&self) -> Option<&'static str> {
        if self.checks.is_empty() {
            return None;
        }
        let mut last = self.last.lock().await;
        if let Some((at, failed)) = *last
            && at.elapsed() < REUSE
        {
            return failed;
        }
        let result = self.run().await;
        let failed = result.as_ref().err().map(|(name, _)| *name);
        // One line per change, not per probe.
        let before = last.and_then(|(_, failed)| failed);
        match result {
            Err((name, why)) if before != Some(name) => {
                eprintln!("orbic: not ready: {name}: {why}");
            }
            Ok(()) if before.is_some() => eprintln!("orbic: ready again"),
            _ => {}
        }
        *last = Some((Instant::now(), failed));
        failed
    }

    async fn run(&self) -> Result<(), (&'static str, String)> {
        let mut current = "";
        let all = async {
            for (name, check) in &self.checks {
                current = name;
                orbic_core::catch_panic(check())
                    .await
                    .and_then(|answer| answer)
                    .map_err(|e| (*name, e.message().to_owned()))?;
            }
            Ok(())
        };
        match tokio::time::timeout(self.timeout, all).await {
            Ok(result) => result,
            Err(_) => Err((current, format!("no answer within {:?}", self.timeout))),
        }
    }
}
