use alloc::boxed::Box;
use core::arch::x86_64::{_mm_lfence, _rdtsc};
use core::cell::UnsafeCell;
use core::future::Future;
use core::pin::Pin;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::task::{Context, Poll, Waker};

use trueos_executor::raw::{AvailableTask, Executor, TaskStorage};
use trueos_time::{Duration, Timer};

use crate::workers::{CORE_KIND_PERF, WorkerSpawner};

#[inline(always)]
fn rdtsc_serialized() -> u64 {
    unsafe {
        _mm_lfence();
        let t = _rdtsc();
        _mm_lfence();
        t
    }
}

struct WakerSlot {
    ready: AtomicBool,
    waker: UnsafeCell<Option<Waker>>,
}

unsafe impl Sync for WakerSlot {}

impl WakerSlot {
    const fn new() -> Self {
        Self {
            ready: AtomicBool::new(false),
            waker: UnsafeCell::new(None),
        }
    }

    #[inline(always)]
    fn register(&self, w: &Waker) {
        unsafe {
            *self.waker.get() = Some(w.clone());
        }
        self.ready.store(true, Ordering::Release);
    }

    #[inline(always)]
    fn wake(&self) {
        if self.ready.load(Ordering::Acquire) {
            unsafe {
                if let Some(ref w) = *self.waker.get() {
                    w.wake_by_ref();
                }
            }
        }
    }

    fn reset(&self) {
        self.ready.store(false, Ordering::Relaxed);
        unsafe {
            *self.waker.get() = None;
        }
    }
}

// =============================================================================
// CASE 1: Same-AP 2-Task Ping-Pong
// =============================================================================

const CASE1_WARMUP: usize = 4_096;
const CASE1_ITERS: usize = 100_000;

static C1_TURN: AtomicUsize = AtomicUsize::new(0);
static C1_COUNT: AtomicUsize = AtomicUsize::new(0);
static C1_REG: AtomicUsize = AtomicUsize::new(0);
static C1_START_TSC: AtomicU64 = AtomicU64::new(0);
static C1_END_TSC: AtomicU64 = AtomicU64::new(0);
static C1_WAKER_A: WakerSlot = WakerSlot::new();
static C1_WAKER_B: WakerSlot = WakerSlot::new();

struct PingPongTask {
    id: usize,
    total_handoffs: usize,
    warmup: usize,
    turn: &'static AtomicUsize,
    count: &'static AtomicUsize,
    reg_count: &'static AtomicUsize,
    my_waker: &'static WakerSlot,
    peer_waker: &'static WakerSlot,
    start_tsc: &'static AtomicU64,
    end_tsc: &'static AtomicU64,
    registered: bool,
}

impl Future for PingPongTask {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if !self.registered {
            self.my_waker.register(cx.waker());
            self.registered = true;
            // Race-free handshake regardless of LIFO/cross-AP first-poll order:
            // whoever finishes registration second wakes Task 0 (initial turn = 0).
            if self.reg_count.fetch_add(1, Ordering::AcqRel) + 1 == 2 {
                if self.id == 0 {
                    cx.waker().wake_by_ref();
                } else {
                    self.peer_waker.wake();
                }
            }
            return Poll::Pending;
        }

        if self.turn.load(Ordering::Acquire) != self.id {
            return Poll::Pending;
        }

        let n = self.count.fetch_add(1, Ordering::Relaxed) + 1;
        if n == self.warmup {
            self.start_tsc.store(rdtsc_serialized(), Ordering::Relaxed);
        }

        let target = self.warmup + self.total_handoffs;
        if n >= target {
            if n == target {
                self.end_tsc.store(rdtsc_serialized(), Ordering::Relaxed);
            }
            self.turn.store(1 - self.id, Ordering::Release);
            self.peer_waker.wake();
            return Poll::Ready(());
        }

        self.turn.store(1 - self.id, Ordering::Release);
        self.peer_waker.wake();
        Poll::Pending
    }
}

fn run_case1_same_ap_pingpong(slot: u32) -> u64 {
    C1_TURN.store(0, Ordering::Relaxed);
    C1_COUNT.store(0, Ordering::Relaxed);
    C1_REG.store(0, Ordering::Relaxed);
    C1_START_TSC.store(0, Ordering::Relaxed);
    C1_END_TSC.store(0, Ordering::Relaxed);
    C1_WAKER_A.reset();
    C1_WAKER_B.reset();

    let exec: &'static Executor = Box::leak(Box::new(Executor::new(null_mut())));
    let spawner = exec.spawner();

    static TASK_A: TaskStorage<PingPongTask> = TaskStorage::new();
    static TASK_B: TaskStorage<PingPongTask> = TaskStorage::new();

    if let Some(avail) = AvailableTask::claim(&TASK_A) {
        spawner.spawn(avail.initialize(|| PingPongTask {
            id: 0,
            total_handoffs: CASE1_ITERS,
            warmup: CASE1_WARMUP,
            turn: &C1_TURN,
            count: &C1_COUNT,
            reg_count: &C1_REG,
            my_waker: &C1_WAKER_A,
            peer_waker: &C1_WAKER_B,
            start_tsc: &C1_START_TSC,
            end_tsc: &C1_END_TSC,
            registered: false,
        }));
    }
    if let Some(avail) = AvailableTask::claim(&TASK_B) {
        spawner.spawn(avail.initialize(|| PingPongTask {
            id: 1,
            total_handoffs: CASE1_ITERS,
            warmup: CASE1_WARMUP,
            turn: &C1_TURN,
            count: &C1_COUNT,
            reg_count: &C1_REG,
            my_waker: &C1_WAKER_B,
            peer_waker: &C1_WAKER_A,
            start_tsc: &C1_START_TSC,
            end_tsc: &C1_END_TSC,
            registered: false,
        }));
    }

    while C1_COUNT.load(Ordering::Relaxed) < CASE1_WARMUP + CASE1_ITERS {
        unsafe { exec.poll() };
    }
    unsafe { exec.poll() };

    let total_cycles = C1_END_TSC
        .load(Ordering::Relaxed)
        .wrapping_sub(C1_START_TSC.load(Ordering::Relaxed));
    let cycles_per_op = total_cycles / (CASE1_ITERS as u64);

    crate::log!(
        "[exec-bench] case1_same_ap_pingpong slot={} iters={} total_cycles={} cycles_per_op={}\n",
        slot,
        CASE1_ITERS,
        total_cycles,
        cycles_per_op
    );
    cycles_per_op
}

// =============================================================================
// CASE 2: Budgeted 16-Task Fan-Out under poll_budget(4)
// =============================================================================

const CASE2_TASKS: usize = 16;
const CASE2_BUDGET: usize = 4;
const CASE2_POLLS_PER_TASK: usize = 4_096;
const CASE2_MEASURED_POLLS: usize = CASE2_TASKS * CASE2_POLLS_PER_TASK;

static C2_DONE: AtomicUsize = AtomicUsize::new(0);

struct SelfWakeTask {
    remaining: usize,
}

impl Future for SelfWakeTask {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.remaining == 0 {
            C2_DONE.fetch_add(1, Ordering::Relaxed);
            return Poll::Ready(());
        }
        self.remaining -= 1;
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

fn run_case2_budget4_fanout16(slot: u32) -> u64 {
    C2_DONE.store(0, Ordering::Relaxed);

    let exec: &'static Executor = Box::leak(Box::new(Executor::new(null_mut())));
    let spawner = exec.spawner();

    static TASKS: [TaskStorage<SelfWakeTask>; CASE2_TASKS] =
        [const { TaskStorage::new() }; CASE2_TASKS];

    for task_slot in TASKS.iter() {
        if let Some(avail) = AvailableTask::claim(task_slot) {
            spawner.spawn(avail.initialize(|| SelfWakeTask {
                remaining: CASE2_POLLS_PER_TASK,
            }));
        }
    }

    // Warm up 1 full round (4 budgeted passes of 4 tasks = 16 polls).
    for _ in 0..(CASE2_TASKS / CASE2_BUDGET) {
        unsafe {
            let _ = exec.poll_budget(CASE2_BUDGET);
        }
    }

    let t0 = rdtsc_serialized();
    while C2_DONE.load(Ordering::Relaxed) < CASE2_TASKS {
        unsafe {
            let _ = exec.poll_budget(CASE2_BUDGET);
        }
    }
    let t1 = rdtsc_serialized();

    let total_cycles = t1.wrapping_sub(t0);
    let cycles_per_op = total_cycles / (CASE2_MEASURED_POLLS as u64);

    crate::log!(
        "[exec-bench] case2_budget4_fanout16 slot={} iters={} total_cycles={} cycles_per_op={}\n",
        slot,
        CASE2_MEASURED_POLLS,
        total_cycles,
        cycles_per_op
    );
    cycles_per_op
}

// =============================================================================
// CASE 3: Cross-AP 2-Task Ping-Pong
// =============================================================================

const CASE3_WARMUP: usize = 1_024;
const CASE3_ITERS: usize = 20_000;

static C3_TURN: AtomicUsize = AtomicUsize::new(0);
static C3_COUNT: AtomicUsize = AtomicUsize::new(0);
static C3_REG: AtomicUsize = AtomicUsize::new(0);
static C3_START_TSC: AtomicU64 = AtomicU64::new(0);
static C3_END_TSC: AtomicU64 = AtomicU64::new(0);
static C3_DONE: AtomicUsize = AtomicUsize::new(0);
static C3_WAKER_A: WakerSlot = WakerSlot::new();
static C3_WAKER_B: WakerSlot = WakerSlot::new();

struct CrossApTask {
    inner: PingPongTask,
}

impl Future for CrossApTask {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        match Pin::new(&mut self.inner).poll(cx) {
            Poll::Ready(()) => {
                C3_DONE.fetch_add(1, Ordering::Release);
                Poll::Ready(())
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

fn run_case3_cross_ap_pingpong(spawner_x: WorkerSpawner, spawner_y: WorkerSpawner) -> u64 {
    C3_TURN.store(0, Ordering::Relaxed);
    C3_COUNT.store(0, Ordering::Relaxed);
    C3_REG.store(0, Ordering::Relaxed);
    C3_START_TSC.store(0, Ordering::Relaxed);
    C3_END_TSC.store(0, Ordering::Relaxed);
    C3_DONE.store(0, Ordering::Relaxed);
    C3_WAKER_A.reset();
    C3_WAKER_B.reset();

    static TASK_X: TaskStorage<CrossApTask> = TaskStorage::new();
    static TASK_Y: TaskStorage<CrossApTask> = TaskStorage::new();

    if let Some(avail) = AvailableTask::claim(&TASK_X) {
        spawner_x.spawn(avail.initialize(|| CrossApTask {
            inner: PingPongTask {
                id: 0,
                total_handoffs: CASE3_ITERS,
                warmup: CASE3_WARMUP,
                turn: &C3_TURN,
                count: &C3_COUNT,
                reg_count: &C3_REG,
                my_waker: &C3_WAKER_A,
                peer_waker: &C3_WAKER_B,
                start_tsc: &C3_START_TSC,
                end_tsc: &C3_END_TSC,
                registered: false,
            },
        }));
    }

    if let Some(avail) = AvailableTask::claim(&TASK_Y) {
        spawner_y.spawn(avail.initialize(|| CrossApTask {
            inner: PingPongTask {
                id: 1,
                total_handoffs: CASE3_ITERS,
                warmup: CASE3_WARMUP,
                turn: &C3_TURN,
                count: &C3_COUNT,
                reg_count: &C3_REG,
                my_waker: &C3_WAKER_B,
                peer_waker: &C3_WAKER_A,
                start_tsc: &C3_START_TSC,
                end_tsc: &C3_END_TSC,
                registered: false,
            },
        }));
    }

    // Safety cap (~15 seconds at ~2 GHz TSC) so coordinator can never hang forever.
    let before_ipi = crate::remote_work_wake::wake_counters_snapshot();
    let wait_t0 = rdtsc_serialized();
    let max_wait_cycles: u64 = 30_000_000_000;
    while C3_DONE.load(Ordering::Acquire) < 2 {
        if rdtsc_serialized().wrapping_sub(wait_t0) > max_wait_cycles {
            crate::log!(
                "[exec-bench] case3_cross_ap_pingpong TIMEOUT slots={}<->{} count={} done={}\n",
                spawner_x.cpu_slot(),
                spawner_y.cpu_slot(),
                C3_COUNT.load(Ordering::Acquire),
                C3_DONE.load(Ordering::Acquire),
            );
            return 0;
        }
        core::hint::spin_loop();
    }

    let after_ipi = crate::remote_work_wake::wake_counters_snapshot();
    let total_cycles = C3_END_TSC
        .load(Ordering::Relaxed)
        .wrapping_sub(C3_START_TSC.load(Ordering::Relaxed));
    let cycles_per_op = total_cycles / (CASE3_ITERS as u64);

    crate::log!(
        "[exec-bench] case3_cross_ap_pingpong slots={}<->{} iters={} total_cycles={} cycles_per_op={} ipi_sent={} ipi_suppressed={} ipi_irqs={}\n",
        spawner_x.cpu_slot(),
        spawner_y.cpu_slot(),
        CASE3_ITERS,
        total_cycles,
        cycles_per_op,
        after_ipi.sent.saturating_sub(before_ipi.sent),
        after_ipi.suppressed.saturating_sub(before_ipi.suppressed),
        after_ipi.interrupts.saturating_sub(before_ipi.interrupts),
    );
    cycles_per_op
}

fn run_case4_live_ap_pingpong(spawner_ap: WorkerSpawner) -> u64 {
    C3_TURN.store(0, Ordering::Relaxed);
    C3_COUNT.store(0, Ordering::Relaxed);
    C3_REG.store(0, Ordering::Relaxed);
    C3_START_TSC.store(0, Ordering::Relaxed);
    C3_END_TSC.store(0, Ordering::Relaxed);
    C3_DONE.store(0, Ordering::Relaxed);
    C3_WAKER_A.reset();
    C3_WAKER_B.reset();

    static LIVE_A: TaskStorage<CrossApTask> = TaskStorage::new();
    static LIVE_B: TaskStorage<CrossApTask> = TaskStorage::new();

    if let Some(avail) = AvailableTask::claim(&LIVE_A) {
        spawner_ap.spawn(avail.initialize(|| CrossApTask {
            inner: PingPongTask {
                id: 0,
                total_handoffs: CASE1_ITERS,
                warmup: CASE1_WARMUP,
                turn: &C3_TURN,
                count: &C3_COUNT,
                reg_count: &C3_REG,
                my_waker: &C3_WAKER_A,
                peer_waker: &C3_WAKER_B,
                start_tsc: &C3_START_TSC,
                end_tsc: &C3_END_TSC,
                registered: false,
            },
        }));
    }
    if let Some(avail) = AvailableTask::claim(&LIVE_B) {
        spawner_ap.spawn(avail.initialize(|| CrossApTask {
            inner: PingPongTask {
                id: 1,
                total_handoffs: CASE1_ITERS,
                warmup: CASE1_WARMUP,
                turn: &C3_TURN,
                count: &C3_COUNT,
                reg_count: &C3_REG,
                my_waker: &C3_WAKER_B,
                peer_waker: &C3_WAKER_A,
                start_tsc: &C3_START_TSC,
                end_tsc: &C3_END_TSC,
                registered: false,
            },
        }));
    }

    let wait_t0 = rdtsc_serialized();
    let max_wait_cycles: u64 = 30_000_000_000;
    while C3_DONE.load(Ordering::Acquire) < 2 {
        if rdtsc_serialized().wrapping_sub(wait_t0) > max_wait_cycles {
            crate::log!(
                "[exec-bench] case4_live_ap_pingpong TIMEOUT slot={} count={} done={}\n",
                spawner_ap.cpu_slot(),
                C3_COUNT.load(Ordering::Acquire),
                C3_DONE.load(Ordering::Acquire),
            );
            return 0;
        }
        core::hint::spin_loop();
    }

    let total_cycles = C3_END_TSC
        .load(Ordering::Relaxed)
        .wrapping_sub(C3_START_TSC.load(Ordering::Relaxed));
    let cycles_per_op = total_cycles / (CASE1_ITERS as u64);

    crate::log!(
        "[exec-bench] case4_live_ap_pingpong slot={} iters={} total_cycles={} cycles_per_op={}\n",
        spawner_ap.cpu_slot(),
        CASE1_ITERS,
        total_cycles,
        cycles_per_op
    );
    cycles_per_op
}

#[trueos_executor::task]
async fn exec_bench_coordinator_task(slot_c: u32, slot_x: u32, slot_y: u32) {
    // Let early boot device/fs bringup settle so perf APs 8/10/11 are idle.
    Timer::after(Duration::from_millis(1_500)).await;

    crate::log!(
        "[exec-bench] starting RDTSC microbenchmark coordinator_slot={} cross_slots={}<->{}\n",
        slot_c,
        slot_x,
        slot_y
    );

    let c1 = run_case1_same_ap_pingpong(slot_c);
    let c2 = run_case2_budget4_fanout16(slot_c);
    let c4 = match crate::workers::spawner_for_slot(slot_x) {
        Some(sx) => run_case4_live_ap_pingpong(sx),
        None => 0,
    };
    let c3 = match (
        crate::workers::spawner_for_slot(slot_x),
        crate::workers::spawner_for_slot(slot_y),
    ) {
        (Some(sx), Some(sy)) => run_case3_cross_ap_pingpong(sx, sy),
        _ => {
            crate::log!(
                "[exec-bench] case3_cross_ap_pingpong skipped (missing spawner for {} or {})\n",
                slot_x,
                slot_y
            );
            0
        }
    };

    crate::log!(
        "[exec-bench] summary spin_iters={} c1_same_ap_cycles={} c2_budget4_cycles={} c4_live_ap_cycles={} c3_cross_ap_cycles={}\n",
        crate::allcaps::executor::AP_IDLE_SPIN_BEFORE_HLT_ITERS,
        c1,
        c2,
        c4,
        c3
    );
}

pub fn maybe_spawn_after_worker_summary(topology_slots: usize) {
    if !crate::allcaps::executor::EXEC_BENCH {
        return;
    }

    // Prefer quiet high perf P-core slots (11, 10, 8), falling back to any
    // registered perf slots >= 2, then any background slots >= 2.
    let mut picked = [0u32; 3];
    let mut n = 0usize;

    for &candidate in &[11u32, 10, 8, 9, 7, 6, 5, 4, 3, 2] {
        if (candidate as usize) < topology_slots
            && crate::workers::core_kind_for_slot(candidate) == CORE_KIND_PERF
            && crate::workers::spawner_for_slot(candidate).is_some()
        {
            picked[n] = candidate;
            n += 1;
            if n == 3 {
                break;
            }
        }
    }

    if n < 3 {
        for candidate in (2..(topology_slots as u32)).rev() {
            if picked[..n].contains(&candidate) {
                continue;
            }
            if crate::workers::spawner_for_slot(candidate).is_some() {
                picked[n] = candidate;
                n += 1;
                if n == 3 {
                    break;
                }
            }
        }
    }

    if n < 3 {
        crate::log!("[exec-bench] skipped: fewer than 3 background AP slots registered\n");
        return;
    }

    if let Some(coord_spawner) = crate::workers::spawner_for_slot(picked[0]) {
        match exec_bench_coordinator_task(picked[0], picked[1], picked[2]) {
            Ok(token) => coord_spawner.spawn(token),
            Err(err) => crate::log!("[exec-bench] coordinator spawn failed: {:?}\n", err),
        }
    }
}
