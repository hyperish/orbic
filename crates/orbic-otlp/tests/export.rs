//! What a collector receives, decoded with OpenTelemetry's own types
//! (`docs/03-adapters-and-pipeline.md` §1, OTLP 내보내기). The whole way
//! from a request is in `crates/orbic/tests/otlp.rs`.

use std::process::Command;

use hyve::trace::{Kind, Level, Span, TraceContext, TraceParent, record};
use hyve::{RequestId, Scope, Value};
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::{KeyValue, any_value};
use opentelemetry_proto::tonic::trace::v1::{Span as Received, span::SpanKind, status::StatusCode};
use orbic_otlp::Otlp;
use prost::Message;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

const OUTCOME: &str = "http.server.request.duration";

/// Accepts every export and hands over its head and body.
async fn collector() -> (String, mpsc::UnboundedReceiver<(String, Vec<u8>)>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/traces", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                while stream.read_buf(&mut buf).await.is_ok_and(|n| n > 0) {
                    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
                    let length = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length: "))
                        .map_or(0, |v| v.parse().unwrap());
                    if buf.len() < end + 4 + length {
                        continue;
                    }
                    let body = buf[end + 4..end + 4 + length].to_vec();
                    buf.drain(..end + 4 + length);
                    tx.send((head, body)).unwrap();
                    let answer = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";
                    stream.write_all(answer).await.unwrap();
                }
            });
        }
    });
    (url, rx)
}

fn spans(body: &[u8]) -> (Vec<KeyValue>, Vec<Received>) {
    let mut request = ExportTraceServiceRequest::decode(body).unwrap();
    let mut resource = request.resource_spans.pop().unwrap();
    let spans = resource.scope_spans.pop().unwrap().spans;
    (resource.resource.unwrap().attributes, spans)
}

fn text(attributes: &[KeyValue], key: &str) -> Option<String> {
    let value = attributes.iter().find(|a| a.key == key)?;
    Some(match value.value.clone()?.value? {
        any_value::Value::StringValue(v) => v,
        any_value::Value::IntValue(v) => v.to_string(),
        any_value::Value::DoubleValue(v) => v.to_string(),
        any_value::Value::BoolValue(v) => v.to_string(),
        other => panic!("{other:?}"),
    })
}

fn map(pairs: &[(&str, Value)]) -> Value {
    let mut map = Value::map();
    for (key, value) in pairs {
        map.insert(*key, value.clone());
    }
    map
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_and_its_child_arrive_as_spans() {
    let (url, mut exports) = collector().await;
    let otlp = Otlp::to(&url).unwrap();
    let app = Scope::root();
    app.provide(otlp.tracer());
    let caller = TraceParent::parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01");
    let id = RequestId::parse("req-1").unwrap();

    let request = Span::incoming(&app, id, caller, "GET /v1/notes/{id}");
    let of_request = request.scope().get::<TraceContext>().unwrap();
    let query = request.child("query");
    query.scope().enter(|| {
        let fields = map(&[
            ("table", "notes".into()),
            ("ids", Value::List(vec![1.into()])),
        ]);
        record("slow", Kind::Log(Level::Warn), fields);
        record("rows", Kind::Count(3), Value::Null);
        for _ in 0..200 {
            record("page", Kind::Gauge(0.5), Value::Null);
        }
    });
    drop(query);
    request.scope().enter(|| {
        let fields = map(&[
            ("http.route", "/v1/notes/{id}".into()),
            ("http.response.status_code", 503.into()),
            ("error.type", "service_unavailable".into()),
        ]);
        record(OUTCOME, Kind::Gauge(0.1), fields);
    });
    drop(request);
    // The caller did not sample this one.
    let quiet = TraceParent::parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-00");
    drop(Span::incoming(&app, RequestId::new(), quiet, "quiet"));
    otlp.shutdown().await;

    let (head, body) = exports.try_recv().unwrap();
    assert!(head.starts_with("post /v1/traces "), "{head}");
    assert!(
        head.contains("content-type: application/x-protobuf"),
        "{head}"
    );
    let (resource, spans) = spans(&body);
    assert!(text(&resource, "service.name").is_some());
    let [query, request] = &spans[..] else {
        panic!("{spans:#?}")
    };

    assert_eq!(request.name, "GET /v1/notes/{id}");
    assert_eq!(request.kind(), SpanKind::Server);
    assert_eq!(request.trace_id, of_request.trace_id.to_bytes());
    assert_eq!(
        request.parent_span_id,
        0x00f0_67aa_0ba9_02b7_u64.to_be_bytes()
    );
    assert_eq!(
        request.span_id,
        (of_request.span_id.to_u128() as u64).to_be_bytes()
    );
    assert!(request.end_time_unix_nano >= request.start_time_unix_nano);
    let of = |key: &str| text(&request.attributes, key);
    assert_eq!(of("orbic.request_id").as_deref(), Some("req-1"));
    assert_eq!(of("http.route").as_deref(), Some("/v1/notes/{id}"));
    assert_eq!(of("http.response.status_code").as_deref(), Some("503"));
    let status = request.status.as_ref().unwrap();
    assert_eq!(status.code(), StatusCode::Error);
    assert_eq!(status.message, "service_unavailable");

    assert_eq!(
        (query.name.as_str(), query.kind()),
        ("query", SpanKind::Internal)
    );
    assert_eq!(query.parent_span_id, request.span_id);
    assert_eq!((query.events.len(), query.dropped_events_count), (128, 74));
    let slow = &query.events[0].attributes;
    assert_eq!(query.events[0].name, "slow");
    assert_eq!(text(slow, "level").as_deref(), Some("WARN"));
    assert_eq!(text(slow, "table").as_deref(), Some("notes"));
    assert_eq!(text(slow, "ids").as_deref(), Some("[1]"));
    assert_eq!(
        text(&query.events[1].attributes, "value").as_deref(),
        Some("3")
    );
}

/// Prints what `from_env` makes of the variables; run by the test below.
#[tokio::test]
#[ignore = "a helper process of `variables_decide`"]
async fn from_env() {
    match Otlp::from_env() {
        Ok(Some(_)) => println!("made: on"),
        Ok(None) => println!("made: off"),
        Err(e) => println!("made: {}", e.message()),
    }
}

#[test]
fn variables_decide() {
    const ENDPOINT: (&str, &str) = ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:9");
    let made = |variables: &[(&str, &str)]| {
        let mut child = Command::new(std::env::current_exe().unwrap());
        child.args(["--exact", "from_env", "--ignored", "--nocapture"]);
        for (name, _) in std::env::vars().filter(|(name, _)| name.starts_with("OTEL_")) {
            child.env_remove(name);
        }
        let output = child.envs(variables.iter().copied()).output().unwrap();
        let output = String::from_utf8(output.stdout).unwrap();
        let line = output.lines().find_map(|l| l.split_once("made: "));
        line.unwrap_or_else(|| panic!("{output}")).1.to_owned()
    };
    assert_eq!(made(&[]), "off");
    assert_eq!(made(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "")]), "off");
    assert_eq!(made(&[("OTEL_SERVICE_NAME", "api")]), "off");
    assert_eq!(made(&[ENDPOINT]), "on");
    let traces = ("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "http://127.0.0.1:9/x");
    assert_eq!(made(&[traces]), "on");
    assert_eq!(made(&[ENDPOINT, ("OTEL_SDK_DISABLED", "true")]), "off");
    assert_eq!(made(&[ENDPOINT, ("OTEL_TRACES_EXPORTER", "none")]), "off");
    // Uncompressed works everywhere, so this does not stop a server.
    let gzip = ("OTEL_EXPORTER_OTLP_COMPRESSION", "gzip");
    assert_eq!(made(&[ENDPOINT, gzip]), "on");
    // Every trace the caller did not leave out, in each way to say it.
    let sampler = ("OTEL_TRACES_SAMPLER", "parentbased_always_on");
    assert_eq!(made(&[ENDPOINT, sampler]), "on");
    let ratio = ("OTEL_TRACES_SAMPLER", "parentbased_traceidratio");
    assert_eq!(made(&[ENDPOINT, ratio]), "on");
    let all = ("OTEL_TRACES_SAMPLER_ARG", "1");
    assert_eq!(made(&[ENDPOINT, ratio, all]), "on");
    let some = made(&[ENDPOINT, ratio, ("OTEL_TRACES_SAMPLER_ARG", "0.25")]);
    assert!(
        some.contains("`parentbased_traceidratio` with `0.25`"),
        "{some}"
    );
    // What cannot work stops the start and names the variable.
    for (name, value) in [
        ("OTEL_EXPORTER_OTLP_ENDPOINT", "127.0.0.1:4318"),
        ("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc"),
        ("OTEL_EXPORTER_OTLP_TIMEOUT", "10s"),
        ("OTEL_TRACES_EXPORTER", "zipkin"),
        ("OTEL_TRACES_SAMPLER", "always_off"),
    ] {
        let message = made(&[ENDPOINT, (name, value)]);
        assert!(
            message.starts_with("cannot export traces: "),
            "{name}: {message}"
        );
    }
}
