# O1UI5 Shingle Floor — cold-read audit

Everything below is a fact found by reading the code or running the listed
checks. No benchmark numbers are invented; no load numbers are asserted beyond
what the code does per call.

## What was read

- `crates/o1ui5/src/pipe.rs`, `atlas.rs`, `scene.rs`, `ring.rs`
- `crates/o1ui5/shaders/shingle.wgsl`, `shingle_v2.wgsl`
- `src/intel/render/shingle_async.rs`, `primary.rs`, `pipeline.rs`, `state.rs`
- `src/gpu/vgpu.rs`, `src/r/io/vgpu_cabi.rs`, `src/hv/vmcall.rs`
- TRUEOS-V `src/vgpu.rs`, `src/bp_abi.rs`
- Blueprints `apps/osm/main.rs`, `apps/osm/shingle_map.rs`, `apps/osm/camera.rs`

## Two shingle systems (facts)

- V1 `shingle.wgsl` is the solid two-triangle path. Frame state is 80 bytes;
  storage bindings are slab (0) and frame (1); the fragment shader returns
  `in.color`.
- V2 `shingle_v2.wgsl` is the same two-triangle topology plus nearest/bilinear
  RGBA8 page-atlas sampling. Frame state is 96 bytes; bindings are slab (0),
  frame (1), and atlas (2). The atlas is also mirrored as the PS storage
  binding.
- Both draw `6 * active_count` vertices with no vertex or index buffer, and both
  walk the parent chain in the vertex shader.
- V1 and V2 are two separately baked shader packages with separate digests.
  They are not one parameterized shader.

## CPU and multi-instance facts

- `SlabRing` dirty tracking is 64-byte cache-line granularity. OSM uploads only
  the dirty span, not the whole slab.
- A steady OSM frame writes 96 frame bytes and only dirty shingle lines. A new
  tile writes one 256x256x4 = 262144-byte page exactly once after decode.
- Tile PNG decode runs in the loader local task; the UI task only copies decoded
  RGBA into the atlas and applies O(1) slab commands.
- The Render0 async shingle ring is one global 16-slot ring with a maximum wave
  of 8. `MAX_SHINGLE_QUEUE_INFLIGHT` is 4 per queue. Multiple Blueprint devices
  therefore share the ring but are bounded per queue.
- Each Blueprint owns its slab and atlas buffers. Slab reuse is gated by the
  two-generation timeline; atlas page eviction is gated on the Blueprint side
  by `PageAtlas`; whole-atlas-buffer destroy is gated on the kernel side by
  `shingle_atlas_timeline`.

## Concrete findings

1. `src/gpu/vgpu.rs:5883` `ensure_shingle_render_import`: if the second BROKER
   lookup fails after an import, the failure is swallowed by `imported.ok()`.
   Under normal BROKER lifetime that branch is unreachable, but it weakens the
   fail-closed intent.

2. `src/intel/render/shingle_async.rs:433` selects V2 solely by
   `frame_push_len == 96`. The length guard rejects other lengths, but an
   explicit shingle-floor kind would be clearer than the magic length.

3. `src/intel/render/shingle_async.rs` around the `vs_storage_bindings` and
   `vf_component_packing` blocks has inconsistent indentation from the V2
   patch. Cosmetic, but it reduces diff readability.

4. `crates/o1ui5/src/pipe.rs:316` reuses `UnalignedSlabOffset` for the atlas
   byte-offset alignment check. The error name no longer matches the field.

5. `apps/osm/main.rs:148` `DRAG_BUTTONS` contains both PRIMARY and MIDDLE, and
   the vertical pan inversion at `main.rs:245` applies to both buttons. If the
   inversion was meant for middle-drag only, the sign needs to be conditional.

6. `apps/osm/shingle_map.rs:76` uses `PageAtlas::new_256()` while
   `ATLAS_PAGE_EDGE = 256` is also defined in the same file. The page-edge
   constant is duplicated.

7. The `ShingleFloorV2` draw construction exists twice:
   `src/intel/render/primary.rs:3523` (synchronous path) and
   `src/intel/render/shingle_async.rs:566` (async path). The two copies must
   stay in sync; a shared constructor is a refactor candidate.

8. `apps/osm/main.rs:369` treats a `commit_tile_upload` failure as a fatal
   app error. In the current single-threaded frame loop that failure is not
   expected, but it is a hard exit rather than a retry.

9. OSM keeps visible atlas pages resident by calling `atlas.lookup` for every
   bound tile on every navigation (`apps/osm/shingle_map.rs:179`). This is
   intentional LRU refresh and works for the current small visible-tile counts.

10. Kernel atlas lifetime is a single max timeline per buffer
    (`shingle_atlas_timeline`), not per page. That is correct for whole-buffer
    destroy; page-level reuse remains a Blueprint-side `PageAtlas` concern.

11. The portal CABI lock was updated additively
    (`abi/portal-cabi-v2.sha256`); the existing V1 symbol was not changed.

## Verification run

- `cargo test -p o1ui5`: 15 passed, 0 failed (includes
  `shingle_floor_submit_v2_validates_atlas_bounds` and both atlas eviction
  tests).
- `cargo check` TRUEOS-V: passed.
- `cargo check --no-default-features` kernel: passed with 1076 pre-existing
  warnings.
- Kernel default-feature check and OSM `trueos` target check require prepared
  Buildins / build-std toolchains and were not run in this session.

## Refactor scope (by priority)

- Share one `ShingleFloorV2` draw constructor between the sync and async paths.
- Replace the `frame_push_len == 96` magic selection with an explicit kind.
- Tighten `ensure_shingle_render_import` so post-import lookup failure returns
  an error and releases the import.
- Rename the atlas alignment error and deduplicate the OSM page-edge constant.
- Decide explicitly whether vertical pan inversion is middle-button only.

## Status after cleanup

- Shared `ShingleFloorKind` and `shingle_floor_native_contract` are wired into
  both the sync and async paths.
- The async encoder now takes the explicit kind instead of the 96-byte magic
  length.
- `ensure_shingle_render_import` now returns an error and releases the import
  if the post-import BROKER lookup fails.
- `UnalignedAtlasOffset` was added; the OSM page-edge constant is no longer
  duplicated.
- OSM vertical pan inversion is now middle-button only; primary drag keeps the
  original vertical direction.
- OSM atlas commit failure no longer exits the app; the tile is retried.
