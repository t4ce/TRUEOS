//! Host-side construction of the TRUEOS Limine request/response handoff.

use std::{mem, slice};

use crate::platform::{Framebuffer, HHDM, MemRange, Topology};

pub const ARENA_BYTES: usize = 2 * 1024 * 1024;
const COMMON: [u64; 2] = [0xc7b1dd30df4c8b88, 0x0a82e883a194f07b];
const BASE: [u64; 2] = [0xf9562b2d5c95a6c8, 0x6a7b384944536bdc];
const BASE_REVISION: u64 = 6;

const HHDM_RESPONSE: usize = 0;
const MEMMAP_RESPONSE: usize = 1;
const EXECUTABLE_ADDRESS_RESPONSE: usize = 2;
const EXECUTABLE_FILE_RESPONSE: usize = 3;
const MODULES_RESPONSE: usize = 4;
const FRAMEBUFFER_RESPONSE: usize = 5;
const CMDLINE_RESPONSE: usize = 6;
const DATE_RESPONSE: usize = 7;
const RSDP_RESPONSE: usize = 8;
const EFI_RESPONSE: usize = 9;
const SMBIOS_RESPONSE: usize = 10;
const STACK_RESPONSE: usize = 11;
const MP_RESPONSE: usize = 12;
const RESPONSE_COUNT: usize = 13;

const IDS: [[u64; 2]; RESPONSE_COUNT] = [
    [0x48dcf1cb8ad2b852, 0x63984e959a98244b],
    [0x67cf3d9d378a806f, 0xe304acdfc50c3c62],
    [0x71ba76863cc55f63, 0xb2644a48c516a487],
    [0xad97e90e83f1ed67, 0x31eb5d1c5ff23b69],
    [0x3e7e279702be32af, 0xca1c4f3bd1280cee],
    [0x9d5827dcd881dd75, 0xa3148604f6fab11b],
    [0x4b161536e598651e, 0xb390ad4a2f1f303a],
    [0x502746e184c088aa, 0xfbc5ec83e6327893],
    [0xc5e77b6b397e7b43, 0x27637845accdcf3c],
    [0x5ceba5163eaaf6d6, 0x0a6981610cf65fcc],
    [0x9e9046f11e095391, 0xaa4a520fefbde5ee],
    [0x224ef0460a8e8926, 0xe1cb0fc25f46ea3d],
    [0x95a67b819a1b857e, 0xa0b61b723b6a73e0],
];

pub const USABLE: u64 = 0;
pub const RESERVED: u64 = 1;
pub const ACPI_RECLAIMABLE: u64 = 2;
pub const ACPI_NVS: u64 = 3;
pub const BAD_MEMORY: u64 = 4;
pub const BOOTLOADER_RECLAIMABLE: u64 = 5;
pub const EXECUTABLE_AND_MODULES: u64 = 6;
pub const FRAMEBUFFER: u64 = 7;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct MemoryRegion {
    pub base: u64,
    pub length: u64,
    pub kind: u64,
}

impl MemoryRegion {
    fn end(self) -> Result<u64, String> {
        self.base
            .checked_add(self.length)
            .ok_or_else(|| "memory region overflow".to_string())
    }
}

#[derive(Clone, Copy)]
pub struct Blob<'a> {
    pub physical: u64,
    pub length: usize,
    pub path: &'a str,
    pub cmdline: &'a str,
}

pub struct Facts<'a> {
    pub kernel_file: Blob<'a>,
    pub kernel_cmdline: &'a str,
    pub modules: &'a [Blob<'a>],
    pub kernel_physical_base: u64,
    pub kernel_virtual_base: u64,
    pub framebuffer: Option<Framebuffer>,
    pub rsdp: u64,
    pub smbios32: u64,
    pub smbios64: u64,
    pub timestamp: i64,
    pub topology: Topology,
}

pub struct KernelTarget<'a> {
    pub bytes: &'a mut [u8],
    pub request_offset: usize,
    pub request_length: usize,
}

#[derive(Debug)]
pub struct Built {
    pub answered_requests: usize,
    pub unanswered_requests: usize,
    pub memory_map_entries: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FileWire {
    revision: u64,
    address: u64,
    size: u64,
    path: u64,
    cmdline: u64,
    media_type: u32,
    tftp_ip: u32,
    tftp_port: u32,
    partition_index: u32,
    mbr_disk_id: u32,
    uuids: [u8; 48],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FramebufferWire {
    address: u64,
    width: u64,
    height: u64,
    pitch: u64,
    bpp: u16,
    memory_model: u8,
    red_mask_size: u8,
    red_mask_shift: u8,
    green_mask_size: u8,
    green_mask_shift: u8,
    blue_mask_size: u8,
    blue_mask_shift: u8,
    reserved: [u8; 7],
    edid_size: u64,
    edid: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MpCpu {
    processor_id: u32,
    lapic_id: u32,
    reserved: u64,
    goto_address: u64,
    extra_argument: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MpReply {
    revision: u64,
    flags: u32,
    bsp_lapic_id: u32,
    cpu_count: u64,
    cpus: u64,
}

struct Arena<'a> {
    bytes: &'a mut [u8],
    physical_base: u64,
    used: usize,
}

impl<'a> Arena<'a> {
    fn new(bytes: &'a mut [u8], physical_base: u64) -> Self {
        Self {
            bytes,
            physical_base,
            used: 0,
        }
    }

    fn allocate(&mut self, length: usize, align: usize) -> Result<(usize, u64), String> {
        if !align.is_power_of_two() {
            return Err("invalid handoff alignment".to_string());
        }
        let offset = self
            .used
            .checked_add(align - 1)
            .map(|value| value & !(align - 1))
            .ok_or("handoff arena overflow")?;
        let end = offset.checked_add(length).ok_or("handoff arena overflow")?;
        let slice = self
            .bytes
            .get_mut(offset..end)
            .ok_or("handoff arena exhausted")?;
        slice.fill(0);
        self.used = end;
        let physical = self
            .physical_base
            .checked_add(offset as u64)
            .ok_or("handoff physical address overflow")?;
        Ok((offset, physical))
    }

    fn virtual_address(&self, physical: u64) -> Result<u64, String> {
        if physical == 0 {
            return Ok(0);
        }
        HHDM.checked_add(physical)
            .ok_or_else(|| "handoff virtual address overflow".to_string())
    }

    fn store<T: Copy>(&mut self, value: T) -> Result<(usize, u64), String> {
        let (offset, physical) = self.allocate(mem::size_of::<T>(), mem::align_of::<T>())?;
        let raw =
            unsafe { slice::from_raw_parts(&value as *const T as *const u8, mem::size_of::<T>()) };
        self.bytes[offset..offset + raw.len()].copy_from_slice(raw);
        Ok((offset, physical))
    }

    fn string(&mut self, value: &str) -> Result<u64, String> {
        if value.as_bytes().contains(&0) {
            return Err("handoff string contains an interior NUL".to_string());
        }
        let (offset, physical) = self.allocate(value.len() + 1, 1)?;
        self.bytes[offset..offset + value.len()].copy_from_slice(value.as_bytes());
        self.virtual_address(physical)
    }

    fn file(&mut self, blob: Blob<'_>) -> Result<u64, String> {
        let address = self.virtual_address(blob.physical)?;
        let path = self.string(blob.path)?;
        let cmdline = self.string(blob.cmdline)?;
        let (_, physical) = self.store(FileWire {
            revision: 0,
            address,
            size: blob.length as u64,
            path,
            cmdline,
            media_type: 0,
            tftp_ip: 0,
            tftp_port: 0,
            partition_index: 0,
            mbr_disk_id: 0,
            uuids: [0; 48],
        })?;
        self.virtual_address(physical)
    }

    fn response(
        &mut self,
        values: &[u64],
        responses: &mut [u64; RESPONSE_COUNT],
        index: usize,
    ) -> Result<(), String> {
        let (offset, physical) = self.allocate(values.len() * 8, 8)?;
        for (slot, value) in values.iter().enumerate() {
            self.bytes[offset + slot * 8..offset + slot * 8 + 8]
                .copy_from_slice(&value.to_le_bytes());
        }
        responses[index] = self.virtual_address(physical)?;
        Ok(())
    }
}

pub fn build(
    environment: &mut [u8],
    environment_physical: u64,
    firmware_memmap: &[MemRange],
    overlays: &[MemoryRegion],
    facts: &Facts<'_>,
    kernel: KernelTarget<'_>,
) -> Result<Built, String> {
    if environment.len() < ARENA_BYTES {
        return Err("environment is smaller than the boot handoff arena".to_string());
    }
    let mut responses = [0u64; RESPONSE_COUNT];
    let mut arena = Arena::new(&mut environment[..ARENA_BYTES], environment_physical);

    arena.response(&[0, HHDM], &mut responses, HHDM_RESPONSE)?;
    arena.response(
        &[0, facts.kernel_physical_base, facts.kernel_virtual_base],
        &mut responses,
        EXECUTABLE_ADDRESS_RESPONSE,
    )?;
    let executable_file = arena.file(facts.kernel_file)?;
    arena.response(
        &[0, executable_file],
        &mut responses,
        EXECUTABLE_FILE_RESPONSE,
    )?;
    let cmdline = arena.string(facts.kernel_cmdline)?;
    arena.response(&[0, cmdline], &mut responses, CMDLINE_RESPONSE)?;

    let module_array_offset = arena.allocate(facts.modules.len().max(1) * 8, 8)?.0;
    for (index, module) in facts.modules.iter().enumerate() {
        let file = arena.file(*module)?;
        arena.bytes[module_array_offset + index * 8..module_array_offset + index * 8 + 8]
            .copy_from_slice(&file.to_le_bytes());
    }
    let modules = arena.virtual_address(environment_physical + module_array_offset as u64)?;
    arena.response(
        &[0, facts.modules.len() as u64, modules],
        &mut responses,
        MODULES_RESPONSE,
    )?;

    if let Some(framebuffer) = facts.framebuffer {
        let address = arena.virtual_address(framebuffer.physical)?;
        let edid_offset = arena.allocate(1, 1)?.0;
        let edid = arena.virtual_address(environment_physical + edid_offset as u64)?;
        let wire = FramebufferWire {
            address,
            width: framebuffer.width,
            height: framebuffer.height,
            pitch: framebuffer.pitch,
            bpp: framebuffer.bpp,
            memory_model: 1,
            red_mask_size: framebuffer.red_size,
            red_mask_shift: framebuffer.red_shift,
            green_mask_size: framebuffer.green_size,
            green_mask_shift: framebuffer.green_shift,
            blue_mask_size: framebuffer.blue_size,
            blue_mask_shift: framebuffer.blue_shift,
            reserved: [0; 7],
            edid_size: 0,
            edid,
        };
        let wire_physical = arena.store(wire)?.1;
        let wire_virtual = arena.virtual_address(wire_physical)?;
        let array_offset = arena.allocate(8, 8)?.0;
        arena.bytes[array_offset..array_offset + 8].copy_from_slice(&wire_virtual.to_le_bytes());
        let array = arena.virtual_address(environment_physical + array_offset as u64)?;
        arena.response(&[0, 1, array], &mut responses, FRAMEBUFFER_RESPONSE)?;
    }

    arena.response(&[0, facts.timestamp as u64], &mut responses, DATE_RESPONSE)?;
    let rsdp = arena.virtual_address(facts.rsdp)?;
    arena.response(&[0, rsdp], &mut responses, RSDP_RESPONSE)?;
    if facts.smbios32 != 0 || facts.smbios64 != 0 {
        let smbios32 = arena.virtual_address(facts.smbios32)?;
        let smbios64 = arena.virtual_address(facts.smbios64)?;
        arena.response(&[0, smbios32, smbios64], &mut responses, SMBIOS_RESPONSE)?;
    }
    arena.response(&[0], &mut responses, STACK_RESPONSE)?;

    let (_, mp_cpu_physical) = arena.store(MpCpu {
        processor_id: facts.topology.bsp_lapic_id,
        lapic_id: facts.topology.bsp_lapic_id,
        reserved: 0,
        goto_address: 0,
        extra_argument: 0,
    })?;
    let mp_cpu = arena.virtual_address(mp_cpu_physical)?;
    let pointers_offset = arena.allocate(8, 8)?.0;
    arena.bytes[pointers_offset..pointers_offset + 8].copy_from_slice(&mp_cpu.to_le_bytes());
    let pointers = arena.virtual_address(environment_physical + pointers_offset as u64)?;
    let (_, mp_reply_physical) = arena.store(MpReply {
        revision: 0,
        flags: u32::from(facts.topology.x2apic),
        bsp_lapic_id: facts.topology.bsp_lapic_id,
        cpu_count: 1,
        cpus: pointers,
    })?;
    responses[MP_RESPONSE] = arena.virtual_address(mp_reply_physical)?;

    let (entries, entry_count) = finalize_memory_map(firmware_memmap, overlays)?;
    let entries_offset = arena
        .allocate(entries.len().max(1) * mem::size_of::<MemoryRegion>(), 8)?
        .0;
    for (index, region) in entries.iter().enumerate() {
        let bytes = unsafe {
            slice::from_raw_parts(
                region as *const MemoryRegion as *const u8,
                mem::size_of::<MemoryRegion>(),
            )
        };
        let at = entries_offset + index * mem::size_of::<MemoryRegion>();
        arena.bytes[at..at + bytes.len()].copy_from_slice(bytes);
    }
    let pointers_offset = arena.allocate(entries.len().max(1) * 8, 8)?.0;
    for index in 0..entries.len() {
        let physical = environment_physical
            + entries_offset as u64
            + (index * mem::size_of::<MemoryRegion>()) as u64;
        let virtual_address = arena.virtual_address(physical)?;
        arena.bytes[pointers_offset + index * 8..pointers_offset + index * 8 + 8]
            .copy_from_slice(&virtual_address.to_le_bytes());
    }
    let pointers = arena.virtual_address(environment_physical + pointers_offset as u64)?;
    arena.response(
        &[0, entries.len() as u64, pointers],
        &mut responses,
        MEMMAP_RESPONSE,
    )?;

    if responses[EFI_RESPONSE] != 0 {
        return Err(
            "internal error: kexec handoff unexpectedly populated EFI response".to_string(),
        );
    }
    let request_end = kernel
        .request_offset
        .checked_add(kernel.request_length)
        .ok_or("kernel request slice overflow")?;
    let request_section = kernel
        .bytes
        .get_mut(kernel.request_offset..request_end)
        .ok_or("kernel request slice is outside the packed image")?;
    let (answered, unanswered) = patch_requests(request_section, &responses)?;
    Ok(Built {
        answered_requests: answered,
        unanswered_requests: unanswered,
        memory_map_entries: entry_count,
    })
}

fn firmware_kind(kind: &str) -> u64 {
    match kind {
        "System RAM" => USABLE,
        "ACPI Tables" => ACPI_RECLAIMABLE,
        "ACPI Non-volatile Storage" => ACPI_NVS,
        "Unusable memory" => BAD_MEMORY,
        _ => RESERVED,
    }
}

fn finalize_memory_map(
    firmware_memmap: &[MemRange],
    overlays: &[MemoryRegion],
) -> Result<(Vec<MemoryRegion>, usize), String> {
    let mut boundaries = Vec::with_capacity(firmware_memmap.len() * 2 + overlays.len() * 2);
    for region in firmware_memmap {
        boundaries.push(region.start);
        boundaries.push(region.end.checked_add(1).ok_or("memory range overflow")?);
    }
    for region in overlays {
        if region.length == 0 {
            continue;
        }
        boundaries.push(region.base);
        boundaries.push(region.end()?);
    }
    boundaries.sort_unstable();
    boundaries.dedup();
    let mut output: Vec<MemoryRegion> = Vec::new();
    for pair in boundaries.windows(2) {
        let start = pair[0];
        let end = pair[1];
        if start == end {
            continue;
        }
        let overlay_kind = overlays.iter().find_map(|region| {
            let region_end = region.base.checked_add(region.length)?;
            (region.base <= start && start < region_end).then_some(region.kind)
        });
        let kind = if let Some(kind) = overlay_kind {
            Some(kind)
        } else {
            firmware_memmap.iter().find_map(|region| {
                (region.start <= start && start <= region.end).then(|| firmware_kind(&region.kind))
            })
        };
        let Some(kind) = kind else {
            continue;
        };
        if kind > FRAMEBUFFER {
            return Err("invalid memory-map kind".to_string());
        }
        if let Some(previous) = output.last_mut()
            && previous.kind == kind
            && previous.base + previous.length == start
        {
            previous.length = previous
                .length
                .checked_add(end - start)
                .ok_or("memory-map entry overflow")?;
            continue;
        }
        output.push(MemoryRegion {
            base: start,
            length: end - start,
            kind,
        });
    }
    let count = output.len();
    Ok((output, count))
}

fn patch_requests(
    section: &mut [u8],
    responses: &[u64; RESPONSE_COUNT],
) -> Result<(usize, usize), String> {
    if section.len() < 48 {
        return Err("invalid kernel request section".to_string());
    }
    let read = |section: &[u8], offset: usize| -> u64 {
        u64::from_le_bytes(section[offset..offset + 8].try_into().unwrap())
    };
    let mut base_offset = None;
    for offset in (0..=section.len() - 24).step_by(8) {
        if [read(section, offset), read(section, offset + 8)] == BASE {
            if base_offset.is_some() || read(section, offset + 16) != BASE_REVISION {
                return Err("unsupported TRUEOS base-revision request".to_string());
            }
            base_offset = Some(offset);
        }
    }
    let base_offset = base_offset.ok_or("kernel ELF has no base-revision request")?;
    let mut seen = [false; RESPONSE_COUNT];
    let mut answered = 0;
    let mut unanswered = 0;
    for offset in (0..=section.len() - 32).step_by(8) {
        if [read(section, offset), read(section, offset + 8)] != COMMON {
            continue;
        }
        let id = [read(section, offset + 16), read(section, offset + 24)];
        let Some(index) = IDS.iter().position(|known| *known == id) else {
            unanswered += 1;
            continue;
        };
        let record_size = match index {
            MODULES_RESPONSE => 64,
            MP_RESPONSE | STACK_RESPONSE => 56,
            _ => 48,
        };
        if offset
            .checked_add(record_size)
            .is_none_or(|end| end > section.len())
            || seen[index]
        {
            return Err("malformed or duplicate kernel request".to_string());
        }
        seen[index] = true;
        if responses[index] == 0 {
            unanswered += 1;
        } else {
            answered += 1;
        }
    }
    for required in [
        HHDM_RESPONSE,
        MEMMAP_RESPONSE,
        EXECUTABLE_ADDRESS_RESPONSE,
        EXECUTABLE_FILE_RESPONSE,
        STACK_RESPONSE,
    ] {
        if !seen[required] || responses[required] == 0 {
            return Err("kernel is missing a required handoff request".to_string());
        }
    }
    for offset in (0..=section.len() - 48).step_by(8) {
        if [read(section, offset), read(section, offset + 8)] != COMMON {
            continue;
        }
        let id = [read(section, offset + 16), read(section, offset + 24)];
        if let Some(index) = IDS.iter().position(|known| *known == id) {
            section[offset + 40..offset + 48].copy_from_slice(&responses[index].to_le_bytes());
        }
    }
    section[base_offset + 8..base_offset + 16].copy_from_slice(&BASE_REVISION.to_le_bytes());
    section[base_offset + 16..base_offset + 24].copy_from_slice(&0u64.to_le_bytes());
    Ok((answered, unanswered))
}

const _: () = assert!(mem::size_of::<FileWire>() == 112);
const _: () = assert!(mem::size_of::<FramebufferWire>() == 64);
const _: () = assert!(mem::size_of::<MemoryRegion>() == 24);
const _: () = assert!(mem::size_of::<MpCpu>() == 32);
const _: () = assert!(mem::size_of::<MpReply>() == 32);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlays_protect_loaded_ranges_from_usable_ram() {
        let firmware = vec![MemRange {
            start: 0x10_0000,
            end: 0x2f_ffff,
            kind: "System RAM".to_string(),
        }];
        let overlays = vec![MemoryRegion {
            base: 0x18_0000,
            length: 0x8_0000,
            kind: EXECUTABLE_AND_MODULES,
        }];
        let (map, count) = finalize_memory_map(&firmware, &overlays).unwrap();
        assert_eq!(count, 3);
        assert_eq!(map[1].kind, EXECUTABLE_AND_MODULES);
        assert_eq!(map.iter().filter(|entry| entry.kind == USABLE).count(), 2);
    }
}
