use std::{fs, path::Path};

pub const HHDM: u64 = 0xffff_8000_0000_0000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemRange {
    pub start: u64,
    /// Inclusive, as reported by Linux's firmware memmap sysfs ABI.
    pub end: u64,
    pub kind: String,
}

impl MemRange {
    pub fn len(&self) -> u64 {
        self.end.saturating_sub(self.start).saturating_add(1)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Framebuffer {
    pub physical: u64,
    pub width: u64,
    pub height: u64,
    pub pitch: u64,
    pub bpp: u16,
    pub red_size: u8,
    pub red_shift: u8,
    pub green_size: u8,
    pub green_shift: u8,
    pub blue_size: u8,
    pub blue_shift: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Topology {
    pub bsp_lapic_id: u32,
    pub x2apic: bool,
}

#[derive(Clone, Debug)]
pub struct Platform {
    pub memmap: Vec<MemRange>,
    pub framebuffer: Option<Framebuffer>,
    pub rsdp: u64,
    pub smbios32: u64,
    pub smbios64: u64,
    pub topology: Topology,
    pub five_level_paging: bool,
}

fn utf8(path: impl AsRef<Path>, what: &str) -> Result<String, String> {
    fs::read_to_string(&path)
        .map_err(|error| format!("read {} ({}): {error}", what, path.as_ref().display()))
}

fn parse_hex(value: &str) -> Result<u64, String> {
    let value = value.trim();
    let digits = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    u64::from_str_radix(digits, 16).map_err(|error| format!("parse hex {value:?}: {error}"))
}

pub fn read_firmware_memmap(root: &Path) -> Result<Vec<MemRange>, String> {
    let mut entries = Vec::new();
    let directory = fs::read_dir(root)
        .map_err(|error| format!("read firmware memmap {}: {error}", root.display()))?;
    for entry in directory {
        let entry = entry.map_err(|error| format!("read firmware memmap entry: {error}"))?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let start = parse_hex(&utf8(path.join("start"), "memmap start")?)?;
        let end = parse_hex(&utf8(path.join("end"), "memmap end")?)?;
        let kind = utf8(path.join("type"), "memmap type")?.trim().to_string();
        if start > end {
            return Err(format!(
                "invalid firmware memmap range {start:#x}..{end:#x}"
            ));
        }
        entries.push(MemRange { start, end, kind });
    }
    entries.sort_by_key(|entry| (entry.start, entry.end));
    if entries.is_empty() {
        return Err(format!(
            "{} contains no firmware memory ranges",
            root.display()
        ));
    }
    for pair in entries.windows(2) {
        if pair[0].end >= pair[1].start {
            return Err(format!(
                "overlapping firmware memory ranges {:#x}..{:#x} and {:#x}..{:#x}",
                pair[0].start, pair[0].end, pair[1].start, pair[1].end
            ));
        }
    }
    Ok(entries)
}

fn u16_le(bytes: &[u8], at: usize) -> Option<u16> {
    bytes
        .get(at..at + 2)
        .map(|bytes| u16::from_le_bytes(bytes.try_into().unwrap()))
}

fn u32_le(bytes: &[u8], at: usize) -> Option<u32> {
    bytes
        .get(at..at + 4)
        .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()))
}

pub fn parse_boot_params_screen_info(bytes: &[u8]) -> Option<Framebuffer> {
    if bytes.len() < 0x1e0 {
        return None;
    }
    let video_type = *bytes.get(0x0f)?;
    if !matches!(video_type, 0x23 | 0x70) {
        return None;
    }
    let width = u64::from(u16_le(bytes, 0x12)?);
    let height = u64::from(u16_le(bytes, 0x14)?);
    let bpp = u16_le(bytes, 0x16)?;
    let mut physical = u64::from(u32_le(bytes, 0x18)?);
    let pitch = u64::from(u16_le(bytes, 0x24)?);
    let capabilities = u32_le(bytes, 0x36)?;
    if capabilities & (1 << 1) != 0 {
        physical |= u64::from(u32_le(bytes, 0x3a)?) << 32;
    }
    let red_size = *bytes.get(0x26)?;
    let red_shift = *bytes.get(0x27)?;
    let green_size = *bytes.get(0x28)?;
    let green_shift = *bytes.get(0x29)?;
    let blue_size = *bytes.get(0x2a)?;
    let blue_shift = *bytes.get(0x2b)?;
    if physical == 0
        || width == 0
        || height == 0
        || !matches!(bpp, 16 | 24 | 32)
        || pitch < width.saturating_mul(u64::from(bpp) / 8)
        || red_size == 0
        || green_size == 0
        || blue_size == 0
    {
        return None;
    }
    Some(Framebuffer {
        physical,
        width,
        height,
        pitch,
        bpp,
        red_size,
        red_shift,
        green_size,
        green_shift,
        blue_size,
        blue_shift,
    })
}

fn parse_efi_systab(text: &str) -> (u64, u64, u64) {
    let mut rsdp = 0;
    let mut smbios32 = 0;
    let mut smbios64 = 0;
    for line in text.lines() {
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let Ok(value) = parse_hex(value) else {
            continue;
        };
        match name.trim() {
            "ACPI20" if rsdp == 0 => rsdp = value,
            "ACPI" if rsdp == 0 => rsdp = value,
            "SMBIOS" => smbios32 = value,
            "SMBIOS3" => smbios64 = value,
            _ => {}
        }
    }
    (rsdp, smbios32, smbios64)
}

pub fn parse_cpuinfo_bsp(text: &str) -> Option<Topology> {
    let mut processor = None;
    let mut apic = None;
    let mut x2apic = false;
    for line in text.lines().chain(std::iter::once("")) {
        if line.trim().is_empty() {
            if processor == Some(0) {
                return apic.map(|bsp_lapic_id| Topology {
                    bsp_lapic_id,
                    x2apic,
                });
            }
            processor = None;
            apic = None;
            x2apic = false;
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        match name.trim() {
            "processor" => processor = value.trim().parse::<u32>().ok(),
            "apicid" if processor == Some(0) => apic = value.trim().parse::<u32>().ok(),
            "flags" if processor == Some(0) => {
                x2apic = value.split_whitespace().any(|flag| flag == "x2apic");
            }
            _ => {}
        }
    }
    None
}

pub fn read_platform() -> Result<Platform, String> {
    let memmap = read_firmware_memmap(Path::new("/sys/firmware/memmap"))?;
    let boot_params = fs::read("/sys/kernel/boot_params/data")
        .map_err(|error| format!("read Linux boot_params: {error}"))?;
    let framebuffer = parse_boot_params_screen_info(&boot_params);
    let systab = fs::read_to_string("/sys/firmware/efi/systab").map_err(|error| {
        format!(
            "read UEFI system-table pointers: {error}. This first kexec shim requires a UEFI-booted Ubuntu host"
        )
    })?;
    let (rsdp, smbios32, smbios64) = parse_efi_systab(&systab);
    if rsdp == 0 {
        return Err("UEFI systab did not provide an ACPI RSDP address".to_string());
    }
    let cpuinfo = utf8("/proc/cpuinfo", "host CPU information")?;
    let topology = parse_cpuinfo_bsp(&cpuinfo).ok_or_else(|| {
        "could not determine the boot processor's APIC ID from /proc/cpuinfo".to_string()
    })?;
    Ok(Platform {
        memmap,
        framebuffer,
        rsdp,
        smbios32,
        smbios64,
        topology,
        five_level_paging: five_level_paging_enabled()?,
    })
}

pub fn five_level_paging_enabled() -> Result<bool, String> {
    let path = Path::new("/sys/kernel/mm/5level_paging/enabled");
    match fs::read_to_string(path) {
        Ok(value) => Ok(matches!(value.trim(), "Y" | "y" | "1" | "true")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("read {}: {error}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_linux_screen_info_with_64_bit_base() {
        let mut bytes = vec![0u8; 0x1e0];
        bytes[0x0f] = 0x70;
        bytes[0x12..0x14].copy_from_slice(&1024u16.to_le_bytes());
        bytes[0x14..0x16].copy_from_slice(&768u16.to_le_bytes());
        bytes[0x16..0x18].copy_from_slice(&32u16.to_le_bytes());
        bytes[0x18..0x1c].copy_from_slice(&0x1234_5000u32.to_le_bytes());
        bytes[0x24..0x26].copy_from_slice(&4096u16.to_le_bytes());
        bytes[0x26] = 8;
        bytes[0x27] = 16;
        bytes[0x28] = 8;
        bytes[0x29] = 8;
        bytes[0x2a] = 8;
        bytes[0x2b] = 0;
        bytes[0x36..0x3a].copy_from_slice(&3u32.to_le_bytes());
        bytes[0x3a..0x3e].copy_from_slice(&0x60u32.to_le_bytes());
        let framebuffer = parse_boot_params_screen_info(&bytes).unwrap();
        assert_eq!(framebuffer.physical, 0x60_1234_5000);
        assert_eq!((framebuffer.width, framebuffer.height), (1024, 768));
    }

    #[test]
    fn parses_uefi_systab_and_boot_cpu() {
        assert_eq!(
            parse_efi_systab("ACPI20=0x12340000\nSMBIOS=0x5000\nSMBIOS3=0x6000\n"),
            (0x1234_0000, 0x5000, 0x6000)
        );
        let topology = parse_cpuinfo_bsp(
            "processor: 0\napicid: 36\nflags: fpu x2apic pat\n\nprocessor: 1\napicid: 37\n",
        )
        .unwrap();
        assert_eq!(topology.bsp_lapic_id, 36);
        assert!(topology.x2apic);
    }
}
