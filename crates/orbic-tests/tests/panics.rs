//! A panicking handler or guard is a `500 internal_error`, and the
//! connection, the server and the request's bookkeeping survive it
//! (`docs/03-adapters-and-pipeline.md` §1, 패닉).
#![cfg(feature = "server")]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use hyve::api::{BoxFuture, ErrorWire, Method, ServerFn, StubFn, provide_transport};
use hyve::prelude::*;
use hyve::serde::Binary;
use orbic::{Cache, InProcess, OrbicApp, TestClient, component};
use orbic_core::{Guard, GuardCtx};
use orbic_tests::{AuthGuard, CurrentUser, Store, User, add_note};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

const SECRET: &str = "hunter2";

async fn boom() -> HyveResult<String> {
    // After a suspension, so the panic is not in the first poll.
    tokio::task::yield_now().await;
    panic!("the password is {SECRET}")
}

async fn odd() -> HyveResult<String> {
    std::panic::panic_any(7u8)
}

static ONCE: AtomicUsize = AtomicUsize::new(0);

/// Panics the first time only.
async fn once() -> HyveResult<String> {
    if ONCE.fetch_add(1, Ordering::SeqCst) == 0 {
        panic!("first call");
    }
    Ok("second call".into())
}

async fn ping() -> HyveResult<String> {
    Ok("pong".into())
}

struct Trap;

impl Guard for Trap {
    fn name(&self) -> &'static str {
        "Trap"
    }
    fn check<'a>(&'a self, _: &'a mut GuardCtx<'_>) -> BoxFuture<'a, HyveResult<()>> {
        Box::pin(async { panic!("in a guard") })
    }
}

fn app() -> OrbicApp {
    OrbicApp::new()
        .provide(Cache::in_memory())
        .route(Method::Get, "/ping", ping)
        .route(Method::Get, "/boom", boom)
        .route(Method::Get, "/odd", odd)
        .mount("/trap", component().wrap(Trap).get("/", ping))
        .mount(
            "/me",
            component()
                .wrap(AuthGuard::require_user())
                .post("/once", once),
        )
}

/// One response off a kept-alive connection; `None` if the server closed it
/// without one.
async fn read_response(stream: &mut TcpStream) -> Option<String> {
    let mut out = Vec::new();
    let mut buf = [0u8; 2048];
    loop {
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
            .await
            .expect("an answer or a closed connection")
            .ok()?;
        if n == 0 {
            return None;
        }
        out.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&out);
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "))
                .expect("a length")
                .parse()
                .unwrap();
            if body.len() >= length {
                return Some(text.into_owned());
            }
        }
    }
}

async fn get(stream: &mut TcpStream, path: &str) -> Option<String> {
    let request =
        format!("GET {path} HTTP/1.1\r\nhost: localhost\r\nx-request-id: panic-1\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    read_response(stream).await
}

#[hyve::test]
async fn a_panic_is_answered_on_its_connection_and_the_server_goes_on() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(orbic::serve(app(), listener, async {
        let _ = stopped.await;
    }));
    let mut stream = TcpStream::connect(addr).await.unwrap();
    for path in ["/boom", "/odd", "/trap"] {
        let r = get(&mut stream, path)
            .await
            .unwrap_or_else(|| panic!("{path}: the connection closed without an answer"));
        assert!(r.starts_with("HTTP/1.1 500 "), "{path}: {r}");
        assert!(r.contains(r#""code":"internal_error""#), "{path}: {r}");
        assert!(r.contains(r#""requestId":"panic-1""#), "{path}: {r}");
        assert!(r.contains("x-request-id: panic-1\r\n"), "{path}: {r}");
        assert!(!r.contains(SECRET) && !r.contains("guard"), "{path}: {r}");
    }
    // The same connection still serves, and the books balance.
    let r = get(&mut stream, "/ping").await.expect("still connected");
    assert!(r.starts_with("HTTP/1.1 200 "), "{r}");
    let metrics = get(&mut stream, "/metrics").await.unwrap();
    assert!(
        metrics.contains("orbic_http_requests_total{class=\"5xx\"} 3\n")
            && metrics.contains("orbic_http_requests_in_flight 0\n"),
        "{metrics}"
    );
    let _ = stop.send(());
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("drained: no request is still counted as running")
        .unwrap()
        .unwrap();
}

#[hyve::test]
async fn test_client_answers_like_the_server_and_leaves_no_scope_behind() {
    let client = TestClient::new(app());
    let before = Scope::current().expect("the test's own scope");
    let r = client.get("/boom").send().await;
    assert_eq!(r.status(), 500);
    let e = r.error();
    assert_eq!(
        (e.kind(), e.code()),
        (ErrorKind::Internal, "internal_error")
    );
    assert!(!e.is_retryable() && r.header("retry-after").is_none());
    assert!(!r.text().contains(SECRET), "{}", r.text());
    assert!(
        Scope::current().is_some_and(|now| now.ptr_eq(&before)),
        "the request's scope is no longer current"
    );
    assert_eq!(client.pipeline().in_flight(), 0);
    client.pipeline().begin_shutdown();
    client.pipeline().idle().await;
}

#[hyve::test]
async fn a_panic_releases_the_idempotency_key() {
    let user = CurrentUser {
        id: Id::<User>::new(),
        name: "ada".into(),
        admin: false,
    };
    let client = TestClient::new(app()).as_user(user);
    let send = || client.post("/me/once").idempotency_key("k").send();
    assert_eq!(send().await.status(), 500);
    let r = send().await;
    assert_eq!(
        (r.status().as_u16(), r.json::<String>().as_str()),
        (200, "second call"),
        "the key is free again, and the failure was not stored"
    );
}

/// A `#[server]` function behind a guard that panics.
fn panicking_server_fn() -> OrbicApp {
    OrbicApp::new()
        .provide(Cache::in_memory())
        .provide(Store {
            prefix: "panic".into(),
        })
        .mount("/v1", component().wrap(Trap).handle(add_note))
}

#[hyve::test]
async fn every_rail_restores_the_same_error() {
    fn descriptor<F: StubFn<A>, A>(_: F) -> &'static hyve::api::ServerFnDescriptor {
        <F::Marker as ServerFn>::descriptor()
    }
    let client = TestClient::new(panicking_server_fn());
    // The fast rail's error is archived, not an envelope.
    let d = descriptor(add_note);
    let r = client
        .post("/v1/notes")
        .header("hyperish-fn", d.id)
        .header("hyperish-schema", &d.fingerprint_hex())
        .body("application/vnd.hyperish.rkyv", vec![0u8; 8])
        .send()
        .await;
    assert_eq!(r.status(), 500);
    assert_eq!(
        r.header("content-type"),
        Some("application/vnd.hyperish.rkyv")
    );
    let wire = ErrorWire::from_binary(&hyve::serde::AlignedBytes::copy_from(r.bytes())).unwrap();
    assert_eq!(HyveError::from(wire).code(), "internal_error");

    let scope = Scope::root();
    provide_transport(
        &scope,
        std::sync::Arc::new(InProcess::new(client.pipeline().clone())),
    );
    let e = scope
        .scoped(async {
            add_note(orbic_tests::Note {
                text: "hi".into(),
                pinned: false,
            })
            .await
        })
        .await
        .unwrap_err();
    assert_eq!(
        (e.kind(), e.code()),
        (ErrorKind::Internal, "internal_error")
    );
    assert!(!e.message().contains("guard"), "{}", e.message());
}
