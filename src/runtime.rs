use std::future::Future;
use std::pin::Pin;
use std::sync::LazyLock;
use std::task::{Context, Poll};

use anyhow::Result;
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

/// Network I/O runs on Tokio; the UI awaits results on its own executor.
static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("minits-io")
        .enable_all()
        .build()
        .expect("failed to start the I/O runtime")
});

/// Runs `future` on the I/O runtime. Dropping the returned [`Job`] cancels it.
pub fn spawn<T: Send + 'static>(
    future: impl Future<Output = Result<T>> + Send + 'static,
) -> Job<T> {
    Job(RUNTIME.spawn(future))
}

pub struct Job<T>(JoinHandle<Result<T>>);

impl<T> Future for Job<T> {
    type Output = Result<T>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(cx).map(|result| result?)
    }
}

impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancellation_is_reported_to_the_caller() {
        let job = spawn::<()>(std::future::pending());
        job.0.abort();
        let error = job.await.unwrap_err();
        assert!(
            error
                .downcast_ref::<tokio::task::JoinError>()
                .unwrap()
                .is_cancelled()
        );
    }
}
