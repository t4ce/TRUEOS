# Intel GNA 3.0 hardware replay

TRUEOS probes the enumerated Intel GNA function from a background worker, with an E-core preference. A build with the stock replay fixture submits one scoring request to the accelerator and compares every acoustic score against the OpenVINO `GNA_SW_EXACT` reference. [Tested firmware and PCI enumeration](../biosGNA/README.md)

## Stock model

The fixture uses Intel’s LibriSpeech s5 demonstration acoustic model. The retained model `lspeech-s5-gna3-int16.gnam` was exported from the `lspeech_s5_ext_v10` IR by OpenVINO `2023.3.0.13775.ceeafaf64f3`, targeting GNA 3.0 with INT16 weights. Its SHA-256 is `6e7ac42409cffc72137ff83d83355257837e736dadd86d1a8c2d5cabc47c419f`. The companion `first-input.f32` and `first-gna-exact-scores.f32` provide the public input and the independent reference. The converter checks the exact model and first-frame hashes and evaluates all 3,312 output scores on the host before packaging the fixture. The input is 143 features, padded to 144 for the first affine layer. [Fixture preparation](prepare_replay.py)

Place those three retained files under `tgt/gna-acoustic-model/librispeech-s5/` or pass `--fixture-dir` to the converter. The generated blob and source inputs live under the Git-ignored `tgt/` directory. Run these commands from the repository root.

```sh
python3 tools/gna/prepare_replay.py
TRUEOS_GNA_REPLAY_BLOB="$PWD/tgt/gna-hardware-replay.bin" cargo rigreal
```

The kernel build pins the replay blob to SHA-256 `98751760d5deb54ade45fbe37b910a7a12b340b047b803be78e2fa11ff18339a`. A build without `TRUEOS_GNA_REPLAY_BLOB` runs the hardware probe alone.

## Memory and result

Intel's 256 MiB ceiling covers the GNA model address space for descriptors and data. The replay maps a `0xED0000`-byte DRAM arena containing the five layer descriptors, fixed-point parameters, activations, and a 2 MiB scratch region. GNA uses its internal buffers during scoring. The matched GNA 3.0 profile reports a 32 KiB input-buffer capability. [Intel GNA model size limit](https://github.com/intel/gna/blob/main/src/gna-lib/HardwareCapabilities.cpp#L20-L23)

On the i5-14500T rig, the relevant PCI function is `00:08.0`, ID `8086:464F`, revision `02`. Use the live boot log to confirm the `intel-gna:` capability line and the `gna-hw-replay:` result. A successful parity run reports `outcome=bit-exact frames=1 scores=3312 mismatches=0`. The logged `replay_us` covers the device transaction and the host-side DMA copies.

## Bare-metal result

The 2026-12-05 release boot ran the service on E-core slot 15. The live device reported BAR0 `0x60E8152000` and a 32 KiB input buffer. It scored the public frame with zero mismatches.

```text
gna-hw-replay: start model=lspeech-s5-gna3-int16 layers=5 frames=1 scores=3312 arena_bytes=15532032 limit_bytes=268435456
gna-hw-replay: outcome=bit-exact frames=1 scores=3312 mismatches=0 replay_us=18000
```
