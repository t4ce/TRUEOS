# O1UI5 Shingle Floor V2 — OSM atlas integration report

## What this covers

This report closes out the last mile between the OSM Blueprint's green
placeholders and real map pixels. Before this pass, the V2 shader, its baked
Gen12 pipeline, the `FramePushV2` / `ShingleFloorSubmitV2` descriptors, and the
`PageAtlas` primitive already existed. The missing work was the actual data
path: async Render0 submission, kernel broker support, the C ABI / vmcall
surface, and the OSM tile upload.

## Work completed

1. `src/intel/render/shingle_async.rs`

   The async 16-slot ring now encodes both V1 and V2 shingle draws from one
   shared path. V2 copies the 96-byte `FramePushV2`, selects the
   `ShingleFloorV2` fragment contract, binds the slab, frame, and optional
   atlas as VS storage bindings 0/1/2, and mirrors the atlas into the PS
   storage binding. V1 remains byte-for-byte unchanged.

2. `src/gpu/vgpu.rs`

   Added `submit_ui4_shingle_floor_v2`. The broker validates the V2 descriptor,
   imports both the slab and the optional atlas buffer into Render0, and
   tracks the atlas with a new `shingle_atlas_timeline` field. That timeline is
   cleared only after full wave retirement. Buffer destroy, pending-lease
   accounting, and device teardown all now respect atlas leases too.

3. C ABI / vmcall surface

   TRUEOS-V now exposes `Device::submit_ui4_shingle_floor_v2` and a 176-byte
   `ShingleFloorSubmitRequestV2`. The kernel side adds
   `trueos_cabi_vgpu_ui4_shingle_floor_submit_v2`, the broker conversion, and
   vmcall op `0x23E`. The portal CABI hash lock was updated because this is a
   strictly additive symbol.

4. OSM Blueprint

   The Blueprint now owns a 64-page 256x256 RGBA8 atlas buffer. Completed tile
   PNGs are decoded once into an atlas page, that page is bound onto the tile
   shingle via `SetAtlasRegion`, and the frame is submitted through V2. Pages
   are timeline-gated and LRU-evicted; visible tiles are touched on every
   navigation so live pages are not evicted under normal viewport sizes.

## Hurdles

- The async encoder was V1-only. Rather than forking it, the single encoder was
  parameterized on frame length and an optional atlas binding, keeping the
  slot/wave/retirement machinery identical.
- Atlas lifetime cannot use the slab's two-generation timeline. A separate
  `shingle_atlas_timeline` was needed so the atlas buffer is not destroyed or
  unmapped while a Render0 wave can still read it.
- The kernel CABI contract is hash-locked. Adding the V2 symbol intentionally
  trips that check; the hash was updated after confirming the change is
  additive and no existing symbol signature changed.
- OSM previously treated "loaded" as "green". Replacing that with an actual
  atlas page meant separating decode state from bound state and keeping a small
  pending-upload queue for tiles that arrive before a page is free.

## Highlights

- V1 and V2 now share one async submission path instead of carrying two rings.
- Validation stays fail-closed on both the Blueprint side and the kernel side.
- Atlas page reuse is gated by the same queue timeline that retires shingle
  generations, so a page is never overwritten while a draw may still sample it.
- The wire format is size-locked (136 bytes V1, 176 bytes V2) and the kernel
  revalidates every field before enqueue.
- The OSM presentation path no longer paints placeholder colors once a tile is
  decoded; it binds the real RGBA8 page.

## Verification

- `cargo test -p o1ui5` passes: 15 tests, including
  `shingle_floor_submit_v2_validates_atlas_bounds`.
- `cargo check` for TRUEOS-V passes.
- `cargo check --no-default-features` for the kernel passes (1076 pre-existing
  warnings only). The default-feature check requires the prepared Buildins
  environment and fails before compilation in this checkout.
- The OSM Blueprint `trueos` target was not typechecked in this session because
  it needs its prepared build-std/libc toolchain.

## Companion files

- `audit-notes.md` — cold-read, fact-only findings and refactor scope.
- `diff-bundle.txt` — truncated diff of the integration changes, capped at 1 MiB.
- `context/` — nine short excerpts of the key contracts and call sites.
