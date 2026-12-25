//! Tyche: kernel entropy and small pseudo-random helpers.
//! The kernel CSPRNG is ChaCha20 seeded from hardware entropy and virtio-rng.
//! `SoftRng` is for UI variation, games, randomized retries, and demos. It is
//! not a cryptographic RNG.
use core::sync::atomic::{AtomicU64, Ordering};
use rand_chacha::ChaCha20Rng;
use rand_core::{RngCore, SeedableRng};
use spin::Mutex;
use zeroize::Zeroize;

use rdrand::{RdRand, RdSeed};

const SPLITMIX_GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;
const TYCHE_SLOTS: usize = 64;
const RESEED_INTERVAL_BYTES: u64 = 1024 * 1024;

struct CpuCsprng {
    rng: ChaCha20Rng,
    bytes_since_reseed: u64,
}

static PER_CPU_CSPRNG: [Mutex<Option<CpuCsprng>>; TYCHE_SLOTS] =
    [const { Mutex::new(None) }; TYCHE_SLOTS];
static TYCHE_HOST_CALLS: AtomicU64 = AtomicU64::new(0);
static TYCHE_HOST_BYTES: AtomicU64 = AtomicU64::new(0);
static TYCHE_RESEEDS: AtomicU64 = AtomicU64::new(0);
static VM_RAND_REFILLS: [AtomicU64; crate::allcaps::hv::VM_ID_LIMIT] =
    [const { AtomicU64::new(0) }; crate::allcaps::hv::VM_ID_LIMIT];
static VM_RAND_BYTES: [AtomicU64; crate::allcaps::hv::VM_ID_LIMIT] =
    [const { AtomicU64::new(0) }; crate::allcaps::hv::VM_ID_LIMIT];
static TYCHE_SEED_SALT: u8 = 0xA7;

#[derive(Clone, Copy, Debug)]
pub struct SoftRng {
    state: u64,
}

impl SoftRng {
    pub fn new() -> Self {
        let local = 0u8;
        let stack_addr = (&local as *const u8 as usize) as u64;
        let salt_addr = (&TYCHE_SEED_SALT as *const u8 as usize) as u64;
        let seed = random_u64().unwrap_or_else(|| {
            mix_seed(
                crate::chronos::monotonic_nanos(),
                stack_addr.rotate_left(17) ^ salt_addr.rotate_right(7),
            )
        });
        Self::from_seed(seed)
    }

    pub const fn from_seed(seed: u64) -> Self {
        Self {
            state: if seed == 0 { SPLITMIX_GAMMA } else { seed },
        }
    }

    pub fn reseed(&mut self, seed: u64) {
        self.state = if seed == 0 { SPLITMIX_GAMMA } else { seed };
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(SPLITMIX_GAMMA);
        mix64(self.state)
    }

    pub fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 32) as u32
    }

    pub fn usize_below(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            return 0;
        }

        let upper64 = upper as u64;
        let zone = u64::MAX - (u64::MAX % upper64);
        loop {
            let value = self.next_u64();
            if value < zone {
                return (value % upper64) as usize;
            }
        }
    }

    pub fn bool(&mut self) -> bool {
        (self.next_u64() & 1) != 0
    }

    pub fn shuffle<T>(&mut self, values: &mut [T]) {
        for idx in (1..values.len()).rev() {
            let swap_with = self.usize_below(idx + 1);
            values.swap(idx, swap_with);
        }
    }
}

impl Default for SoftRng {
    fn default() -> Self {
        Self::new()
    }
}

pub fn soft_rng() -> SoftRng {
    SoftRng::new()
}

pub fn rdrand_u64() -> Option<u64> {
    let rng = RdRand::new().ok()?;
    rng.try_next_u64().ok()
}

pub fn rdseed_u64() -> Option<u64> {
    let rng = RdSeed::new().ok()?;
    rng.try_next_u64().ok()
}

fn hw_seed_32() -> Option<[u8; 32]> {
    let mut seed = [0u8; 32];
    for chunk in seed.chunks_mut(8) {
        let v = rdseed_u64().or_else(rdrand_u64)?;
        chunk.copy_from_slice(&v.to_le_bytes());
    }
    Some(seed)
}

fn virtio_seed_32() -> Option<[u8; 32]> {
    let mut seed = [0u8; 32];
    match crate::pci::vrng::try_fill_bytes(&mut seed) {
        Ok(()) => Some(seed),
        Err(_) => None,
    }
}

fn seed_32() -> Option<[u8; 32]> {
    hw_seed_32().or_else(virtio_seed_32)
}

#[inline]
fn current_tyche_slot() -> usize {
    crate::percpu::current_slot() % TYCHE_SLOTS
}

fn ensure_slot_csprng(slot: usize) -> bool {
    {
        let guard = PER_CPU_CSPRNG[slot].lock();
        if guard.is_some() {
            return true;
        }
    }

    let Some(mut seed) = seed_32() else {
        return false;
    };

    let rng = ChaCha20Rng::from_seed(seed);
    seed.zeroize();

    let mut guard = PER_CPU_CSPRNG[slot].lock();
    if guard.is_none() {
        *guard = Some(CpuCsprng {
            rng,
            bytes_since_reseed: 0,
        });
    }
    true
}

/// Initialize the current CPU's CSPRNG slot.
///
/// Safe to call multiple times; later calls are no-ops after successful init.
pub fn init() -> bool {
    ensure_slot_csprng(current_tyche_slot())
}

/// Fill `dest` with cryptographically-strong random bytes.
///
/// Backed by a per-CPU ChaCha20 CSPRNG seeded from hardware and/or virtio
/// entropy and periodically reseeded every `RESEED_INTERVAL_BYTES`.
pub fn fill_bytes(dest: &mut [u8]) -> bool {
    let slot = current_tyche_slot();
    if !ensure_slot_csprng(slot) {
        return false;
    }
    let needs_reseed = {
        let mut guard = PER_CPU_CSPRNG[slot].lock();
        let Some(state) = guard.as_mut() else {
            return false;
        };
        state.rng.fill_bytes(dest);
        state.bytes_since_reseed = state.bytes_since_reseed.saturating_add(dest.len() as u64);
        state.bytes_since_reseed >= RESEED_INTERVAL_BYTES
    };
    TYCHE_HOST_CALLS.fetch_add(1, Ordering::Relaxed);
    TYCHE_HOST_BYTES.fetch_add(dest.len() as u64, Ordering::Relaxed);

    if needs_reseed {
        let fresh = seed_32();
        let mut guard = PER_CPU_CSPRNG[slot].lock();
        if let Some(state) = guard.as_mut() {
            if let Some(mut fresh_seed) = fresh {
                let mut current_key = [0u8; 32];
                state.rng.fill_bytes(&mut current_key);
                for (a, b) in current_key.iter_mut().zip(fresh_seed.iter()) {
                    *a ^= *b;
                }
                state.rng = ChaCha20Rng::from_seed(current_key);
                current_key.zeroize();
                fresh_seed.zeroize();
                TYCHE_RESEEDS.fetch_add(1, Ordering::Relaxed);
            }
            state.bytes_since_reseed = 0;
        }
    }
    true
}

pub fn record_vmcall_fill(vm_id: u8, bytes: usize) {
    let idx = vm_id as usize;
    if idx < crate::allcaps::hv::VM_ID_LIMIT {
        VM_RAND_REFILLS[idx].fetch_add(1, Ordering::Relaxed);
        VM_RAND_BYTES[idx].fetch_add(bytes as u64, Ordering::Relaxed);
    }
}

pub fn log_and_reset_vm_stats(vm_id: u8) {
    let idx = vm_id as usize;
    if idx >= crate::allcaps::hv::VM_ID_LIMIT {
        return;
    }
    let refills = VM_RAND_REFILLS[idx].swap(0, Ordering::Relaxed);
    let vmcall_bytes = VM_RAND_BYTES[idx].swap(0, Ordering::Relaxed);
    if refills > 0 {
        crate::log_info!(
            target: "blueprint";
            "tyche-rng vm={} refills={} vmcall_bytes={} host_calls={} host_bytes={} reseeds={}\n",
            vm_id,
            refills,
            vmcall_bytes,
            TYCHE_HOST_CALLS.load(Ordering::Relaxed),
            TYCHE_HOST_BYTES.load(Ordering::Relaxed),
            TYCHE_RESEEDS.load(Ordering::Relaxed),
        );
    }
}

pub fn random_u64() -> Option<u64> {
    let mut bytes = [0u8; 8];
    fill_bytes(&mut bytes).then(|| u64::from_le_bytes(bytes))
}

#[cfg(any(target_os = "none", target_os = "trueos", target_os = "zkvm"))]
#[unsafe(no_mangle)]
unsafe extern "Rust" fn __getrandom_v03_custom(
    dest: *mut u8,
    len: usize,
) -> Result<(), getrandom::Error> {
    if len == 0 {
        return Ok(());
    }
    // getrandom may supply uninitialized storage. Initialize it before forming
    // the byte slice required by the kernel CSPRNG.
    let dest = unsafe {
        // SAFETY: the custom-backend contract provides writable storage for len
        // bytes, exclusively borrowed for this call. The length is nonzero.
        core::ptr::write_bytes(dest, 0, len);
        core::slice::from_raw_parts_mut(dest, len)
    };
    if fill_bytes(dest) {
        Ok(())
    } else {
        Err(getrandom::Error::new_custom(1))
    }
}

#[inline]
const fn mix_seed(a: u64, b: u64) -> u64 {
    a ^ b ^ 0xD1B5_4A32_D192_ED03
}

#[inline]
fn mix64(mut value: u64) -> u64 {
    value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    value ^ (value >> 31)
}
