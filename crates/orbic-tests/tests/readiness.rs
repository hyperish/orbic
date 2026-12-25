//! `/health/ready` follows the database, `/health` does not
//! (`docs/03-adapters-and-pipeline.md` §1, 준비 상태).
#![cfg(feature = "server")]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use hyve::api::Method;
use hyve::prelude::*;
use orbic::__private::db::testing::TempPostgres;
use orbic::{Cache, Db, HttpApp, HttpConfig, OrbicApp, PoolConfig, TestClient, component};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;

/// Longer than an answer is reused.
const FRESH: Duration = Duration::from_millis(1100);

#[derive(Clone, Copy, PartialEq, Debug)]
enum Link {
    Up,
    /// Nothing listens; open connections are cut.
    Refused,
    /// Connections open and stay silent, as behind a dead route.
    Silent,
}

/// A TCP relay in front of the test server, to take the database away and
/// give it back without touching the server.
struct Relay {
    addr: SocketAddr,
    link: watch::Sender<Link>,
}

impl Relay {
    async fn start(upstream: String) -> Relay {
        let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = first.local_addr().unwrap();
        let (link, mut state) = watch::channel(Link::Up);
        tokio::spawn(async move {
            let mut listener = Some(first);
            loop {
                let now = *state.borrow_and_update();
                let mut open = JoinSet::new();
                if now == Link::Refused {
                    drop(listener.take());
                } else if listener.is_none() {
                    listener = Some(TcpListener::bind(addr).await.unwrap());
                }
                loop {
                    let accept = async {
                        match &listener {
                            Some(l) => l.accept().await.unwrap().0,
                            None => std::future::pending().await,
                        }
                    };
                    tokio::select! {
                        changed = state.changed() => {
                            if changed.is_err() {
                                return;
                            }
                            break; // Dropping `open` cuts its connections.
                        }
                        mut client = accept => {
                            let upstream = upstream.clone();
                            open.spawn(async move {
                                if now == Link::Silent {
                                    std::future::pending::<()>().await;
                                }
                                let mut server = TcpStream::connect(upstream).await.unwrap();
                                let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                            });
                        }
                    }
                }
            }
        });
        Relay { addr, link }
    }

    fn set(&self, link: Link) {
        self.link.send(link).unwrap();
    }
}

async fn ping() -> HyveResult<String> {
    Ok("pong".into())
}

fn app() -> OrbicApp {
    OrbicApp::new()
        .provide(Cache::in_memory())
        .route(Method::Get, "/ping", ping)
}

async fn probe(client: &TestClient, path: &str) -> (u16, String) {
    let r = client.get(path).send().await;
    assert_eq!(r.header("content-type"), Some("text/plain; charset=utf-8"));
    assert!(r.header("x-request-id").is_some());
    (r.status().as_u16(), r.text().to_owned())
}

fn ok() -> (u16, String) {
    (200, "ok".into())
}

fn unavailable() -> (u16, String) {
    (503, "database unavailable".into())
}

#[hyve::test]
async fn an_outage_takes_the_server_out_of_rotation_but_not_down() {
    let server = TempPostgres::new().await;
    let url = server.url();
    let upstream = url
        .split_once('@')
        .and_then(|(_, rest)| rest.split_once('/'))
        .map(|(host, _)| host.to_owned())
        .expect("user@host:port/name");
    let relay = Relay::start(upstream.clone()).await;
    let through = url.replacen(&upstream, &relay.addr.to_string(), 1);
    // Provided in a component: the root's values alone would miss it.
    let db = Db::connect(&through).await.unwrap();
    let client = TestClient::new(app().mount("/v1", component().provide(db).get("/ping", ping)));
    assert_eq!(probe(&client, "/health/ready").await, ok());

    for outage in [Link::Refused, Link::Silent] {
        relay.set(outage);
        tokio::time::sleep(FRESH).await;
        let started = Instant::now();
        assert_eq!(
            probe(&client, "/health/ready").await,
            unavailable(),
            "{outage:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{outage:?}: the answer took {:?}",
            started.elapsed()
        );
        // Alive all the while: nothing should restart it.
        assert_eq!(probe(&client, "/health").await, ok(), "{outage:?}");
        assert_eq!(client.get("/ping").send().await.status(), 200);

        relay.set(Link::Up);
        let started = Instant::now();
        while probe(&client, "/health/ready").await != ok() {
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "{outage:?}: not ready after the database came back"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    client.pipeline().begin_shutdown();
    assert_eq!(
        probe(&client, "/health/ready").await,
        (503, "shutting down".into())
    );
}

#[hyve::test]
async fn sqlite_and_apps_without_a_database() {
    assert_eq!(probe(&TestClient::new(app()), "/health/ready").await, ok());
    let db = Db::in_memory().await;
    let client = TestClient::new(app().provide(db.clone()));
    assert_eq!(probe(&client, "/health/ready").await, ok());
    db.close().await;
    tokio::time::sleep(FRESH).await;
    assert_eq!(probe(&client, "/health/ready").await, unavailable());
    assert_eq!(probe(&client, "/health").await, ok());
}

/// A server that cannot get a connection cannot serve requests that need one.
#[hyve::test]
async fn an_exhausted_pool_is_not_ready_within_the_probe_timeout() {
    let config = PoolConfig::default().max_connections(1);
    let db = Db::connect_with("sqlite::memory:", config).await.unwrap();
    let client = TestClient::new(
        app()
            .provide(db.clone())
            .provide(HttpConfig::default().ready_timeout(Duration::from_millis(100))),
    );
    db.tx(|_| async {
        let started = Instant::now();
        assert_eq!(probe(&client, "/health/ready").await, unavailable());
        // The pool itself would wait 5 s.
        assert!(started.elapsed() < Duration::from_secs(2));
        Ok(())
    })
    .await
    .unwrap();
    tokio::time::sleep(FRESH).await;
    assert_eq!(probe(&client, "/health/ready").await, ok());
}

/// Anyone may call it, so probes must not add up to load on the database.
#[hyve::test]
async fn probes_share_one_check_a_second() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let http = HttpApp::new(app().build().unwrap())
        .unwrap()
        .ready_when("queue", move || {
            let calls = counted.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                match calls.fetch_add(1, Ordering::SeqCst) {
                    0 => Ok(()),
                    1 => panic!("a broken check"),
                    _ => Err(HyveError::internal("the queue's password is hunter2")),
                }
            }
        });
    let http = Arc::new(http);
    let ask = |http: Arc<HttpApp>| async move {
        // Not a trusted proxy, and plain HTTP: probes are exempt, like /health.
        let peer = "203.0.113.9:5000".parse().unwrap();
        let request = http::Request::get("/health/ready")
            .body(Bytes::new())
            .unwrap();
        let r = http.handle(request, peer).await;
        (
            r.status().as_u16(),
            String::from_utf8(r.into_body().to_vec()).unwrap(),
        )
    };
    let mut probes = JoinSet::new();
    for _ in 0..50 {
        probes.spawn(ask(http.clone()));
    }
    while let Some(answer) = probes.join_next().await {
        assert_eq!(answer.unwrap(), ok());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    for _ in 0..2 {
        tokio::time::sleep(FRESH).await;
        assert_eq!(ask(http.clone()).await, (503, "queue unavailable".into()));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[test]
fn the_path_is_reserved_and_the_timeout_checked() {
    let e = HttpApp::new(
        OrbicApp::new()
            .provide(HttpConfig::default().ready_timeout(Duration::ZERO))
            .route(Method::Get, "/health/ready", ping)
            .build()
            .unwrap(),
    )
    .unwrap_err()
    .to_string();
    assert!(
        e.contains("`/health/ready` is answered by the HTTP adapter"),
        "{e}"
    );
    assert!(e.contains("ready_timeout: 0"), "{e}");
}
