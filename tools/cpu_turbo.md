# CPU clock: why the rig runs at about 0.9 GHz

Rig: Core i5-14500T (6 P + 8 E cores, 20 logical CPUs), JGINYUE B760I Snow Dream D5, TRUEOS own bootstrap and a patched AMI BIOS (see [biosGNA](biosGNA/README.md)). Last updated 2026-12-10.

## Finding

Every CPU sits at multiplier 9 (about 900 MHz) because **nothing in TRUEOS has ever asked the CPU for a frequency**. The kernel only *reads* HWP capabilities ([power/mod.rs](../src/power/mod.rs)); `set_pstate_ratio` exists but has no caller. The firmware leaves the legacy request at the lowest ratio and HWP off.

This is a policy gap, not a heat or power limit.

## Evidence

| Observation | Source |
| --- | --- |
| The emulator's core measures 0.96 GHz, flat across 13 consecutive 5 s windows, `cpu_kind=P`, slot 7. The probe clock ticks at 1 ms, so the true value is about 0.93–1.0 GHz. | `n64-perf` records in `bld/baremetal-logs/LatestOfThree.logs` |
| A 13900K P-core runs the same emulator core at 5.49 GHz, about 5.7× faster, which matches the observed 6–7× per-instruction gap (about 60 ns on the rig, 11 ns on the host). | [n64 probe.rs](../../TRUEOS-Blueprints/apps/n64/src/probe.rs) and a host benchmark |
| On the rig the executing P-core reports HWP off, `PERF_CTL` ratio 8 (800 MHz request), granted ratio 9, turbo not disabled. | `tlb hwp`, 2026-12-10 03:51 |
| All 20 CPUs report `PERF_STATUS` ratio 9 (slot 19 reports 10), package 30 °C, TjMax 100, no thermal, PROCHOT, power-limit or current-limit flag. | `tlb thermal`, 2026-12-10 03:53 |
| Package power 6.46 W against a 35 W PL1. | `tlb rapl`, 2026-12-10 03:53 |
| The kernel's boot log shows `POWER: intel=true msr=true eist=true hwp=true msr_armed=false`, and nothing writes `IA32_PM_ENABLE` (`0x770`), `IA32_HWP_REQUEST` (`0x774`) or `IA32_PERF_CTL` (`0x199`). | boot log, `src/power` |

## Why the emulator stutters

The emulator produces one video frame of audio (1/60 s) per loop pass but only manages about 25 passes per second, so audio is produced at about 40% of real time. The kernel audio sink waits for 120 ms of queued audio before it plays and again after every underrun, so slow production sounds like play, silence, play. The sink behaves correctly. See the `realtime_pct` field in `n64-perf`.

## How frequency control works on this CPU

- **Per logical CPU:** `IA32_PERF_CTL` and the HWP request. A core runs at the highest request of its hyperthreads. Each P-core has its own clock; E-cores share a clock in clusters of four (believed, not checked).
- **Package-wide limits, which the OS cannot override:** PL1, PL2 and its time window (MSR `0x610`), the turbo ratio table, TjMax and PROCHOT.
- **HWP:** write `IA32_PM_ENABLE` = 1 once (it cannot be undone until reset). Then each CPU gets its own request: minimum, maximum, desired and energy-performance preference (0 favours speed). HWP values are abstract units, not 100 MHz steps. Do not read the HWP capability or request registers before HWP is enabled.
- **The iGPU is separate.** F12 asks the GPU's power controller for its top frequency ([gt_state.rs](../src/intel/gt_state.rs)). The CPU never had an equivalent.

## Result on the rig (2026-12-10 04:09, release build via `cargo rigreal`)

`tlb hwp` before: all 20 CPUs HWP off, granted ratio 9, `PERF_CTL` 8.

"hwp apply" from the TLB menu, then `tlb hwp` again:

| Core type | HWP capabilities low/efficient/guaranteed/highest | Request min/max/desired/epp | Granted ratio |
| --- | --- | --- | --- |
| P (slots 0–11) | 1 / 11–13 / 22 / 61 | 22 / 61 / 0 / 0 | **41** (4.1 GHz) |
| E (slots 12–18) | 1 / 8–10 / 12 / 34 | 12 / 34 / 0 / 0 | **34** (3.4 GHz) |

- Apply result 0 (ok) on every reporting CPU. The BSP's live ratio from `tlb thermal` is 41.
- 19 of 20 CPUs answered within the 800 ms wait. Slot 19 was halted and never answered. Its row appears once it wakes.
- Afterwards the package was 35 °C with no thermal, PROCHOT, power-limit or current-limit flag, and drew 25.8 W against the 35 W PL1.
- HWP capability units are about 78.7 MHz on a P-core (guaranteed 22 is the 1.7 GHz base, highest 61 is the 4.8 GHz turbo). Granted ratios are multiples of 100 MHz.
- **Emulator after the change** (n64 relaunched after the reset, `n64-perf` records): `fps` 58.8 (was 22–29), `realtime_pct` 97–98 (was 42–48), `emulation` about 6 ms per frame (was 21–26), `sleep` about 6.5 ms per frame, meaning the loop now has slack. The `imul_mhz`/`add_mhz` value in those records, 2880, is the old 1 ms-tick probe and is only a lower bound; the rebuilt app uses the TSC.

## What has been added

- [src/power/hwp_policy.rs](../src/power/hwp_policy.rs): pure policy. A level (`lowest`, `efficient`, `guaranteed`, `highest` or a raw 1–255 value) is resolved against each CPU's own capabilities, so one setting works for P and E cores. A setting is min, max and preference. Four profiles:

  | Profile | Min | Max | Preference | Meaning |
  | --- | --- | --- | --- | --- |
  | Performance | guaranteed | highest | 0 | full speed (F11) |
  | Balanced | lowest | highest | 0x80 | hardware ramps by load |
  | Efficient | lowest | guaranteed | 0xc0 | capped at the base clock |
  | Low | lowest | efficient | 0xff | about the firmware default |

- [src/power/hwp.rs](../src/power/hwp.rs): per-CPU state and requests. Each CPU applies and reports for itself, passively, like the thermal cache. A generation counter is checked in `poll_current_cpu()`, called from the AP loop next to the passive thermal sample, from the BSP loop and from `smp::poll()` (the hypervisor loops, so the n64 VM's CPU answers too). A halted CPU is never woken for it and answers at its next natural wake-up, which keeps the time-based power saving intact. Until the first request no MSR is touched. Once a request exists, each CPU also refreshes its own snapshot every 10 s when awake. `apply` is sticky until reset, and a policy change takes effect on each CPU at its next wake-up. Both the P and the E policy are kept separately.
- **F11** toggles Performance and Balanced. **F8** is now the software cursor size (it was F11). Both are global hotkeys in [input_broker.rs](../src/ui4/input_broker.rs). F11 only publishes the request, so it is safe from the hook.
- **`cpu`** is a new System command, [shell3/system/cpu.rs](../src/shell3/system/cpu.rs), listed after `tlb`. It offers State, the four profiles, and edit forms for P and E cores (`min|max|epp VALUE`, for example `max 40` or `epp balanced`). The result table is printed into the slot that opened it.
- `tlb hwp [apply]` shows the table with the policy line. `tlb turbo` now reads the latest per-CPU snapshots (with a refresh request and no wait) instead of the old mailbox, so it no longer reports `busy`.
- [n64 probe](../../TRUEOS-Blueprints/apps/n64/src/probe.rs): measures the real clock and core type from inside the app and logs `n64-probe` and `n64-perf` fields.

An earlier version forced mailbox calls and wake IPIs onto idle APs. That fought the kernel's HLT power saving and was dropped. The old mailbox is not used by this feature.

## Verified on the rig (release build via `cargo rigreal`)

- `cpu` menu opens; State, each profile and the P-core edit form all work, and the table matches the request: Low gives min 1, max efficient, preference 255 and ratio 10 on P and E; Performance gives 22/61 on P and 12/34 on E and ratio 41/34; the edit `max 30` shows `profile custom | P min=lowest max=30`.
- F11 and F8 were sent through the real HID path (`trueos-rdp` subsystem). The log shows `F11 global CPU profile requested profile=Performance` and `F8 global software cursor size cycled`. The profile and cursor changed.
- One CPU (slot 19) never wakes while idle and does not report. It applies the sticky policy as soon as it wakes.
- A freshly written request shows the old ratio for a moment (for example ratio 8 right after the write); run State again after a few seconds to see the settled value.

## Next steps

1. Step through the profiles and edits once more while watching `n64-perf` (`realtime_pct`, `fps`) and `tlb thermal` (temperature, flags) and `tlb rapl` (watts) for each.
2. Decide a default profile for boot. Currently nothing is applied until F11 or `cpu`, as intended.
3. If a later load shows the ratio dropping, read `MSR_PKG_POWER_LIMIT` (`0x610`) and the core limit-reason bits to see whether PL1 is the limit. The patched BIOS in [biosGNA](biosGNA/README.md) can expose hidden Setup questions if needed.
4. Per-core-kind profiles exist in the policy store (P and E are separate) but the menu only edits one field at a time. A combined "P fast, E balanced" profile is a small addition.

## Caveats

- All figures above are from one rig and one boot. The pure policy passes its seven unit tests standalone; the kernel ran the rest. The `policy_text` wording change ("not requested yet") was compiled but not yet deployed.
