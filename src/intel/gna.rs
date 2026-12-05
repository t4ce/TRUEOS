//! Poll-mode transport for an enumerated Intel GNA 3.0 scoring accelerator.
//!
//! The kernel owns the request and its DMA arena. Register and page-table layouts
//! follow the Intel-authored Linux driver series, patches 02/14, 04/14 and 08/14.

use core::{
    mem,
    ops::Range,
    ptr::{self, NonNull},
    sync::atomic::{AtomicBool, Ordering, fence},
};

use trueos_time::Timer;

use crate::pci::{self, PciDevice};

mod dma_guard;
pub(crate) mod keyword_affine;

const OWNER: &str = "intel-gna";
const GNA_CLASS: u8 = 0x08;
const GNA_SUBCLASS: u8 = 0x80;
const GNA_IDS: [u16; 2] = [0x464f, 0xa74f];
const INPUT_BUFFER_KIB: u32 = 32;

const PCI_COMMAND: u16 = 0x04;
const PCI_BAR0: u16 = 0x10;
const PCI_MEM: u16 = 1 << 1;
const PCI_MASTER: u16 = 1 << 2;
const PCI_INTX_DISABLE: u16 = 1 << 10;
const PCI_CAP_PM: u8 = 0x01;
const BAR_SIZE: usize = 4096;
const BAR_FLAGS: u32 = 0x04;

const STATUS: usize = 0x80;
const CONTROL: usize = 0x84;
const DESCRIPTOR_BASE: usize = 0xb0;
const INPUT_BUFFER_SIZE: usize = 0xb4;
const STATUS_COMPLETE: u32 = 1;
const STATUS_ERRORS: u32 = 0x1f0;
const STATUS_SATURATION: u32 = 1 << 17;
const CONTROL_START: u32 = 1;
const CONTROL_ABORT: u32 = 1 << 2;
const CONTROL_XNN: u32 = 1 << 5;
const CONTROL_CONFIG: u32 = 0x0000_f567;
const SCORE_TIMEOUT_MS: u64 = 1000;

const PAGE_BYTES: usize = 4096;
const TABLE_ENTRIES: usize = PAGE_BYTES / size_of::<u32>();
const DIRECTORY_ENTRIES: usize = 64;
const INVALID_DIRECTORY_ENTRY: u32 = 1;
pub(crate) const MAX_MODEL_BYTES: usize = DIRECTORY_ENTRIES * TABLE_ENTRIES * PAGE_BYTES;

const LAYER_DESCRIPTOR_BYTES: usize = 128;
const MAX_LAYER_COUNT: u16 = 4096;
const XNN_BASE_OFFSET: usize = 0x100;
const XNN_COUNT_OFFSET: usize = 0x104;
const MAX_VIRTUAL_ADDRESS_OFFSET: usize = 0x200;
const PAGE_DIRECTORY_OFFSET: usize = 0x210;

static OWNER_HELD: AtomicBool = AtomicBool::new(false);

struct Claim {
    device: PciDevice,
    original_command: Option<u16>,
    quarantined: bool,
}

impl Claim {
    fn new(device: PciDevice) -> Result<Self, &'static str> {
        // The global PCI registry treats a repeated claim by the same name as idempotent.
        if OWNER_HELD.swap(true, Ordering::AcqRel) {
            return Err("GNA function is already owned or quarantined");
        }
        if pci::claim_device(&device, OWNER).is_err() {
            OWNER_HELD.store(false, Ordering::Release);
            return Err("could not claim the GNA PCI function");
        }
        Ok(Self {
            device,
            original_command: None,
            quarantined: false,
        })
    }

    fn identity_matches(&self) -> bool {
        let expected = u32::from(self.device.vendor_id) | (u32::from(self.device.device_id) << 16);
        self.read(0x00) == expected
    }

    fn read(&self, reg: u16) -> u32 {
        let PciDevice {
            bus,
            slot,
            function,
            ..
        } = self.device;
        pci::config_read_u32(bus, slot, function, reg)
    }

    fn write(&self, reg: u16, value: u32) {
        let PciDevice {
            bus,
            slot,
            function,
            ..
        } = self.device;
        pci::config_write_u32(bus, slot, function, reg, value);
    }

    fn set_command(&self, command: u16) -> bool {
        if !self.identity_matches() {
            return false;
        }
        // Writing zero to PCI status preserves all adjacent write-one-to-clear bits.
        self.write(PCI_COMMAND, u32::from(command));
        self.read(PCI_COMMAND) as u16 == command
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if self.quarantined {
            return;
        }
        if let Some(command) = self.original_command
            && !self.set_command(command)
        {
            crate::log_warn!(target: "service"; "intel-gna: PCI command restore failed, retaining claim\n");
            return;
        }
        let PciDevice {
            bus,
            slot,
            function,
            ..
        } = self.device;
        pci::release_device_claim(bus, slot, function, OWNER);
        OWNER_HELD.store(false, Ordering::Release);
    }
}

struct Arena {
    physical: u64,
    pointer: NonNull<u8>,
    dma_bytes: usize,
    model_bytes: usize,
    page_table_count: usize,
}

impl Arena {
    fn allocate(model_bytes: usize) -> Result<Self, &'static str> {
        let model_pages = model_bytes.div_ceil(PAGE_BYTES);
        let page_table_count = model_pages.div_ceil(TABLE_ENTRIES);
        let dma_bytes = (1 + page_table_count + model_pages) * PAGE_BYTES;
        let (physical, pointer) = crate::dma::alloc(dma_bytes, PAGE_BYTES)
            .ok_or("could not allocate the GNA DMA arena")?;
        let pointer = NonNull::new(pointer).ok_or("GNA DMA address unavailable")?;
        let arena = Self {
            physical,
            pointer,
            dma_bytes,
            model_bytes,
            page_table_count,
        };
        if physical % PAGE_BYTES as u64 != 0
            || physical
                .checked_add(dma_bytes as u64)
                .is_none_or(|end| end > 1 << 32)
        {
            return Err("GNA DMA allocation escaped the addressable range");
        }

        // SAFETY: the DMA allocator returned an owned, contiguous allocation. No device has
        // been given its address. Page 0 is the descriptor, then come PT pages and model data.
        unsafe { ptr::write_bytes(arena.pointer.as_ptr(), 0, dma_bytes) };
        arena.write_u32(
            MAX_VIRTUAL_ADDRESS_OFFSET,
            (model_pages * PAGE_BYTES - 1) as u32,
        );
        for i in 0..DIRECTORY_ENTRIES {
            let entry = if i < page_table_count {
                arena.frame_number(i + 1)
            } else {
                INVALID_DIRECTORY_ENTRY
            };
            arena.write_u32(PAGE_DIRECTORY_OFFSET + i * size_of::<u32>(), entry);
        }
        for i in 0..model_pages {
            arena.write_u32(
                PAGE_BYTES + i * size_of::<u32>(),
                arena.frame_number(arena.model_page() + i),
            );
        }
        Ok(arena)
    }

    fn model_page(&self) -> usize {
        1 + self.page_table_count
    }

    fn frame_number(&self, page: usize) -> u32 {
        (self.physical / PAGE_BYTES as u64 + page as u64) as u32
    }

    fn write_u32(&self, offset: usize, value: u32) {
        // SAFETY: caller-supplied offsets describe aligned dwords within the owned descriptor/PTs.
        unsafe {
            self.pointer
                .as_ptr()
                .add(offset)
                .cast::<u32>()
                .write(value.to_le())
        };
    }

    fn load(&mut self, model: &[u8], layer_base: u32, layers: u16) {
        self.write_u32(XNN_BASE_OFFSET, layer_base);
        self.write_u32(XNN_COUNT_OFFSET, u32::from(layers));
        let offset = self.model_page() * PAGE_BYTES;
        // SAFETY: the original model length must match the arena, including its page padding.
        // This address is an owned bounce buffer and cannot alias the caller's model slice.
        unsafe {
            let model_base = self.pointer.as_ptr().add(offset);
            ptr::copy_nonoverlapping(model.as_ptr(), model_base, model.len());
            ptr::write_bytes(
                model_base.add(model.len()),
                0,
                self.dma_bytes - offset - model.len(),
            );
        }
    }

    fn copy_result(&self, offset: usize, output: &mut [u8]) {
        // SAFETY: score validated the output span within the loaded model. The bounce
        // buffer does not alias `output`, and PCI bus mastering has been disabled.
        unsafe {
            let source = self
                .pointer
                .as_ptr()
                .add(self.model_page() * PAGE_BYTES + offset);
            ptr::copy_nonoverlapping(source, output.as_mut_ptr(), output.len());
        }
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        crate::dma::dealloc(self.pointer.as_ptr(), self.dma_bytes);
    }
}

pub(crate) struct Device {
    claim: Claim,
    mmio: NonNull<u8>,
    bar0: u64,
    idle_command: u16,
    arena: Option<Arena>,
    running: bool,
}

// SAFETY: the PCI claim, uncached MMIO window and owned DMA allocation travel together.
// Access requires exclusive ownership of the device, including across asynchronous waits.
unsafe impl Send for Device {}

impl Device {
    pub(crate) fn open() -> Result<Self, &'static str> {
        let device = pci::find_by_class(GNA_CLASS)
            .into_iter()
            .find(|device| {
                device.vendor_id == super::INTEL_VENDOR_ID
                    && GNA_IDS.contains(&device.device_id)
                    && device.subclass == GNA_SUBCLASS
                    && (device.bus, device.slot, device.function) == (0, 8, 0)
            })
            .ok_or("GNA 3.0 PCI function 00:08.0 was not enumerated")?;
        let mut claim = Claim::new(device)?;
        let PciDevice {
            bus,
            slot,
            function,
            device_id,
            ..
        } = device;
        if !claim.identity_matches() {
            return Err("GNA identity changed since enumeration");
        }
        let pm = pci::find_capability_bdf(bus, slot, function, PCI_CAP_PM)
            .filter(|&offset| offset <= 0xf8)
            .ok_or("GNA PCI power capability missing or malformed")?;
        if pci::config_read_u16(bus, slot, function, pm + 4) & 3 != 0 {
            return Err("GNA PCI function is not in D0");
        }
        let original = claim.read(PCI_COMMAND) as u16;
        if original == u16::MAX || original & PCI_MASTER != 0 {
            return Err("GNA PCI command unavailable or bus mastering already enabled");
        }
        let low = claim.read(PCI_BAR0);
        let high = claim.read(PCI_BAR0 + 4);
        let bar = (u64::from(high) << 32) | u64::from(low & !0xf);
        // GNABAL exposes address bits 31:12 and the flags of a 64-bit MMIO BAR.
        // GNABAH implements address bits 38:32. The firmware already assigned the BAR.
        if low & (BAR_SIZE as u32 - 1) != BAR_FLAGS || high >= 0x80 || bar == 0 {
            return Err("invalid GNA BAR0 format or firmware assignment");
        }
        let mmio = pci::mmio::map_mmio_region_exact(bar, BAR_SIZE)
            .map_err(|_| "could not map GNA BAR0")?;
        let idle_command = original | PCI_MEM | PCI_INTX_DISABLE;
        claim.original_command = Some(original);
        if !claim.set_command(idle_command)
            || claim.read(PCI_BAR0) != low
            || claim.read(PCI_BAR0 + 4) != high
        {
            return Err("GNA PCI memory decode or BAR verification failed");
        }
        let result = Self {
            claim,
            mmio,
            bar0: bar,
            idle_command,
            arena: None,
            running: false,
        };
        let status = result.read(STATUS);
        let input_buffer = result.read(INPUT_BUFFER_SIZE);
        if status == u32::MAX || input_buffer & 0xff != INPUT_BUFFER_KIB {
            return Err("GNA MMIO is missing or its GNA 3.0 input-buffer profile is incompatible");
        }
        crate::log_os::service_important_line(format_args!(
            "intel-gna: bdf=00:08.0 device=8086:{device_id:04x} bar0={bar:#x} status={status:#010x} input_buffer_kib={INPUT_BUFFER_KIB}\n"
        ));
        Ok(result)
    }

    fn read(&self, reg: usize) -> u32 {
        // SAFETY: each register is a dword-aligned offset inside the checked 4 KiB MMIO BAR.
        unsafe { ptr::read_volatile(self.mmio.as_ptr().add(reg).cast::<u32>()) }
    }

    fn write(&self, reg: usize, value: u32) {
        // SAFETY: ownership of the mapped register aperture is held by `claim`.
        unsafe { ptr::write_volatile(self.mmio.as_ptr().add(reg).cast::<u32>(), value) }
    }

    fn aperture_matches(&self) -> bool {
        self.claim.identity_matches()
            && self.claim.read(PCI_BAR0) == (self.bar0 as u32 | BAR_FLAGS)
            && self.claim.read(PCI_BAR0 + 4) == (self.bar0 >> 32) as u32
    }

    fn quarantine(&mut self) {
        if self.claim.quarantined {
            return;
        }
        if self.aperture_matches() && self.claim.read(PCI_COMMAND) as u16 & PCI_MEM != 0 {
            let control = self.read(CONTROL);
            if control != u32::MAX {
                self.write(CONTROL, (control & !CONTROL_CONFIG) | CONTROL_ABORT);
                let _ = self.read(STATUS);
            }
        }
        let stopped = self.claim.set_command(self.idle_command);
        if let Some(arena) = self.arena.take() {
            // An abort request or a clear PCI bus-master bit alone does not prove that earlier
            // DMA completed. Keep both memory and the claim reserved until reboot.
            mem::forget(arena);
        }
        self.claim.quarantined = true;
        crate::log_warn!(target: "service";
            "intel-gna: quarantined request, bus-master-clear-readback={stopped}\n");
    }

    async fn clear_status(&mut self) -> Result<u32, &'static str> {
        let control = self.read(CONTROL);
        let status = self.read(STATUS);
        if control == u32::MAX || status == u32::MAX {
            return Err("GNA control/status registers unavailable");
        }
        if status & STATUS_SATURATION != 0 {
            self.write(STATUS, STATUS_SATURATION);
        }
        let preserved = control & !CONTROL_CONFIG;
        self.write(CONTROL, preserved | CONTROL_ABORT);
        for _ in 0..10 {
            let status = self.read(STATUS);
            if status != u32::MAX && status & (STATUS_COMPLETE | STATUS_ERRORS) == 0 {
                return Ok(preserved);
            }
            Timer::after_millis(1).await;
        }
        Err("GNA rejected clearing the previous score state")
    }

    /// Run one XNN request and copy its output tensor back after verified completion.
    ///
    /// # Safety
    /// The caller must provide kernel-validated GNA3 descriptors with tensor, scratch and
    /// weight references entirely within `arena`, and `output` must identify the final
    /// output tensor. User-originated request bytes are not valid.
    pub(crate) async unsafe fn score(
        &mut self,
        arena: &mut [u8],
        layer_base: u32,
        layers: u16,
        output: Range<usize>,
    ) -> Result<(), &'static str> {
        if self.running {
            self.quarantine();
        }
        if self.claim.quarantined {
            return Err("GNA request transport is quarantined");
        }
        let descriptor_end = layer_base as usize + usize::from(layers) * LAYER_DESCRIPTOR_BYTES;
        if arena.is_empty()
            || arena.len() > MAX_MODEL_BYTES
            || layers == 0
            || layers > MAX_LAYER_COUNT
            || layer_base as usize % 64 != 0
            || descriptor_end > arena.len()
        {
            return Err("invalid GNA arena or XNN layer range");
        }
        if output.start < descriptor_end || output.is_empty() || output.end > arena.len() {
            return Err("invalid GNA result span");
        }
        if !self.aperture_matches() || self.claim.read(PCI_COMMAND) as u16 != self.idle_command {
            return Err("GNA PCI function changed before scoring");
        }
        let preserved = self.clear_status().await?;
        if self
            .arena
            .as_ref()
            .is_none_or(|current| current.model_bytes != arena.len())
        {
            self.arena = Some(Arena::allocate(arena.len())?);
        }
        let dma = self.arena.as_mut().expect("GNA DMA arena allocated");
        dma.load(arena, layer_base, layers);
        let descriptor = dma.frame_number(0);
        fence(Ordering::SeqCst);
        dma_guard::check()?;
        self.write(DESCRIPTOR_BASE, descriptor);
        if self.read(DESCRIPTOR_BASE) != descriptor {
            return Err("GNA hardware did not retain the score descriptor address");
        }
        self.running = true;
        if !self.claim.set_command(self.idle_command | PCI_MASTER) {
            self.quarantine();
            return Err("could not enable GNA PCI bus mastering");
        }
        self.write(CONTROL, preserved | CONTROL_XNN | CONTROL_START);
        for _ in 0..SCORE_TIMEOUT_MS {
            let status = self.read(STATUS);
            if status == u32::MAX || status & STATUS_ERRORS != 0 {
                crate::log_warn!(target: "service"; "intel-gna: score error status={status:#010x}\n");
                self.quarantine();
                return Err("GNA hardware reported a scoring error");
            }
            if status & STATUS_COMPLETE != 0 {
                if !self.claim.set_command(self.idle_command) {
                    self.quarantine();
                    return Err("could not disable GNA PCI bus mastering after completion");
                }
                fence(Ordering::SeqCst);
                self.arena
                    .as_ref()
                    .expect("GNA DMA arena active")
                    .copy_result(output.start, &mut arena[output]);
                self.running = false;
                return Ok(());
            }
            Timer::after_millis(1).await;
        }
        self.quarantine();
        Err("GNA hardware score timed out")
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // A dropped request future can leave a job active in the device.
        if self.running {
            self.quarantine();
        }
    }
}
