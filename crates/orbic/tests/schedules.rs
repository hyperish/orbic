//! Serving starts component timers, while TestClient stays deterministic.
#![cfg(feature = "jobs")]

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use hyve::{HyveResult, Scope, Value};
use orbic::{
    Cache, Db, OrbicApp, TestClient, component,
    jobs::{Job, JobQueue},
};

#[tokio::test]
async fn component_timer_runs_only_in_the_server_with_its_dependencies() {
    let queue = JobQueue::new(Db::in_memory().await).await.unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    async fn task() -> HyveResult<()> {
        let scope = Scope::current().unwrap();
        assert_eq!(scope.require::<Job>()?.payload, Value::Null);
        scope
            .require::<Arc<AtomicUsize>>()?
            .fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    let app = || {
        OrbicApp::new()
            .provide(Cache::in_memory())
            .provide(queue.clone())
            .mount(
                "/notes",
                component().provide(count.clone()).every("30ms", task),
            )
    };
    let client = TestClient::new(app());
    assert_eq!(client.pipeline().schedules().len(), 1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(count.load(Ordering::Relaxed), 0);
    let socket = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let shutdown = async {
        while count.load(Ordering::Relaxed) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(
        Duration::from_secs(5),
        orbic::serve(app(), socket, shutdown),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(count.load(Ordering::Relaxed), 1);
    assert!(
        OrbicApp::new()
            .mount("/notes", component().every("xx", task))
            .build()
            .is_err()
    );
}

/// Closures in one component share a type name; `every` keeps them apart
/// by declaration order, while explicit names must still be unique.
#[test]
fn closures_in_one_component_get_distinct_schedule_names() {
    let pipeline = OrbicApp::new()
        .mount(
            "/jobs",
            component()
                .every("1m", || async { Ok(()) })
                .every("1h", || async { Ok(()) })
                .every("1d", || async { Ok(()) }),
        )
        .build()
        .unwrap();
    let names: Vec<_> = pipeline
        .schedules()
        .iter()
        .map(|t| t.name.clone())
        .collect();
    assert_eq!(names.len(), 3);
    assert!(!names[0].contains('#'), "{names:?}");
    assert!(
        names[1].ends_with("#2") && names[2].ends_with("#3"),
        "{names:?}"
    );
    let duplicate = OrbicApp::new()
        .mount(
            "/jobs",
            component()
                .scheduled("sweep", orbic::Schedule::every("1m"), || async { Ok(()) })
                .scheduled("sweep", orbic::Schedule::every("1h"), || async { Ok(()) }),
        )
        .build();
    assert!(duplicate.is_err());
}
