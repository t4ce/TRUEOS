# GNA firmware lab record

## Before the flash

The saved TRUEOS boot record identifies the rig firmware and SMBIOS board. The one-shot check verified the stock Setup PE32 and read `SaSetup[0x7F]` as `0` before the firmware rejected the variable write with `EFI_WRITE_PROTECTED` (`0x8000000000000008`). The firmware rule that returned this status remains unidentified.

```text
firmware vendor=Some("American Megatrends International, LLC.") version=Some("JI760D514") date=Some("04/08/2025")
board vendor=Some("JGINYUE") product=Some("B760I Snow Dream D5") version=Some("V1.0")
SaSetup status=Status(0) size=0x587 attributes=0x3
visibility bdf=00:08.0 config_id=0xffffffff legacy_id=0xffffffff host_deven=0x000200f1 d8en=0 host_capid0_b=0x90200000 gmm_dis=0
```

The earlier direct PCI configuration experiment also left `D8EN` clear. Intel documents the host bridge's Device Enable register at `0x54` and the separate GNA disable field in Capability B at `0xE8`. These observations establish that the earlier boot hid the function. They leave the source of the failed writes unverified. [Intel Device Enable](https://edc.intel.com/content/www/us/en/design/publications/13th-generation-core-processors-datasheet-volume-2-of-2/device-enable-deven-0-0-0-pci-offset-54/) · [Intel Capability B](https://edc.intel.com/content/www/us/en/design/publications/13th-generation-core-processors-datasheet-volume-2-of-2/capabilities-b-capid0-b-0-0-0-pci-offset-e8/)

The original session logs, when retained locally, are `bld/baremetal-logs/gna-fw-version.I1CK9U/trueos-baremetal.0.log` (lines 395–398, 440–442, and 890–893), `bld/baremetal-logs/gna-setting-once.Wwbic3/trueos-baremetal.0.log` (lines 384–387), and `bld/baremetal-logs/gna-cf8.tommSv/trueos-baremetal.0.log` (lines 260–261). The logs are outside this folder and Git does not track them.

## Image contents and verification

| Item | Exact value |
| --- | --- |
| Vendor full flash image | `16,777,216` bytes, SHA-256 `2ec5725547317805cb0886a87e7a99a17669ca29f7857f117b172e686f0d5901` |
| Vendor `104` full flash image, comparison only | `16,777,216` bytes, SHA-256 `bc0f6522e9e298e455269d1addd1b71fa97386fce2dd9c38f995719278ee400b` |
| USB test image | `16,777,216` bytes, SHA-256 `f411f5cf035a0becb337cb89575cf5af58249e70e9490781fa3fce745900a860` |
| Setup file GUID | `899407D7-99FE-43D8-9A21-79EC328CAC21` |
| Stock Setup PE32 | `1,165,984` bytes, SHA-256 `4c82a522dd75c3de630d1bbbed68e4ecc72175e4c3a084167e867a233de8dbed` in both vendor releases |
| Test Setup PE32 | `1,165,984` bytes, SHA-256 `b13e1ec02e13a6abcf7283e50e97fe4a75eec83c0d2e50ef6fc0d0b905af4e30` |
| AMITSESetupData GUID | `FE612B72-203C-47B1-8560-A66D946EB371` |
| `SaSetup` | GUID `72C5E28C-7783-43A1-8767-FAD73FCCAFA4`, store ID `0x0004`, size `0x0587`, GNA byte at `0x007F` |
| GNA question | `GNA Device (B0:D8:F0)`, form `0x27AC`, question `0x0580`, Setup PE32 offset `0x40E1F` in stock and `0x40E63` in the test image |
| Raw flash image comparison | All bytes in `[0x000000, 0x4910C0)` and `[0x990000, 0x1000000)` match the stock `12C` image |

UEFIExtract NE A76 re-parsed the rebuilt image, independently extracted the changed Setup PE32 and AMI menu data, and emitted the same diagnostics as for the stock input. The stock parser already emitted Boot Guard manifest parsing diagnostics. The parser result verifies the file structure and scope of the edit, while the subsequent boot established that the rig could run it. IFRExtractor-RS confirmed that only the GNA question moved out of suppression and both defaults stayed Disabled. [Setup form diff](setup-form.diff)

The FAT32 drive `FLL` contained `EFI/BOOT/BOOTX64.EFI`, `EFI/BOOT/startup.nsh`, `EFI/BIN/Fpt.efi`, `EFI/BIN/F.nsh`, and the tested ROM at `EFI/BIN/JI760D514.bin`. All five hashes matched the staged kit after copying. The vendor startup script searches `FS0` through `FS9`, then its flash script requests a global reset after running the updater. [USB checksums](SHA256SUMS)

## After the flash, 2026-12-05

The operator reported reaching the new BIOS Setup and then bringing TRUEOS live. The following rows were captured directly from the live TRUEOS SSH terminal's **System → `tlb` → `pci`** diagnostic. The vendor and device IDs are shown in hex.

```text
Address     VID     PID     Rev   Chip/XID
00:08.0     8086    464F    02    -
00:00.0     8086    4640    02    -
```

The live microcode diagnostic reported the following fields.

```text
target                core-i5-14500t/rpl-hx-s-c0
signature             0x000B06F2
platform-mask         0x02
selected-revision     0x0000003E
current-revision      0x0000003E
```

The live SMBIOS firmware inventory also reported firmware version `JI760D514` and firmware component release date `04/08/2025`. The archive hashes identify the image placed on the USB. A live SPI readback and independent verification of the saved Setup byte remain outstanding. PCI revision `02` is the configuration-space revision field. Intel separately identifies this processor's accelerator as GNA 3.0. [Intel processor specifications](https://www.intel.com/content/www/us/en/products/sku/236780/intel-core-i5-processor-14500t-24m-cache-up-to-4-80-ghz/specifications.html)
