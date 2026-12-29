# TRUEOS manual kexec handoff

`trueos-kexec` is an explicitly invoked Ubuntu x86-64 program that stages a
TRUEOS kernel ELF with Linux's `kexec_load` system call and then commits the
jump with `LINUX_REBOOT_CMD_KEXEC`. Linux is discarded in RAM; the selected
TRUEOS kernel continues on the same physical machine without a firmware reboot.

This tool does not install a service, boot entry, initramfs hook, shell profile,
desktop launcher, timer, or automatic startup action. The user has to run it.

## Build

Build from outside the TRUEOS workspace configuration so Cargo uses the normal
Ubuntu host standard library:

```sh
cd /tmp
cargo +nightly-2026-07-10 build --release \
  --manifest-path /home/t4ce/Repositories/TRUEOS/tools/trueos-kexec/Cargo.toml \
  --target x86_64-unknown-linux-gnu \
  --target-dir /home/t4ce/Repositories/TRUEOS/tgt/trueos-kexec
```

The resulting binary is:

```text
/home/t4ce/Repositories/TRUEOS/tgt/trueos-kexec/x86_64-unknown-linux-gnu/release/trueos-kexec
```

The build needs a C compiler, `objcopy`, and Cargo. The generated program has no
third-party Cargo dependencies.

## Inspect without running anything

`inspect` only reads and validates the TRUEOS ELF. It performs no privileged
operation and does not call kexec or reboot:

```sh
BIN=/home/t4ce/Repositories/TRUEOS/tgt/trueos-kexec/x86_64-unknown-linux-gnu/release/trueos-kexec
IMAGE=/home/t4ce/Repositories/TRUEOS/tgt/usb-release/TRUEOS.elf

"$BIN" inspect "$IMAGE"
```

`enter --dry-run` additionally reads the live UEFI system-table pointers and
Linux firmware memory map, builds the exact page tables and handoff, and prints
the plan. It still calls neither `kexec_load` nor `reboot`:

```sh
sudo "$BIN" enter --dry-run "$IMAGE"
```

## Enter TRUEOS manually

Run the binary as the logged-in user. It asks for one `yes` confirmation, then
uses `sudo` to perform the privileged load and jump:

```sh
"$BIN" enter "$IMAGE"
```

It is equivalent to running the binary with `sudo`, except the first form asks
the confirmation before starting the sudo prompt. `sudo -v` first will avoid a
password prompt after the confirmation:

```sh
sudo -v
"$BIN" enter "$IMAGE"
```

An optional GuC firmware module can be included with `--firmware`:

```sh
"$BIN" enter --firmware /home/t4ce/Repositories/TRUEOS/tgt/usb-release/EFI/BOOT/tgl_guc_70.bin "$IMAGE"
```

The default command line is `timezone=Europe/Berlin keyboard=de`; override it
with `--cmdline TEXT`. The tool appends `trueos.boot=native-kexec`.

## What this first attempt reconstructs

The host tool parses the same static ELF subset as `tools/trueos-boot`, copies
every `PT_LOAD` segment into one packed physical kernel allocation, patches the
ELF's `.limine_requests` response pointers, and builds these boot responses:

- HHDM offset and the final Limine-style memory map;
- executable physical/virtual bases and executable-file metadata;
- the command line, date, ACPI RSDP, and available SMBIOS entry points;
- a boot-time framebuffer description from Linux's saved `screen_info`;
- the module array and stack-size request;
- a one-CPU MP response for the actual BSP APIC ID.

It builds four-level page tables for identity and HHDM mappings, maps the kernel
at its linked high-half virtual address, and reserves the loaded kernel, original
ELF file, environment, and modules so the TRUEOS allocator cannot reuse them.

The physical entry shim then loads those page tables, restores the PAT and
fixed segment state expected by the native UEFI loader, installs its GDT/TSS,
clears Linux's FS/GS bases, enables NX support, and jumps to the TRUEOS entry.

## Recovery

Kexec cannot return to the former Linux kernel in memory. A normal reboot or
power cycle starts Ubuntu again because this tool did not change the firmware
boot order, EFI variables, or disks. Keep the machine on AC power and have the
firmware boot menu available while testing an early handoff.

## Deliberate limits of this first attempt

- This is a four-level-paging x86-64 path. It refuses a host with active
  five-level paging.
- It requires an Ubuntu host booted through UEFI so Linux exposes the physical
  ACPI RSDP and SMBIOS pointers in `/sys/firmware/efi/systab`. The legacy BIOS
  fallback is not implemented.
- The shim starts only the boot processor and publishes a one-CPU MP response.
  It does not yet port the native loader's INIT/SIPI AP bring-up.
- The framebuffer response comes from Linux's saved boot `screen_info` and has
  no EDID payload. Native GPU initialization still has to establish the final
  display configuration.
- The PCI firmware BAR-reservation and installer `BOOTX64.EFI` helper modules
  are not staged. Optional GuC firmware is staged only when passed explicitly.
- Secure Boot lockdown or a kernel built without `CONFIG_KEXEC` can reject
  `kexec_load`; the program reports that failure without issuing a reboot.

These limits matter for a useful desktop bring-up. The dry-run plan makes the
chosen addresses and reconstructed state reviewable before the irreversible
jump, and the runtime still requires the user's explicit action.
