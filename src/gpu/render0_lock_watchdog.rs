//! DECONSTRUCT AFTER THE CATCH: temporary evidence for the Render0/vGPU lock inversion.

use core::sync::atomic::{AtomicU64, Ordering};

const MODE: Option<&str> = option_env!("TRUEOS_DECONSTRUCT_AFTER_CATCH_RENDER0_WATCHDOG");
pub(crate) const ENABLED: bool =
    matches!(MODE, Some(value) if matches!(value.as_bytes(), b"observe" | b"recover"));
pub(crate) const RECOVER_AFTER_CATCH: bool =
    matches!(MODE, Some(value) if matches!(value.as_bytes(), b"recover"));
const HOLD_MS: u64 = 3_000;

// Publish the generation, guest and stage together. An observer must never
// combine a wait from one call with the guest or release from another call.
const GUEST_SHIFT: u32 = 8;
const GUEST_MASK: u64 = 0x1_FFFF << GUEST_SHIFT;
const GENERATION_SHIFT: u32 = 25;

#[repr(align(64))]
struct CpuProbe {
    generation: AtomicU64,
    state: AtomicU64,
    abort_requested: AtomicU64,
    abort_completed: AtomicU64,
}

static CPUS: [CpuProbe; crate::percpu::CPU_SLOT_LIMIT] = [const {
    CpuProbe {
        generation: AtomicU64::new(0),
        state: AtomicU64::new(0),
        abort_requested: AtomicU64::new(0),
        abort_completed: AtomicU64::new(0),
    }
}; crate::percpu::CPU_SLOT_LIMIT];

#[derive(Clone, Copy)]
pub(crate) enum TextureMap {
    Map,
    Unmap,
}

#[derive(Clone, Copy)]
pub(crate) enum RenderBroker {
    Submit,
    Retire,
    Isolate,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum Stage {
    IndexedTexture = 1,
    RenderRuntime = 2,
    TextureMapWait = 3,
    TextureMapAcquired = 4,
    TextureUnmapWait = 5,
    TextureUnmapAcquired = 6,
    RenderSubmitWait = 7,
    RenderSubmitAcquired = 8,
    RenderRetireWait = 9,
    RenderRetireAcquired = 10,
    RenderIsolateWait = 11,
    RenderIsolateAcquired = 12,
    FaultBrokerWait = 13,
    FaultBrokerAcquired = 14,
}

pub(crate) struct Probe(Option<ActiveProbe>);

struct ActiveProbe {
    cpu: &'static CpuProbe,
    previous: u64,
    current: u64,
    acquired: Stage,
}

// DECONSTRUCT AFTER THE CATCH: carry the guest identity while the texture path owns BROKER.
#[inline(always)]
pub(crate) fn indexed_texture(guest: Option<u16>) -> Probe {
    let guest = guest.map_or(0, |guest| u64::from(guest) + 1) << GUEST_SHIFT;
    begin(Stage::IndexedTexture, Stage::IndexedTexture, None, guest)
}

// DECONSTRUCT AFTER THE CATCH: distinguish Render0 operations holding the runtime lock.
#[inline(always)]
pub(crate) fn render_runtime() -> Probe {
    begin(Stage::RenderRuntime, Stage::RenderRuntime, None, 0)
}

// DECONSTRUCT AFTER THE CATCH: record only the texture path's exact runtime-lock wait.
#[inline(always)]
pub(crate) fn texture_runtime_wait(operation: TextureMap) -> Probe {
    let (waiting, acquired) = match operation {
        TextureMap::Map => (Stage::TextureMapWait, Stage::TextureMapAcquired),
        TextureMap::Unmap => (Stage::TextureUnmapWait, Stage::TextureUnmapAcquired),
    };
    begin(waiting, acquired, Some(Stage::IndexedTexture), 0)
}

// DECONSTRUCT AFTER THE CATCH: record a BROKER wait only while the runtime is held.
#[inline(always)]
pub(crate) fn render_broker_wait(operation: RenderBroker) -> Probe {
    let (waiting, acquired) = match operation {
        RenderBroker::Submit => (Stage::RenderSubmitWait, Stage::RenderSubmitAcquired),
        RenderBroker::Retire => (Stage::RenderRetireWait, Stage::RenderRetireAcquired),
        RenderBroker::Isolate => (Stage::RenderIsolateWait, Stage::RenderIsolateAcquired),
    };
    begin(waiting, acquired, Some(Stage::RenderRuntime), 0)
}

// DECONSTRUCT AFTER THE CATCH: show whether the fault pump also got stuck at BROKER.
#[inline(always)]
pub(crate) fn fault_broker_wait() -> Probe {
    begin(Stage::FaultBrokerWait, Stage::FaultBrokerAcquired, None, 0)
}

// DECONSTRUCT AFTER THE CATCH: store a one-word scope on this CPU without taking a lock.
#[inline(always)]
fn begin(waiting: Stage, acquired: Stage, parent: Option<Stage>, guest: u64) -> Probe {
    if !ENABLED {
        return Probe(None);
    }
    let Some(cpu) = CPUS.get(crate::percpu::current_slot()) else {
        return Probe(None);
    };
    let previous = cpu.state.load(Ordering::Acquire);
    if parent.is_some_and(|stage| previous as u8 != stage as u8) {
        return Probe(None);
    }
    let guest = if parent.is_some() {
        previous & GUEST_MASK
    } else {
        guest
    };
    let generation = cpu.generation.fetch_add(1, Ordering::Relaxed);
    let current = (generation << GENERATION_SHIFT) | guest | waiting as u64;
    if cpu
        .state
        .compare_exchange(previous, current, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Probe(None);
    }
    Probe(Some(ActiveProbe {
        cpu,
        previous,
        current,
        acquired,
    }))
}

impl Probe {
    // DECONSTRUCT AFTER THE CATCH: retain normal lock acquisition at untracked call sites.
    #[inline(always)]
    pub(crate) fn is_tracking(&self) -> bool {
        self.0.is_some()
    }

    // DECONSTRUCT AFTER THE CATCH: only an exact pending map can consume a recovery request.
    #[inline(always)]
    pub(crate) fn abort_requested(&self) -> bool {
        RECOVER_AFTER_CATCH
            && self.0.as_ref().is_some_and(|probe| {
                probe.current as u8 == Stage::TextureMapWait as u8
                    && probe.cpu.abort_requested.load(Ordering::Acquire) == probe.current
            })
    }

    // DECONSTRUCT AFTER THE CATCH: tell the enclosing upload that recovery aborted its map.
    #[inline(always)]
    pub(crate) fn record_abort(&self) {
        if RECOVER_AFTER_CATCH
            && let Some(probe) = &self.0
            && probe.current as u8 == Stage::TextureMapWait as u8
        {
            // The caller has either observed the exact abort request or is
            // refusing a subsequent contended map after the first recovery.
            let _ = probe.cpu.abort_requested.compare_exchange(
                probe.current,
                0,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            probe
                .cpu
                .abort_completed
                .store(probe.previous, Ordering::Release);
        }
    }

    // DECONSTRUCT AFTER THE CATCH: distinguish an intentional abort from an allocator failure.
    #[inline(always)]
    pub(crate) fn map_aborted(&self) -> bool {
        RECOVER_AFTER_CATCH
            && self.0.as_ref().is_some_and(|probe| {
                probe.current as u8 == Stage::IndexedTexture as u8
                    && probe
                        .cpu
                        .abort_completed
                        .compare_exchange(probe.current, 0, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
            })
    }

    // DECONSTRUCT AFTER THE CATCH: a completed lock acquisition must no longer look like a wait.
    #[inline(always)]
    pub(crate) fn acquired(&mut self) {
        if !ENABLED {
            return;
        }
        if let Some(probe) = &mut self.0 {
            let acquired = (probe.current & !0xFF) | probe.acquired as u64;
            if probe
                .cpu
                .state
                .compare_exchange(probe.current, acquired, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                probe.current = acquired;
            }
        }
    }
}

impl Drop for Probe {
    // DECONSTRUCT AFTER THE CATCH: clear the marker on every early return and restore its parent.
    #[inline(always)]
    fn drop(&mut self) {
        if !ENABLED {
            return;
        }
        if let Some(probe) = &self.0 {
            let _ = probe.cpu.state.compare_exchange(
                probe.current,
                probe.previous,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Wait {
    pub(crate) cpu: usize,
    pub(crate) guest: Option<u16>,
    pub(crate) stage: Stage,
    state: u64,
}

impl Wait {
    // DECONSTRUCT AFTER THE CATCH: verify this exact acquisition is still pending on its CPU.
    fn still_waiting(self) -> bool {
        CPUS[self.cpu].state.load(Ordering::Acquire) == self.state
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Pair {
    texture: Wait,
    render: Wait,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Catch {
    pub(crate) texture: Wait,
    pub(crate) render: Wait,
    pub(crate) fault: Option<Wait>,
    pub(crate) first_seen_ms: u64,
    pub(crate) caught_at_ms: u64,
}

impl Catch {
    // DECONSTRUCT AFTER THE CATCH: recheck the opposing waits before requesting recovery.
    pub(crate) fn still_waiting(self) -> bool {
        self.texture.still_waiting() && self.render.still_waiting()
    }

    // DECONSTRUCT AFTER THE CATCH: cancel only this prospective map, keeping both locks owned.
    pub(crate) fn request_texture_map_abort(self) -> bool {
        if !RECOVER_AFTER_CATCH
            || self.texture.stage != Stage::TextureMapWait
            || !self.still_waiting()
        {
            return false;
        }
        CPUS[self.texture.cpu]
            .abort_requested
            .store(self.texture.state, Ordering::Release);
        true
    }
}

pub(crate) struct Detector {
    observed: Option<(Pair, u64)>,
    reported: bool,
}

impl Detector {
    // DECONSTRUCT AFTER THE CATCH: start a one-shot observer on an independent CPU.
    pub(crate) const fn new() -> Self {
        Self {
            observed: None,
            reported: false,
        }
    }

    // DECONSTRUCT AFTER THE CATCH: corroborate the same exact inverse wait across multiple polls.
    pub(crate) fn poll(&mut self) -> Option<Catch> {
        if !ENABLED || self.reported {
            return None;
        }
        let (pair, fault) = sample();
        let now = trueos_time::Instant::now().as_millis();
        let first_seen_ms = self.observe(pair, now)?;
        let pair = pair?;
        let caught = Catch {
            texture: pair.texture,
            render: pair.render,
            fault: fault.filter(|wait| wait.still_waiting()),
            first_seen_ms,
            caught_at_ms: now,
        };
        if !caught.still_waiting() {
            self.observed = None;
            return None;
        }
        self.reported = true;
        Some(caught)
    }

    // DECONSTRUCT AFTER THE CATCH: a different acquisition generation restarts the wait interval.
    fn observe(&mut self, pair: Option<Pair>, now: u64) -> Option<u64> {
        if let (Some(pair), Some((observed, since))) = (pair, self.observed)
            && observed == pair
            && now >= since
        {
            return (now - since >= HOLD_MS).then_some(since);
        }
        self.observed = pair.map(|pair| (pair, now));
        None
    }
}

// DECONSTRUCT AFTER THE CATCH: read exact active wait stages without locking another CPU.
fn sample() -> (Option<Pair>, Option<Wait>) {
    let mut texture = None;
    let mut render = None;
    let mut fault = None;
    let count = crate::percpu::total_slots().min(CPUS.len());
    for (cpu, probe) in CPUS[..count].iter().enumerate() {
        let state = probe.state.load(Ordering::Acquire);
        let (destination, stage) = match state as u8 {
            n if n == Stage::TextureMapWait as u8 => (&mut texture, Stage::TextureMapWait),
            n if n == Stage::TextureUnmapWait as u8 => (&mut texture, Stage::TextureUnmapWait),
            n if n == Stage::RenderSubmitWait as u8 => (&mut render, Stage::RenderSubmitWait),
            n if n == Stage::RenderRetireWait as u8 => (&mut render, Stage::RenderRetireWait),
            n if n == Stage::RenderIsolateWait as u8 => (&mut render, Stage::RenderIsolateWait),
            n if n == Stage::FaultBrokerWait as u8 => (&mut fault, Stage::FaultBrokerWait),
            _ => continue,
        };
        let guest = ((state & GUEST_MASK) >> GUEST_SHIFT)
            .checked_sub(1)
            .map(|guest| guest as u16);
        *destination = Some(Wait {
            cpu,
            guest,
            stage,
            state,
        });
    }
    // A single scan spans multiple times. Re-read both generations after it
    // so a pair assembled across unrelated calls cannot start the hold timer.
    let pair = match (texture, render) {
        (Some(texture), Some(render)) if texture.still_waiting() && render.still_waiting() => {
            Some(Pair { texture, render })
        }
        _ => None,
    };
    (pair, fault)
}

#[cfg(test)]
mod tests {
    use super::*;

    // DECONSTRUCT AFTER THE CATCH: a flurry of different requests cannot count as one deadlock.
    #[test]
    fn requires_one_continuous_wait_generation() {
        let mut detector = Detector::new();
        let mut pair = Pair {
            texture: Wait {
                cpu: 1,
                guest: Some(7),
                stage: Stage::TextureMapWait,
                state: Stage::TextureMapWait as u64,
            },
            render: Wait {
                cpu: 2,
                guest: None,
                stage: Stage::RenderSubmitWait,
                state: Stage::RenderSubmitWait as u64,
            },
        };
        assert_eq!(detector.observe(Some(pair), 100), None);
        assert_eq!(detector.observe(Some(pair), 100 + HOLD_MS - 1), None);
        pair.render.state |= 1 << GENERATION_SHIFT;
        assert_eq!(detector.observe(Some(pair), 100 + HOLD_MS), None);
        assert_eq!(detector.observe(None, 100 + HOLD_MS + 1), None);
        assert_eq!(detector.observe(Some(pair), 100 + HOLD_MS * 2), None);
        assert_eq!(
            detector.observe(Some(pair), 100 + HOLD_MS * 3),
            Some(100 + HOLD_MS * 2),
        );
    }
}
