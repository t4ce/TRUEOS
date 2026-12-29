//! Single-carrier event-driven I/O wait and minimal `Future` runner.
//!
//! Designed for native TRUEOS Blueprints that run directly on ticket-based
//! kernel operations (`async_fs_cabi`, `http_request_cabi`, etc.) without
//! Tokio, `mio`, `sync::Mutex`, or stack-swapping worker threads.
//!
//! Both `async` polling (`poll_io_until`) and top-level driving (`block_on_io`)
//! observe and park on the owning VM's `BLUEPRINT_IO_WAIT_KEY` generation queue.
use crate::abi;
use alloc::sync::Arc;
use core::{
    future::{Future, poll_fn},
    pin::pin,
    sync::atomic::{AtomicBool, Ordering},
    task::{Context, Poll, RawWaker, RawWakerVTable, Waker},
};

/// Shared per-VM generation wait key signaled by async FS, HTTP, socket/Mio,
/// and attached terminal producers.
pub const BLUEPRINT_IO_WAIT_KEY: u64 = 0x4250_494f_0000_0001;

/// Observe the current I/O generation before checking pending ticket state.
#[inline]
pub fn observe_io() -> u32 {
    unsafe { abi::trueos_tokio_platform_wait_observe(BLUEPRINT_IO_WAIT_KEY) }
}

/// Park until the I/O generation advances past `observed` or `timeout_ms` elapses.
#[inline]
pub fn wait_io_after(observed: u32, timeout_ms: u64) -> bool {
    unsafe { abi::trueos_tokio_platform_wait_after(BLUEPRINT_IO_WAIT_KEY, observed, timeout_ms) }
}

/// Wake waiters parked on the owning VM's I/O generation queue.
#[inline]
pub fn wake_io() -> usize {
    unsafe { abi::trueos_tokio_platform_wake_all(BLUEPRINT_IO_WAIT_KEY) }
}

/// Poll a non-blocking ticket operation until it produces `Some(T)`.
///
/// The caller keeps every yield point explicit via `.await`. When driven by
/// [`block_on_io`], `Poll::Pending` parks on `BLUEPRINT_IO_WAIT_KEY` instead of
/// spinning the carrier AP.
pub async fn poll_io_until<T>(mut step: impl FnMut() -> Option<T>) -> T {
    poll_fn(|_| match step() {
        Some(value) => Poll::Ready(value),
        None => Poll::Pending,
    })
    .await
}

const WAKER_VTABLE: RawWakerVTable =
    RawWakerVTable::new(waker_clone, waker_wake, waker_wake_by_ref, waker_drop);

unsafe fn waker_clone(ptr: *const ()) -> RawWaker {
    unsafe { Arc::increment_strong_count(ptr.cast::<AtomicBool>()) };
    RawWaker::new(ptr, &WAKER_VTABLE)
}

unsafe fn waker_wake(ptr: *const ()) {
    let flag = unsafe { Arc::from_raw(ptr.cast::<AtomicBool>()) };
    flag.store(true, Ordering::Release);
    let _ = wake_io();
}

unsafe fn waker_wake_by_ref(ptr: *const ()) {
    let flag = unsafe { &*ptr.cast::<AtomicBool>() };
    flag.store(true, Ordering::Release);
    let _ = wake_io();
}

unsafe fn waker_drop(ptr: *const ()) {
    unsafe { drop(Arc::from_raw(ptr.cast::<AtomicBool>())) };
}

fn flag_waker(flag: &Arc<AtomicBool>) -> Waker {
    let ptr = Arc::into_raw(Arc::clone(flag)).cast::<()>();
    unsafe { Waker::from_raw(RawWaker::new(ptr, &WAKER_VTABLE)) }
}

/// Drive one `Future` to completion on the calling carrier without Tokio or `Mutex`.
///
/// Before each poll, this observes `BLUEPRINT_IO_WAIT_KEY` so completions fired
/// concurrently with `poll` advance the generation and prevent lost wakeups.
/// Self-woken cooperative futures re-poll immediately; idle I/O waits park with
/// a bounded 50 ms safety timeout.
pub fn block_on_io<F: Future>(future: F) -> F::Output {
    let flag = Arc::new(AtomicBool::new(false));
    let waker = flag_waker(&flag);
    let mut cx = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        flag.store(false, Ordering::Release);
        let observed = observe_io();
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => return output,
            Poll::Pending => {
                if flag.load(Ordering::Acquire) {
                    continue;
                }
                let _ = wait_io_after(observed, 50);
            }
        }
    }
}
