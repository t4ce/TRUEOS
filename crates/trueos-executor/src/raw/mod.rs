//! Raw executor.
//!
//! This module exposes "raw" Executor and Task structs for more low level control.
//!
//! ## WARNING: here be dragons!
//!
//! Using this module requires respecting subtle safety contracts. If you can, prefer using the safe
//! [executor wrappers](crate::Executor) and the [`trueos_executor::task`](trueos_executor_macros::task) macro, which are fully safe.

mod run_queue;

#[path = "state_atomics.rs"]
mod state;

#[cfg(feature = "_any_trace")]
pub mod trace;
pub(crate) mod util;
#[cfg_attr(feature = "turbowakers", path = "waker_turbo.rs")]
mod waker;

#[cfg(feature = "scheduler-deadline")]
mod deadline;

use core::future::Future;
use core::marker::PhantomData;
use core::mem;
use core::pin::Pin;
use core::ptr::NonNull;
use core::sync::atomic::AtomicPtr;
use core::sync::atomic::AtomicU64;
use core::sync::atomic::AtomicUsize;
use core::sync::atomic::Ordering;
use core::task::{Context, Poll, Waker};

#[cfg(feature = "scheduler-deadline")]
pub(crate) use deadline::Deadline;
use embassy_executor_timer_queue::TimerQueueItem;

use self::run_queue::{LocalRunQueue, RemoteRunQueue, RunQueueItem};
use self::state::State;
use self::util::{SyncUnsafeCell, UninitCell};
pub use self::waker::task_from_waker;
use self::waker::try_task_from_waker;
use super::SpawnToken;
use crate::{Metadata, SpawnError};

#[cfg(feature = "platform-spin")]
unsafe extern "Rust" {
    fn __trueos_executor_enter_poll(exec: *const ()) -> *const ();
    fn __trueos_executor_leave_poll(prev: *const ());
    fn __trueos_executor_is_current_non_isr(exec: *const ()) -> bool;
}

#[cfg(feature = "trueos-task-profile")]
unsafe extern "Rust" {
    fn __trueos_executor_task_new(executor_id: usize, task_id: usize, task_name: &'static str);
    fn __trueos_executor_task_poll_begin(executor_id: usize, task_id: usize);
    fn __trueos_executor_task_poll_end(executor_id: usize, task_id: usize);
}

#[unsafe(no_mangle)]
extern "Rust" fn __embassy_time_queue_item_from_waker(
    waker: &Waker,
) -> &'static mut TimerQueueItem {
    unsafe { task_from_waker(waker).timer_queue_item() }
}

#[unsafe(no_mangle)]
extern "Rust" fn __try_embassy_time_queue_item_from_waker(
    waker: &Waker,
) -> Option<&'static mut TimerQueueItem> {
    unsafe { try_task_from_waker(waker).map(|task| task.timer_queue_item()) }
}

/// Raw task header for use in task pointers.
///
/// A task can be in one of the following states:
///
/// - Not spawned: the task is ready to spawn.
/// - `SPAWNED`: the task is currently spawned and may be running.
/// - `RUN_ENQUEUED`: the task is enqueued to be polled. Note that the task may be `!SPAWNED`.
///    In this case, the `RUN_ENQUEUED` state will be cleared when the task is next polled, without
///    polling the task's future.
///
/// A task's complete life cycle is as follows:
///
/// ```text
/// ┌────────────┐   ┌────────────────────────┐
/// │Not spawned │◄─5┤Not spawned|Run enqueued│
/// │            ├6─►│                        │
/// └─────┬──────┘   └──────▲─────────────────┘
///       1                 │
///       │    ┌────────────┘
///       │    4
/// ┌─────▼────┴─────────┐
/// │Spawned|Run enqueued│
/// │                    │
/// └─────┬▲─────────────┘
///       2│
///       │3
/// ┌─────▼┴─────┐
/// │  Spawned   │
/// │            │
/// └────────────┘
/// ```
///
/// Transitions:
/// - 1: Task is spawned - `AvailableTask::claim -> Executor::spawn`
/// - 2: During poll - `RunQueue::dequeue_all -> State::run_dequeue`
/// - 3: Task wakes itself, waker wakes task, or task exits - `Waker::wake -> wake_task -> State::run_enqueue`
/// - 4: A run-queued task exits - `TaskStorage::poll -> Poll::Ready`
/// - 5: Task is dequeued. The task's future is not polled, because exiting the task replaces its `poll_fn`.
/// - 6: A task is waken when it is not spawned - `wake_task -> State::run_enqueue`
#[repr(C)]
pub(crate) struct TaskHeader {
    pub(crate) state: State,
    pub(crate) run_queue_item: RunQueueItem,

    pub(crate) executor: AtomicPtr<SyncExecutor>,
    poll_fn: SyncUnsafeCell<Option<unsafe fn(TaskRef)>>,

    /// Integrated timer queue storage. This field should not be accessed outside of the timer queue.
    pub(crate) timer_queue_item: TimerQueueItem,

    pub(crate) metadata: Metadata,

    #[cfg(feature = "metadata-name")]
    diagnostic_name_ptr: AtomicPtr<u8>,
    #[cfg(feature = "metadata-name")]
    diagnostic_name_len: AtomicUsize,

    #[cfg(feature = "rtos-trace")]
    all_tasks_next: AtomicPtr<TaskHeader>,
}

/// This is essentially a `&'static TaskStorage<F>` where the type of the future has been erased.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TaskRef {
    ptr: NonNull<TaskHeader>,
}

unsafe impl Send for TaskRef where &'static TaskHeader: Send {}
unsafe impl Sync for TaskRef where &'static TaskHeader: Sync {}

impl TaskRef {
    fn new<F: Future + 'static>(task: &'static TaskStorage<F>) -> Self {
        Self {
            ptr: NonNull::from(task).cast(),
        }
    }

    /// Safety: The pointer must have been obtained with `Task::as_ptr`
    pub(crate) unsafe fn from_ptr(ptr: *const TaskHeader) -> Self {
        Self {
            ptr: NonNull::new_unchecked(ptr as *mut TaskHeader),
        }
    }

    pub(crate) fn header(self) -> &'static TaskHeader {
        unsafe { self.ptr.as_ref() }
    }

    pub(crate) fn metadata(self) -> &'static Metadata {
        unsafe { &self.ptr.as_ref().metadata }
    }

    #[cfg(feature = "metadata-name")]
    fn diagnostic_name(self) -> Option<&'static str> {
        let header = self.header();
        let ptr = header.diagnostic_name_ptr.load(Ordering::Acquire);
        if ptr.is_null() {
            return None;
        }
        let len = header.diagnostic_name_len.load(Ordering::Relaxed);
        Some(unsafe { core::str::from_utf8_unchecked(core::slice::from_raw_parts(ptr, len)) })
    }

    /// Returns a reference to the executor that the task is currently running on.
    pub unsafe fn executor(self) -> Option<&'static Executor> {
        let executor = self.header().executor.load(Ordering::Relaxed);
        executor.as_ref().map(|e| Executor::wrap(e))
    }

    /// Returns a mutable reference to the timer queue item.
    ///
    /// Safety
    ///
    /// This function must only be called in the context of the integrated timer queue.
    pub unsafe fn timer_queue_item(mut self) -> &'static mut TimerQueueItem {
        unsafe { &mut self.ptr.as_mut().timer_queue_item }
    }

    /// The returned pointer is valid for the entire TaskStorage.
    pub(crate) fn as_ptr(self) -> *const TaskHeader {
        self.ptr.as_ptr()
    }

    /// Returns the task ID.
    /// This can be used in combination with rtos-trace to match task names with IDs
    pub fn id(&self) -> u32 {
        self.as_ptr() as u32
    }
}

/// Raw storage in which a task can be spawned.
///
/// This struct holds the necessary memory to spawn one task whose future is `F`.
/// At a given time, the `TaskStorage` may be in spawned or not-spawned state. You
/// may spawn it with [`TaskStorage::spawn()`], which will fail if it is already spawned.
///
/// A `TaskStorage` must live forever, it may not be deallocated even after the task has finished
/// running. Hence the relevant methods require `&'static self`. It may be reused, however.
///
/// Internally, the [trueos_executor::task](trueos_executor_macros::task) macro allocates an array of `TaskStorage`s
/// in a `static`. The most common reason to use the raw `Task` is to have control of where
/// the memory for the task is allocated: on the stack, or on the heap with e.g. `Box::leak`, etc.

// repr(C) is needed to guarantee that the Task is located at offset 0
// This makes it safe to cast between TaskHeader and TaskStorage pointers.
#[repr(C)]
pub struct TaskStorage<F: Future + 'static> {
    raw: TaskHeader,
    future: UninitCell<F>, // Valid if STATE_SPAWNED
}

unsafe fn poll_exited(_p: TaskRef) {
    // Nothing to do, the task is already !SPAWNED and dequeued.
}

impl<F: Future + 'static> TaskStorage<F> {
    const NEW: Self = Self::new();

    /// Create a new TaskStorage, in not-spawned state.
    pub const fn new() -> Self {
        Self {
            raw: TaskHeader {
                state: State::new(),
                run_queue_item: RunQueueItem::new(),
                executor: AtomicPtr::new(core::ptr::null_mut()),
                // Note: this is lazily initialized so that a static `TaskStorage` will go in `.bss`
                poll_fn: SyncUnsafeCell::new(None),

                timer_queue_item: TimerQueueItem::new(),
                metadata: Metadata::new(),
                #[cfg(feature = "metadata-name")]
                diagnostic_name_ptr: AtomicPtr::new(core::ptr::null_mut()),
                #[cfg(feature = "metadata-name")]
                diagnostic_name_len: AtomicUsize::new(0),
                #[cfg(feature = "rtos-trace")]
                all_tasks_next: AtomicPtr::new(core::ptr::null_mut()),
            },
            future: UninitCell::uninit(),
        }
    }

    /// Try to spawn the task.
    ///
    /// The `future` closure constructs the future. It's only called if spawning is
    /// actually possible. It is a closure instead of a simple `future: F` param to ensure
    /// the future is constructed in-place, avoiding a temporary copy in the stack thanks to
    /// NRVO optimizations.
    ///
    /// This function will fail if the task is already spawned and has not finished running.
    /// In this case, the error is delayed: a "poisoned" SpawnToken is returned, which will
    /// cause [`Spawner::spawn()`](super::Spawner::spawn) to return the error.
    ///
    /// Once the task has finished running, you may spawn it again. It is allowed to spawn it
    /// on a different executor.
    pub fn spawn(
        &'static self,
        future: impl FnOnce() -> F,
    ) -> Result<SpawnToken<impl Sized>, SpawnError> {
        let task = AvailableTask::claim(self);
        match task {
            Some(task) => Ok(task.initialize(future)),
            None => Err(SpawnError::Busy),
        }
    }

    unsafe fn poll(p: TaskRef) {
        let this = &*p.as_ptr().cast::<TaskStorage<F>>();

        let future = Pin::new_unchecked(this.future.as_mut());
        let waker = waker::from_task(p);
        let mut cx = Context::from_waker(&waker);
        match future.poll(&mut cx) {
            Poll::Ready(_) => {
                // As the future has finished and this function will not be called
                // again, we can safely drop the future here.
                this.future.drop_in_place();
                finish_ready_task(p);
            }
            Poll::Pending => {}
        }

        // the compiler is emitting a virtual call for waker drop, but we know
        // it's a noop for our waker.
        mem::forget(waker);
    }

    #[doc(hidden)]
    fn _assert_sync(self) {
        fn assert_sync<T: Sync>(_: T) {}

        assert_sync(self)
    }
}

/// An uninitialized [`TaskStorage`].
pub struct AvailableTask<F: Future + 'static> {
    task: &'static TaskStorage<F>,
}

impl<F: Future + 'static> AvailableTask<F> {
    /// Try to claim a [`TaskStorage`].
    ///
    /// This function returns `None` if a task has already been spawned and has not finished running.
    pub fn claim(task: &'static TaskStorage<F>) -> Option<Self> {
        task.raw.state.spawn().then(|| Self { task })
    }

    fn initialize_impl<S>(self, future: impl FnOnce() -> F) -> SpawnToken<S> {
        unsafe {
            self.task.raw.metadata.reset();
            #[cfg(feature = "metadata-name")]
            {
                let name = core::any::type_name::<F>();
                self.task.raw.metadata.set_name(name);
                self.task
                    .raw
                    .diagnostic_name_len
                    .store(name.len(), Ordering::Relaxed);
                self.task
                    .raw
                    .diagnostic_name_ptr
                    .store(name.as_ptr().cast_mut(), Ordering::Release);
            }
            self.task.raw.poll_fn.set(Some(TaskStorage::<F>::poll));
            self.task.future.write_in_place(future);

            let task = TaskRef::new(self.task);

            SpawnToken::new(task)
        }
    }

    /// Initialize the [`TaskStorage`] to run the given future.
    pub fn initialize(self, future: impl FnOnce() -> F) -> SpawnToken<F> {
        self.initialize_impl::<F>(future)
    }

    /// Initialize the [`TaskStorage`] to run the given future.
    ///
    /// # Safety
    ///
    /// `future` must be a closure of the form `move || my_async_fn(args)`, where `my_async_fn`
    /// is an `async fn`, NOT a hand-written `Future`.
    #[doc(hidden)]
    pub unsafe fn __initialize_async_fn<FutFn>(
        self,
        future: impl FnOnce() -> F,
    ) -> SpawnToken<FutFn> {
        // When send-spawning a task, we construct the future in this thread, and effectively
        // "send" it to the executor thread by enqueuing it in its queue. Therefore, in theory,
        // send-spawning should require the future `F` to be `Send`.
        //
        // The problem is this is more restrictive than needed. Once the future is executing,
        // it is never sent to another thread. It is only sent when spawning. It should be
        // enough for the task's arguments to be Send. (and in practice it's super easy to
        // accidentally make your futures !Send, for example by holding an `Rc` or a `&RefCell` across an `.await`.)
        //
        // We can do it by sending the task args and constructing the future in the executor thread
        // on first poll. However, this cannot be done in-place, so it'll waste stack space for a copy
        // of the args.
        //
        // Luckily, an `async fn` future contains just the args when freshly constructed. So, if the
        // args are Send, it's OK to send a !Send future, as long as we do it before first polling it.
        //
        // (Note: this is how the generators are implemented today, it's not officially guaranteed yet,
        // but it's possible it'll be guaranteed in the future. See zulip thread:
        // https://rust-lang.zulipchat.com/#narrow/stream/187312-wg-async/topic/.22only.20before.20poll.22.20Send.20futures )
        //
        // The `FutFn` captures all the args, so if it's Send, the task can be send-spawned.
        // This is why we return `SpawnToken<FutFn>` below.
        //
        // This ONLY holds for `async fn` futures. The other `spawn` methods can be called directly
        // by the user, with arbitrary hand-implemented futures. This is why these return `SpawnToken<F>`.
        self.initialize_impl::<FutFn>(future)
    }
}

/// Raw storage that can hold up to N tasks of the same type.
///
/// This is essentially a `[TaskStorage<F>; N]`.
pub struct TaskPool<F: Future + 'static, const N: usize> {
    pool: [TaskStorage<F>; N],
}

impl<F: Future + 'static, const N: usize> TaskPool<F, N> {
    /// Create a new TaskPool, with all tasks in non-spawned state.
    pub const fn new() -> Self {
        Self {
            pool: [TaskStorage::NEW; N],
        }
    }

    fn spawn_impl<T>(
        &'static self,
        future: impl FnOnce() -> F,
    ) -> Result<SpawnToken<T>, SpawnError> {
        match self.pool.iter().find_map(AvailableTask::claim) {
            Some(task) => Ok(task.initialize_impl::<T>(future)),
            None => Err(SpawnError::Busy),
        }
    }

    /// Try to spawn a task in the pool.
    ///
    /// See [`TaskStorage::spawn()`] for details.
    ///
    /// This will loop over the pool and spawn the task in the first storage that
    /// is currently free. If none is free, a "poisoned" SpawnToken is returned,
    /// which will cause [`Spawner::spawn()`](super::Spawner::spawn) to return the error.
    pub fn spawn(
        &'static self,
        future: impl FnOnce() -> F,
    ) -> Result<SpawnToken<impl Sized>, SpawnError> {
        self.spawn_impl::<F>(future)
    }

    /// Like spawn(), but allows the task to be send-spawned if the args are Send even if
    /// the future is !Send.
    ///
    /// Not covered by semver guarantees. DO NOT call this directly. Intended to be used
    /// by the Embassy macros ONLY.
    ///
    /// SAFETY: `future` must be a closure of the form `move || my_async_fn(args)`, where `my_async_fn`
    /// is an `async fn`, NOT a hand-written `Future`.
    #[doc(hidden)]
    pub unsafe fn _spawn_async_fn<FutFn>(
        &'static self,
        future: FutFn,
    ) -> Result<SpawnToken<impl Sized>, SpawnError>
    where
        FutFn: FnOnce() -> F,
    {
        // See the comment in AvailableTask::__initialize_async_fn for explanation.
        self.spawn_impl::<FutFn>(future)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Pender(*mut ());

unsafe impl Send for Pender {}
unsafe impl Sync for Pender {}

impl Pender {
    #[inline(always)]
    pub(crate) fn pend(self) {
        #[cfg(feature = "platform-spin")]
        if self.0.is_null() {
            return;
        }
        unsafe extern "Rust" {
            fn __pender(context: *mut ());
        }
        unsafe { __pender(self.0) };
    }
}

#[cold]
#[inline(never)]
unsafe fn finish_ready_task(p: TaskRef) {
    let header = p.header();
    #[cfg(feature = "_any_trace")]
    let exec_ptr: *const SyncExecutor = header.executor.load(Ordering::Relaxed);

    // Replace poll_fn with a no-op despawn function so any stale queue entry exits cleanly.
    header.poll_fn.set(Some(poll_exited));

    let executor = header.executor.load(Ordering::Relaxed);
    if let Some(executor) = executor.as_ref() {
        executor.remote.spawned_tasks.fetch_sub(1, Ordering::AcqRel);
    }

    // Despawn last so other threads can only reuse the slot after cleanup completes.
    header.state.despawn();

    #[cfg(feature = "_any_trace")]
    trace::task_end(exec_ptr, &p);
}

#[repr(C, align(64))]
struct RemoteIngress {
    run_queue: RemoteRunQueue,
    pender: Pender,
    enqueued_tasks: AtomicUsize,
    spawned_tasks: AtomicUsize,
    timer_slack_ticks: AtomicU64,
}

#[repr(C, align(64))]
struct OwnerHot {
    local_queue: LocalRunQueue,
    active_task: AtomicUsize,
    local_enqueued_tasks: AtomicUsize,
    dequeued_tasks: AtomicUsize,
    pending_migration_target: SyncUnsafeCell<usize>,
    poll_limit_tasks: AtomicUsize,
}

#[repr(C)]
pub(crate) struct SyncExecutor {
    remote: RemoteIngress,
    owner: OwnerHot,
}

const _: () = {
    assert!(core::mem::offset_of!(SyncExecutor, owner) == 64);
    assert!(core::mem::size_of::<SyncExecutor>() == 128);
    assert!(core::mem::offset_of!(TaskHeader, poll_fn) < 32);
    assert!(core::mem::align_of::<TaskHeader>() >= 8);
};

struct PollScopeGuard<'a> {
    executor: &'a SyncExecutor,
    #[cfg(feature = "platform-spin")]
    prev_active: *const (),
}

impl<'a> PollScopeGuard<'a> {
    #[inline(always)]
    fn enter(executor: &'a SyncExecutor) -> Self {
        #[cfg(feature = "platform-spin")]
        let prev_active = unsafe {
            __trueos_executor_enter_poll((executor as *const SyncExecutor).cast())
        };
        Self {
            executor,
            #[cfg(feature = "platform-spin")]
            prev_active,
        }
    }
}

impl Drop for PollScopeGuard<'_> {
    #[inline(always)]
    fn drop(&mut self) {
        #[cfg(feature = "platform-spin")]
        unsafe {
            __trueos_executor_leave_poll(self.prev_active);
        }
        if !self.executor.owner.local_queue.is_empty() {
            self.executor.remote.pender.pend();
        }
    }
}

/// Result counters from a bounded executor poll pass.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PollStats {
    /// Number of queued tasks that were polled in this pass.
    pub polled_tasks: usize,
    /// Number of spawned tasks still attached to the executor after polling.
    pub spawned_tasks: usize,
    /// Number of tasks still queued to be polled after this pass.
    pub ready_tasks: usize,
}

impl PollStats {
    /// Returns true when more queued work remains after the poll pass.
    pub const fn has_ready_tasks(self) -> bool {
        self.ready_tasks != 0
    }
}

impl SyncExecutor {
    pub(crate) fn new(pender: Pender) -> Self {
        Self {
            remote: RemoteIngress {
                run_queue: RemoteRunQueue::new(),
                pender,
                enqueued_tasks: AtomicUsize::new(0),
                spawned_tasks: AtomicUsize::new(0),
                timer_slack_ticks: AtomicU64::new(0),
            },
            owner: OwnerHot {
                local_queue: LocalRunQueue::new(),
                active_task: AtomicUsize::new(0),
                local_enqueued_tasks: AtomicUsize::new(0),
                dequeued_tasks: AtomicUsize::new(0),
                pending_migration_target: SyncUnsafeCell::new(0),
                poll_limit_tasks: AtomicUsize::new(0),
            },
        }
    }

    #[inline(always)]
    fn is_current_polling_non_isr(&self) -> bool {
        #[cfg(feature = "platform-spin")]
        {
            unsafe { __trueos_executor_is_current_non_isr((self as *const Self).cast()) }
        }
        #[cfg(not(feature = "platform-spin"))]
        {
            false
        }
    }

    #[inline(always)]
    fn note_task_queued_remote(&self) {
        self.remote.enqueued_tasks.fetch_add(1, Ordering::Release);
    }

    #[inline(always)]
    #[cfg_attr(not(feature = "platform-spin"), allow(dead_code))]
    fn note_task_queued_local(&self) {
        let next = self
            .owner
            .local_enqueued_tasks
            .load(Ordering::Relaxed)
            .wrapping_add(1);
        self.owner
            .local_enqueued_tasks
            .store(next, Ordering::Release);
    }

    #[inline(always)]
    fn note_task_dequeued(&self) {
        let next = self
            .owner
            .dequeued_tasks
            .load(Ordering::Relaxed)
            .wrapping_add(1);
        self.owner.dequeued_tasks.store(next, Ordering::Release);
    }

    /// Enqueue a task in the task queue
    ///
    /// # Safety
    /// - `task` must be a valid pointer to a spawned task.
    /// - `task` must be set up to run in this executor.
    /// - `task` must NOT be already enqueued (in this executor or another one).
    #[inline(always)]
    unsafe fn enqueue(&self, task: TaskRef, l: state::Token) {
        #[cfg(feature = "_any_trace")]
        trace::task_ready_begin(self, &task);

        if self.is_current_polling_non_isr() {
            self.note_task_queued_local();
            self.owner.local_queue.push_next(task);
            return;
        }

        self.note_task_queued_remote();
        if self.remote.run_queue.enqueue(task, l) {
            self.remote.pender.pend();
        }
    }

    pub(super) unsafe fn spawn(&'static self, task: TaskRef) {
        task.header()
            .executor
            .store((self as *const Self).cast_mut(), Ordering::Relaxed);
        self.remote.spawned_tasks.fetch_add(1, Ordering::AcqRel);

        #[cfg(feature = "trueos-task-profile")]
        unsafe {
            __trueos_executor_task_new(
                self as *const Self as usize,
                task.as_ptr() as usize,
                task.metadata().name().unwrap_or("unnamed-task"),
            );
        }

        #[cfg(feature = "_any_trace")]
        trace::task_new(self, &task);

        state::locked(|l| {
            self.enqueue(task, l);
        })
    }

    /// # Safety
    ///
    /// Same as [`Executor::poll`], plus you must only call this on the thread this executor was created.
    pub(crate) unsafe fn poll(&'static self) {
        #[cfg(feature = "_any_trace")]
        trace::poll_start(self);

        {
            let _guard = PollScopeGuard::enter(self);
            self.owner
                .local_queue
                .dequeue_all(&self.remote.run_queue, |p| {
                    unsafe { self.poll_task(p) };
                });
        }

        #[cfg(feature = "_any_trace")]
        trace::executor_idle(self)
    }

    /// # Safety
    ///
    /// Same as [`Executor::poll_budget`], plus you must only call this on the thread this executor was created.
    pub(crate) unsafe fn poll_budget(&'static self, max_tasks: usize) -> PollStats {
        #[cfg(feature = "_any_trace")]
        trace::poll_start(self);

        let max_tasks = self.effective_poll_budget(max_tasks);
        let polled_tasks = {
            let _guard = PollScopeGuard::enter(self);
            self.owner
                .local_queue
                .dequeue_budget(&self.remote.run_queue, max_tasks, |p| {
                    unsafe { self.poll_task(p) };
                })
        };

        #[cfg(feature = "_any_trace")]
        trace::executor_idle(self);

        PollStats {
            polled_tasks,
            spawned_tasks: self.spawned_task_count(),
            ready_tasks: self.ready_task_count(),
        }
    }

    unsafe fn poll_task(&'static self, p: TaskRef) {
        self.note_task_dequeued();
        let task = p.header();
        let trueos_executor_task = p.as_ptr() as usize;
        // Bit 0 marks actively polling; align_of::<TaskHeader>() >= 8 guarantees it is otherwise 0.
        self.owner
            .active_task
            .store(trueos_executor_task | 1, Ordering::Release);

        #[cfg(feature = "trueos-task-profile")]
        unsafe {
            __trueos_executor_task_poll_begin(self as *const Self as usize, p.as_ptr() as usize);
        }

        #[cfg(feature = "_any_trace")]
        trace::task_exec_begin(self, &p);

        task.poll_fn.get().unwrap_unchecked()(p);

        self.owner
            .active_task
            .store(trueos_executor_task, Ordering::Release);

        #[cfg(feature = "trueos-task-profile")]
        unsafe {
            __trueos_executor_task_poll_end(self as *const Self as usize, p.as_ptr() as usize);
        }

        #[cfg(feature = "_any_trace")]
        trace::task_exec_end(self, &p);

        self.finish_task_migration(p);
    }

    #[inline(always)]
    fn finish_task_migration(&'static self, task: TaskRef) {
        let target = unsafe { self.owner.pending_migration_target.get() };
        if target == 0 {
            return;
        }
        self.finish_task_migration_cold(task, target as *mut SyncExecutor);
    }

    #[cold]
    #[inline(never)]
    fn finish_task_migration_cold(&'static self, task: TaskRef, target: *mut SyncExecutor) {
        unsafe { self.owner.pending_migration_target.set(0) };
        let header = task.header();
        if !header.state.is_spawned() {
            // Task exited in the same poll (e.g. another branch of a select! won)
            // after MigrateCurrentTask reserved STATE_RUN_QUEUED. Clear that bit
            // so the slot returns cleanly to state == 0 without double-despawning.
            header.state.run_dequeue();
            return;
        }
        let target = unsafe { &*target };
        header
            .executor
            .store((target as *const SyncExecutor).cast_mut(), Ordering::Release);

        if !core::ptr::eq(self, target) {
            self.remote.spawned_tasks.fetch_sub(1, Ordering::AcqRel);
            target.remote.spawned_tasks.fetch_add(1, Ordering::AcqRel);
        }

        state::locked(|l| unsafe {
            target.enqueue(task, l);
        });
    }

    pub fn spawned_task_count(&self) -> usize {
        self.remote.spawned_tasks.load(Ordering::Acquire)
    }

    pub fn ready_task_count(&self) -> usize {
        // Load dequeued FIRST, then local_enqueued and remote_enqueued, so a
        // concurrent enqueue+dequeue cannot observe deq > (remote_enq + local_enq).
        let deq = self.owner.dequeued_tasks.load(Ordering::Acquire);
        let local_enq = self.owner.local_enqueued_tasks.load(Ordering::Acquire);
        let remote_enq = self.remote.enqueued_tasks.load(Ordering::Acquire);
        remote_enq.wrapping_add(local_enq).saturating_sub(deq)
    }

    /// Return the name of the TRUEOS executor task currently being polled.
    pub fn current_trueos_executor_task_name(&self) -> Option<&'static str> {
        let val = self.owner.active_task.load(Ordering::Acquire);
        if val & 1 == 0 {
            return None;
        }
        self.trueos_executor_task_name((val & !1) as *mut TaskHeader)
    }

    /// Return the name of the TRUEOS executor task most recently polled.
    pub fn last_trueos_executor_task_name(&self) -> Option<&'static str> {
        let val = self.owner.active_task.load(Ordering::Acquire);
        self.trueos_executor_task_name((val & !1) as *mut TaskHeader)
    }

    fn trueos_executor_task_name(&self, task: *mut TaskHeader) -> Option<&'static str> {
        if task.is_null() {
            return None;
        }
        #[cfg(feature = "metadata-name")]
        {
            return unsafe { TaskRef::from_ptr(task) }.diagnostic_name();
        }
        #[cfg(not(feature = "metadata-name"))]
        {
            let _ = task;
            None
        }
    }

    pub fn set_timer_slack_ticks(&self, ticks: u64) {
        self.remote.timer_slack_ticks.store(ticks, Ordering::Release);
    }

    pub fn timer_slack_ticks(&self) -> u64 {
        self.remote.timer_slack_ticks.load(Ordering::Acquire)
    }

    #[inline]
    fn effective_poll_budget(&self, max_tasks: usize) -> usize {
        match self.owner.poll_limit_tasks.load(Ordering::Acquire) {
            0 => max_tasks,
            limit => max_tasks.min(limit),
        }
    }

    pub fn set_poll_limit_tasks(&self, tasks: usize) {
        self.owner.poll_limit_tasks.store(tasks, Ordering::Release);
    }

    pub fn poll_limit_tasks(&self) -> usize {
        self.owner.poll_limit_tasks.load(Ordering::Acquire)
    }
}

/// Raw executor.
///
/// This is the core of the Embassy executor. It is low-level, requiring manual
/// handling of wakeups and task polling. If you can, prefer using one of the
/// [higher level executors](crate::Executor).
///
/// The raw executor leaves it up to you to handle wakeups and scheduling:
///
/// - To get the executor to do work, call `poll()`. This will poll all queued tasks (all tasks
///   that "want to run").
/// - You must supply a pender function, as shown below. The executor will call it to notify you
///   it has work to do. You must arrange for `poll()` to be called as soon as possible.
/// - Enabling `arch-xx` features will define a pender function for you. This means that you
///   are limited to using the executors provided to you by the architecture/platform
///   implementation. If you need a different executor, you must not enable `arch-xx` features.
///
/// The pender can be called from *any* context: any thread, any interrupt priority
/// level, etc. It may be called synchronously from any `Executor` method call as well.
/// You must deal with this correctly.
///
/// In particular, you must NOT call `poll` directly from the pender callback, as this violates
/// the requirement for `poll` to not be called reentrantly.
///
/// The pender function must be exported with the name `__pender` and have the following signature:
///
/// ```rust
/// #[unsafe(export_name = "__pender")]
/// fn pender(context: *mut ()) {
///    // schedule `poll()` to be called
/// }
/// ```
///
/// The `context` argument is a piece of arbitrary data the executor will pass to the pender.
/// You can set the `context` when calling [`Executor::new()`]. You can use it to, for example,
/// differentiate between executors, or to pass a pointer to a callback that should be called.
#[repr(transparent)]
pub struct Executor {
    pub(crate) inner: SyncExecutor,

    _not_sync: PhantomData<*mut ()>,
}

impl Executor {
    pub(crate) unsafe fn wrap(inner: &SyncExecutor) -> &Self {
        mem::transmute(inner)
    }

    /// Create a new executor.
    ///
    /// When the executor has work to do, it will call the pender function and pass `context` to it.
    ///
    /// See [`Executor`] docs for details on the pender.
    pub fn new(context: *mut ()) -> Self {
        Self {
            inner: SyncExecutor::new(Pender(context)),
            _not_sync: PhantomData,
        }
    }

    /// Spawn a task in this executor.
    ///
    /// # Safety
    ///
    /// `task` must be a valid pointer to an initialized but not-already-spawned task.
    ///
    /// It is OK to use `unsafe` to call this from a thread that's not the executor thread.
    /// In this case, the task's Future must be Send. This is because this is effectively
    /// sending the task to the executor thread.
    pub(super) unsafe fn spawn(&'static self, task: TaskRef) {
        self.inner.spawn(task)
    }

    /// Poll all queued tasks in this executor.
    ///
    /// This loops over all tasks that are queued to be polled (i.e. they're
    /// freshly spawned or they've been woken). Other tasks are not polled.
    ///
    /// You must call `poll` after receiving a call to the pender. It is OK
    /// to call `poll` even when not requested by the pender, but it wastes
    /// energy.
    ///
    /// # Safety
    ///
    /// You must NOT call `poll` reentrantly on the same executor.
    ///
    /// In particular, note that `poll` may call the pender synchronously. Therefore, you
    /// must NOT directly call `poll()` from the pender callback. Instead, the callback has to
    /// somehow schedule for `poll()` to be called later, at a time you know for sure there's
    /// no `poll()` already running.
    pub unsafe fn poll(&'static self) {
        self.inner.poll()
    }

    /// Poll up to `max_tasks` queued tasks in this executor.
    ///
    /// This is useful for hosting an executor as a schedulable lane inside another runtime.
    ///
    /// # Safety
    ///
    /// You must NOT call `poll_budget` reentrantly on the same executor, and it must be called
    /// from the executor's owning thread.
    pub unsafe fn poll_budget(&'static self, max_tasks: usize) -> PollStats {
        self.inner.poll_budget(max_tasks)
    }

    /// Set how far timers owned by this executor may be delayed for wake coalescing.
    ///
    /// A value of zero means exact timer wakes.
    pub fn set_timer_slack_ticks(&self, ticks: u64) {
        self.inner.set_timer_slack_ticks(ticks);
    }

    /// Return this executor's timer slack in embassy-time ticks.
    pub fn timer_slack_ticks(&self) -> u64 {
        self.inner.timer_slack_ticks()
    }

    /// Limit how many queued tasks [`poll_budget`](Self::poll_budget) may poll per pass.
    ///
    /// A value of zero disables this executor-local limit. The caller supplied
    /// `max_tasks` still applies either way.
    pub fn set_poll_limit_tasks(&self, tasks: usize) {
        self.inner.set_poll_limit_tasks(tasks);
    }

    /// Return this executor's per-pass task poll limit.
    ///
    /// A value of zero means no executor-local limit.
    pub fn poll_limit_tasks(&self) -> usize {
        self.inner.poll_limit_tasks()
    }

    /// Return the number of currently spawned tasks attached to this executor.
    pub fn spawned_task_count(&'static self) -> usize {
        self.inner.spawned_task_count()
    }

    /// Return the number of tasks currently queued to be polled.
    pub fn ready_task_count(&'static self) -> usize {
        self.inner.ready_task_count()
    }

    /// Return the name of the TRUEOS executor task currently being polled.
    pub fn current_trueos_executor_task_name(&self) -> Option<&'static str> {
        self.inner.current_trueos_executor_task_name()
    }

    /// Return the name of the TRUEOS executor task most recently polled.
    pub fn last_trueos_executor_task_name(&self) -> Option<&'static str> {
        self.inner.last_trueos_executor_task_name()
    }

    /// Get a spawner that spawns tasks in this executor.
    ///
    /// It is OK to call this method multiple times to obtain multiple
    /// `Spawner`s. You may also copy `Spawner`s.
    pub fn spawner(&'static self) -> super::Spawner {
        super::Spawner::new(self)
    }

    /// Get a unique ID for this Executor.
    pub fn id(&'static self) -> usize {
        &self.inner as *const SyncExecutor as usize
    }

    /// Return a migration target for cooperative task handoff.
    pub fn migration_target(&'static self) -> MigrationTarget {
        MigrationTarget {
            executor: (&self.inner as *const SyncExecutor).cast_mut(),
        }
    }
}

/// Destination handle for cooperative task migration.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct MigrationTarget {
    pub(crate) executor: *mut SyncExecutor,
}

unsafe impl Send for MigrationTarget {}
unsafe impl Sync for MigrationTarget {}

impl MigrationTarget {
    /// Return true if this target does not point at an executor.
    pub fn is_null(self) -> bool {
        self.executor.is_null()
    }

    /// Return the executor id for this target.
    pub fn executor_id(self) -> usize {
        self.executor as usize
    }
}

/// Result of one cooperative migration request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MigrationResult {
    /// Task id of the migrated task.
    pub task_id: u32,
    /// Executor id observed before the migration request.
    pub from_executor_id: usize,
    /// Requested destination executor id.
    pub to_executor_id: usize,
    /// Executor id observed when this future completed.
    pub current_executor_id: usize,
    /// Whether the task reached the requested executor.
    pub migrated: bool,
}

/// Future returned by [`migrate_current_task_to`].
pub struct MigrateCurrentTask {
    target: MigrationTarget,
    requested: bool,
    task_id: u32,
    from_executor_id: usize,
}

impl Future for MigrateCurrentTask {
    type Output = MigrationResult;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let task = task_from_waker(cx.waker());
        let header = task.header();
        let current = header.executor.load(Ordering::Acquire);
        let current_executor_id = current as usize;

        if self.requested {
            return Poll::Ready(MigrationResult {
                task_id: self.task_id,
                from_executor_id: self.from_executor_id,
                to_executor_id: self.target.executor_id(),
                current_executor_id,
                migrated: current == self.target.executor,
            });
        }

        let task_id = task.id();
        if self.target.is_null() || current.is_null() || current == self.target.executor {
            return Poll::Ready(MigrationResult {
                task_id,
                from_executor_id: current_executor_id,
                to_executor_id: self.target.executor_id(),
                current_executor_id,
                migrated: false,
            });
        }

        if !header.state.mark_run_queued() {
            return Poll::Ready(MigrationResult {
                task_id,
                from_executor_id: current_executor_id,
                to_executor_id: self.target.executor_id(),
                current_executor_id,
                migrated: false,
            });
        }

        unsafe {
            (*current)
                .owner
                .pending_migration_target
                .set(self.target.executor as usize);
        }
        self.requested = true;
        self.task_id = task_id;
        self.from_executor_id = current_executor_id;
        Poll::Pending
    }
}

/// Cooperatively move the currently polling task to `target`.
///
/// The request is made while the task is polling, but the source executor only
/// commits the handoff after that poll returns. The task is then queued on the
/// destination executor and this future completes on its next poll.
///
/// # Safety
///
/// The current task must be safe to resume on the destination executor. For a
/// cross-CPU migration this means the task future and all state held across the
/// migration point must be `Send`.
pub unsafe fn migrate_current_task_to(target: MigrationTarget) -> MigrateCurrentTask {
    MigrateCurrentTask {
        target,
        requested: false,
        task_id: 0,
        from_executor_id: 0,
    }
}

/// Wake a task by `TaskRef`.
///
/// You can obtain a `TaskRef` from a `Waker` using [`task_from_waker`].
pub fn wake_task(task: TaskRef) {
    let header = task.header();
    header.state.run_enqueue(|l| {
        // We have just marked the task as scheduled, so enqueue it.
        unsafe {
            let executor = header
                .executor
                .load(Ordering::Relaxed)
                .as_ref()
                .unwrap_unchecked();
            executor.enqueue(task, l);
        }
    });
}

/// Wake a task by `TaskRef` without calling pend.
///
/// You can obtain a `TaskRef` from a `Waker` using [`task_from_waker`].
pub fn wake_task_no_pend(task: TaskRef) {
    let header = task.header();
    header.state.run_enqueue(|l| {
        // We have just marked the task as scheduled, so enqueue it.
        unsafe {
            let executor = header
                .executor
                .load(Ordering::Relaxed)
                .as_ref()
                .unwrap_unchecked();
            if executor.is_current_polling_non_isr() {
                executor.note_task_queued_local();
                executor.owner.local_queue.push_next(task);
            } else {
                executor.note_task_queued_remote();
                executor.remote.run_queue.enqueue(task, l);
            }
        }
    });
}

/// Return the timer slack for the executor that owns `waker`.
///
/// Wakers not created by this executor, or wakers not currently attached to a
/// spawned task, have zero slack.
pub fn timer_slack_ticks_for_waker(waker: &Waker) -> u64 {
    let Some(task) = try_task_from_waker(waker) else {
        return 0;
    };

    let executor = task.header().executor.load(Ordering::Relaxed);
    unsafe { executor.as_ref().map_or(0, SyncExecutor::timer_slack_ticks) }
}
