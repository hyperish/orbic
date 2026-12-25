//! A server with the `otlp` feature sends its request spans to the collector
//! the environment names, and does not depend on that collector
//! (`docs/03-adapters-and-pipeline.md` §1, OTLP 내보내기). The variables are
//! the process's, so each server here is a process of its own.
#![cfg(feature = "otlp")]

use std::net::SocketAddr;
use std::process::Stdio;
use std::time::{Duration, Instant};

use hyve::HyveResult;
use orbic::{Cache, OrbicApp, component};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

async fn hello() -> HyveResult<String> {
    Ok("hello".into())
}

/// The server process: says where it listens, and stops when its input ends.
#[tokio::test]
#[ignore = "a helper process of the tests below"]
async fn server() {
    let app = OrbicApp::new()
        .provide(Cache::in_memory())
        .mount("/v1", component().get("/hello/{name}", hello));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    println!("\nlistening {}", listener.local_addr().unwrap());
    let stop = async {
        let _ = tokio::io::stdin().read_to_end(&mut Vec::new()).await;
    };
    orbic::serve(app, listener, stop).await.unwrap();
}

struct Server {
    process: Child,
    addr: SocketAddr,
}

impl Server {
    async fn start(endpoint: Option<&str>) -> Server {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "server", "--ignored", "--nocapture"]);
        for (name, _) in std::env::vars().filter(|(name, _)| name.starts_with("OTEL_")) {
            command.env_remove(name);
        }
        command.env("OTEL_BSP_SCHEDULE_DELAY", "50");
        if let Some(endpoint) = endpoint {
            command.env("OTEL_EXPORTER_OTLP_ENDPOINT", endpoint);
        }
        let mut process = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(process.stdout.take().unwrap()).lines();
        let addr = loop {
            let line = lines.next_line().await.unwrap().expect("an address");
            if let Some(addr) = line.strip_prefix("listening ") {
                break addr.parse().unwrap();
            }
        };
        // Keeps the pipe open and empty.
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
        Server { process, addr }
    }

    /// The time one request took.
    async fn hello(&self) -> Duration {
        let start = Instant::now();
        let answer = reqwest::Client::new()
            .get(format!("http://{}/v1/hello/ada", self.addr))
            .header("traceparent", format!("00-{TRACE}-00f067aa0ba902b7-01"))
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), 200);
        start.elapsed()
    }

    /// Stops it as an operator would; how long that took and what it wrote.
    async fn stop(mut self) -> (Duration, String) {
        let start = Instant::now();
        drop(self.process.stdin.take());
        let output = self.process.wait_with_output().await.unwrap();
        let errors = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{errors}");
        (start.elapsed(), errors)
    }
}

/// Answers export after export with the statuses it is told, then `200`.
async fn collector(statuses: &'static [u16]) -> (String, mpsc::UnboundedReceiver<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut statuses = statuses.iter();
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            loop {
                stream.read_buf(&mut request).await.unwrap();
                let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                let length = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .unwrap();
                if request.len() >= end + 4 + length.parse::<usize>().unwrap() {
                    break;
                }
            }
            let status = statuses.next().unwrap_or(&200);
            let answer =
                format!("HTTP/1.1 {status} X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
            stream.write_all(answer.as_bytes()).await.unwrap();
            tx.send(request).unwrap();
        }
    });
    (url, rx)
}

fn contains(bytes: &[u8], part: &[u8]) -> bool {
    bytes.windows(part.len()).any(|w| w == part)
}

#[tokio::test]
async fn a_request_reaches_the_collector() {
    let (url, mut exports) = collector(&[]).await;
    let server = Server::start(Some(&url)).await;
    server.hello().await;
    let export = tokio::time::timeout(Duration::from_secs(10), exports.recv())
        .await
        .expect("an export while the server runs")
        .unwrap();
    assert!(export.starts_with(b"POST /v1/traces "));
    let trace: Vec<u8> = (0..16)
        .map(|i| u8::from_str_radix(&TRACE[2 * i..2 * i + 2], 16).unwrap())
        .collect();
    assert!(contains(&export, &trace), "the caller's trace");
    assert!(contains(&export, b"GET /v1/hello/{name}"));
    assert!(!contains(&export, b"ada"), "the path stays out");

    // What the last batch has not sent yet goes out with the shutdown.
    server.hello().await;
    let (_, errors) = server.stop().await;
    assert!(exports.try_recv().is_ok(), "{errors}");
    assert!(!errors.contains("orbic:"), "{errors}");
}

#[tokio::test]
async fn a_broken_collector_does_not_reach_the_requests() {
    // Accepts connections and never answers.
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", silent.local_addr().unwrap());
    let server = Server::start(Some(&url)).await;
    for _ in 0..20 {
        assert!(server.hello().await < Duration::from_secs(1));
    }
    let (took, errors) = server.stop().await;
    assert!(took < Duration::from_secs(8), "{took:?}");
    assert!(
        errors.contains("orbic: the last traces may be lost"),
        "{errors}"
    );

    // Refuses, then recovers: a line for each, whatever the number of batches.
    let (url, mut exports) = collector(&[400, 400, 400]).await;
    let server = Server::start(Some(&url)).await;
    for _ in 0..5 {
        server.hello().await;
        exports.recv().await.unwrap();
    }
    let (_, errors) = server.stop().await;
    let lines: Vec<_> = errors.lines().filter(|l| l.starts_with("orbic:")).collect();
    assert_eq!(
        lines,
        [
            "orbic: traces are not reaching the collector: \
             Operation failed: HTTP export failed with status code: 400",
            "orbic: traces are reaching the collector again",
        ]
    );
}

#[tokio::test]
async fn without_an_endpoint_there_is_nothing() {
    let server = Server::start(None).await;
    server.hello().await;
    let (_, errors) = server.stop().await;
    assert!(!errors.contains("orbic"), "{errors}");
}
