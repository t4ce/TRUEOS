#![no_std]
//! # O1UI5 — The Shingle Floor
//!
//! A minimal, `no_std`, O(1)-mutated UI geometry floor built around a single
//! 2-triangle primitive (`Shingle`) aligned to one 64-byte Gen12 L3 cache line.
//!
//! ## Architecture
//! - `scene`: Flat DDR5 `Shingle` slab, N-child parent hierarchy, zero-alloc
//!   SVG `<g>`/`<rect>` loader, surgical `Cmd` mutations, and whole-line slot
//!   reuse for newly forged shingles (no diff engine).
//! - `pipe`:  80-byte push-constant contract (`FramePush`), `VgpuSink` trait for
//!   TRUEOS `vlayer`/`vgpu`, and embedded procedural 2-triangle WGSL shader.
//! - `demo`:  The default mostly-static dashboard plus an optional retained
//!   shingle-tree generator that grows, moves, shrinks, and recycles
//!   hierarchical shingles. Space swaps between both views in the Blueprint app.
//!
//! ## 2-Line `ui4` Quickstart
//! ```ignore
//! // Once (backing slab can live in static memory or a PAT0/WB DDR5 MappedRange):
//! let mut slab = [o1ui5::Shingle::HIDDEN; o1ui5::STATIC_SLAB_CAPACITY];
//! let mut demo = o1ui5::Demo::init(&mut slab, width as f32, height as f32);
//!
//! // Per frame inside the ui4 frame loop:
//! demo.step(dt_sec);
//! demo.blit_ui4_xrgb(frame_pixels, width, height, stride);
//! // Or once vlayer/vgpu pipeline is bound:
//! // demo.submit_vgpu(&mut vgpu_sink)?;
//! ```

pub mod demo;
pub mod atlas;
pub mod pipe;
pub mod ring;
pub mod scene;
pub mod telemetry;
mod tree;

pub use demo::{Demo, DemoMode, OwnedDemo, STATIC_SLAB_CAPACITY};
pub use atlas::{
    AtlasAcquireError, AtlasLayout, AtlasRegion, PageAcquire, PageAtlas, PageShelf,
    PageUploadLease, DEFAULT_PAGE_EDGE,
};
pub use pipe::{
    fnv1a64, FramePush, FramePushV2, ShingleBatch, ShingleFloorSubmitV1, ShingleFloorSubmitV2,
    ShingleSink, ShingleSubmissionReceipt, ShingleSubmitError, VgpuSink, SHINGLE_V2_WGSL,
    SHINGLE_V2_WGSL_FNV1A64, SHINGLE_WGSL, SHINGLE_WGSL_FNV1A64,
};
pub use ring::{RingAcquireError, SlabRing};
pub use scene::{rgba, Cmd, Handle, Scene, Shingle, SvgLoadReport, NO_PARENT};
pub use telemetry::{FrameTelemetry, FrameTimings, PresentOutcome, TelemetrySnapshot};
pub use tree::TREE_SLAB_CAPACITY;
