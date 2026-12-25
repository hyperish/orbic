//! The way out: OpenTelemetry's batching and OTLP encoding over the HTTP
//! client and TLS that orbic already uses.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use hyve::HyveResult;
use opentelemetry_http::{Bytes, HttpClient, HttpError, Request, Response, ResponseBodyTooLarge};
use opentelemetry_otlp::{Protocol, WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{BatchSpanProcessor, SpanData, SpanExporter, SpanProcessor};
use tokio::runtime::Handle;

use crate::{invalid, var};

/// `OTEL_EXPORTER_OTLP_TIMEOUT` when it is not set.
const TIMEOUT: Duration = Duration::from_secs(10);

/// A collector answers with a few bytes.
const MAX_RESPONSE: usize = 4 * 1024 * 1024;

pub(crate) fn batches(endpoint: Option<&str>) -> HyveResult<BatchSpanProcessor> {
    // The exporter would warn into a log nobody has and use protobuf.
    for name in [
        "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL",
        "OTEL_EXPORTER_OTLP_PROTOCOL",
    ] {
        if let Some(protocol) = var(name).filter(|p| p != "http/protobuf") {
            return Err(invalid(format!(
                "{name}: `{protocol}` is not supported; use `http/protobuf` \
                 (the collector's port 4318, not 4317)"
            )));
        }
    }
    check_sampler()?;
    let runtime = Handle::try_current()
        .map_err(|_| invalid("the exporter must be made inside a tokio runtime".into()))?;
    let client = reqwest::Client::builder()
        .timeout(timeout()?)
        // The headers carry the collector's key; a redirect would take it
        // elsewhere.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| invalid(e.to_string()))?;
    let mut exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_protocol(Protocol::HttpBinary)
        .with_http_client(Client { client, runtime });
    if let Some(endpoint) = endpoint {
        exporter = exporter.with_endpoint(endpoint);
    }
    let exporter = exporter.build().map_err(|e| invalid(e.to_string()))?;
    let mut batches = BatchSpanProcessor::builder(Reporting {
        exporter,
        failing: AtomicBool::new(false),
    })
    .build();
    // `OTEL_SERVICE_NAME` and `OTEL_RESOURCE_ATTRIBUTES`.
    batches.set_resource(&Resource::builder().build());
    Ok(batches)
}

/// Spans are not sampled here: every trace is sent, except those the caller
/// left out. Ignoring a variable that asks for fewer would send, and bill,
/// all of them.
fn check_sampler() -> HyveResult<()> {
    let Some(sampler) = var("OTEL_TRACES_SAMPLER") else {
        return Ok(());
    };
    let ratio = var("OTEL_TRACES_SAMPLER_ARG");
    let every = match sampler.as_str() {
        "parentbased_always_on" => true,
        // Without a ratio, OpenTelemetry takes 1.
        "parentbased_traceidratio" => ratio.as_ref().is_none_or(|r| r.parse() == Ok(1.0)),
        _ => false,
    };
    if every {
        return Ok(());
    }
    let ratio = ratio.map_or_else(String::new, |r| format!(" with `{r}`"));
    Err(invalid(format!(
        "OTEL_TRACES_SAMPLER: `{sampler}`{ratio} is not supported; use `parentbased_always_on` \
         (every trace the caller did not leave out) and sample in the collector"
    )))
}

fn timeout() -> HyveResult<Duration> {
    for name in [
        "OTEL_EXPORTER_OTLP_TRACES_TIMEOUT",
        "OTEL_EXPORTER_OTLP_TIMEOUT",
    ] {
        if let Some(value) = var(name) {
            return match value.parse() {
                Ok(ms) if ms > 0 => Ok(Duration::from_millis(ms)),
                _ => Err(invalid(format!(
                    "{name}: `{value}` is not a number of milliseconds"
                ))),
            };
        }
    }
    Ok(TIMEOUT)
}

/// Says once that traces stopped arriving, and once that they arrive again.
#[derive(Debug)]
struct Reporting {
    exporter: opentelemetry_otlp::SpanExporter,
    failing: AtomicBool,
}

impl SpanExporter for Reporting {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        let result = self.exporter.export(batch).await;
        let failed_before = self.failing.swap(result.is_err(), Ordering::Relaxed);
        match &result {
            Err(e) if !failed_before => {
                eprintln!("orbic: traces are not reaching the collector: {e}");
            }
            Ok(()) if failed_before => {
                eprintln!("orbic: traces are reaching the collector again");
            }
            _ => {}
        }
        result
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.exporter.shutdown_with_timeout(timeout)
    }

    fn shutdown(&self) -> OTelSdkResult {
        self.exporter.shutdown()
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.exporter.force_flush()
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.exporter.set_resource(resource);
    }
}

/// Batches are sent from a plain thread, so requests run on the server's
/// runtime.
#[derive(Debug)]
struct Client {
    client: reqwest::Client,
    runtime: Handle,
}

impl HttpClient for Client {
    // `HttpClient` is an `async_trait`; this is the signature it expands to.
    fn send_bytes<'s, 'f>(
        &'s self,
        request: Request<Bytes>,
    ) -> Pin<Box<dyn Future<Output = Result<Response<Bytes>, HttpError>> + Send + 'f>>
    where
        's: 'f,
        Self: 'f,
    {
        let sent = self.runtime.spawn(send(self.client.clone(), request));
        Box::pin(async move { sent.await? })
    }
}

async fn send(
    client: reqwest::Client,
    request: Request<Bytes>,
) -> Result<Response<Bytes>, HttpError> {
    let mut response = client.execute(request.try_into()?).await?;
    let mut answer = Response::builder().status(response.status());
    if let Some(headers) = answer.headers_mut() {
        headers.clone_from(response.headers());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > MAX_RESPONSE {
            return Err(ResponseBodyTooLarge::new().into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(answer.body(body.into())?)
}
