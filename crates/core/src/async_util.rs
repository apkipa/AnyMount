use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use crate::error::{VfsError, VfsResult};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Owned future resolving when a [`CancelToken`] (or any ancestor) is cancelled.
pub type CancelledFuture = WaitForCancellationFutureOwned;

/// Dual sync/async return value: zero heap allocation on sync `Ready` fast-paths,
/// seamlessly awaitable as a `Future + Unpin` on async paths.
pub struct MaybeAsync<T> {
    state: MaybeAsyncState<T>,
}

enum MaybeAsyncState<T> {
    Ready(T),
    Pending(BoxFuture<'static, T>),
    Done,
}

impl<T> fmt::Debug for MaybeAsync<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.state {
            MaybeAsyncState::Ready(_) => f.write_str("MaybeAsync::Ready(..)"),
            MaybeAsyncState::Pending(_) => f.write_str("MaybeAsync::Pending(..)"),
            MaybeAsyncState::Done => f.write_str("MaybeAsync::Done"),
        }
    }
}

impl<T> Unpin for MaybeAsync<T> {}

impl<T> MaybeAsync<T> {
    #[inline]
    pub fn ready(val: T) -> Self {
        Self {
            state: MaybeAsyncState::Ready(val),
        }
    }

    #[inline]
    pub fn pending<F>(fut: F) -> Self
    where
        F: Future<Output = T> + Send + 'static,
    {
        Self {
            state: MaybeAsyncState::Pending(Box::pin(fut)),
        }
    }

    #[inline]
    pub fn from_boxed(fut: BoxFuture<'static, T>) -> Self {
        Self {
            state: MaybeAsyncState::Pending(fut),
        }
    }

    #[inline]
    pub fn is_ready(&self) -> bool {
        matches!(self.state, MaybeAsyncState::Ready(_))
    }

    #[inline]
    pub fn try_into_ready(self) -> Result<T, BoxFuture<'static, T>> {
        match self.state {
            MaybeAsyncState::Ready(v) => Ok(v),
            MaybeAsyncState::Pending(fut) => Err(fut),
            MaybeAsyncState::Done => panic!("MaybeAsync consumed after completion"),
        }
    }

    #[inline]
    pub fn unwrap_ready(self) -> T {
        match self.try_into_ready() {
            Ok(v) => v,
            Err(_) => panic!("expected MaybeAsync::Ready, got Pending"),
        }
    }

    pub fn map<U, F>(self, f: F) -> MaybeAsync<U>
    where
        T: Send + 'static,
        U: Send + 'static,
        F: FnOnce(T) -> U + Send + 'static,
    {
        match self.state {
            MaybeAsyncState::Ready(v) => MaybeAsync::ready(f(v)),
            MaybeAsyncState::Pending(fut) => MaybeAsync::pending(async move { f(fut.await) }),
            MaybeAsyncState::Done => panic!("MaybeAsync mapped after completion"),
        }
    }

    pub fn and_then<U, F>(self, f: F) -> MaybeAsync<U>
    where
        T: Send + 'static,
        U: Send + 'static,
        F: FnOnce(T) -> MaybeAsync<U> + Send + 'static,
    {
        match self.state {
            MaybeAsyncState::Ready(v) => f(v),
            MaybeAsyncState::Pending(fut) => MaybeAsync::pending(async move { f(fut.await).await }),
            MaybeAsyncState::Done => panic!("MaybeAsync chained after completion"),
        }
    }
}

impl<T> Future for MaybeAsync<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match &mut this.state {
            MaybeAsyncState::Ready(_) => {
                let prev = std::mem::replace(&mut this.state, MaybeAsyncState::Done);
                match prev {
                    MaybeAsyncState::Ready(v) => Poll::Ready(v),
                    _ => unreachable!(),
                }
            }
            MaybeAsyncState::Pending(fut) => match fut.as_mut().poll(cx) {
                Poll::Ready(v) => {
                    this.state = MaybeAsyncState::Done;
                    Poll::Ready(v)
                }
                Poll::Pending => Poll::Pending,
            },
            MaybeAsyncState::Done => panic!("MaybeAsync polled after completion"),
        }
    }
}

/// Polls a batch of `BoxFuture<'static, VfsResult<T>>` concurrently without extra dependencies,
/// preserving output order and cancelling (dropping) all sibling futures on the first error.
pub(crate) struct TryJoinAll<T> {
    futs: Vec<Option<BoxFuture<'static, VfsResult<T>>>>,
    results: Vec<Option<T>>,
    remaining: usize,
}

impl<T> Unpin for TryJoinAll<T> {}

impl<T> TryJoinAll<T> {
    pub(crate) fn new(futs: Vec<BoxFuture<'static, VfsResult<T>>>) -> Self {
        let len = futs.len();
        Self {
            futs: futs.into_iter().map(Some).collect(),
            results: (0..len).map(|_| None).collect(),
            remaining: len,
        }
    }
}

impl<T> Future for TryJoinAll<T> {
    type Output = VfsResult<Vec<T>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        for idx in 0..this.futs.len() {
            let Some(fut) = this.futs[idx].as_mut() else {
                continue;
            };
            match fut.as_mut().poll(cx) {
                Poll::Ready(Ok(val)) => {
                    this.futs[idx] = None;
                    this.results[idx] = Some(val);
                    this.remaining -= 1;
                }
                Poll::Ready(Err(e)) => {
                    this.futs.clear();
                    return Poll::Ready(Err(e));
                }
                Poll::Pending => {}
            }
        }
        if this.remaining == 0 {
            let out = this
                .results
                .iter_mut()
                .map(|slot| slot.take().expect("TryJoinAll result missing"))
                .collect();
            Poll::Ready(Ok(out))
        } else {
            Poll::Pending
        }
    }
}

/// Cooperative cancellation token backed by `tokio_util::sync::CancellationToken`
/// (runtime-agnostic; parent->child propagation and zero-leak async waiters).
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    inner: CancellationToken,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }

    #[inline]
    pub fn check(&self) -> VfsResult<()> {
        if self.is_cancelled() {
            Err(VfsError::cancelled())
        } else {
            Ok(())
        }
    }

    /// Cancels this token and all derived children (idempotent, deadlock-free).
    pub fn cancel(&self) {
        self.inner.cancel();
    }

    /// Creates a child token cancelled automatically when this parent is cancelled.
    pub fn child(&self) -> Self {
        Self {
            inner: self.inner.child_token(),
        }
    }

    /// Returns a future resolving when this token is cancelled.
    pub fn cancelled(&self) -> CancelledFuture {
        self.inner.clone().cancelled_owned()
    }
}

/// Pure cross-cutting request context (1 pointer = 8 bytes; zero source/Sink leakage).
#[derive(Debug, Clone, Default)]
pub struct IoCtx {
    pub cancel: CancelToken,
}

impl IoCtx {
    pub fn new(cancel: CancelToken) -> Self {
        Self { cancel }
    }
}

/// Static execution model declared by each Sink to the Graph Compiler for compile-time driver binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SinkExecModel {
    SyncThreadPool,
    AsyncEventLoop,
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::Waker;

    use super::*;

    struct CountingWake(AtomicBool);
    impl std::task::Wake for CountingWake {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }

    #[test]
    fn cancel_token_propagates_and_wakes_children() {
        let root = CancelToken::new();
        let wake_flag = Arc::new(CountingWake(AtomicBool::new(false)));
        let waker = Waker::from(Arc::clone(&wake_flag));
        let mut cx = Context::from_waker(&waker);

        let active_child = root.child();
        let mut active_fut = Box::pin(active_child.cancelled());
        assert_eq!(active_fut.as_mut().poll(&mut cx), Poll::Pending);

        root.cancel();
        assert!(root.is_cancelled());
        assert!(active_child.is_cancelled());
        assert!(wake_flag.0.load(Ordering::Acquire));
        assert_eq!(active_fut.as_mut().poll(&mut cx), Poll::Ready(()));
    }
}
