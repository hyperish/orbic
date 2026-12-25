//! One span per request, with its route, status and duration
//! (`docs/03-adapters-and-pipeline.md` §1, 요청 추적). The adapter opens it
//! because only the adapter knows the status, also of requests that never
//! reach a handler.

use std::time::Instant;

use http::{Method, StatusCode};
use hyve::trace::{Kind, Span, TraceContext, TraceParent, record};
use hyve::{RequestId, Value};
use orbic_core::Pipeline;

/// The record that carries a request's outcome, emitted before its span
/// closes: the time in seconds, and the fields OpenTelemetry's HTTP
/// conventions name.
const DURATION: &str = "http.server.request.duration";

/// The code of an error answered with a 5xx, kept in the response's
/// extensions for [`RequestSpan::answered`].
#[derive(Clone)]
pub(crate) struct ErrorType(pub(crate) String);

/// The open span of one request. Dropped without an answer (the client went
/// away, the server stopped) it closes as `cancelled`.
pub(crate) struct RequestSpan {
    span: Span,
    start: Instant,
    method: &'static str,
    route: Option<String>,
    answered: bool,
}

impl RequestSpan {
    pub(crate) fn open(
        pipeline: &Pipeline,
        method: &Method,
        route: Option<String>,
        remote: Option<TraceParent>,
        id: &RequestId,
    ) -> Self {
        let method = known(method);
        let verb = if method == OTHER { "HTTP" } else { method };
        let name = match &route {
            Some(route) => format!("{verb} {route}"),
            None => verb.to_owned(),
        };
        RequestSpan {
            span: pipeline.request_span(id.clone(), remote, name),
            start: Instant::now(),
            method,
            route,
            answered: false,
        }
    }

    /// The identity the pipeline runs under.
    pub(crate) fn context(&self) -> Option<TraceContext> {
        self.span
            .scope()
            .get::<TraceContext>()
            .map(|context| (*context).clone())
    }

    pub(crate) fn answered<B>(mut self, response: &http::Response<B>) {
        self.answered = true;
        let status = response.status();
        let error = status.is_server_error().then(|| {
            response
                .extensions()
                .get::<ErrorType>()
                .map_or_else(|| status.as_str().to_owned(), |e| e.0.clone())
        });
        self.outcome(Some(status), error);
    }

    fn outcome(&self, status: Option<StatusCode>, error: Option<String>) {
        let mut fields = Value::map();
        fields.insert("http.request.method", self.method);
        if let Some(route) = &self.route {
            fields.insert("http.route", route.as_str());
        }
        if let Some(status) = status {
            fields.insert("http.response.status_code", i64::from(status.as_u16()));
        }
        if let Some(error) = error {
            fields.insert("error.type", error);
        }
        let seconds = self.start.elapsed().as_secs_f64();
        self.span
            .scope()
            .enter(|| record(DURATION, Kind::Gauge(seconds), fields));
    }
}

impl Drop for RequestSpan {
    fn drop(&mut self) {
        if !self.answered {
            self.outcome(None, Some("cancelled".to_owned()));
        }
    }
}

const OTHER: &str = "_OTHER";

/// Clients choose the method's text, so only the standard ones become names.
fn known(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::PATCH => "PATCH",
        Method::DELETE => "DELETE",
        Method::OPTIONS => "OPTIONS",
        Method::TRACE => "TRACE",
        Method::CONNECT => "CONNECT",
        _ => OTHER,
    }
}
