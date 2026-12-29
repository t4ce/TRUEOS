//! Four-level initial page tables for the kexec handoff.

use crate::platform::HHDM;

pub const PAGE_4K: u64 = 4096;
pub const PAGE_2M: u64 = 2 * 1024 * 1024;
const ADDRESS_MASK: u64 = 0x000f_ffff_ffff_f000;
const ENTRY_PRESENT_WRITE: u64 = 0x3;
const HUGE_RW: u64 = 0x83;
const HUGE_UNCACHED_RW: u64 = 0x9b;

pub struct PageTables<'a> {
    memory: &'a mut [u8],
    physical_base: u64,
    next_offset: usize,
    root: u64,
}

impl<'a> PageTables<'a> {
    pub fn new(
        memory: &'a mut [u8],
        physical_base: u64,
        start_offset: usize,
    ) -> Result<Self, String> {
        let start_offset = align_offset(start_offset, PAGE_4K as usize)?;
        let mut tables = Self {
            memory,
            physical_base,
            next_offset: start_offset,
            root: 0,
        };
        tables.root = tables.allocate_page()?;
        Ok(tables)
    }

    pub fn root_physical(&self) -> u64 {
        self.root
    }

    pub fn next_offset(&self) -> usize {
        self.next_offset
    }

    fn allocate_page(&mut self) -> Result<u64, String> {
        let offset = align_offset(self.next_offset, PAGE_4K as usize)?;
        let end = offset
            .checked_add(PAGE_4K as usize)
            .ok_or("page-table arena overflow")?;
        let page = self
            .memory
            .get_mut(offset..end)
            .ok_or("page-table arena exhausted")?;
        page.fill(0);
        self.next_offset = end;
        self.physical_base
            .checked_add(offset as u64)
            .ok_or_else(|| "page-table physical address overflow".to_string())
    }

    fn table_offset(&self, physical: u64) -> Result<usize, String> {
        if physical & (PAGE_4K - 1) != 0 || physical < self.physical_base {
            return Err(format!("invalid page-table address {physical:#x}"));
        }
        let offset = usize::try_from(physical - self.physical_base)
            .map_err(|_| "page-table offset overflow")?;
        if offset
            .checked_add(PAGE_4K as usize)
            .is_none_or(|end| end > self.memory.len())
        {
            return Err(format!("page-table address {physical:#x} outside arena"));
        }
        Ok(offset)
    }

    fn read_entry(&self, table: u64, index: usize) -> Result<u64, String> {
        let offset = self.table_offset(table)? + index * 8;
        Ok(u64::from_le_bytes(
            self.memory[offset..offset + 8].try_into().unwrap(),
        ))
    }

    fn write_entry(&mut self, table: u64, index: usize, value: u64) -> Result<(), String> {
        let offset = self.table_offset(table)? + index * 8;
        self.memory[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        Ok(())
    }

    fn ensure_child(&mut self, parent: u64, index: usize) -> Result<u64, String> {
        let existing = self.read_entry(parent, index)?;
        if existing & 1 != 0 {
            if existing & (1 << 7) != 0 {
                return Err(format!(
                    "page-table child conflicts with a huge mapping at index {index}"
                ));
            }
            return Ok(existing & ADDRESS_MASK);
        }
        let child = self.allocate_page()?;
        self.write_entry(parent, index, child | ENTRY_PRESENT_WRITE)?;
        Ok(child)
    }

    fn table_for_4k(&mut self, address: u64) -> Result<(u64, usize), String> {
        let pml4_index = ((address >> 39) & 0x1ff) as usize;
        let pdpt_index = ((address >> 30) & 0x1ff) as usize;
        let pd_index = ((address >> 21) & 0x1ff) as usize;
        let pt_index = ((address >> 12) & 0x1ff) as usize;
        let pdpt = self.ensure_child(self.root, pml4_index)?;
        let pd = self.ensure_child(pdpt, pdpt_index)?;
        let pt = self.ensure_child(pd, pd_index)?;
        Ok((pt, pt_index))
    }

    fn map_4k(&mut self, virtual_address: u64, physical_address: u64) -> Result<(), String> {
        if virtual_address & (PAGE_4K - 1) != 0 || physical_address & (PAGE_4K - 1) != 0 {
            return Err("unaligned 4 KiB mapping".to_string());
        }
        let (pt, index) = self.table_for_4k(virtual_address)?;
        let value = (physical_address & ADDRESS_MASK) | ENTRY_PRESENT_WRITE;
        let existing = self.read_entry(pt, index)?;
        if existing & 1 != 0 && existing != value {
            return Err(format!(
                "conflicting kernel mapping at {virtual_address:#x}: existing {existing:#x}, new {value:#x}"
            ));
        }
        self.write_entry(pt, index, value)
    }

    fn map_2m(
        &mut self,
        virtual_address: u64,
        physical_address: u64,
        uncached: bool,
    ) -> Result<(), String> {
        if virtual_address & (PAGE_2M - 1) != 0 || physical_address & (PAGE_2M - 1) != 0 {
            return Err("unaligned 2 MiB mapping".to_string());
        }
        let pml4_index = ((virtual_address >> 39) & 0x1ff) as usize;
        let pdpt_index = ((virtual_address >> 30) & 0x1ff) as usize;
        let pd_index = ((virtual_address >> 21) & 0x1ff) as usize;
        let pdpt = self.ensure_child(self.root, pml4_index)?;
        let pd = self.ensure_child(pdpt, pdpt_index)?;
        let value = physical_address | if uncached { HUGE_UNCACHED_RW } else { HUGE_RW };
        let existing = self.read_entry(pd, pd_index)?;
        if existing & 1 != 0 {
            if existing == value {
                return Ok(());
            }
            /* A firmware range can cross a 2 MiB boundary already mapped by an
             * adjacent range. Keep the first mapping when both are WB. */
            if !uncached && existing & (1 << 7) != 0 {
                return Ok(());
            }
            return Err(format!(
                "conflicting huge mapping at {virtual_address:#x}: existing {existing:#x}, new {value:#x}"
            ));
        }
        self.write_entry(pd, pd_index, value)
    }

    pub fn map_physical_range(
        &mut self,
        physical_base: u64,
        length: u64,
        uncached: bool,
    ) -> Result<(), String> {
        let end = physical_base
            .checked_add(length)
            .ok_or("physical mapping overflow")?;
        if end > 0x0000_8000_0000_0000 {
            return Err("physical mapping exceeds four-level HHDM".to_string());
        }
        let mut address = physical_base & !(PAGE_2M - 1);
        let limit = align_up(end, PAGE_2M)?;
        while address < limit {
            let hhdm = HHDM.checked_add(address).ok_or("HHDM mapping overflow")?;
            self.map_2m(address, address, uncached)?;
            self.map_2m(hhdm, address, uncached)?;
            address += PAGE_2M;
        }
        Ok(())
    }

    pub fn map_kernel(
        &mut self,
        virtual_base: u64,
        physical_base: u64,
        length: u64,
    ) -> Result<(), String> {
        let mut offset = 0u64;
        while offset < length {
            self.map_4k(
                virtual_base
                    .checked_add(offset)
                    .ok_or("kernel virtual address overflow")?,
                physical_base
                    .checked_add(offset)
                    .ok_or("kernel physical address overflow")?,
            )?;
            offset += PAGE_4K;
        }
        Ok(())
    }
}

fn align_offset(value: usize, alignment: usize) -> Result<usize, String> {
    value
        .checked_add(alignment - 1)
        .map(|value| value & !(alignment - 1))
        .ok_or_else(|| "alignment overflow".to_string())
}

fn align_up(value: u64, alignment: u64) -> Result<u64, String> {
    value
        .checked_add(alignment - 1)
        .map(|value| value & !(alignment - 1))
        .ok_or_else(|| "alignment overflow".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn translate(tables: &PageTables<'_>, address: u64) -> (u64, u64) {
        let pml4 = tables
            .read_entry(tables.root, ((address >> 39) & 0x1ff) as usize)
            .unwrap();
        let pdpt = tables
            .read_entry(pml4 & ADDRESS_MASK, ((address >> 30) & 0x1ff) as usize)
            .unwrap();
        let pd = tables
            .read_entry(pdpt & ADDRESS_MASK, ((address >> 21) & 0x1ff) as usize)
            .unwrap();
        if pd & (1 << 7) != 0 {
            return ((pd & ADDRESS_MASK) | (address & (PAGE_2M - 1)), pd);
        }
        let pt = pd & ADDRESS_MASK;
        let entry = tables
            .read_entry(pt & ADDRESS_MASK, ((address >> 12) & 0x1ff) as usize)
            .unwrap();
        ((entry & ADDRESS_MASK) | (address & (PAGE_4K - 1)), entry)
    }

    #[test]
    fn maps_identity_hhdm_and_four_kib_kernel_pages() {
        let mut memory = vec![0u8; 64 * 4096];
        let mut tables = PageTables::new(&mut memory, 0x20_0000, 0).unwrap();
        tables
            .map_physical_range(0x10_0000, 4 * 1024 * 1024, false)
            .unwrap();
        tables
            .map_kernel(0xffff_ffff_8020_0000, 0x30_0000, PAGE_4K)
            .unwrap();
        assert_eq!(tables.root_physical() & 0xfff, 0);
        assert!(tables.next_offset() <= tables.memory.len());
        let (physical, flags) = translate(&tables, 0x10_2000);
        assert_eq!(physical, 0x10_2000);
        assert_ne!(flags & (1 << 7), 0);
        let (physical, _) = translate(&tables, HHDM + 0x10_2000);
        assert_eq!(physical, 0x10_2000);
        let (physical, flags) = translate(&tables, 0xffff_ffff_8020_0000);
        assert_eq!(physical, 0x30_0000);
        assert_eq!(flags & (1 << 7), 0);
    }
}
