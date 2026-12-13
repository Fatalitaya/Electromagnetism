//! Poll trials on the calling thread. Suspension retains progress, while deadline and cancellation
//! references belong to the current call.
use std::{
    cell::Cell,
    future::{Future, poll_fn},
    pin::{Pin, pin},
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
struct Slice {
    started: Instant,
    budget: Duration,
    until_clock_check: u8,
}

scoped_tls::scoped_thread_local!(static CANCELLED: std::sync::atomic::AtomicBool);
thread_local! {
    static POOL: std::cell::OnceCell<Option<rayon_core::ThreadPool>> = const { std::cell::OnceCell::new() };
    static HELPER: Cell<bool> = const { Cell::new(false) };
    static SLICE: Cell<Option<Slice>> = const { Cell::new(None) };
}

pub(crate) async fn checkpoint() {
    poll_fn(|_| {
        SLICE.with(|slot| {
            let Some(mut slice) = slot.get() else {
                return Poll::Ready(());
            };
            if slice.until_clock_check == 0 {
                if slice.started.elapsed() >= slice.budget
                    || CANCELLED.with(|c| c.load(std::sync::atomic::Ordering::Acquire))
                {
                    return Poll::Pending;
                }
                slice.until_clock_check = 15;
            } else {
                slice.until_clock_check -= 1;
            }
            slot.set(Some(slice));
            Poll::Ready(())
        })
    })
    .await
}

pub(crate) fn poll<T>(
    future: Pin<&mut (impl Future<Output = T> + ?Sized)>,
    started: Instant,
    budget: Duration,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Poll<T> {
    struct Reset(Option<Slice>);
    impl Drop for Reset {
        fn drop(&mut self) {
            SLICE.with(|slot| slot.set(self.0));
        }
    }
    let _reset = Reset(SLICE.with(|slot| {
        slot.replace(Some(Slice {
            started,
            budget,
            until_clock_check: 0,
        }))
    }));
    CANCELLED.set(cancelled, || {
        future.poll(&mut Context::from_waker(Waker::noop()))
    })
}

pub(crate) fn complete<T>(
    future: impl Future<Output = Result<T, super::SolveError>>,
) -> Result<T, super::SolveError> {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => unreachable!("unbudgeted solver suspended"),
    }
}
/// Bind the Java scheduler's spare parallelism permit to this synchronous JNI call.
pub fn with_helper<T>(available: bool, work: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            HELPER.set(self.0);
        }
    }
    let _reset = Reset(HELPER.replace(available));
    work()
}

// Keep both large verification trajectories out of the enclosing trial future.
// Build them only when this step actually needs independent verification.
pub(super) fn trajectories<A: Send, B>(
    heavy: bool,
    full: impl Future<Output = Result<A, super::SolveError>> + Send,
    halves: impl Future<Output = Result<B, super::SolveError>>,
) -> impl Future<Output = Result<(A, B), super::SolveError>> {
    let full = Box::pin(super::progress::timed_trajectory(0, full));
    let halves = Box::pin(super::progress::timed_trajectory(1, halves));
    async move {
        if !heavy || !helper_available() {
            return Ok((full.await?, halves.await?));
        }
        poll_pair(full, halves).await
    }
}

pub(super) fn helper_available() -> bool {
    HELPER.get() && SLICE.get().is_some()
}

/// Poll two independent jobs under the current JNI slice and spare worker permit.
/// A resumed request may run on another thread or have no spare permit.
pub(super) async fn poll_pair<A: Send, B>(
    first: impl Future<Output = Result<A, super::SolveError>> + Send,
    second: impl Future<Output = Result<B, super::SolveError>>,
) -> Result<(A, B), super::SolveError> {
    let mut first = pin!(first);
    let mut second = pin!(second);
    let mut first_result = None;
    let mut second_result = None;
    poll_fn(|cx| {
        let slice = SLICE.get();
        if HELPER.get()
            && first_result.is_none()
            && second_result.is_none()
            && let Some(slice) = slice
        {
            let request = super::progress::request();
            let mut worker_result = None;
            POOL.with(|pool| {
                let pool = pool.get_or_init(|| {
                    rayon_core::ThreadPoolBuilder::new()
                        .num_threads(1)
                        .thread_name(|_| "electromagnetism-trajectory".into())
                        .build()
                        .ok()
                });
                if let Some(pool) = pool {
                    CANCELLED.with(|cancelled| {
                        pool.in_place_scope(|scope| {
                            scope.spawn(|_| {
                                worker_result = Some(super::progress::on_worker(request, || {
                                    poll(first.as_mut(), slice.started, slice.budget, cancelled)
                                }));
                            });
                            // The worker holds this permit until the scope joins.
                            if let Poll::Ready(result) =
                                with_helper(false, || second.as_mut().poll(cx))
                            {
                                second_result = Some(result);
                            }
                        })
                    });
                } else if let Poll::Ready(result) = first.as_mut().poll(cx) {
                    first_result = Some(result);
                }
            });
            if let Some((result, counts)) = worker_result {
                super::progress::merge_worker(counts);
                if let Poll::Ready(value) = result {
                    first_result = Some(value);
                }
            }
        } else {
            if first_result.is_none() {
                match first.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(value) => first_result = Some(value),
                }
            }
            if second_result.is_none()
                && let Poll::Ready(value) = second.as_mut().poll(cx)
            {
                second_result = Some(value);
            }
        }
        match (first_result.take(), second_result.take()) {
            (Some(Err(error)), _) => Poll::Ready(Err(error)),
            (Some(Ok(first)), Some(second)) => Poll::Ready(second.map(|second| (first, second))),
            (pending_first, pending_second) => {
                first_result = pending_first;
                second_result = pending_second;
                Poll::Pending
            }
        }
    })
    .await
}
