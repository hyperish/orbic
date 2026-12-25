//! Correlation follows a real HTTP request into its handler and exporter,
//! and every request leaves one span with its route, status and duration
//! (`docs/03-adapters-and-pipeline.md` §1, 요청 추적).
#![cfg(feature = "server")]

use bytes::Bytes;
use hyve::prelude::*;
use hyve::trace::{Kind, Level, Record, TraceContext, Tracer, record};
use orbic::{Cache, HttpConfig, OrbicApp, TestClient, component};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};

const DURATION: &str = "http.server.request.duration";
const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const PARENT: &str = "00f067aa0ba902b7";

async fn observed() -> HyveResult<String> {
    let context = TraceContext::current().unwrap();
    record("opened", Kind::Log(Level::Info), Value::from("note"));
    record("notes_read", Kind::Count(1), Value::Null);
    Ok(context.request_id.to_string())
}

/// What the app's `Tracer` received.
#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<Record>>>);

impl Sink {
    fn tracer(&self) -> Tracer {
        let records = self.0.clone();
        Tracer::new(move |r| records.lock().unwrap().push(r))
    }

    fn take(&self) -> Vec<Record> {
        std::mem::take(&mut self.0.lock().unwrap())
    }

    /// The only span since the last call: its opening and its outcome.
    fn one(&self, what: &str) -> (Record, Record) {
        let records = self.take();
        let kinds: Vec<&Kind> = records.iter().map(|r| &r.kind).collect();
        assert!(
            matches!(kinds[..], [Kind::Open, Kind::Gauge(_), Kind::Close]),
            "{what}: {records:#?}"
        );
        assert!(
            records.iter().all(|r| r.context == records[0].context),
            "{what}: {records:#?}"
        );
        assert_eq!(records[1].name, DURATION, "{what}");
        (records[0].clone(), records[1].clone())
    }

    /// Waits for a span to close (the server notices a lost client later).
    async fn closed(&self) {
        for _ in 0..500 {
            if (self.0.lock().unwrap().iter()).any(|r| r.kind == Kind::Close) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the span is still open: {:#?}", self.0.lock().unwrap());
    }
}

fn fields(pairs: &[(&str, Value)]) -> Value {
    let mut map = Value::map();
    for (key, value) in pairs {
        map.insert(*key, value.clone());
    }
    map
}

#[hyve::test]
async fn request_id_reaches_structured_logs_and_metrics() {
    let sink = Sink::default();
    let client = TestClient::new(
        OrbicApp::new()
            .provide(Cache::in_memory())
            .provide(sink.tracer())
            .mount("/v1", component().get("/notes/{id}", observed)),
    );
    let response = client
        .get("/v1/notes/7")
        .header("X-Request-Id", "trace-test-1")
        .send()
        .await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.header("X-Request-Id"), Some("trace-test-1"));
    let records = sink.take();
    let kinds: Vec<_> = records.iter().map(|r| r.kind.clone()).collect();
    let Kind::Gauge(seconds) = kinds[3] else {
        panic!("{kinds:?}")
    };
    assert_eq!(
        kinds,
        [
            Kind::Open,
            Kind::Log(Level::Info),
            Kind::Count(1),
            Kind::Gauge(seconds),
            Kind::Close
        ]
    );
    assert_eq!(records[1].fields, Value::from("note"));
    assert_eq!(records[0].context.request_id.as_str(), "trace-test-1");
    assert!(records.iter().all(|r| r.context == records[0].context));
    assert!(TraceContext::current().is_none());
    // The outcome names the route, never the path that was asked for.
    assert_eq!(records[0].name, "GET /v1/notes/{id}");
    assert_eq!(records[3].name, DURATION);
    assert!((0.0..5.0).contains(&seconds), "{seconds}");
    assert_eq!(
        records[3].fields,
        fields(&[
            ("http.request.method", "GET".into()),
            ("http.route", "/v1/notes/{id}".into()),
            ("http.response.status_code", 200.into()),
        ])
    );
}

async fn ok() -> HyveResult<String> {
    Ok("ok".into())
}
async fn down() -> HyveResult<String> {
    Err(HyveError::infra("billing_unavailable", "no answer"))
}
async fn boom() -> HyveResult<String> {
    panic!("boom")
}
async fn forever() -> HyveResult<String> {
    std::future::pending().await
}

fn app(sink: &Sink, http: HttpConfig) -> OrbicApp {
    OrbicApp::new()
        .provide(Cache::in_memory())
        .provide(sink.tracer())
        .provide(http)
        .mount(
            "/v1",
            component()
                .get("/items/{id}", ok)
                .get("/down", down)
                .get("/boom", boom)
                .get("/forever", forever)
                .post("/items", ok),
        )
}

#[hyve::test]
async fn every_answer_leaves_one_span_with_its_status() {
    let sink = Sink::default();
    let http = HttpConfig::default()
        .request_timeout(Some(Duration::from_millis(300)))
        .max_body(16);
    let client = TestClient::new(app(&sink, http));
    let send = |method: &'static str, path: &'static str, body: &'static str| {
        let request = http::Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "text/csv")
            .body(Bytes::from_static(body.as_bytes()))
            .unwrap();
        client.send_http(request)
    };
    // Method, path, body; the span's name, status and error.
    let table = [
        ("GET", "/v1/items/1", "", "GET /v1/items/{id}", 200, ""),
        ("GET", "/v1/nope/1", "", "GET", 404, ""),
        ("PUT", "/v1/items", "", "PUT /v1/items", 405, ""),
        ("BREW", "/v1/items", "", "HTTP /v1/items", 405, ""),
        ("POST", "/v1/items", "a,b", "POST /v1/items", 415, ""),
        (
            "POST",
            "/v1/items",
            "far more than sixteen bytes",
            "POST /v1/items",
            413,
            "",
        ),
        (
            "GET",
            "/v1/down",
            "",
            "GET /v1/down",
            503,
            "service_unavailable",
        ),
        ("GET", "/v1/boom", "", "GET /v1/boom", 500, "internal_error"),
        ("GET", "/v1/forever", "", "GET /v1/forever", 503, "timeout"),
    ];
    for (method, path, body, name, status, error) in table {
        let what = format!("{method} {path}");
        let response = send(method, path, body).await;
        assert_eq!(response.status(), status, "{what}: {}", response.text());
        let (opened, outcome) = sink.one(&what);
        assert_eq!(opened.name, name, "{what}");
        let verb = if method == "BREW" { "_OTHER" } else { method };
        let mut expected = vec![("http.request.method", Value::from(verb))];
        if let Some((_, route)) = name.split_once(' ') {
            expected.push(("http.route", route.into()));
        }
        expected.push(("http.response.status_code", status.into()));
        if !error.is_empty() {
            expected.push(("error.type", error.into()));
        }
        assert_eq!(outcome.fields, fields(&expected), "{what}");
    }
    // Probes are not requests to the app.
    for path in ["/health", "/health/ready", "/metrics"] {
        send("GET", path, "").await;
        assert_eq!(sink.take(), [], "{path}");
    }
}

#[hyve::test]
async fn an_incoming_traceparent_is_the_parent() {
    let sink = Sink::default();
    let client = TestClient::new(app(&sink, HttpConfig::default()));
    for (flags, sampled) in [("01", true), ("00", false)] {
        client
            .get("/v1/items/1")
            .header("traceparent", &format!("00-{TRACE}-{PARENT}-{flags}"))
            .send()
            .await;
        let context = sink.one(flags).0.context;
        assert_eq!(context.trace_id.to_string(), TRACE);
        let parent = context.parent.unwrap().to_u128();
        assert_eq!(format!("{parent:016x}"), PARENT);
        assert_eq!(context.sampled, sampled);
    }
    // A header nobody can mean starts a trace of its own.
    client
        .get("/v1/items/1")
        .header("traceparent", &format!("00-{TRACE}-0000000000000000-01"))
        .send()
        .await;
    let context = sink.one("invalid").0.context;
    assert_ne!(context.trace_id.to_string(), TRACE);
    assert_eq!((context.parent, context.sampled), (None, true));
}

#[hyve::test]
async fn a_client_that_leaves_closes_its_span_as_cancelled() {
    let sink = Sink::default();
    let app = app(&sink, HttpConfig::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(orbic::serve(app, listener, std::future::pending()));
    let mut client = TcpStream::connect(addr).await.unwrap();
    client
        .write_all(b"GET /v1/forever HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    while sink.0.lock().unwrap().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    drop(client);
    sink.closed().await;
    assert_eq!(
        sink.one("cancelled").1.fields,
        fields(&[
            ("http.request.method", "GET".into()),
            ("http.route", "/v1/forever".into()),
            ("error.type", "cancelled".into()),
        ])
    );
    server.abort();
}

/// With one at the root as well, the component's span is a child of the
/// request's, and each tracer sees its span whole.
#[hyve::test]
async fn a_tracer_in_a_component_adds_to_the_roots() {
    let (root, own) = (Sink::default(), Sink::default());
    let part = component().provide(own.tracer()).get("/own", observed);
    let client = TestClient::new(
        OrbicApp::new()
            .provide(Cache::in_memory())
            .provide(root.tracer())
            .mount("/v1", part),
    );
    client.get("/v1/own").send().await;
    let (request, _) = root.one("the request");
    let records = own.take();
    let kinds: Vec<_> = records.iter().map(|r| r.kind.clone()).collect();
    assert_eq!(
        kinds,
        [
            Kind::Open,
            Kind::Log(Level::Info),
            Kind::Count(1),
            Kind::Close
        ]
    );
    assert!(records.iter().all(|r| r.context == records[0].context));
    assert_eq!(records[0].context.trace_id, request.context.trace_id);
    assert_eq!(records[0].context.parent, Some(request.context.span_id));
}

/// A `Tracer` for one component sees that component's requests as before:
/// the adapter only reports to the root's.
#[hyve::test]
async fn a_tracer_in_a_component_keeps_its_spans() {
    let sink = Sink::default();
    let client = TestClient::new(OrbicApp::new().provide(Cache::in_memory()).mount(
        "/v1",
        component().provide(sink.tracer()).get("/items/{id}", ok),
    ));
    client.get("/v1/items/1").send().await;
    client.get("/v1/nope").send().await;
    let records = sink.take();
    let kinds: Vec<_> = records.iter().map(|r| r.kind.clone()).collect();
    assert_eq!(kinds, [Kind::Open, Kind::Close]);
    assert_eq!(records[0].name, "/v1/items/{id}");
}
