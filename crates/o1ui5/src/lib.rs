#![no_std]
//! # O1UI5 — The Shingle Floor
//!
//! A minimal, `no_std`, O(1)-mutated UI geometry floor built around a single
//! 2-triangle primitive (`Shingle`) aligned to one 64-byte Gen12 L3 cache line.
//!
//! ## Architecture
//! - `scene`: Flat DDR5 `Shingle` slab, N-child parent hierarchy, zero-alloc
//!   SVG `<g>`/`<rect>` loader, and surgical `Cmd` mutations (no diff engine).
//! - `pipe`:  80-byte push-constant contract (`FramePush`), `VgpuSink` trait for
//!   TRUEOS `vlayer`/`vgpu`, and embedded procedural 2-triangle WGSL shader.
//! - `demo`:  Drop-in demo that renders immediately inside a `ui4` (`shell3`)
//!   frame or dispatches straight to `vgpu`.
//!
//! ## 2-Line `ui4` (`shell3`) Quickstart
//! ```ignore
//! // Once (backing slab can live in static memory or a PAT0/WB DDR5 MappedRange):
//! let mut slab = [o1ui5::Shingle::HIDDEN; 256];
//! let mut demo = o1ui5::Demo::init(&mut slab, width as f32, height as f32);
//!
//! // Per frame inside shell3's ui4 frame callback:
//! demo.step(dt_sec);
//! demo.blit_ui4_xrgb(frame_pixels, width, height, stride);
//! // Or once vlayer/vgpu pipeline is bound:
//! // demo.submit_vgpu(&mut vgpu_sink)?;
//! ```

pub mod demo;
pub mod pipe;
pub mod ring;
pub mod scene;
pub mod telemetry;

pub use demo::{Demo, OwnedDemo};
pub use pipe::{
    fnv1a64, FramePush, ShingleBatch, ShingleFloorSubmitV1, ShingleSink, ShingleSubmissionReceipt,
    ShingleSubmitError, VgpuSink, SHINGLE_WGSL, SHINGLE_WGSL_FNV1A64,
};
pub use ring::{RingAcquireError, SlabRing};
pub use scene::{rgba, Cmd, Handle, Scene, Shingle, SvgLoadReport, NO_PARENT};
pub use telemetry::{FrameTelemetry, FrameTimings, PresentOutcome, TelemetrySnapshot};
