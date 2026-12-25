//! Panics as errors: a request that panics fails like any other internal
//! fault (`docs/03-adapters-and-pipeline.md` §1, 패닉).

use std::any::Any;
use std::future::{Future, poll_fn};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::pin;

use hyve_core::{HyveError, RequestId};

/// Runs `work`; a panic in it becomes an `Internal` error carrying the panic
/// message, which [`publish`] logs and hides. Unwinding drops what `work`
/// held (transactions roll back, idempotency keys are released). The process's
/// panic hook still runs first and prints where it happened. With
/// `panic = "abort"` there is nothing to catch.
///
/// Unwind safety: `work` is never polled again after it panicked, and the
/// state requests share (stores behind poison-tolerant locks, atomics, the
/// pool) stays usable when one of them unwinds.
pub async fn catch_panic<T>(work: impl Future<Output = T>) -> Result<T, HyveError> {
    let mut work = pin!(work);
    poll_fn(
        |cx| match catch_unwind(AssertUnwindSafe(|| work.as_mut().poll(cx))) {
            Ok(poll) => poll.map(Ok),
            Err(payload) => std::task::Poll::Ready(Err(HyveError::internal(format!(
                "panicked: {}",
                message(&*payload)
            )))),
        },
    )
    .await
}

/// The text of `panic!("...")`; other payloads (`panic_any`) have none.
fn message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&'static str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("a value that is not text")
}

/// The form of `e` that leaves the server, with the request's ID. What that
/// form hides (internal faults, private `Infra` codes) goes to standard error
/// first: the original survives nowhere else (`docs/04-open-questions.md`,
/// 로그).
pub fn publish(e: HyveError, request_id: &RequestId) -> HyveError {
    let public = e.to_public();
    if public.code() != e.code() || public.message() != e.message() {
        eprintln!(
            "orbic [{}] {:?} {}: {}",
            request_id.as_str(),
            e.kind(),
            e.code(),
            e.message()
        );
    }
    public.with_request_id(request_id.clone())
}
