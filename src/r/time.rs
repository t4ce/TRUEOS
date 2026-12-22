use core::arch::x86_64::_rdtsc;
use core::sync::atomic::{AtomicU64, Ordering};
use core::task::Waker;

use embassy_time_driver::{Driver, TICK_HZ};
use heapless::Vec;
use raw_cpuid::CpuId;
use spin::{Mutex, Once};

struct WakeEntry {
    at: u64,
    waker: Waker,
}

const MAX_WAKEUPS: usize = 9000;
const KERNEL_BUILD_UNIX_SECONDS: u64 =
    u64::from_le_bytes(*include_bytes!(concat!(env!("OUT_DIR"), "/kernel-build-time.bin")));

#[repr(C, align(64))]
struct ClockCalibration {
    start_tsc: AtomicU64,
    tsc_hz: AtomicU64,
    tsc_to_ticks_q64: AtomicU64,
}

#[repr(C, align(64))]
struct NextWakeCache {
    tick: AtomicU64,
}

#[repr(C, align(64))]
struct WakeQueueCell {
    queue: Mutex<Vec<WakeEntry, MAX_WAKEUPS>>,
}

static CLOCK_CAL: ClockCalibration = ClockCalibration {
    start_tsc: AtomicU64::new(0),
    tsc_hz: AtomicU64::new(0),
    tsc_to_ticks_q64: AtomicU64::new(0),
};
static INIT: Once<()> = Once::new();
static NEXT_WAKE: NextWakeCache = NextWakeCache {
    tick: AtomicU64::new(u64::MAX),
};
static WAKE_QUEUE: WakeQueueCell = WakeQueueCell {
    queue: Mutex::new(Vec::new()),
};

#[inline]
fn read_cycle_counter() -> u64 {
    unsafe { _rdtsc() }
}

#[inline]
pub fn uptime_seconds() -> u64 {
    let ticks = embassy_time_driver::now();
    let hz = TICK_HZ;
    if hz == 0 { 0 } else { ticks / hz }
}

#[inline]
pub fn tsc_hz() -> u64 {
    init_once();
    CLOCK_CAL.tsc_hz.load(Ordering::Relaxed).max(1)
}

/// Best-effort Unix time (seconds since epoch).
///
/// Advances the boot timestamp, or the kernel build timestamp if newer, by uptime.
#[inline]
pub fn unix_time_seconds() -> Option<u64> {
    let base = usable_boot_timestamp().unwrap_or(KERNEL_BUILD_UNIX_SECONDS);
    Some(base.saturating_add(uptime_seconds()))
}

fn usable_boot_timestamp() -> Option<u64> {
    crate::limine::boot_timestamp_secs().filter(|&secs| secs >= KERNEL_BUILD_UNIX_SECONDS)
}

pub(crate) fn report_build_time_fallback() {
    if usable_boot_timestamp().is_some() {
        return;
    }
    let build_time = v::vclock::UtcDateTime::from_unix_seconds(KERNEL_BUILD_UNIX_SECONDS);
    let message = alloc::format!(
        "Boot timestamp missing or older than the kernel. Using kernel build time ({build_time}) until NTP sync."
    );
    crate::log_warn!(target: "global"; "{message}\n");
    crate::shell3::MatrixSlots::echo_default(message);
}

fn init_once() {
    INIT.call_once(|| {
        let start = read_cycle_counter();
        CLOCK_CAL.start_tsc.store(start, Ordering::Relaxed);
        let hz = detect_tsc_hz().max(1);
        let tick_scale_q64 = tsc_to_ticks_q64(hz);
        if crate::log_os::flags::BOOT_INFO_LOGS {
            crate::log!("time: tsc_hz={}\n", hz);
        }
        CLOCK_CAL.tsc_hz.store(hz, Ordering::Relaxed);
        CLOCK_CAL
            .tsc_to_ticks_q64
            .store(tick_scale_q64, Ordering::Relaxed);
    });
}

fn detect_tsc_hz() -> u64 {
    if let Some(hpet) = crate::efi::acpi::hpet::ensure()
        && let Some(calibrated_hz) = calibrate_tsc_hz_with_hpet(hpet)
    {
        if crate::log_os::flags::BOOT_INFO_LOGS {
            crate::log!("time: tsc_hz calibrated via HPET: {}\n", calibrated_hz);
        }
        return calibrated_hz;
    }

    detect_tsc_hz_from_cpuid()
}

fn detect_tsc_hz_from_cpuid() -> u64 {
    let cpuid = CpuId::new();
    let tsc = cpuid.get_tsc_info();
    let denom = tsc.as_ref().map(|info| info.denominator()).unwrap_or(0) as u64;
    let numer = tsc.as_ref().map(|info| info.numerator()).unwrap_or(0) as u64;
    let crystal_hz = tsc
        .as_ref()
        .map(|info| info.nominal_frequency())
        .unwrap_or(0) as u64;
    if crate::log_os::flags::BOOT_INFO_LOGS {
        crate::log!(
            "time: cpuid 0x15: denom={} numer={} crystal_hz={}\n",
            denom,
            numer,
            crystal_hz
        );
    }

    if denom != 0 && numer != 0 && crystal_hz != 0 {
        let hz = ((crystal_hz as u128) * (numer as u128) / (denom as u128)) as u64;
        if hz >= 1_000_000 {
            return hz;
        }
        // If the value is suspiciously low (e.g. in MHz instead of Hz, common in some virt/TCG quirks),
        // try scaling it.
        if hz > 0 {
            let mhz_estimate = hz * 1_000_000;
            if mhz_estimate >= 100_000_000 {
                return mhz_estimate;
            }
        }
    }

    let base_mhz = cpuid
        .get_processor_frequency_info()
        .map(|info| info.processor_base_frequency() as u64)
        .unwrap_or(0);
    if crate::log_os::flags::BOOT_INFO_LOGS {
        crate::log!("time: cpuid 0x16: base_mhz={}\n", base_mhz);
    }

    if base_mhz != 0 {
        return base_mhz * 1_000_000;
    }

    1_000_000_000
}

fn calibrate_tsc_hz_with_hpet(hpet: &crate::efi::acpi::hpet::Hpet) -> Option<u64> {
    let hpet_hz = hpet.frequency_hz();
    if hpet_hz == 0 {
        return None;
    }

    const SAMPLE_MS: u64 = 50;
    let target_hpet_ticks = ((hpet_hz as u128) * (SAMPLE_MS as u128) / 1000u128) as u64;
    if target_hpet_ticks == 0 {
        return None;
    }

    let hpet_start = hpet.main_counter();
    let tsc_start = unsafe { _rdtsc() };

    loop {
        let hpet_now = hpet.main_counter();
        let elapsed = hpet.counter_delta(hpet_start, hpet_now);
        if elapsed >= target_hpet_ticks {
            let tsc_end = read_cycle_counter();
            let tsc_delta = tsc_end.wrapping_sub(tsc_start);
            let hz = ((tsc_delta as u128) * 1000u128 / (SAMPLE_MS as u128)) as u64;
            if hz >= 1_000_000 {
                return Some(hz);
            }
            return None;
        }
        core::hint::spin_loop();
    }
}

fn tsc_to_ticks_q64(tsc_hz: u64) -> u64 {
    debug_assert!(tsc_hz > TICK_HZ);
    (((TICK_HZ as u128) << 64) / (tsc_hz as u128)) as u64
}

#[inline]
fn ticks_from_tsc_delta(delta_tsc: u64, tsc_hz: u64, tick_scale_q64: u64) -> u64 {
    let estimate = (((delta_tsc as u128) * (tick_scale_q64 as u128)) >> 64) as u64;

    // The floored Q64 reciprocal can leave the estimate at most one tick low
    // for any u64 delta. Test that sole candidate with multiplication so the
    // result stays identical to `delta_tsc * TICK_HZ / tsc_hz`.
    let next = estimate + 1;
    let exact_numerator = (delta_tsc as u128) * (TICK_HZ as u128);
    estimate + (((next as u128) * (tsc_hz as u128) <= exact_numerator) as u64)
}

#[inline(always)]
fn sync_next_wake_tick(queue: &Vec<WakeEntry, MAX_WAKEUPS>) {
    let next = queue.first().map_or(u64::MAX, |entry| entry.at);
    // Avoid dirtying the shared cache line when a non-front insert leaves the head unchanged.
    if NEXT_WAKE.tick.load(Ordering::Relaxed) != next {
        NEXT_WAKE.tick.store(next, Ordering::Release);
    }
}

#[inline]
pub fn poll() {
    let next = NEXT_WAKE.tick.load(Ordering::Acquire);
    if next == u64::MAX {
        return;
    }
    let now = embassy_time_driver::now();
    if now < next {
        return;
    }
    poll_due_slow(now);
}

#[cold]
#[inline(never)]
fn poll_due_slow(now: u64) {
    const WAKE_BATCH: usize = 64;
    let mut to_wake: Vec<Waker, WAKE_BATCH> = Vec::new();

    loop {
        let more = {
            let mut queue = WAKE_QUEUE.queue.lock();
            let due = queue.partition_point(|entry| entry.at <= now);
            if due == 0 {
                sync_next_wake_tick(&queue);
                return;
            }
            let take = due.min(WAKE_BATCH);
            for entry in queue.drain(..take) {
                let _ = to_wake.push(entry.waker);
            }
            sync_next_wake_tick(&queue);
            due > take
        };

        for w in to_wake.drain(..) {
            w.wake();
        }
        if !more {
            break;
        }
    }
}

#[inline]
pub fn next_wake_tick() -> Option<u64> {
    let next = NEXT_WAKE.tick.load(Ordering::Acquire);
    (next != u64::MAX).then_some(next)
}

#[inline]
pub fn ticks_until_next_wake() -> Option<u64> {
    let at = next_wake_tick()?;
    let now = embassy_time_driver::now();
    Some(at.saturating_sub(now))
}

fn coalesced_wake_tick(queue: &Vec<WakeEntry, MAX_WAKEUPS>, at: u64, slack: u64) -> u64 {
    if slack == 0 {
        return at;
    }

    let latest = at.saturating_add(slack);
    for entry in queue.iter() {
        if entry.at < at {
            continue;
        }
        if entry.at <= latest {
            return entry.at;
        }
        break;
    }
    latest
}

struct TimeDriver;

impl Driver for TimeDriver {
    fn now(&self) -> u64 {
        init_once();

        let start = CLOCK_CAL.start_tsc.load(Ordering::Relaxed);
        let tsc_hz = CLOCK_CAL.tsc_hz.load(Ordering::Relaxed).max(1);
        let tick_scale_q64 = CLOCK_CAL.tsc_to_ticks_q64.load(Ordering::Relaxed);
        let tsc = read_cycle_counter();
        let delta = tsc.wrapping_sub(start);
        ticks_from_tsc_delta(delta, tsc_hz, tick_scale_q64)
    }

    fn schedule_wake(&self, at: u64, waker: &Waker) {
        let now = self.now();
        if at <= now {
            waker.wake_by_ref();
            return;
        }

        let mut queue = WAKE_QUEUE.queue.lock();
        // Reserve u64::MAX strictly as the empty-queue sentinel for NEXT_WAKE.
        let at = coalesced_wake_tick(
            &queue,
            at,
            trueos_executor::raw::timer_slack_ticks_for_waker(waker),
        )
        .min(u64::MAX - 1);

        // A task can poll the same pending timer repeatedly, or have several
        // timers sharing its waker. Retain its earliest wake rather than using
        // bounded queue capacity for duplicate registrations. An earlier wake
        // causes the task to poll and register any remaining timers again.
        if let Some(mut idx) = queue.iter().position(|entry| entry.waker.will_wake(waker)) {
            if queue[idx].at <= at {
                return;
            }
            queue[idx].at = at;
            while idx != 0 && queue[idx - 1].at > at {
                queue.swap(idx - 1, idx);
                idx -= 1;
            }
            sync_next_wake_tick(&queue);
            return;
        }

        let idx = queue.partition_point(|entry| entry.at <= at);
        let entry = WakeEntry {
            at,
            waker: waker.clone(),
        };

        if queue.insert(idx, entry).is_err()
            && let Some(last) = queue.last()
            && at < last.at
        {
            let _ = queue.pop();
            let insert_idx = idx.min(queue.len());
            let _ = queue.insert(
                insert_idx,
                WakeEntry {
                    at,
                    waker: waker.clone(),
                },
            );
        }
        sync_next_wake_tick(&queue);
    }
}

embassy_time_driver::time_driver_impl!(static DRIVER: TimeDriver = TimeDriver);

/// Host-side target for an Embassy time import made by a Blueprint.
///
/// `embassy-time-driver` intentionally exposes its clock through the private
/// `_embassy_time_now` symbol. A Blueprint carries that symbol as an ELF
/// import, so the REL loader must bind it to this already-live kernel driver
/// rather than leaving the call relocation at zero.
#[inline]
pub(crate) fn blueprint_embassy_time_now() -> u64 {
    _embassy_time_now()
}
