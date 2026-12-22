#[inline]
fn local_cpu() -> Option<&'static crate::percpu::PerCpu> {
    let cpu_ptr = crate::percpu::this_cpu_ptr();
    if cpu_ptr.is_null() {
        return None;
    }
    Some(unsafe { &*cpu_ptr })
}

#[inline]
fn local_executor(
    cpu: &'static crate::percpu::PerCpu,
) -> Option<&'static trueos_executor::raw::Executor> {
    let ex_ptr = cpu.executor_ptr();
    if ex_ptr.is_null() {
        return None;
    }
    Some(unsafe { &*ex_ptr })
}

#[inline]
fn poll_executor_on(
    cpu: &'static crate::percpu::PerCpu,
    executor: &'static trueos_executor::raw::Executor,
) {
    if !cpu.try_enter_executor_poll() {
        return;
    }
    let slot = cpu.cpu_index() as usize;
    crate::r::progress_probe::poll_begin(slot);
    unsafe { executor.poll() };
    crate::r::progress_probe::poll_end(slot);
    cpu.leave_executor_poll();
}

/// Poll the current CPU's executor once (if initialized).
#[inline]
pub fn poll_local_executor() {
    let Some(cpu) = local_cpu() else { return };
    let Some(executor) = local_executor(cpu) else {
        return;
    };
    crate::executor_cache::warm_bsp_executor(cpu, executor);
    poll_executor_on(cpu, executor);
}

#[inline]
fn wants_chill_for(
    executor: &'static trueos_executor::raw::Executor,
    sleep_ticks: u64,
) -> Option<u64> {
    if executor.ready_task_count() != 0 {
        return None;
    }

    if executor.spawned_task_count() == 0 {
        return Some(u64::MAX);
    }

    Some(sleep_ticks)
}

pub fn run_ap_forever() -> ! {
    let cpu = local_cpu().expect("AP percpu initialized");
    let executor = local_executor(cpu).expect("AP executor initialized");
    disable_interrupts();

    loop {
        crate::live_update::poll_ap_transition_safe_point();
        crate::time::poll();
        poll_executor_on(cpu, executor);

        // Busy fast path: when queued work remains (same-AP wake or remote batch),
        // skip timer/thermal/HWP/cli/PAUSE and immediately poll the next batch.
        if executor.ready_task_count() != 0 {
            continue;
        }

        let spin_iters = crate::allcaps::executor::AP_IDLE_SPIN_BEFORE_HLT_ITERS;
        if spin_iters != 0 {
            let mut woke = false;
            for _ in 0..spin_iters {
                if executor.ready_task_count() != 0 {
                    woke = true;
                    break;
                }
                core::hint::spin_loop();
            }
            if woke {
                continue;
            }
        }

        crate::live_update::poll_ap_transition_safe_point();
        let sleep_ticks = crate::time::ticks_until_next_wake().unwrap_or(u64::MAX);
        crate::power::thermal::poll_current_core_passive(sleep_ticks);
        crate::power::hwp::poll_current_cpu();

        disable_interrupts();
        if let Some(sleep_ticks) = wants_chill_for(executor, sleep_ticks) {
            if try_sti_hlt(cpu, executor, sleep_ticks) {
                continue;
            }
            core::hint::spin_loop();
        }
    }
}

#[inline(always)]
fn try_sti_hlt(
    cpu: &'static crate::percpu::PerCpu,
    executor: &'static trueos_executor::raw::Executor,
    sleep_ticks: u64,
) -> bool {
    // Publish `needs_wake_ipi = true` (SeqCst) BEFORE re-checking ready tasks and
    // live-update rendezvous requests so a concurrent waker either sees `true`
    // (and sends an IPI) or its work is observed below before halting.
    cpu.set_needs_wake_ipi(true);
    if executor.ready_task_count() != 0 || crate::live_update::ap_transition_requested() {
        cpu.clear_needs_wake_ipi();
        return false;
    }

    let _ = cpu.take_chronos_timer_fired();
    let armed_timer = crate::chronos::arm_local_tsc_deadline_after_ticks(sleep_ticks);
    if armed_timer {
        crate::r::progress_probe::timer_armed(cpu.cpu_index() as usize);
    }
    if sleep_ticks != u64::MAX && !armed_timer {
        cpu.clear_needs_wake_ipi();
        return false;
    }

    crate::smp::mark_current_hlt_state(true);
    unsafe {
        core::arch::asm!("sti; hlt", options(nomem, nostack));
    }
    disable_interrupts();
    cpu.clear_needs_wake_ipi();

    // If `CHRONOS_TIMER` fired, hardware already cleared IA32_TSC_DEADLINE.
    if armed_timer && !cpu.take_chronos_timer_fired() {
        crate::chronos::disarm_local_timer();
    }
    crate::smp::mark_current_hlt_state(false);
    true
}

#[inline(always)]
fn disable_interrupts() {
    unsafe {
        core::arch::asm!("cli", options(nomem, nostack, preserves_flags));
    }
}
