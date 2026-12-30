# Spirit C++/IGC visual repass

> **Historical runtime record.** TRUEOS no longer links, embeds, or uploads the
> Spirit VFX kernels. The shader sources, compiled artifacts, and offline preview
> tools remain available for visual review. References below to Spirit workers,
> control pages, and runtime tests describe the retired bare-metal integration.

Spirit's C++ shaders provide the visual vocabulary without replacing its
runtime architecture. The two `.clcpp` entry sources and their headers compile through
Clang C++ for OpenCL, SPIR-V, and Intel IGC. They are the sole maintained
Spirit shader sources; there is no parallel OpenCL-C implementation.

The compiler stack is build-time only. The retired runtime embedded the audited
SPIR-V and Zebin images; it did not contain Clang, a C++ runtime, `llvm-spirv`,
`ocloc`, or IGC.

## What changed visually

The nine original background IDs retain their large-form ideas:

- energy ring gains counter-rotating beads and a fine inner corona;
- magic circle gains two rotating rune belts;
- nebula smoke gains sparse, edge-safe star seeds;
- cyber grid gains pulsing circuit intersections;
- portal vortex gains an event-horizon line and travelling spiral sparks;
- speed lines gain independently travelling comet heads;
- bokeh gains crisp specular pins inside soft discs;
- water ripples gain angular caustic breaks;
- pixel burst gains smaller counter-phase chips.

Background ID 11, `Magic time circle`, retains the segmented Magic circle
grammar. The shader takes a dial pose through the clock dword so the headless
capture can still compare explicit hour, minute, and second positions. Live
Spirit uses the fixed decorative pose 10:09:42.

Background IDs 12 and 13 append the procedural knot studies selected from
`tools/lilly/spirit-knot-vfx-offline/knot.frag`. Their shared geometry lives in
`include/spirit_vfx_knot.hpp`; no logo texture or mask is uploaded.

Terminal activity selects **Spark lattice (12)** while Codex is working and
**Resonance (13)** after a completed turn remains unread. Codex's existing
acknowledgement report releases the ready effect on CLI interaction. Blocked
input keeps Water ripples. These are transient overrides of the persistent panel.

Spark lattice has fixed speed **3**, opacity **0.75**, and fixed scale **1.38**.
Intensity follows a smooth cosine cycle **1 → 4 → 1 over seven seconds** of
wall time, independently of shader speed. Repeated status reports do not restart
it. Resonance retains its preview speed **1** and intensity **2**, with fixed scale **1.35** and the same opacity. Entry fades opacity over 650 ms without ramping speed.
On exit, backgrounds fade to zero over 650 ms at their fixed reviewed size.
Resuming the outgoing status reverses opacity continuously; size stays fixed.
new requests during exit replace the pending effect without restarting exit.

The fifteen non-clean sprite effects retain their authored algorithms and
four-slider controls. C++ templates add restrained secondary filaments grouped
by visual intent: pearlescent aura/dream contours, energized neon/ice/electric
edges, fire/dissolve/impact sparks, quantized hologram/glitch/pixel packets,
spectral ghost/prism/liquid arcs, and a sparse toon-ink cel highlight.
`Original / clean` ID 0 is byte-behavior-preserving at the shader level and
does not receive the secondary layer.

## Retired runtime contract

The repass preserves:

- kernel names and pointer argument order;
- stable original background IDs `2..10`, appended C++ background IDs `11..13`, and
  sprite IDs `0..15`;
- the version-1 layout in dwords 0–31 plus append-only clock dword 32;
- SIMD16 and 96 bytes of local-ID payload;
- background 2-BTI / 64-byte cross-thread ABI;
- sprite 3-BTI / 96-byte cross-thread ABI;
- clean one-walker and background-enabled ordered two-walker batches;
- GuC post-sync producer release and final Intel cursor `CUR_SURFLIVE` proof.

Both generated manifests record `variant=cpp-native` under
`cpp-native-aot-v1`, with no legacy ABI-reference dependency. They retain the
reviewed exact target `8086:4680` revision `0x0c`, zero scratch/SLM, all
transitive inputs, the reviewed toolchain lock, the exact expected kernel set,
and byte-identical two-root reproduction.

| Artifact | Bytes | SHA-256 |
| --- | ---: | --- |
| `spirit_vfx_background_rgba8.bin` | 224,248 | `af8097d1f52e914091e480f3ee43111cab92b5bba19bd2f73f3f3456e9a506d8` |
| `spirit_vfx_sprite_rgba8.bin` | 658,352 | `3909b5025e181361ef0b2aa8a029ad5a680f136c44a28e60df2b935f5315ea2b` |

The background maps at `0x0D430000`; its larger C++ image requires the sprite
mapping at `0x0D470000`. In a two-walker batch the background remains the
instruction base and the sprite entry is relative `0x40040`. Compile-time bounds
checks keep both images disjoint and below the demo window. A clean batch
uses the sprite mapping as its instruction base and entry `0x40`.

The direct host regression scripts for the activity envelope, control page,
and submission encoding were retired with the bare-metal integration. The
offline tools below remain the supported way to inspect the retained shader
artifacts.

## Bake and review

With the reviewed tools available:

```sh
make intel-gpu-bake-spirit-cpp
make intel-gpu-verify-cpp-artifacts
```

The first command publishes both artifacts reproducibly. The second is
compiler-free and audits all four published C++ artifacts and host regression
tests.

The offline viewers load the published C++ SPIR-V on the host GPU. They contain
no alternate shader implementation or source-compilation fallback:

```sh
make -C tools/lilly/spirit-vfx-offline render \
  OUTPUT=bld/spirit-vfx-grid-cpp.png TIME=2.25

make -C tools/spirit-sprite-vfx-offline render \
  OUTPUT=bld/spirit-sprite-vfx-grid-cpp.png TIME=2.25
```

On the physical TestRig, Shell2 exposes all `10 × 16` combinations without
creating a new renderer or ownership path:

```text
cpp spirit list
cpp spirit
cpp spirit show 3 9
cpp spirit show 11 1
cpp spirit show 9 14
cpp spirit status
cpp spirit clean
```

`cpp spirit` selects the showcase pairing `Magic circle + Electric arc`.
`show` atomically publishes the chosen IDs, their authored parameter defaults,
and their authored palettes into the existing Spirit control panel. `clean`
restores transparent background plus `Original / clean`.

Idle mode selects the decorative `Magic time circle` behind Lily and retains
its single frame. For animated effects the background worker renders up to
four 256×256 frames in one GuC submission. It keeps at most nine samples ready
for the active effect, at 15 samples per wall-clock second. Shader time
continues forward at the selected speed. Playback interpolates adjacent
samples across batch boundaries and holds the last image if a batch is late.

The retired runtime's original finite loop cache was available through
`USE_ROLLING_SEGMENTS` in `src/spirit/background_cache.rs`. The offline
background panel can switch
between rolling segments, continuous shaders, and cached loops with **C**.

Both playback paths use premultiplied BGRA8 and apply live opacity and
approximate intensity during the copy to the hidden cursor buffer. The
existing sprite walker composites Lily and still uses the same retirement
and display latch checks. A rolling batch shares the GPU execution lane with
the sprite pass. The `spirit background segment` marker records samples,
submissions, and GPU retirement time. The `background segment playback`
marker reports selected samples and underruns in five-second windows.
Backgrounds use the fixed reviewed per-effect scales in
`SpiritVfxBackgroundEffect::default_scale`, matching the production preview.
Scale 1 remains the native authored 256-pixel canvas; each effect's calibrated
scale determines its visible footprint. Runtime status transitions change opacity,
never presentation scale.
