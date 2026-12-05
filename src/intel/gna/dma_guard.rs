//! Require untranslated DMA before submitting physical addresses to GNA.

use alloc::vec::Vec;
use core::ptr::read_volatile;
use spin::Once;

use crate::{efi::acpi, pci::mmio};

const DMAR_HEADER_BYTES: usize = acpi::SDT_HEADER_LEN + 12;
const STRUCTURE_HEADER_BYTES: usize = 4;
const DRHD: u16 = 0;
const DRHD_HEADER_BYTES: usize = 16;
const REGISTER_ALIGNMENT: u64 = 4096;
const GLOBAL_STATUS: usize = 0x1c;
const TRANSLATION_ENABLED: u32 = 1 << 31;

// MMIO mappings last for the boot. Cache the addresses, and read the status
// again before enabling PCI bus mastering on each request.
static REMAPPING_UNITS: Once<Result<Vec<usize>, &'static str>> = Once::new();

pub(super) fn check() -> Result<(), &'static str> {
    let units = REMAPPING_UNITS.call_once(map_remapping_units).as_ref();
    for &base in units.map_err(|&error| error)? {
        // SAFETY: this is the aligned, uncached MMIO range validated and mapped
        // by map_remapping_units. Both fields are read-only 32-bit registers.
        let (version, status) = unsafe {
            let version = read_volatile(base as *const u32);
            let status = read_volatile((base + GLOBAL_STATUS) as *const u32);
            (version, status)
        };
        if matches!(version, 0 | u32::MAX) || status == u32::MAX {
            return Err("Intel DMA remapping registers are unavailable");
        }
        if status & TRANSLATION_ENABLED != 0 {
            return Err("Intel DMA translation is enabled for segment zero");
        }
    }
    Ok(())
}

fn map_remapping_units() -> Result<Vec<usize>, &'static str> {
    let tables = acpi::ensure_tables().ok_or("ACPI tables unavailable for GNA DMA")?;
    let mut dmar = tables
        .table_headers()
        .filter(|(_, header)| header.signature.as_str() == "DMAR");
    let Some((physical, _)) = dmar.next() else {
        return Ok(Vec::new());
    };
    if dmar.next().is_some() {
        return Err("multiple ACPI DMAR tables");
    }
    let table = acpi::map_table_bytes(physical).ok_or("ACPI DMAR table is unavailable")?;
    let units = remapping_register_bases(table)?;
    units
        .into_iter()
        .map(|base| {
            mmio::map_mmio_region_exact(base, GLOBAL_STATUS + size_of::<u32>())
                .map(|registers| registers.as_ptr() as usize)
                .map_err(|_| "could not map Intel DMA remapping registers")
        })
        .collect()
}

fn remapping_register_bases(table: &[u8]) -> Result<Vec<u64>, &'static str> {
    if table.len() < DMAR_HEADER_BYTES
        || !table.starts_with(b"DMAR")
        || table.iter().copied().fold(0u8, u8::wrapping_add) != 0
    {
        return Err("invalid ACPI DMAR table");
    }

    let mut units = Vec::new();
    let mut structures = &table[DMAR_HEADER_BYTES..];
    while !structures.is_empty() {
        let &[kind_lo, kind_hi, length_lo, length_hi] = structures
            .first_chunk()
            .ok_or("truncated ACPI DMAR structure")?;
        let kind = u16::from_le_bytes([kind_lo, kind_hi]);
        let length = usize::from(u16::from_le_bytes([length_lo, length_hi]));
        if !(STRUCTURE_HEADER_BYTES..=structures.len()).contains(&length) {
            return Err("invalid ACPI DMAR structure length");
        }
        let (entry, rest) = structures.split_at(length);
        structures = rest;
        if kind != DRHD {
            continue;
        }
        if entry.len() < DRHD_HEADER_BYTES {
            return Err("truncated ACPI DMA remapping hardware definition");
        }
        if entry[6..8] != [0, 0] {
            continue;
        }
        let base = u64::from_le_bytes(entry[8..16].try_into().unwrap());
        if base == 0
            || !base.is_multiple_of(REGISTER_ALIGNMENT)
            || x86_64::PhysAddr::try_new(base).is_err()
        {
            return Err("invalid ACPI DMA remapping register base");
        }
        units.push(base);
    }
    if units.is_empty() {
        return Err("ACPI DMAR has no DMA remapping hardware for segment zero");
    }
    Ok(units)
}
