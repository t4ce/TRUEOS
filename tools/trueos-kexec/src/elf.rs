//! The fixed-address ELF64 subset accepted by the TRUEOS UEFI loader.

pub const PAGE_SIZE: u64 = 4096;
pub const MAX_KERNEL_SPAN: u64 = 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub struct Segment {
    pub virtual_address: u64,
    pub file_offset: usize,
    pub file_size: usize,
    pub memory_size: usize,
    pub flags: u32,
}

#[derive(Debug)]
pub struct Image {
    pub entry: u64,
    pub base: u64,
    pub size: usize,
    pub requests: u64,
    pub requests_size: usize,
    pub segments: Vec<Segment>,
}

fn u16_at(bytes: &[u8], at: usize) -> Result<u16, String> {
    bytes
        .get(at..at + 2)
        .ok_or_else(|| "truncated ELF".to_string())
        .map(|v| u16::from_le_bytes(v.try_into().unwrap()))
}

fn u32_at(bytes: &[u8], at: usize) -> Result<u32, String> {
    bytes
        .get(at..at + 4)
        .ok_or_else(|| "truncated ELF".to_string())
        .map(|v| u32::from_le_bytes(v.try_into().unwrap()))
}

fn u64_at(bytes: &[u8], at: usize) -> Result<u64, String> {
    bytes
        .get(at..at + 8)
        .ok_or_else(|| "truncated ELF".to_string())
        .map(|v| u64::from_le_bytes(v.try_into().unwrap()))
}

fn check_table(bytes: &[u8], offset: u64, count: usize, stride: usize) -> Result<(), String> {
    let offset = usize::try_from(offset).map_err(|_| "ELF table offset overflow")?;
    let length = count.checked_mul(stride).ok_or("ELF table overflow")?;
    let end = offset.checked_add(length).ok_or("ELF table overflow")?;
    if end > bytes.len() {
        return Err("ELF table outside file".to_string());
    }
    Ok(())
}

pub fn parse(bytes: &[u8]) -> Result<Image, String> {
    if bytes.get(..7) != Some(&b"\x7fELF\x02\x01\x01"[..])
        || u16_at(bytes, 16)? != 2
        || u16_at(bytes, 18)? != 62
        || u32_at(bytes, 20)? != 1
    {
        return Err("expected an x86-64 executable ELF".to_string());
    }

    let entry = u64_at(bytes, 24)?;
    let program_headers = u64_at(bytes, 32)?;
    let section_headers = u64_at(bytes, 40)?;
    let program_stride = usize::from(u16_at(bytes, 54)?);
    let program_count = usize::from(u16_at(bytes, 56)?);
    let section_stride = usize::from(u16_at(bytes, 58)?);
    let section_count = usize::from(u16_at(bytes, 60)?);
    let names_index = usize::from(u16_at(bytes, 62)?);
    if program_stride != 56 || section_stride != 64 || names_index >= section_count {
        return Err("unsupported ELF tables".to_string());
    }
    check_table(bytes, program_headers, program_count, program_stride)?;
    check_table(bytes, section_headers, section_count, section_stride)?;

    let mut segments: Vec<Segment> = Vec::new();
    let mut base = u64::MAX;
    let mut end = 0u64;
    for index in 0..program_count {
        let at = usize::try_from(program_headers)
            .map_err(|_| "ELF program header offset overflow")?
            .checked_add(
                index
                    .checked_mul(program_stride)
                    .ok_or("ELF table overflow")?,
            )
            .ok_or("ELF table overflow")?;
        let kind = u32_at(bytes, at)?;
        if kind == 2 || kind == 3 {
            return Err("dynamic ELF is unsupported".to_string());
        }
        if kind != 1 {
            continue;
        }
        let file_offset = usize::try_from(u64_at(bytes, at + 8)?)
            .map_err(|_| "ELF segment file offset overflow")?;
        let virtual_address = u64_at(bytes, at + 16)?;
        let file_size = usize::try_from(u64_at(bytes, at + 32)?)
            .map_err(|_| "ELF segment file size overflow")?;
        let memory_size = usize::try_from(u64_at(bytes, at + 40)?)
            .map_err(|_| "ELF segment memory size overflow")?;
        let flags = u32_at(bytes, at + 4)?;
        let limit = virtual_address
            .checked_add(memory_size as u64)
            .ok_or("ELF address overflow")?;
        if virtual_address < 0xffff_ffff_8000_0000
            || limit < virtual_address
            || virtual_address & (PAGE_SIZE - 1) != 0
            || file_size > memory_size
            || file_offset
                .checked_add(file_size)
                .is_none_or(|n| n > bytes.len())
        {
            return Err("invalid TRUEOS load segment".to_string());
        }
        let segment = Segment {
            virtual_address,
            file_offset,
            file_size,
            memory_size,
            flags,
        };
        for previous in &segments {
            let previous_end = previous.virtual_address + previous.memory_size as u64;
            if segment.virtual_address < previous_end && previous.virtual_address < limit {
                return Err("overlapping ELF segments".to_string());
            }
        }
        base = base.min(virtual_address);
        end = end.max(limit);
        segments.push(segment);
    }

    if !segments.iter().any(|segment| {
        segment.flags & 1 != 0
            && entry >= segment.virtual_address
            && entry < segment.virtual_address + segment.memory_size as u64
    }) {
        return Err("ELF entry is outside executable segments".to_string());
    }

    let names_header = usize::try_from(section_headers)
        .map_err(|_| "ELF section header offset overflow")?
        .checked_add(
            names_index
                .checked_mul(section_stride)
                .ok_or("ELF table overflow")?,
        )
        .ok_or("ELF table overflow")?;
    let names_offset = usize::try_from(u64_at(bytes, names_header + 24)?)
        .map_err(|_| "ELF name table offset overflow")?;
    let names_len = usize::try_from(u64_at(bytes, names_header + 32)?)
        .map_err(|_| "ELF name table size overflow")?;
    let names_end = names_offset
        .checked_add(names_len)
        .ok_or("ELF name table overflow")?;
    let names = bytes
        .get(names_offset..names_end)
        .ok_or_else(|| "invalid ELF name table".to_string())?;

    let mut requests = None;
    for index in 0..section_count {
        let at = usize::try_from(section_headers)
            .map_err(|_| "ELF section header offset overflow")?
            .checked_add(
                index
                    .checked_mul(section_stride)
                    .ok_or("ELF table overflow")?,
            )
            .ok_or("ELF table overflow")?;
        let name_at = usize::try_from(u32_at(bytes, at)?).map_err(|_| "bad section name")?;
        let tail = names
            .get(name_at..)
            .ok_or_else(|| "invalid ELF section name".to_string())?;
        let length = tail
            .iter()
            .position(|&byte| byte == 0)
            .ok_or_else(|| "unterminated ELF section name".to_string())?;
        if &tail[..length] != b".limine_requests" {
            continue;
        }
        let address = u64_at(bytes, at + 16)?;
        let size = usize::try_from(u64_at(bytes, at + 32)?)
            .map_err(|_| "request section size overflow")?;
        let limit = address
            .checked_add(size as u64)
            .ok_or("request section overflow")?;
        if requests.is_some()
            || address & 7 != 0
            || !segments.iter().any(|segment| {
                segment.flags & 2 != 0
                    && address >= segment.virtual_address
                    && limit <= segment.virtual_address + segment.memory_size as u64
            })
        {
            return Err("invalid request section".to_string());
        }
        requests = Some((address, size));
    }
    let (requests, requests_size) = requests.ok_or("missing kernel boot requests")?;
    let span = end.checked_sub(base).ok_or("empty ELF")?;
    if span == 0 || span > MAX_KERNEL_SPAN {
        return Err("kernel image exceeds loader limit".to_string());
    }
    Ok(Image {
        entry,
        base,
        size: usize::try_from(span).map_err(|_| "kernel span overflow")?,
        requests,
        requests_size,
        segments,
    })
}

pub fn page_align(value: u64) -> Result<u64, String> {
    value
        .checked_add(PAGE_SIZE - 1)
        .map(|value| value & !(PAGE_SIZE - 1))
        .ok_or_else(|| "alignment overflow".to_string())
}

pub fn pack(bytes: &[u8], image: &Image) -> Result<Vec<u8>, String> {
    let mut packed = vec![0u8; usize::try_from(page_align(image.size as u64)?).unwrap()];
    for segment in &image.segments {
        let offset = usize::try_from(segment.virtual_address - image.base).unwrap();
        let end = offset
            .checked_add(segment.file_size)
            .ok_or("packed ELF span overflow")?;
        if end > packed.len() {
            return Err("ELF segment exceeds packed image".to_string());
        }
        packed[offset..end]
            .copy_from_slice(&bytes[segment.file_offset..segment.file_offset + segment.file_size]);
    }
    Ok(packed)
}
