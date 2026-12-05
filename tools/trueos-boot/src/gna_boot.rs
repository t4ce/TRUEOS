//! Opt-in PCI exposure of a hidden desktop Intel GNA function before kernel enumeration.

use core::{arch::asm, ffi::c_void, fmt::Write, mem, ptr, slice};
use r_efi::{
    base::{Guid, Handle, Status},
    system::{self, BootServices, SystemTable},
};

use crate::{BootFiles, Console, gna_mmio};

const ROOT_BRIDGE_IO: Guid = Guid::from_fields(
    0x2f707ebb,
    0x4a1a,
    0x11d4,
    0x9a,
    0x38,
    &[0x00, 0x90, 0x27, 0x3f, 0xc1, 0x4d],
);
const UINT32: u32 = 2;
const HOST_BRIDGE: u8 = 0;
const GNA: u8 = 8;
const ID: u8 = 0;
const COMMAND: u8 = 0x04;
const CLASS_AND_REVISION: u8 = 0x08;
const BAR_LOW: u8 = 0x10;
const BAR_HIGH: u8 = 0x14;
const DEVEN: u8 = 0x54;
const CAPID0_B: u8 = 0xe8;
const D8EN: u32 = 1 << 15;
const GMM_DIS: u32 = 1 << 8;
const DECODE_OR_BUS_MASTER: u32 = 0x07;
const BAR_64_BIT_NON_PREFETCHABLE: u32 = 4;

type Access = unsafe extern "efiapi" fn(*mut RootBridgeIo, u32, u64, usize, *mut c_void) -> Status;

// EFI_PCI_ROOT_BRIDGE_IO_PROTOCOL; opaque entries occupy one firmware pointer.
#[repr(C)]
pub(super) struct RootBridgeIo {
    _parent_handle: Handle,
    _poll_mem: usize,
    _poll_io: usize,
    _mem_and_io: [usize; 4],
    pci_read: Access,
    pci_write: Access,
    _copy_mem_through_set_attributes: [usize; 8],
    pub(super) configuration:
        unsafe extern "efiapi" fn(*mut RootBridgeIo, *mut *mut c_void) -> Status,
    pub(super) segment_number: u32,
}

const _: () = {
    assert!(mem::offset_of!(RootBridgeIo, pci_read) == 56);
    assert!(mem::offset_of!(RootBridgeIo, configuration) == 136);
    assert!(mem::offset_of!(RootBridgeIo, segment_number) == 144);
};

#[derive(Clone, Copy)]
struct Root {
    handle: Handle,
    io: *mut RootBridgeIo,
}

impl Root {
    unsafe fn read(self, dev: u8, reg: u8) -> Result<u32, &'static str> {
        let address = (u64::from(dev) << 16) | u64::from(reg);
        let mut data = 0u32;
        let status =
            ((*self.io).pci_read)(self.io, UINT32, address, 1, ptr::from_mut(&mut data).cast());
        if status != Status::SUCCESS {
            return Err("UEFI root bridge PCI read failed");
        }
        Ok(data)
    }

    unsafe fn write(self, dev: u8, reg: u8, mut data: u32) -> Status {
        let address = (u64::from(dev) << 16) | u64::from(reg);
        ((*self.io).pci_write)(self.io, UINT32, address, 1, ptr::from_mut(&mut data).cast())
    }

    unsafe fn bar(self) -> Result<(u32, u32), &'static str> {
        Ok((self.read(GNA, BAR_LOW)?, self.read(GNA, BAR_HIGH)?))
    }

    unsafe fn write_bar(self, low: u32, high: u32) -> bool {
        let hi_status = self.write(GNA, BAR_HIGH, high);
        let lo_status = self.write(GNA, BAR_LOW, low);
        hi_status == Status::SUCCESS
            && lo_status == Status::SUCCESS
            && self.bar() == Ok((low, high))
    }
}

// Test desktop PCI configuration mechanism 1 directly. Preserve the address
// latch and keep firmware IRQ handlers out of the address/data transaction.
unsafe fn legacy_deven(expected: u32, requested: u32) -> (u32, u32) {
    let before: u32;
    let after: u32;
    asm!(
        "pushfq",
        "cli",
        "mov dx, 0xcf8",
        "in eax, dx",
        "mov {saved:e}, eax",
        "mov eax, {address}",
        "out dx, eax",
        "mov dx, 0xcfc",
        "in eax, dx",
        "mov {before:e}, eax",
        "cmp eax, {expected:e}",
        "jne 2f",
        "cmp eax, {requested:e}",
        "je 2f",
        "mov eax, {requested:e}",
        "out dx, eax",
        "in eax, dx",
        "2:",
        "mov {after:e}, eax",
        "mov dx, 0xcf8",
        "mov eax, {saved:e}",
        "out dx, eax",
        "popfq",
        address = const (0x8000_0000u32 | DEVEN as u32),
        expected = in(reg) expected,
        requested = in(reg) requested,
        saved = out(reg) _,
        before = out(reg) before,
        after = out(reg) after,
        out("eax") _,
        out("dx") _,
    );
    (before, after)
}

unsafe fn hide_gna() -> Result<(), &'static str> {
    let (current, _) = legacy_deven(0, 0);
    if current == u32::MAX {
        return Err("host bridge DEVEN unreadable during rollback");
    }
    let (before, after) = legacy_deven(current, current & !D8EN);
    if before != current || after & D8EN != 0 {
        return Err("could not restore the host bridge D8EN bit");
    }
    Ok(())
}

pub(super) unsafe fn probe(st: *mut SystemTable, image: Handle, files: &BootFiles) {
    let result = if matches!(files, BootFiles::Network(network)
        if target_mac().is_some_and(|target| network.client_mac() == Some(target)))
    {
        run(st, image)
    } else {
        Ok("skipped: PXE client does not match the opt-in MAC")
    };
    match result {
        Ok(outcome) => log!("gna-direct: outcome={outcome}"),
        Err(reason) => log!("gna-direct: outcome=stopped detail={reason}"),
    }
}

fn target_mac() -> Option<[u8; 6]> {
    let mut fields = option_env!("TRUEOS_GNA_PROBE_PXE_MAC")?.split(':');
    let mut mac = [0; 6];
    for octet in &mut mac {
        let field = fields.next()?;
        if field.len() != 2 {
            return None;
        }
        *octet = u8::from_str_radix(field, 16).ok()?;
    }
    fields.next().is_none().then_some(mac)
}

unsafe fn run(st: *mut SystemTable, image: Handle) -> Result<&'static str, &'static str> {
    let (root, expected_gna) = root_for_bus_zero((*st).boot_services)?;
    if root.read(GNA, ID)? != u32::MAX {
        return Ok("already-visible: leave the firmware-configured function alone");
    }
    let deven = root.read(HOST_BRIDGE, DEVEN)?;
    let capid = root.read(HOST_BRIDGE, CAPID0_B)?;
    if deven == u32::MAX || capid == u32::MAX || deven & D8EN != 0 || capid & GMM_DIS != 0 {
        return Err("host bridge is not in the expected GNA-hidden state");
    }
    let requested = deven | D8EN;
    let (before, observed) = legacy_deven(deven, requested);
    log!(
        "gna-direct: DEVEN path=cf8 before={before:#010x} requested={requested:#010x} observed={observed:#010x}"
    );
    if before != deven {
        return Err("UEFI and legacy PCI configuration disagree before write");
    }
    let result = if observed == deven {
        Err("D8EN stayed clear")
    } else if observed == requested && root.read(HOST_BRIDGE, DEVEN) == Ok(requested) {
        prepare_device(st, root, image, expected_gna)
    } else {
        Err("unexpected DEVEN readback result")
    };
    if result.is_err() && observed != deven {
        hide_gna()?;
    }
    result
}

unsafe fn prepare_device(
    st: *mut SystemTable,
    root: Root,
    image: Handle,
    expected_gna: u32,
) -> Result<&'static str, &'static str> {
    let id = root.read(GNA, ID)?;
    log!("gna-direct: after enable bdf=00:08.0 config_id={id:#010x}");
    if id != expected_gna || root.read(GNA, CLASS_AND_REVISION)? >> 16 != 0x0880 {
        return Err("expected GNA PCI identity did not appear");
    }
    if root.read(GNA, COMMAND)? & DECODE_OR_BUS_MASTER != 0 {
        return Err("GNA PCI decoding or bus mastering already active");
    }
    let (low, high) = root.bar()?;
    if low & 0xfff != BAR_64_BIT_NON_PREFETCHABLE || high >= 0x80 {
        return Err("unexpected GNA BAR0 format");
    }
    let existing = (u64::from(high) << 32) | u64::from(low & !0xf);
    let page = gna_mmio::reserve_page(
        st,
        root.io,
        root.handle,
        image,
        (existing != 0).then_some(existing),
    )?;
    if existing == 0
        && !root.write_bar(
            page.base as u32 | BAR_64_BIT_NON_PREFETCHABLE,
            (page.base >> 32) as u32,
        )
    {
        if root.write_bar(low, high) {
            page.release();
        } else {
            log!("gna-direct: BAR0 restore failed; retaining MMIO reservation until reboot");
        }
        return Err("GNA BAR0 write or readback failed");
    }
    log!(
        "gna-direct: reserved BAR0={:#x} bytes=4096 source=UEFI-GCD firmware_base={existing:#x}",
        page.base
    );
    // Keep the reservation through handoff. The normal kernel GNA service
    // claims the enumerated function and probes it with bus mastering off.
    Ok("ready for the TRUEOS GNA service")
}

unsafe fn root_for_bus_zero(bs: *mut BootServices) -> Result<(Root, u32), &'static str> {
    let mut guid = ROOT_BRIDGE_IO;
    let mut count = 0;
    let mut handles = ptr::null_mut();
    let status = ((*bs).locate_handle_buffer)(
        system::BY_PROTOCOL,
        &mut guid,
        ptr::null_mut(),
        &mut count,
        &mut handles,
    );
    if status != Status::SUCCESS || handles.is_null() || !(1..=64).contains(&count) {
        if !handles.is_null() {
            ((*bs).free_pool)(handles.cast());
        }
        return Err("UEFI root bridge handles unavailable");
    }
    let mut matched = None;
    for &handle in slice::from_raw_parts(handles, count) {
        let mut interface = ptr::null_mut();
        let status = ((*bs).handle_protocol)(handle, &mut guid, &mut interface);
        if status != Status::SUCCESS || interface.is_null() {
            continue;
        }
        let io = interface.cast::<RootBridgeIo>();
        if (*io).segment_number != 0 {
            continue;
        }
        let root = Root { handle, io };
        let expected_gna = match root.read(HOST_BRIDGE, ID) {
            Ok(0x4640_8086) => 0x464f_8086,
            Ok(0xa700_8086) => 0xa74f_8086,
            _ => continue,
        };
        if matched.is_some() {
            matched = None;
            break;
        }
        matched = Some((root, expected_gna));
    }
    ((*bs).free_pool)(handles.cast());
    matched.ok_or("could not identify a unique UEFI root bridge for segment 0 bus 0")
}
