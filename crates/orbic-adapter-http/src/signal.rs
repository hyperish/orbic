//! The process signals that stop a server (`docs/03-adapters-and-pipeline.md`
//! §1, 2026-12-08).

use std::future::Future;

/// Completes when the process is asked to stop: SIGINT (Ctrl-C) or SIGTERM
/// on Unix, which is what `docker stop`, Kubernetes and systemd send, or
/// Ctrl-C elsewhere. Pass it to [`HttpApp::serve`](crate::HttpApp::serve)
/// (or `orbic::serve`), which then drains: new requests get a retryable
/// `503`, running ones get [`shutdown_grace`](crate::HttpConfig::shutdown_grace)
/// to finish.
///
/// The handlers are installed when this is called, not when the future is
/// first polled, so a signal that arrives while the server is starting
/// still counts. Call it inside the Tokio runtime (`#[tokio::main]`). If the
/// operating system refuses a handler, that signal keeps its default action
/// (it ends the process) and the future never completes on its account.
pub fn shutdown_signal() -> impl Future<Output = ()> + Send + 'static {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let interrupt = signal(SignalKind::interrupt()).ok();
        let terminate = signal(SignalKind::terminate()).ok();
        async move {
            let wait = |s: Option<tokio::signal::unix::Signal>| async move {
                match s {
                    Some(mut s) => {
                        s.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                () = wait(interrupt) => {}
                () = wait(terminate) => {}
            }
        }
    }
    #[cfg(not(unix))]
    {
        // `tokio::signal::ctrl_c()` registers only when first polled; this
        // registers now, like the Unix branch.
        let ctrl_c = tokio::signal::windows::ctrl_c().ok();
        async move {
            match ctrl_c {
                Some(mut c) => {
                    c.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        }
    }
}
