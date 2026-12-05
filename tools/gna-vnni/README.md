# GNA fixed-point inference with AVX-VNNI

This host demo runs the five affine layers and four piecewise-linear activations
from the prepared LibriSpeech GNA 3.0 INT16 export. It loads the weights straight
from the GNAM arena, proves that every VNNI lane stays within `i32`, and uses
`VPDPWSSD` for all dot products. The final reduction and bias use `i64` before
GNA's row-level saturation. The executable requires AVX2 and AVX-VNNI.

Run the LibriSpeech reference comparison from the repository root.

```sh
rustc --edition 2024 -O tools/gna-vnni/main.rs -o tgt/gna-vnni-demo
tgt/gna-vnni-demo
```

Run the same comparison on the recorded “TrueOS” clip.

```sh
python3 tools/gna-vnni/prepare_audio.py \
  tgt/gna-audio-fixtures/trueos-positive.wav \
  tgt/gna-vnni-fixtures/trueos-input.f32
tgt/gna-vnni-demo \
  tgt/gna-acoustic-model/librispeech-s5/lspeech-s5-gna3-int16.gnam \
  tgt/gna-vnni-fixtures/trueos-input.f32 \
  tgt/gna-vnni-fixtures/trueos-gna-exact-scores.f32
```

The prepared audio uses 16 kHz mono, a deterministic Kaldi LibriSpeech MFCC
recipe with dithering disabled, and the shipped splice and normalization
transform. The expected scores were generated independently with OpenVINO
2023.3 in `GNA_SW_EXACT`. The comparison covers acoustic scores for identical
features. Wake-word detection also needs a keyword decision stage.

## Bare-metal replay

Pack the public fixture and build an opt-in loader from the repository root.

```sh
python3 tools/gna-vnni/pack_baremetal.py
TRUEOS_GNA_REPLAY_BLOB="$PWD/tgt/gna-vnni-fixtures/baremetal-replay.bin" \
  cargo boot --features gna-vnni-replay
```

Boot the loader with a kernel containing the shared scorer. The GNA service
checks AVX-VNNI and YMM state on its assigned background AP, replays the frames,
and reports parity and per-frame scoring time as `gna-cpu-replay`. The fixture
contains public reference data. Replay reads the boot module and leaves the
live audio queue available to capture clients.

## Live TrueOS keyword

Enroll a short isolated 48 kHz stereo PCM WAV from `aud`. The file produced by
enrollment contains quantized log-Mel features and a distance threshold.

```sh
rustc --edition 2024 -O tools/gna-vnni/keyword_template.rs -o tgt/keyword-template
tgt/keyword-template enroll tgt/gna-audio-fixtures/trueos-positive.wav tgt/trueos-keyword.bin 12000
tgt/keyword-template replay tgt/trueos-keyword.bin /path/to/another-capture.wav
TRUEOS_KEYWORD_TEMPLATE="$PWD/tgt/trueos-keyword.bin" cargo boot --features trueos-keyword-enroll
```

Use the enrollment loader for one rig boot with the matching kernel. It seeds
the host-only `trueos/voice-keyword.v1` file on the primary TRUEOSFS volume and
preserves an existing enrollment. After `wake-keyword: enrollment=stored` or
`enrollment=already-stored`, restore the ordinary loader. The kernel reads
the installed template on subsequent boots, and the installer and standard
update archive carry no speaker template. Use `trueos-keyword` instead of
`trueos-keyword-enroll` for an entirely transient test boot.

The E-core service consumes the live UDP microphone tap and matches one
enrolled word using AVX-VNNI. Look for `wake-keyword: state=listening` when audio
arrives and `wake-keyword: event=detected keyword=TrueOS` on a match. Detection
reports a half-open range in extended 48 kHz RTP sample ticks, the stream
generation and SSRC, and the decision's monotonic clock time. Smaller distance
scores indicate closer matches. The opt-in EFI loader carries the private
template for a test boot. The example threshold was selected on this recording
and should be checked with new utterances before relying on it.
