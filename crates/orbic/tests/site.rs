//! The production host answers real HTTP requests against a versioned bundle.
#![cfg(feature = "serge")]

use bytes::Bytes;
use futures_util::{StreamExt, stream};
use hyve::{HyveError, HyveResult, Scope, Ulid, api::BoxFuture};
use orbic::{OrbicApp, site::*};
use orbic_core::{Guard, GuardCtx, Principal};
use serde_json::json;
use std::{
    fs,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

const DIGEST: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
fn bundle(root: &Path, build: &str, filename: &str) {
    fs::write(root.join(filename), "abc").unwrap();
    fs::write(root.join("page.html"), format!("page {build}")).unwrap();
    fs::write(root.join("serge-bundle.json"),serde_json::to_vec(&json!({
        "version":1,"buildId":build,
        "assets":[{"url":format!("/assets/{DIGEST}/{filename}"),"file":filename,"bytes":3,"mediaType":"text/javascript","sha256":DIGEST}],
        "routes":[{"mode":"ssg","pattern":"/","file":"page.html"},{"mode":"csr","pattern":"/private","file":"page.html"},
                  {"mode":"ssr","pattern":"/live/{id}"},{"mode":"ssr","pattern":"/redirect"}]
    })).unwrap()).unwrap();
}
struct Signed;
impl Guard for Signed {
    fn check<'a>(&'a self, cx: &'a mut GuardCtx<'_>) -> BoxFuture<'a, HyveResult<()>> {
        Box::pin(async move {
            cx.response.rate_limit = Some(orbic_core::RateLimitInfo {
                limit: 10,
                remaining: 8,
                reset_secs: 60,
            });
            if !matches!(cx.meta.credential,Some(orbic_core::Credential::Bearer(ref token)) if token=="local-session")
            {
                return Err(HyveError::domain("unauthenticated", "sign in"));
            }
            cx.scope.provide(Principal::new("reader"));
            Ok(())
        })
    }
}
struct Render {
    id: String,
    last: Arc<Mutex<Option<Scope>>>,
}
impl SergeSsrHandler for Render {
    fn build_id(&self) -> &str {
        &self.id
    }
    fn render(&self, request: SsrRequest) -> SsrFuture {
        *self.last.lock().unwrap() = Some(request.scope.clone());
        Box::pin(async move {
            if request.query == "panic" {
                panic!("the renderer knows hunter2");
            }
            if request.path == "/redirect" {
                return Ok(SsrResponse::Redirect {
                    location: if request.query == "bad" {
                        "//another.test"
                    } else {
                        "/private"
                    }
                    .into(),
                    permanent: false,
                });
            }
            let p = request.scope.require::<Principal>()?;
            let chunk = Bytes::from(format!(
                "{} {} {} {}",
                p.as_str(),
                request.path,
                request.query,
                request.request_id.as_str()
            ));
            let body: SsrBody = if request.query == "cut" {
                // Pending first, so that hyper sends what it has.
                Box::pin(stream::iter([Ok(chunk)]).chain(stream::once(async {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    panic!("the stream knows hunter2")
                })))
            } else {
                Box::pin(stream::iter([Ok(chunk)]).chain(stream::pending()))
            };
            Ok(SsrResponse::Html { status: 200, body })
        })
    }
}

async fn open(addr: std::net::SocketAddr, method: &str, path: &str, headers: &str) -> TcpStream {
    let mut conn = TcpStream::connect(addr).await.unwrap();
    conn.write_all(
        format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{headers}\r\n"
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    conn
}
async fn request(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    headers: &str,
) -> (u16, String, String) {
    let mut conn = open(addr, method, path, headers).await;
    let mut data = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), conn.read_to_end(&mut data))
        .await
        .unwrap()
        .unwrap();
    let text = String::from_utf8(data).unwrap();
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    (
        head.split_whitespace().nth(1).unwrap().parse().unwrap(),
        head.to_ascii_lowercase(),
        body.into(),
    )
}

#[tokio::test]
async fn guarded_files_atomic_reloads_and_disconnect_during_ssr() {
    let last = Arc::new(Mutex::new(None));
    let renderer = |id: &str| {
        Some(Arc::new(Render {
            id: id.into(),
            last: last.clone(),
        }) as Arc<dyn SergeSsrHandler>)
    };
    let one = tempfile::tempdir().unwrap();
    let first = Ulid::new().to_string();
    bundle(one.path(), &first, "first.js");
    let policy = Policies::new()
        .public("/")
        .guard("/private", Signed)
        .guard("/live", Signed);
    assert!(SergeHost::open(one.path(), Policies::new(), renderer(&first)).is_err());
    assert!(SergeHost::open(one.path(), policy.clone(), None).is_err());
    assert!(
        SergeHost::open(
            one.path(),
            policy.clone(),
            renderer(&Ulid::new().to_string())
        )
        .is_err()
    );
    let site = SergeHost::open(one.path(), policy, renderer(&first)).unwrap();
    let http = orbic::http_app(OrbicApp::new().provide(site)).unwrap();
    let host = http.pipeline().provided::<SergeHost>().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, halt) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(http.serve(listener, async {
        let _ = halt.await;
    }));
    let (code, head, html) = request(addr, "GET", "/", "").await;
    assert_eq!(code, 200);
    assert_eq!(html, format!("page {first}"));
    assert!(head.contains("cache-control: no-cache"));
    let etag = head.lines().find_map(|l| l.strip_prefix("etag: ")).unwrap();
    let conditional = format!("If-None-Match: W/{etag}\r\n");
    assert_eq!(request(addr, "GET", "/", &conditional).await.0, 304);
    let auth = "Authorization: Bearer local-session\r\n";
    let (denied, headers, _) = request(addr, "GET", "/private", &conditional).await;
    assert_eq!(denied, 401);
    assert!(headers.contains("ratelimit-remaining: 8"));
    assert_eq!(request(addr, "HEAD", "/private", &conditional).await.0, 401);
    let (code, h, b) = request(addr, "HEAD", "/private", auth).await;
    assert_eq!(code, 200);
    assert!(b.is_empty() && h.contains("private, no-store"));
    assert!(h.contains("ratelimit-limit: 10"));
    assert_eq!(
        request(addr, "GET", "/private", &format!("{auth}{conditional}"))
            .await
            .0,
        304
    );
    assert_eq!(request(addr, "POST", "/", "").await.0, 405);
    for path in ["/missing", "/v1/missing", "/assets/missing", "/page.html"] {
        assert_eq!(request(addr, "GET", path, "").await.0, 404);
    }
    assert_eq!(request(addr, "GET", "/redirect", "").await.0, 307);
    assert_eq!(request(addr, "GET", "/redirect?bad", "").await.0, 500);
    assert_eq!(request(addr, "GET", "/live/3", "").await.0, 401);
    let mut stream = open(
        addr,
        "GET",
        "/live/3?n=7",
        &format!("{auth}X-Request-Id: reader-123\r\n"),
    )
    .await;
    let mut received = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut buf = [0; 256];
        while !String::from_utf8_lossy(&received).contains("reader /live/3 n=7 reader-123") {
            let n = stream.read(&mut buf).await.unwrap();
            assert_ne!(n, 0);
            received.extend_from_slice(&buf[..n]);
        }
    })
    .await
    .unwrap();
    let scope = last.lock().unwrap().clone().unwrap();
    assert!(!scope.is_disposed());
    let two = tempfile::tempdir().unwrap();
    let next = Ulid::new().to_string();
    bundle(two.path(), &next, "second.js");
    fs::remove_file(two.path().join("second.js")).unwrap();
    assert!(host.reload(two.path(), renderer(&next)).is_err());
    assert_eq!(
        request(addr, "GET", "/", "").await.2,
        format!("page {first}")
    );
    fs::write(two.path().join("second.js"), "abc").unwrap();
    host.reload(two.path(), renderer(&next)).unwrap();
    assert_eq!(
        request(addr, "GET", "/", "").await.2,
        format!("page {next}")
    );
    for f in ["first.js", "second.js"] {
        let (code, head, data) = request(addr, "GET", &format!("/assets/{DIGEST}/{f}"), "").await;
        assert_eq!((code, data.as_str()), (200, "abc"));
        assert!(head.contains("immutable"));
    }
    drop(stream);
    tokio::time::timeout(Duration::from_secs(3), scope.cancellation().cancelled())
        .await
        .unwrap();
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}

/// `docs/03-adapters-and-pipeline.md` §1, 패닉: pages do not go through the
/// pipeline, so the HTTP adapter catches for them.
#[tokio::test]
async fn a_panicking_page_is_a_500_and_a_panicking_stream_is_cut() {
    let root = tempfile::tempdir().unwrap();
    let build = Ulid::new().to_string();
    bundle(root.path(), &build, "first.js");
    let render = Arc::new(Render {
        id: build,
        last: Arc::default(),
    });
    let policy = Policies::new().public("/").guard("/live", Signed);
    let site = SergeHost::open(root.path(), policy, Some(render)).unwrap();
    let http = orbic::http_app(OrbicApp::new().provide(site)).unwrap();
    let pipeline = http.pipeline().clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, halt) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(http.serve(listener, async {
        let _ = halt.await;
    }));
    let auth = "Authorization: Bearer local-session\r\nX-Request-Id: page-1\r\n";

    let (code, head, body) = request(addr, "GET", "/live/3?panic", auth).await;
    assert_eq!(code, 500, "{head}");
    assert!(head.contains("content-type: application/json"), "{head}");
    assert!(body.contains(r#""code":"internal_error""#), "{body}");
    assert!(body.contains(r#""requestId":"page-1""#), "{body}");
    assert!(!body.contains("hunter2"), "{body}");

    // The head is out: the stream ends without its last (empty) chunk.
    let (code, _, body) = request(addr, "GET", "/live/3?cut", auth).await;
    assert_eq!(code, 200);
    assert!(body.contains("reader /live/3 cut page-1"), "{body}");
    assert!(!body.ends_with("0\r\n\r\n"), "{body}");

    assert_eq!(request(addr, "GET", "/", "").await.0, 200);
    assert_eq!(pipeline.in_flight(), 0);
    // The site leaves the probes to the adapter.
    for probe in ["/health", "/health/ready"] {
        let (code, _, body) = request(addr, "GET", probe, "").await;
        assert_eq!((code, body.as_str()), (200, "ok"), "{probe}");
    }
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}

/// `docs/03-adapters-and-pipeline.md` §1, 요청 추적: a page request has the
/// same span as an API one, and a child that lasts as long as its stream.
#[tokio::test]
async fn a_page_continues_the_callers_trace() {
    use hyve::trace::{Kind, Record, TraceContext, Tracer};
    const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
    let auth = format!(
        "traceparent: 00-{TRACE}-00f067aa0ba902b7-01\r\nAuthorization: Bearer local-session\r\n"
    );

    let start = async |tracer: Option<Tracer>| {
        let root = tempfile::tempdir().unwrap();
        let build = Ulid::new().to_string();
        bundle(root.path(), &build, "first.js");
        let last = Arc::new(Mutex::new(None));
        let render = Arc::new(Render {
            id: build,
            last: last.clone(),
        });
        let policy = Policies::new().public("/").guard("/live", Signed);
        let site = SergeHost::open(root.path(), policy, Some(render)).unwrap();
        let mut app = OrbicApp::new().provide(site);
        if let Some(tracer) = tracer {
            app = app.provide(tracer);
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(orbic::serve(app, listener, std::future::pending()));
        (addr, last, server)
    };

    // Without a tracer the trace still reaches what the page calls.
    let (addr, last, server) = start(None).await;
    let stream = open(addr, "GET", "/live/3", &auth).await;
    let scope = loop {
        // While the page streams: afterwards its scope is empty.
        if let Some(scope) = last.lock().unwrap().clone() {
            break scope;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    let context = scope.get::<TraceContext>().unwrap();
    assert_eq!(context.trace_id.to_string(), TRACE);
    drop(stream);
    server.abort();

    let records: Arc<Mutex<Vec<Record>>> = Arc::default();
    let sink = records.clone();
    let tracer = Tracer::new(move |r| sink.lock().unwrap().push(r));
    let (addr, _, server) = start(Some(tracer)).await;
    let take = || std::mem::take(&mut *records.lock().unwrap());
    let stream = open(addr, "GET", "/live/3", &auth).await;
    let mut seen = Vec::new();
    while !seen.iter().any(|r: &Record| r.kind == Kind::Close) {
        tokio::time::sleep(Duration::from_millis(5)).await;
        seen.append(&mut take());
    }
    let names: Vec<_> = seen.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "GET /live/{id}",
            "/live/{id}",
            "http.server.request.duration",
            "GET /live/{id}"
        ]
    );
    let (of_request, of_page) = (&seen[0].context, &seen[1].context);
    assert_eq!(of_request.trace_id.to_string(), TRACE);
    assert_eq!(of_page.trace_id, of_request.trace_id);
    assert_eq!(of_page.parent, Some(of_request.span_id));
    drop(stream);
    while take().iter().all(|r| r.kind != Kind::Close) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Everything the site answers, by its route.
    for (path, name, status) in [
        (format!("/assets/{DIGEST}/first.js"), "GET /assets", 200),
        ("/missing".to_owned(), "GET", 404),
        ("/live/3".to_owned(), "GET /live/{id}", 401),
        ("/redirect?panic".to_owned(), "GET /redirect", 500),
    ] {
        assert_eq!(request(addr, "GET", &path, "").await.0, status, "{path}");
        let records = take();
        let outcome = (records.iter())
            .find(|r| matches!(r.kind, Kind::Gauge(_)))
            .unwrap();
        assert_eq!(records[0].name, name, "{path}");
        let fields = format!("{:?}", outcome.fields);
        assert!(fields.contains(&format!("Int({status})")), "{fields}");
        assert_eq!(fields.contains("error.type"), status == 500, "{fields}");
    }
    server.abort();
}
