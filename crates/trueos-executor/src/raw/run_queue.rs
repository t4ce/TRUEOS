use core::ptr::{NonNull, addr_of_mut};

use cordyceps::Linked;
#[cfg(any(feature = "scheduler-priority", feature = "scheduler-deadline"))]
use cordyceps::SortedList;
use cordyceps::sorted_list::Links;

#[cfg(target_has_atomic = "ptr")]
type TransferStack<T> = cordyceps::TransferStack<T>;

#[cfg(not(target_has_atomic = "ptr"))]
type TransferStack<T> = MutexTransferStack<T>;

use super::util::SyncUnsafeCell;
use super::{TaskHeader, TaskRef};

/// Use `cordyceps::sorted_list::Links` as the singly linked list
/// for RunQueueItems.
pub(crate) type RunQueueItem = Links<TaskHeader>;

/// Implements the `Linked` trait, allowing for singly linked list usage
/// of any of cordyceps' `TransferStack` (used for the atomic runqueue),
/// `SortedList` (used with the DRS scheduler), or `Stack`, which is
/// popped atomically from the `TransferStack`.
unsafe impl Linked<Links<TaskHeader>> for TaskHeader {
    type Handle = TaskRef;

    // Convert a TaskRef into a TaskHeader ptr
    fn into_ptr(r: TaskRef) -> NonNull<TaskHeader> {
        r.ptr
    }

    // Convert a TaskHeader into a TaskRef
    unsafe fn from_ptr(ptr: NonNull<TaskHeader>) -> TaskRef {
        TaskRef { ptr }
    }

    // Given a pointer to a TaskHeader, obtain a pointer to the Links structure,
    // which can be used to traverse to other TaskHeader nodes in the linked list
    unsafe fn links(ptr: NonNull<TaskHeader>) -> NonNull<Links<TaskHeader>> {
        let ptr: *mut TaskHeader = ptr.as_ptr();
        NonNull::new_unchecked(addr_of_mut!((*ptr).run_queue_item))
    }
}

/// Remote/ISR atomic ingress stack (lives on `RemoteIngress` cache line).
///
/// Remote APs and interrupt handlers push here using lock-free atomic CAS,
/// while the owning AP drains batches in O(1) when non-empty.
pub(crate) struct RemoteRunQueue {
    stack: TransferStack<TaskHeader>,
}

impl RemoteRunQueue {
    pub const fn new() -> Self {
        Self {
            stack: TransferStack::new(),
        }
    }

    #[inline(always)]
    pub(crate) fn take_if_nonempty(&self) -> cordyceps::Stack<TaskHeader> {
        #[cfg(target_has_atomic = "ptr")]
        if self.stack.is_empty() {
            return cordyceps::Stack::new();
        }
        self.stack.take_all()
    }

    /// Enqueues an item into the atomic remote stack. Returns true if it was previously empty.
    ///
    /// # Safety
    ///
    /// `item` must NOT be already enqueued in any queue.
    #[inline(always)]
    pub(crate) unsafe fn enqueue(&self, task: TaskRef, _tok: super::state::Token) -> bool {
        self.stack.push_was_empty(
            task,
            #[cfg(not(target_has_atomic = "ptr"))]
            _tok,
        )
    }
}

/// Owner-exclusive non-atomic run queue state (lives on `OwnerHot` cache line).
///
/// `pending` and `staged` hold the currently draining batch across bounded
/// `dequeue_budget` passes without touching `RemoteIngress` or executing any
/// atomic RMWs. `local_next` receives same-AP non-ISR wakes produced while
/// `poll` / `poll_budget` is on the stack, isolated from the in-progress pass
/// so self-yielding tasks neither re-run in the same pass nor starve `remote`.
pub(crate) struct LocalRunQueue {
    pending: SyncUnsafeCell<cordyceps::Stack<TaskHeader>>,
    staged: SyncUnsafeCell<cordyceps::Stack<TaskHeader>>,
    local_next: SyncUnsafeCell<cordyceps::Stack<TaskHeader>>,
}

impl LocalRunQueue {
    pub const fn new() -> Self {
        Self {
            pending: SyncUnsafeCell::new(cordyceps::Stack::new()),
            staged: SyncUnsafeCell::new(cordyceps::Stack::new()),
            local_next: SyncUnsafeCell::new(cordyceps::Stack::new()),
        }
    }

    /// Push a same-AP non-ISR wake onto `local_next` with zero atomics.
    ///
    /// # Safety
    ///
    /// Caller must be executing inside `poll` / `poll_budget` on the owning AP
    /// outside of any ISR, and `task` must not already be enqueued in any queue.
    #[inline(always)]
    #[cfg_attr(not(feature = "platform-spin"), allow(dead_code))]
    pub(crate) unsafe fn push_next(&self, task: TaskRef) {
        (*self.local_next.as_ptr()).push(task);
    }

    #[inline(always)]
    pub(crate) fn is_empty(&self) -> bool {
        unsafe {
            (*self.local_next.as_ptr()).is_empty()
                && (*self.pending.as_ptr()).is_empty()
                && (*self.staged.as_ptr()).is_empty()
        }
    }

    /// # Standard runqueue
    ///
    /// Snapshot all currently queued local and remote batches once, then call
    /// `on_task` for each task. Tasks woken during `on_task` land in `local_next`
    /// or `remote` and wait for the next `dequeue_all` / `dequeue_budget` pass.
    #[cfg(not(any(feature = "scheduler-priority", feature = "scheduler-deadline")))]
    pub(crate) fn dequeue_all(&self, remote: &RemoteRunQueue, on_task: impl Fn(TaskRef)) {
        let pending = unsafe { (*self.pending.as_ptr()).take_all() };
        let staged = unsafe { (*self.staged.as_ptr()).take_all() };
        let local_next = unsafe { (*self.local_next.as_ptr()).take_all() };
        let taken = remote.take_if_nonempty();

        for taskref in pending {
            run_dequeue(&taskref);
            on_task(taskref);
        }
        for taskref in staged {
            run_dequeue(&taskref);
            on_task(taskref);
        }
        for taskref in local_next {
            run_dequeue(&taskref);
            on_task(taskref);
        }
        for taskref in taken {
            run_dequeue(&taskref);
            on_task(taskref);
        }
    }

    /// Empty up to `limit` tasks from the queue and call `on_task` for each one.
    ///
    /// Snapshots `local_next` before polling any task in this pass and drains
    /// `remote` at most once per batch, guaranteeing zero requeue atomics, at
    /// most one poll per self-yielding task per pass, and zero `remote`
    /// starvation even under `poll_budget(1)`.
    #[cfg(not(any(feature = "scheduler-priority", feature = "scheduler-deadline")))]
    pub(crate) fn dequeue_budget(
        &self,
        remote: &RemoteRunQueue,
        limit: usize,
        on_task: impl Fn(TaskRef),
    ) -> usize {
        if limit == 0 {
            return 0;
        }

        let mut pending = unsafe { (*self.pending.as_ptr()).take_all() };
        let mut staged = unsafe { (*self.staged.as_ptr()).take_all() };
        let mut drained_remote = false;

        if pending.is_empty() {
            if !staged.is_empty() {
                pending = staged;
                staged = unsafe { (*self.local_next.as_ptr()).take_all() };
            } else {
                pending = unsafe { (*self.local_next.as_ptr()).take_all() };
                staged = remote.take_if_nonempty();
                drained_remote = true;
            }
        } else if staged.is_empty() {
            staged = unsafe { (*self.local_next.as_ptr()).take_all() };
        }

        let mut dequeued = 0;
        while dequeued < limit {
            let taskref = if let Some(taskref) = pending.pop() {
                taskref
            } else if let Some(taskref) = staged.pop() {
                pending = staged;
                staged = cordyceps::Stack::new();
                taskref
            } else if !drained_remote {
                drained_remote = true;
                pending = remote.take_if_nonempty();
                let Some(taskref) = pending.pop() else {
                    break;
                };
                taskref
            } else {
                break;
            };

            run_dequeue(&taskref);
            on_task(taskref);
            dequeued += 1;
        }

        unsafe {
            self.pending.set(pending);
            self.staged.set(staged);
        }
        dequeued
    }

    /// # Earliest Deadline First Scheduler
    #[cfg(any(feature = "scheduler-priority", feature = "scheduler-deadline"))]
    pub(crate) fn dequeue_all(&self, remote: &RemoteRunQueue, on_task: impl Fn(TaskRef)) {
        let mut sorted = SortedList::<TaskHeader>::new_with_cmp(|lhs, rhs| {
            #[cfg(feature = "scheduler-priority")]
            {
                let lp = lhs.metadata.priority();
                let rp = rhs.metadata.priority();
                if lp != rp {
                    return lp.cmp(&rp).reverse();
                }
            }
            #[cfg(feature = "scheduler-deadline")]
            {
                let ld = lhs.metadata.deadline();
                let rd = rhs.metadata.deadline();
                if ld != rd {
                    return ld.cmp(&rd);
                }
            }
            core::cmp::Ordering::Equal
        });

        sorted.extend(unsafe { (*self.pending.as_ptr()).take_all() });
        sorted.extend(unsafe { (*self.staged.as_ptr()).take_all() });

        loop {
            sorted.extend(unsafe { (*self.local_next.as_ptr()).take_all() });
            sorted.extend(remote.take_if_nonempty());

            let Some(taskref) = sorted.pop_front() else {
                return;
            };

            run_dequeue(&taskref);
            on_task(taskref);
        }
    }

    /// Empty up to `limit` tasks from the queue and call `on_task` for each one.
    #[cfg(any(feature = "scheduler-priority", feature = "scheduler-deadline"))]
    pub(crate) fn dequeue_budget(
        &self,
        remote: &RemoteRunQueue,
        limit: usize,
        on_task: impl Fn(TaskRef),
    ) -> usize {
        if limit == 0 {
            return 0;
        }

        let mut dequeued = 0;
        let mut sorted = SortedList::<TaskHeader>::new_with_cmp(|lhs, rhs| {
            #[cfg(feature = "scheduler-priority")]
            {
                let lp = lhs.metadata.priority();
                let rp = rhs.metadata.priority();
                if lp != rp {
                    return lp.cmp(&rp).reverse();
                }
            }
            #[cfg(feature = "scheduler-deadline")]
            {
                let ld = lhs.metadata.deadline();
                let rd = rhs.metadata.deadline();
                if ld != rd {
                    return ld.cmp(&rd);
                }
            }
            core::cmp::Ordering::Equal
        });

        sorted.extend(unsafe { (*self.pending.as_ptr()).take_all() });
        sorted.extend(unsafe { (*self.staged.as_ptr()).take_all() });
        sorted.extend(unsafe { (*self.local_next.as_ptr()).take_all() });
        sorted.extend(remote.take_if_nonempty());

        while dequeued < limit {
            let Some(taskref) = sorted.pop_front() else {
                return dequeued;
            };

            run_dequeue(&taskref);
            on_task(taskref);
            dequeued += 1;
        }

        let mut pending = cordyceps::Stack::new();
        while let Some(taskref) = sorted.pop_front() {
            pending.push(taskref);
        }
        unsafe { self.pending.set(pending) };
        dequeued
    }
}

/// atomic state does not require a cs...
#[cfg(target_has_atomic = "ptr")]
#[inline(always)]
fn run_dequeue(taskref: &TaskRef) {
    taskref.header().state.run_dequeue();
}

/// ...while non-atomic state does
#[cfg(not(target_has_atomic = "ptr"))]
#[inline(always)]
fn run_dequeue(taskref: &TaskRef) {
    critical_section::with(|cs| {
        taskref.header().state.run_dequeue(cs);
    })
}

/// A wrapper type that acts like TransferStack by wrapping a normal Stack in a CS mutex
#[cfg(not(target_has_atomic = "ptr"))]
struct MutexTransferStack<T: Linked<cordyceps::stack::Links<T>>> {
    inner: critical_section::Mutex<core::cell::UnsafeCell<cordyceps::Stack<T>>>,
}

#[cfg(not(target_has_atomic = "ptr"))]
impl<T: Linked<cordyceps::stack::Links<T>>> MutexTransferStack<T> {
    const fn new() -> Self {
        Self {
            inner: critical_section::Mutex::new(core::cell::UnsafeCell::new(
                cordyceps::Stack::new(),
            )),
        }
    }

    /// Push an item to the transfer stack, returning whether the stack was previously empty
    fn push_was_empty(&self, item: T::Handle, token: super::state::Token) -> bool {
        // SAFETY: The critical-section mutex guarantees that there is no *concurrent* access
        // for the lifetime of the token, but does NOT protect against re-entrant access.
        // However, we never *return* the reference, nor do we recurse (or call another method
        // like `take_all`) that could ever allow for re-entrant aliasing. Therefore, the
        // presence of the critical section is sufficient to guarantee exclusive access to
        // the `inner` field for the purposes of this function.
        let inner = unsafe { &mut *self.inner.borrow(token).get() };
        let is_empty = inner.is_empty();
        inner.push(item);
        is_empty
    }

    fn take_all(&self) -> cordyceps::Stack<T> {
        critical_section::with(|cs| {
            // SAFETY: The critical-section mutex guarantees that there is no *concurrent* access
            // for the lifetime of the token, but does NOT protect against re-entrant access.
            // However, we never *return* the reference, nor do we recurse (or call another method
            // like `push_was_empty`) that could ever allow for re-entrant aliasing. Therefore, the
            // presence of the critical section is sufficient to guarantee exclusive access to
            // the `inner` field for the purposes of this function.
            let inner = unsafe { &mut *self.inner.borrow(cs).get() };
            inner.take_all()
        })
    }
}
