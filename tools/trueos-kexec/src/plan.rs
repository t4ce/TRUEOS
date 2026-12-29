use std::time::{SystemTime, UNIX_EPOCH};

use crate::{
    boot::{
        self, BOOTLOADER_RECLAIMABLE, Blob, EXECUTABLE_AND_MODULES, FRAMEBUFFER, Facts,
        KernelTarget, MemoryRegion,
    },
    elf,
    paging::{PAGE_2M, PAGE_4K, PageTables},
    platform::{self, HHDM, Platform},
};

const ENV_CAPACITY: usize = 16 * 1024 * 1024;
const SHIM_STACK_BYTES: usize = 64 * 1024;
const MARK_CR3: u64 = 0x4b45_5845_435f_5233;
const MARK_GDTR: u64 = 0x4b45_5845_435f_4744;
const MARK_STACK: u64 = 0x4b45_5845_435f_5354;
const MARK_ENTRY: u64 = 0x4b45_5845_435f_454e;
const SHIM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/trueos-kexec-shim.bin"));

pub struct ModuleInput {
    pub path: String,
    pub cmdline: String,
    pub bytes: Vec<u8>,
}

pub struct PlannedModule {
    pub path: String,
    pub cmdline: String,
    pub physical: u64,
    pub bytes: Vec<u8>,
    pub memory_size: u64,
}

pub struct Plan {
    pub kernel_physical: u64,
    pub kernel_virtual: u64,
    pub kernel_entry_virtual: u64,
    pub kernel_memory_size: u64,
    pub kernel_bytes: Vec<u8>,
    pub executable_file: Vec<u8>,
    pub executable_file_physical: u64,
    pub executable_file_memory_size: u64,
    pub modules: Vec<PlannedModule>,
    pub environment: Vec<u8>,
    pub environment_physical: u64,
    pub shim_physical: u64,
    pub page_table_root: u64,
    pub answered_requests: usize,
    pub unanswered_requests: usize,
    pub memory_map_entries: usize,
    pub framebuffer: Option<platform::Framebuffer>,
}

impl Plan {
    pub fn total_load_bytes(&self) -> u64 {
        self.kernel_memory_size
            + self.executable_file_memory_size
            + self.environment.len() as u64
            + self
                .modules
                .iter()
                .map(|module| module.memory_size)
                .sum::<u64>()
    }
}

pub fn build(
    image_bytes: &[u8],
    platform: &Platform,
    cmdline: &str,
    modules: Vec<ModuleInput>,
) -> Result<Plan, String> {
    if platform.five_level_paging {
        return Err(
            "five-level paging is active; this first kexec shim supports four-level paging only"
                .to_string(),
        );
    }
    let image = elf::parse(image_bytes)?;
    let mut kernel_bytes = elf::pack(image_bytes, &image)?;
    let kernel_memory_size = checked_align(kernel_bytes.len(), PAGE_4K)?;
    let executable_memory_size = checked_align(image_bytes.len(), PAGE_4K)?;
    let module_memory_sizes = modules
        .iter()
        .map(|module| checked_align(module.bytes.len(), PAGE_4K))
        .collect::<Result<Vec<_>, _>>()?;

    let region = choose_region(
        platform,
        kernel_memory_size,
        executable_memory_size,
        &module_memory_sizes,
    )?;
    let mut cursor = align_up(region.start.max(0x10_0000), PAGE_2M)?;
    let kernel_physical = cursor;
    cursor = checked_add(cursor, align_up(kernel_memory_size, PAGE_2M)?)?;
    let executable_file_physical = cursor;
    cursor = checked_add(cursor, align_up(executable_memory_size, PAGE_2M)?)?;

    let mut planned_modules = Vec::with_capacity(modules.len());
    for (module, memory_size) in modules.into_iter().zip(module_memory_sizes) {
        let physical = cursor;
        cursor = checked_add(cursor, align_up(memory_size, PAGE_2M)?)?;
        planned_modules.push(PlannedModule {
            path: module.path,
            cmdline: module.cmdline,
            physical,
            bytes: module.bytes,
            memory_size,
        });
    }
    let environment_physical = cursor;
    let region_end = checked_add(environment_physical, ENV_CAPACITY as u64)?;
    if region_end > region.end + 1 {
        return Err(
            "selected physical region became too small for the handoff environment".to_string(),
        );
    }

    let mut environment = vec![0u8; ENV_CAPACITY];
    let (page_table_root, runtime_offset) = {
        let mut tables =
            PageTables::new(&mut environment, environment_physical, boot::ARENA_BYTES)?;
        for range in &platform.memmap {
            if matches!(
                range.kind.as_str(),
                "System RAM" | "ACPI Tables" | "ACPI Non-volatile Storage"
            ) {
                tables.map_physical_range(range.start, range.len(), false)?;
            }
        }
        tables.map_physical_range(platform.rsdp & !(PAGE_4K - 1), PAGE_4K, false)?;
        if platform.smbios32 != 0 {
            tables.map_physical_range(platform.smbios32 & !(PAGE_4K - 1), PAGE_4K, false)?;
        }
        if platform.smbios64 != 0 {
            tables.map_physical_range(platform.smbios64 & !(PAGE_4K - 1), PAGE_4K, false)?;
        }
        tables.map_physical_range(0xfee0_0000, PAGE_4K, true)?;
        if let Some(framebuffer) = platform.framebuffer {
            let length = framebuffer
                .pitch
                .checked_mul(framebuffer.height)
                .ok_or("framebuffer size overflow")?;
            tables.map_physical_range(framebuffer.physical, length, true)?;
        }
        tables.map_kernel(image.base, kernel_physical, kernel_memory_size)?;
        (tables.root_physical(), tables.next_offset())
    };

    let mut runtime = align_up_usize(runtime_offset, 64 * 1024)?;
    let stack_physical = checked_add(environment_physical, runtime as u64)?;
    runtime = runtime
        .checked_add(SHIM_STACK_BYTES)
        .ok_or("environment runtime overflow")?;
    let stack_top = HHDM
        .checked_add(stack_physical)
        .and_then(|address| address.checked_add(SHIM_STACK_BYTES as u64 - 16))
        .ok_or("shim stack address overflow")?;

    let gdt_physical = checked_add(environment_physical, runtime as u64)?;
    let gdt_virtual = HHDM
        .checked_add(gdt_physical)
        .ok_or("GDT address overflow")?;
    let tss_physical = checked_add(gdt_physical, 40)?;
    let tss_virtual = HHDM
        .checked_add(tss_physical)
        .ok_or("TSS address overflow")?;
    let tss_descriptor = 103u64
        | ((tss_virtual & 0xffff) << 16)
        | (((tss_virtual >> 16) & 0xff) << 32)
        | (0x89 << 40)
        | (((tss_virtual >> 24) & 0xff) << 56);
    let mut gdt = [0u8; 40];
    for (index, value) in [
        0u64,
        0x00af_9a00_0000_ffff,
        0x00cf_9200_0000_ffff,
        tss_descriptor,
        tss_virtual >> 32,
    ]
    .into_iter()
    .enumerate()
    {
        gdt[index * 8..index * 8 + 8].copy_from_slice(&value.to_le_bytes());
    }
    environment[runtime..runtime + gdt.len()].copy_from_slice(&gdt);
    let tss_offset = usize::try_from(tss_physical - environment_physical).unwrap();
    environment[tss_offset + 102..tss_offset + 104].copy_from_slice(&104u16.to_le_bytes());
    runtime = tss_offset + 104;

    runtime = align_up_usize(runtime, 8)?;
    let gdtr_physical = checked_add(environment_physical, runtime as u64)?;
    let gdtr_virtual = HHDM
        .checked_add(gdtr_physical)
        .ok_or("GDTR address overflow")?;
    environment[runtime..runtime + 2].copy_from_slice(&39u16.to_le_bytes());
    environment[runtime + 2..runtime + 10].copy_from_slice(&gdt_virtual.to_le_bytes());
    runtime += 10;

    runtime = align_up_usize(runtime, PAGE_4K as usize)?;
    let shim_physical = checked_add(environment_physical, runtime as u64)?;
    let shim_end = runtime
        .checked_add(SHIM.len())
        .ok_or("shim offset overflow")?;
    if shim_end > environment.len() {
        return Err("handoff environment exhausted while placing the entry shim".to_string());
    }
    environment[runtime..shim_end].copy_from_slice(SHIM);
    patch_marker(
        &mut environment[runtime..shim_end],
        MARK_CR3,
        page_table_root,
    )?;
    patch_marker(&mut environment[runtime..shim_end], MARK_GDTR, gdtr_virtual)?;
    patch_marker(&mut environment[runtime..shim_end], MARK_STACK, stack_top)?;
    patch_marker(&mut environment[runtime..shim_end], MARK_ENTRY, image.entry)?;
    let environment_len = checked_align_usize(shim_end, PAGE_4K as usize)?;
    environment.truncate(environment_len);

    let mut overlays = vec![
        MemoryRegion {
            base: kernel_physical,
            length: kernel_memory_size,
            kind: EXECUTABLE_AND_MODULES,
        },
        MemoryRegion {
            base: executable_file_physical,
            length: executable_memory_size,
            kind: EXECUTABLE_AND_MODULES,
        },
        MemoryRegion {
            base: environment_physical,
            length: environment.len() as u64,
            kind: BOOTLOADER_RECLAIMABLE,
        },
    ];
    for module in &planned_modules {
        overlays.push(MemoryRegion {
            base: module.physical,
            length: module.memory_size,
            kind: EXECUTABLE_AND_MODULES,
        });
    }
    if let Some(framebuffer) = platform.framebuffer {
        overlays.push(MemoryRegion {
            base: framebuffer.physical,
            length: framebuffer
                .pitch
                .checked_mul(framebuffer.height)
                .ok_or("framebuffer size overflow")?,
            kind: FRAMEBUFFER,
        });
    }

    let module_blobs = planned_modules
        .iter()
        .map(|module| Blob {
            physical: module.physical,
            length: module.bytes.len(),
            path: &module.path,
            cmdline: &module.cmdline,
        })
        .collect::<Vec<_>>();
    let kernel_cmdline = format!("{cmdline} trueos.boot=native-kexec");
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| format!("host clock: {error}"))?
        .as_secs() as i64;
    let facts = Facts {
        kernel_file: Blob {
            physical: executable_file_physical,
            length: image_bytes.len(),
            path: "/TRUEOS.elf",
            cmdline: &kernel_cmdline,
        },
        kernel_cmdline: &kernel_cmdline,
        modules: &module_blobs,
        kernel_physical_base: kernel_physical,
        kernel_virtual_base: image.base,
        framebuffer: platform.framebuffer,
        rsdp: platform.rsdp,
        smbios32: platform.smbios32,
        smbios64: platform.smbios64,
        timestamp,
        topology: platform.topology,
    };
    let request_offset = usize::try_from(image.requests - image.base).unwrap();
    let built = boot::build(
        &mut environment,
        environment_physical,
        &platform.memmap,
        &overlays,
        &facts,
        KernelTarget {
            bytes: &mut kernel_bytes,
            request_offset,
            request_length: image.requests_size,
        },
    )?;

    Ok(Plan {
        kernel_physical,
        kernel_virtual: image.base,
        kernel_entry_virtual: image.entry,
        kernel_memory_size,
        kernel_bytes,
        executable_file: image_bytes.to_vec(),
        executable_file_physical,
        executable_file_memory_size: executable_memory_size,
        modules: planned_modules,
        environment,
        environment_physical,
        shim_physical,
        page_table_root,
        answered_requests: built.answered_requests,
        unanswered_requests: built.unanswered_requests,
        memory_map_entries: built.memory_map_entries,
        framebuffer: platform.framebuffer,
    })
}

fn choose_region(
    platform: &Platform,
    kernel_size: u64,
    executable_size: u64,
    module_sizes: &[u64],
) -> Result<platform::MemRange, String> {
    let modules = module_sizes.iter().try_fold(0u64, |total, size| {
        checked_add(total, align_up(*size, PAGE_2M)?)
    })?;
    let required = checked_add(
        checked_add(
            checked_add(
                align_up(kernel_size, PAGE_2M)?,
                align_up(executable_size, PAGE_2M)?,
            )?,
            modules,
        )?,
        ENV_CAPACITY as u64,
    )?;
    let mut candidates = platform
        .memmap
        .iter()
        .filter(|range| range.kind == "System RAM" && range.end < (1u64 << 46))
        .filter_map(|range| {
            let aligned_start = align_up(range.start.max(0x10_0000), PAGE_2M).ok()?;
            let end = range.end.checked_add(1)?;
            let capacity = end.checked_sub(aligned_start)?;
            (capacity >= required).then_some((capacity, aligned_start, range.clone()))
        })
        .collect::<Vec<_>>();
    candidates.sort_by_key(|(capacity, start, _)| {
        let below_4g = *start < (1u64 << 32);
        (u8::from(!below_4g), std::cmp::Reverse(*capacity))
    });
    candidates
        .into_iter()
        .next()
        .map(|(_, _, range)| range)
        .ok_or_else(|| {
            format!(
                "no contiguous System RAM range can hold {required} bytes for the kernel, file blob, modules, and handoff environment"
            )
        })
}

fn patch_marker(image: &mut [u8], marker: u64, value: u64) -> Result<(), String> {
    let needle = marker.to_le_bytes();
    let matches = image
        .windows(needle.len())
        .enumerate()
        .filter_map(|(index, bytes)| (bytes == needle).then_some(index))
        .collect::<Vec<_>>();
    if matches.len() != 1 {
        return Err(format!(
            "entry shim marker {marker:#x} appeared {} times instead of once",
            matches.len()
        ));
    }
    let at = matches[0];
    image[at..at + 8].copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn checked_add(left: u64, right: u64) -> Result<u64, String> {
    left.checked_add(right)
        .ok_or_else(|| "address arithmetic overflow".to_string())
}

fn align_up(value: u64, alignment: u64) -> Result<u64, String> {
    value
        .checked_add(alignment - 1)
        .map(|value| value & !(alignment - 1))
        .ok_or_else(|| "alignment overflow".to_string())
}

fn checked_align(length: usize, alignment: u64) -> Result<u64, String> {
    align_up(length as u64, alignment)
}

fn align_up_usize(value: usize, alignment: usize) -> Result<usize, String> {
    value
        .checked_add(alignment - 1)
        .map(|value| value & !(alignment - 1))
        .ok_or_else(|| "alignment overflow".to_string())
}

fn checked_align_usize(length: usize, alignment: usize) -> Result<usize, String> {
    align_up_usize(length, alignment)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{Framebuffer, MemRange, Platform, Topology};

    const BASE: [u64; 2] = [0xf956_2b2d_5c95_a6c8, 0x6a7b_3849_4453_6bdc];
    const COMMON: [u64; 2] = [0xc7b1_dd30_df4c_8b88, 0x0a82_e883_a194_f07b];
    const IDS: [[u64; 2]; 13] = [
        [0x48dc_f1cb_8ad2_b852, 0x6398_4e95_9a98_244b],
        [0x67cf_3d9d_378a_806f, 0xe304_acdf_c50c_3c62],
        [0x71ba_7686_3cc5_5f63, 0xb264_4a48_c516_a487],
        [0xad97_e90e_83f1_ed67, 0x31eb_5d1c_5ff2_3b69],
        [0x3e7e_2797_02be_32af, 0xca1c_4f3b_d128_0cee],
        [0x9d58_27dc_d881_dd75, 0xa314_8604_f6fa_b11b],
        [0x4b16_1536_e598_651e, 0xb390_ad4a_2f1f_303a],
        [0x5027_46e1_84c0_88aa, 0xfbc5_ec83_e632_7893],
        [0xc5e7_7b6b_397e_7b43, 0x2763_7845_accd_cf3c],
        [0x5ceb_a516_3eaa_f6d6, 0x0a69_8161_0cf6_5fcc],
        [0x9e90_46f1_1e09_5391, 0xaa4a_520f_efbd_e5ee],
        [0x224e_f046_0a8e_8926, 0xe1cb_0fc2_5f46_ea3d],
        [0x95a6_7b81_9a1b_857e, 0xa0b6_1b72_3b6a_73e0],
    ];

    fn put_u16(bytes: &mut [u8], at: usize, value: u16) {
        bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn put_u32(bytes: &mut [u8], at: usize, value: u32) {
        bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn put_u64(bytes: &mut [u8], at: usize, value: u64) {
        bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn fixture_elf() -> Vec<u8> {
        let base = 0xffff_ffff_8000_0000u64;
        let mut bytes = vec![0u8; 0x5000];
        bytes[..4].copy_from_slice(b"\x7fELF");
        bytes[4] = 2;
        bytes[5] = 1;
        bytes[6] = 1;
        put_u16(&mut bytes, 16, 2);
        put_u16(&mut bytes, 18, 62);
        put_u32(&mut bytes, 20, 1);
        put_u64(&mut bytes, 24, base);
        put_u64(&mut bytes, 32, 64);
        put_u64(&mut bytes, 40, 0x4000);
        put_u16(&mut bytes, 52, 64);
        put_u16(&mut bytes, 54, 56);
        put_u16(&mut bytes, 56, 1);
        put_u16(&mut bytes, 58, 64);
        put_u16(&mut bytes, 60, 3);
        put_u16(&mut bytes, 62, 2);

        put_u32(&mut bytes, 64, 1);
        put_u32(&mut bytes, 68, 7);
        put_u64(&mut bytes, 72, 0x1000);
        put_u64(&mut bytes, 80, base);
        put_u64(&mut bytes, 88, 0);
        put_u64(&mut bytes, 96, 0x1400);
        put_u64(&mut bytes, 104, 0x10000);
        put_u64(&mut bytes, 112, 0x1000);

        let request = 0x2000;
        for (index, value) in BASE.into_iter().chain([6, 0]).enumerate() {
            put_u64(&mut bytes, request + index * 8, value);
        }
        let mut cursor = 32;
        for (index, id) in IDS.iter().enumerate() {
            put_u64(&mut bytes, request + cursor, COMMON[0]);
            put_u64(&mut bytes, request + cursor + 8, COMMON[1]);
            put_u64(&mut bytes, request + cursor + 16, id[0]);
            put_u64(&mut bytes, request + cursor + 24, id[1]);
            cursor += if index == 4 {
                64
            } else if index == 11 || index == 12 {
                56
            } else {
                48
            };
        }

        let names = b"\0.limine_requests\0.shstrtab\0";
        bytes[0x3000..0x3000 + names.len()].copy_from_slice(names);
        put_u32(&mut bytes, 0x4040, 1);
        put_u32(&mut bytes, 0x4044, 1);
        put_u64(&mut bytes, 0x4048, 3);
        put_u64(&mut bytes, 0x4050, base + 0x1000);
        put_u64(&mut bytes, 0x4058, request as u64);
        put_u64(&mut bytes, 0x4060, 0x400);
        put_u64(&mut bytes, 0x4070, 8);

        put_u32(&mut bytes, 0x4080, 17);
        put_u32(&mut bytes, 0x4084, 3);
        put_u64(&mut bytes, 0x4098, 0x3000);
        put_u64(&mut bytes, 0x40a0, names.len() as u64);
        put_u64(&mut bytes, 0x40b0, 1);
        bytes
    }

    fn fixture_platform() -> Platform {
        Platform {
            memmap: vec![MemRange {
                start: 0x10_0000,
                end: 0x1ff_ffff,
                kind: "System RAM".to_string(),
            }],
            framebuffer: Some(Framebuffer {
                physical: 0x4000_0000,
                width: 1024,
                height: 768,
                pitch: 4096,
                bpp: 32,
                red_size: 8,
                red_shift: 16,
                green_size: 8,
                green_shift: 8,
                blue_size: 8,
                blue_shift: 0,
            }),
            rsdp: 0x0f_0000,
            smbios32: 0,
            smbios64: 0,
            topology: Topology {
                bsp_lapic_id: 0,
                x2apic: true,
            },
            five_level_paging: false,
        }
    }

    #[test]
    fn builds_a_complete_kexec_plan_from_a_trueos_elf() {
        let elf = fixture_elf();
        let parsed = elf::parse(&elf).unwrap();
        assert_eq!(parsed.size, 0x10000);
        let plan = build(&elf, &fixture_platform(), "test=1", Vec::new()).unwrap();
        assert_eq!(plan.page_table_root & 0xfff, 0);
        assert!(plan.page_table_root >= plan.environment_physical);
        assert!(plan.page_table_root < plan.environment_physical + plan.environment.len() as u64);
        assert!(plan.shim_physical >= plan.environment_physical);
        assert!(plan.shim_physical < plan.environment_physical + plan.environment.len() as u64);
        assert_eq!(plan.environment.len() & 4095, 0);
        assert!(plan.unanswered_requests >= 1); /* optional EFI response */
        assert!(plan.answered_requests >= 5);
        let marker_bytes = MARK_ENTRY.to_le_bytes();
        assert!(
            !plan
                .environment
                .windows(8)
                .any(|window| window == marker_bytes)
        );

        let request = usize::try_from(parsed.requests - parsed.base).unwrap();
        assert_eq!(
            u64::from_le_bytes(
                plan.kernel_bytes[request + 8..request + 16]
                    .try_into()
                    .unwrap()
            ),
            6
        );
        let record = request + 32; /* HHDM is the first common request. */
        let hhdm_response = u64::from_le_bytes(
            plan.kernel_bytes[record + 40..record + 48]
                .try_into()
                .unwrap(),
        );
        assert!(hhdm_response >= HHDM);
    }

    #[test]
    #[ignore = "uses the repository TRUEOS.elf and the current Ubuntu host's firmware memmap"]
    fn plans_the_current_host_and_repository_kernel() {
        use std::{fs, path::Path};

        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let image_path = manifest.join("../../tgt/usb-release/TRUEOS.elf");
        let image = fs::read(&image_path)
            .unwrap_or_else(|error| panic!("read {}: {error}", image_path.display()));
        let memmap = platform::read_firmware_memmap(Path::new("/sys/firmware/memmap")).unwrap();
        let boot_params = fs::read("/sys/kernel/boot_params/data").unwrap();
        let cpuinfo = fs::read_to_string("/proc/cpuinfo").unwrap();
        let host = Platform {
            memmap,
            framebuffer: platform::parse_boot_params_screen_info(&boot_params),
            /* The real address is root-only when Linux is UEFI booted. Mapping
             * and reporting are independent of the value's contents. */
            rsdp: 0x0f_0000,
            smbios32: 0,
            smbios64: 0,
            topology: platform::parse_cpuinfo_bsp(&cpuinfo).unwrap(),
            five_level_paging: platform::five_level_paging_enabled().unwrap(),
        };
        let plan = build(&image, &host, "test=1", Vec::new()).unwrap();
        assert!(plan.kernel_memory_size >= 58 * 1024 * 1024);
        assert!(plan.environment.len() <= ENV_CAPACITY);
        assert_eq!(plan.environment.len() & 4095, 0);
        assert!(plan.page_table_root >= plan.environment_physical);
    }
}
