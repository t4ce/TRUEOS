# JGINYUE B760I Snow Dream D5 GNA BIOS experiment

On 2026-12-05, the `JI760D514` test image reached BIOS Setup on the TRUEOS bare-metal rig. After the experiment, TRUEOS enumerated Intel GNA at **`00:08.0` with PCI ID `8086:464F` and PCI revision `02`**. The pre-flash probe found no device at that address. The image exposes the stock GNA toggle and keeps it **Disabled** by default. [Lab record](evidence.md)

## Tested configuration

| Item | Exact value | Basis |
| --- | --- | --- |
| Board | JGINYUE `B760I Snow Dream D5`, `V1.0` | Rig SMBIOS. The physical PCB silkscreen was unverified. |
| Chipset and socket | Intel B760, LGA1700, DDR5 variant | JGINYUE’s D5 product listing. |
| CPU | Intel Core i5-14500T, CPUID signature `0x000B06F2`, platform mask `0x02` | TRUEOS microcode diagnostic. Intel lists GNA 3.0 for this SKU. |
| Firmware | American Megatrends International, LLC., `JI760D514`, SMBIOS date `04/08/2025` | Firmware-reported values. The test image retains the stock identification strings. |
| Base package | Vendor `JI760D514 (12C)` posted `2025-04-22` | Vendor publication date and exact archive checksum. The branch originally installed on the rig remains unverified. |
| Test ROM | `JI760D514-12C-GNA-test.bin`, `16,777,216` bytes | SHA-256 `f411f5cf035a0becb337cb89575cf5af58249e70e9490781fa3fce745900a860`. The USB kit names the same bytes `JI760D514.bin`. |
| PCI host bridge | `00:00.0`, `8086:4640`, PCI revision `02` | Live TRUEOS PCI table. |
| GNA endpoint | `00:08.0`, `8086:464F`, PCI revision `02` | Live TRUEOS PCI table. Intel lists `464F` at bus 0, device 8, function 0. |

[JGINYUE board and BIOS catalog](https://www.jginyue.com/index/Article/show/cat_id/22/id/8) · [Intel i5-14500T specifications](https://www.intel.com/content/www/us/en/products/sku/236780/intel-core-i5-processor-14500t-24m-cache-up-to-4-80-ghz/specifications.html) · [Intel PCI device IDs](https://edc.intel.com/content/www/xl/es/design/products/platforms/details/raptor-lake-s/13th-generation-core-processors-datasheet-volume-1-of-2/009/014/device-ids/)

The two vendor `JI760D514` archives share their Setup module, flash descriptor, ME region, and the microcode relevant to this CPUID. The `104` and `12C` labels distinguish an update for CPUID `0x000B0671`. Both images contain revision `0x36` covering `0x000B06F2` through an extended signature. TRUEOS reported selected and running revision `0x3E` on the test boot. The builder is pinned to the exact `12C` image. [Lab record](evidence.md)

## Rebuild or reuse the tested image

The workspace copy under `artifacts/` keeps the original vendor archive and the exact five-file USB tree that was written to `FLL`. Git ignores those local copies of the vendor and modified firmware. On a fresh checkout, download the matching package and rebuild from the tracked script. `SHA256SUMS` records the contents of the local archive and USB tree. [Vendor 12C archive](https://www.jginyue.com.cn/public/upload/90/27b0d0245abc20805466a4ef4fbdeb.rar)

1. Select the `B760I Snow Dream D5 (JI760D514)(12C)` release. Verify that `JI760D514.rar` has SHA-256 `6d82d08222fa144765b05c89c0bb5bf382ca91cd83842b158e98dba4c436e7a0`.
2. Extract the archive. Its UEFI USB kit is under `JI760D514/U盘自动刷/EFI/`. Take the stock `EFI/BIN/JI760D514.bin` as the build input. Its SHA-256 is `2ec5725547317805cb0886a87e7a99a17669ca29f7857f117b172e686f0d5901`.
3. From the repository root, run the builder with the two paths. It writes a new file only when its output matches the hardware-tested hash. The reference build used Python 3.14.4 with liblzma 5.8.3. [Builder](build.py)

   ```sh
   python3 tools/biosGNA/build.py /path/to/stock/JI760D514.bin /path/to/JI760D514-12C-GNA-test.bin
   ```

To check the retained artifacts, run this from the repository root.

```sh
cd tools/biosGNA && sha256sum --strict -c SHA256SUMS
```

## USB and bare-metal procedure

This procedure was tested on the rig above. The board's **Clear CMOS** button resets settings. A firmware recovery path that works without POST remains unverified on this rig. Keep the known-good memory configuration for the flash and first boot. [JGINYUE board documentation](https://www.jginyue.com/index/Article/show/cat_id/22/id/8)

1. Copy the complete vendor `EFI` folder to the root of a FAT32 USB drive. Replace its `EFI/BIN/JI760D514.bin` with the tested image under that exact filename. If you have the local artifacts, `artifacts/usb/EFI/` is already prepared. The original `FLL` drive was FAT32.
2. Verify the SHA-256 of `EFI/BIN/JI760D514.bin` on the USB. Safely unmount the drive before unplugging it.
3. On the test rig, use **F11** and select the **UEFI USB** entry. Selecting it starts the vendor updater automatically. Wait for successful completion and unplug the USB as reset starts to avoid a second flash. If the updater fails or rejects the image, record the exact message and stop the trial. [JGINYUE USB update tutorial](https://www.youtube.com/watch?v=KnTM6HRJLD0)
4. Enter BIOS Setup with **Delete**. On the first boot, verify that Setup works and that **Chipset → System Agent Configuration → GNA Device (B0:D8:F0)** shows **Disabled**. JGINYUE’s normal update flow loads optimized defaults with **F9** after the flash. Save those defaults if you load them. [JGINYUE USB update tutorial](https://www.youtube.com/watch?v=KnTM6HRJLD0)
5. Set **GNA Device (B0:D8:F0)** to **Enabled**, choose **Save & Exit**, and let TRUEOS boot.
6. In TRUEOS, press **Tab** from CMD to enter System/ADM, type `tlb`, then choose the first entry, **pci**. For a remote check, connect with an interactive SSH PTY and use the same menu. Look for `00:08.0`, VID `8086`, PID `464F`, revision `02`. [TRUEOS PCI diagnostic](../../src/efi/acpi/tlb.rs#L25)

## What changed in the ROM

- Stock Setup places the GNA question under a constant-true `SuppressIf` shared with other System Agent controls. The edit moves that one question out of the group. It retains form ID `0x27AC`, question ID `0x0580`, and `SaSetup[0x7F]`, with Enabled `1` and both standard and manufacturing defaults Disabled `0`.
- AMI’s `AMITSESetupData` contains separate pointers into Setup. The edit adjusts the GNA pointer and its condition, and relocates the two neighboring references for CRID and WRC so they still resolve to their original suppression condition. Making the whole group visible would expose unrelated controls. [Setup form diff](setup-form.diff)
- The edit affects the Setup PE32 resource and nine decompressed bytes in `AMITSESetupData`. The firmware file headers and padding were rebuilt to preserve subsequent file positions. The flash descriptor, ME, stored defaults, memory initialization, microcode, and FIT all compare byte for byte with the `12C` base. [Lab record](evidence.md)

The result confirms firmware-controlled PCI visibility on this rig. BAR mapping, accelerator execution, wake-word detection, and compatibility with other boards or firmware releases remain outside this verification.
