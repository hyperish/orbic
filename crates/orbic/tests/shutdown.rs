//! SIGTERM, as `docker stop`, Kubernetes and systemd send it, drains a
//! server stopped by [`orbic::shutdown_signal`] the way Ctrl-C does
//! (`docs/03-adapters-and-pipeline.md` §1, 2026-12-08).
//!
//! This test signals its own process, so it stays alone in its test binary.
#![cfg(unix)]

use std::sync::Arc;
use std::time::Duration;

use hyve::{Ctx, HyveResult};
use orbic::{OrbicApp, component};
use tokio::sync::Notify;

/// Started requests wait here until released.
struct Gate {
    entered: Notify,
    release: Notify,
}

async fn work(gate: Ctx<Arc<Gate>>) -> HyveResult<String> {
    gate.entered.notify_one();
    gate.release.notified().await;
    Ok("finished".into())
}

#[tokio::test]
async fn sigterm_drains_running_requests_then_stops() {
    let gate = Arc::new(Gate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    let app = OrbicApp::new()
        .provide(orbic::Cache::in_memory())
        .provide(gate.clone())
        .mount("/v1", component().get("/work", work));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // Installed here, before anything below can signal.
    let server = tokio::spawn(orbic::serve(app, listener, orbic::shutdown_signal()));

    let http = reqwest::Client::new();
    let running = tokio::spawn(http.get(format!("http://{addr}/v1/work")).send());
    tokio::time::timeout(Duration::from_secs(10), gate.entered.notified())
        .await
        .expect("the request started");

    let killed = std::process::Command::new("kill")
        .args(["-TERM", &std::process::id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());

    // Draining: the probe says so and new requests are turned away, while
    // the running one is still waiting.
    let mut draining = false;
    for _ in 0..100 {
        match http.get(format!("http://{addr}/health")).send().await {
            Ok(r) if r.status() == 503 => {
                draining = true;
                break;
            }
            // The listener may already be closed: also draining.
            Err(_) => {
                draining = true;
                break;
            }
            Ok(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
    assert!(draining, "SIGTERM did not start the drain");
    assert!(!server.is_finished(), "serve returned before its request");

    gate.release.notify_one();
    let answer = running
        .await
        .unwrap()
        .expect("the running request answered");
    assert_eq!(answer.status(), 200);
    assert_eq!(answer.text().await.unwrap(), r#"{"data":"finished"}"#);
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("serve returned after the drain")
        .unwrap()
        .unwrap();
}
