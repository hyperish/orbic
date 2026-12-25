//! `orbic-otlp` — sends the spans of a [`Tracer`] to an OpenTelemetry
//! collector over OTLP/HTTP (`docs/03-adapters-and-pipeline.md` §1, OTLP
//! 내보내기).
//!
//! With `orbic`'s `otlp` feature, `orbic::serve` does all of this when
//! `OTEL_EXPORTER_OTLP_ENDPOINT` is set. An app with a `Tracer` of its own
//! forwards to [`Otlp::record`]:
//!
//! ```ignore
//! let otlp = Otlp::from_env()?;
//! let sink = otlp.clone();
//! let app = app.provide(Tracer::new(move |record| {
//!     my_log(&record);
//!     if let Some(otlp) = &sink { otlp.record(record) }
//! }));
//! orbic::serve(app, listener, orbic::shutdown_signal()).await?;
//! if let Some(otlp) = otlp { otlp.shutdown().await }
//! ```

mod export;
mod span;

use std::sync::Arc;
use std::time::Duration;

use hyve::trace::{Record, Tracer};
use hyve::{HyveError, HyveResult};
use opentelemetry_sdk::trace::{BatchSpanProcessor, SpanProcessor};

/// How long [`Otlp::shutdown`] tries to send what is left.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

const TRACES_ENDPOINT: &str = "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT";
const ENDPOINT: &str = "OTEL_EXPORTER_OTLP_ENDPOINT";

/// An exporter to one collector. Clones share it.
///
/// Spans are queued and sent in batches from a thread of its own, over
/// connections on the runtime it was made in. Nothing waits for the
/// collector: when the queue is full, spans are dropped.
#[derive(Clone)]
pub struct Otlp(Arc<Inner>);

struct Inner {
    spans: span::Spans,
    batches: BatchSpanProcessor,
}

impl std::fmt::Debug for Otlp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Otlp").finish_non_exhaustive()
    }
}

impl Otlp {
    /// The exporter the standard `OTEL_*` variables describe, or `None`
    /// (no thread, no connection) unless one of
    /// `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` and
    /// `OTEL_EXPORTER_OTLP_ENDPOINT` is set, and when
    /// `OTEL_SDK_DISABLED=true` or `OTEL_TRACES_EXPORTER=none`. Values that
    /// cannot work are errors. Call it inside the tokio runtime.
    pub fn from_env() -> HyveResult<Option<Self>> {
        let endpoint = var(TRACES_ENDPOINT).map(|v| (TRACES_ENDPOINT, v));
        let Some((name, endpoint)) = endpoint.or_else(|| var(ENDPOINT).map(|v| (ENDPOINT, v)))
        else {
            return Ok(None);
        };
        if var("OTEL_SDK_DISABLED").is_some_and(|v| v.eq_ignore_ascii_case("true")) {
            return Ok(None);
        }
        match var("OTEL_TRACES_EXPORTER").as_deref() {
            None | Some("otlp") => {}
            Some("none") => return Ok(None),
            Some(other) => {
                return Err(invalid(format!(
                    "OTEL_TRACES_EXPORTER: `{other}` is not supported; use `otlp` or `none`"
                )));
            }
        }
        check_endpoint(name, &endpoint)?;
        // The exporter reads the variable itself, and adds `/v1/traces` to
        // the general one.
        Self::start(None).map(Some)
    }

    /// An exporter to `endpoint`, used as it is
    /// (`http://collector:4318/v1/traces`). Everything else still comes from
    /// the `OTEL_*` variables. Call it inside the tokio runtime.
    pub fn to(endpoint: &str) -> HyveResult<Self> {
        check_endpoint("endpoint", endpoint)?;
        Self::start(Some(endpoint))
    }

    fn start(endpoint: Option<&str>) -> HyveResult<Self> {
        Ok(Otlp(Arc::new(Inner {
            spans: span::Spans::default(),
            batches: export::batches(endpoint)?,
        })))
    }

    /// A tracer that sends every span here.
    pub fn tracer(&self) -> Tracer {
        let otlp = self.clone();
        Tracer::new(move |record| otlp.record(record))
    }

    /// Takes one record of a [`Tracer`]. A span is queued when it closes,
    /// with its logs, counts and measurements as events. Spans that the
    /// caller's trace did not sample are left out.
    pub fn record(&self, record: Record) {
        if let Some(span) = self.0.spans.take(record) {
            self.0.batches.on_end(span);
        }
    }

    /// Sends what is queued, for at most [`SHUTDOWN_TIMEOUT`], and stops.
    /// Records after it are dropped.
    pub async fn shutdown(&self) {
        let otlp = self.clone();
        let sent = tokio::task::spawn_blocking(move || {
            otlp.0.batches.shutdown_with_timeout(SHUTDOWN_TIMEOUT)
        });
        if let Ok(Err(e)) = sent.await {
            eprintln!("orbic: the last traces may be lost: {e}");
        }
    }
}

/// An environment variable; empty means unset, as OpenTelemetry says.
fn var(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn invalid(problem: String) -> HyveError {
    HyveError::internal(format!("cannot export traces: {problem}"))
}

/// Without a scheme (`collector:4318`) every export would fail, not the
/// start.
fn check_endpoint(name: &str, endpoint: &str) -> HyveResult<()> {
    if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
        return Ok(());
    }
    Err(invalid(format!(
        "{name}: `{endpoint}` is not an HTTP URL (`http://collector:4318`)"
    )))
}
