use std::{ffi::c_void, io};

const SYS_KEXEC_LOAD: std::ffi::c_long = 246;
const KEXEC_ARCH_X86_64: usize = 62 << 16;
const LINUX_REBOOT_CMD_KEXEC: std::ffi::c_int = 0x4558_4543;

#[repr(C)]
#[derive(Clone, Copy)]
struct KexecSegment {
    buffer: *const c_void,
    buffer_size: usize,
    memory: *const c_void,
    memory_size: usize,
}

const _: () = assert!(std::mem::size_of::<KexecSegment>() == 32);

pub struct Image<'a> {
    pub bytes: &'a [u8],
    pub memory_size: usize,
    pub physical: u64,
}

unsafe extern "C" {
    fn syscall(number: std::ffi::c_long, ...) -> std::ffi::c_long;
    fn reboot(command: std::ffi::c_int) -> std::ffi::c_int;
    fn sync();
    fn geteuid() -> u32;
}

pub fn effective_uid() -> u32 {
    unsafe { geteuid() }
}

fn load_raw(entry: u64, segments: &[KexecSegment]) -> io::Result<()> {
    let result = unsafe {
        syscall(
            SYS_KEXEC_LOAD,
            entry as usize,
            segments.len(),
            segments.as_ptr(),
            KEXEC_ARCH_X86_64,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn load(entry: u64, images: &[Image<'_>]) -> io::Result<()> {
    if images.is_empty() || images.len() > 16 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "kexec_load requires between 1 and 16 segments",
        ));
    }
    let mut segments = Vec::with_capacity(images.len());
    for image in images {
        if image.memory_size & 4095 != 0 || image.physical & 4095 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "kexec segment destination and memory size must be page aligned",
            ));
        }
        if image.bytes.len() > image.memory_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "kexec segment buffer exceeds its destination size",
            ));
        }
        segments.push(KexecSegment {
            buffer: image.bytes.as_ptr().cast(),
            buffer_size: image.bytes.len(),
            memory: usize::try_from(image.physical).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "physical address overflow")
            })? as *const c_void,
            memory_size: image.memory_size,
        });
    }
    load_raw(entry, &segments)
}

pub fn unload() -> io::Result<()> {
    load_raw(0, &[])
}

pub fn jump() -> io::Result<()> {
    unsafe {
        sync();
    }
    let result = unsafe { reboot(LINUX_REBOOT_CMD_KEXEC) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn explain(error: &io::Error) -> String {
    let mut message = error.to_string();
    if matches!(
        error.raw_os_error(),
        Some(1) | Some(13) | Some(38) | Some(95) | Some(161)
    ) {
        message.push_str(
            "; check that Ubuntu was built with CONFIG_KEXEC, is not in secure-boot lockdown, and that kernel.kexec_load_disabled is not set",
        );
    }
    message
}
