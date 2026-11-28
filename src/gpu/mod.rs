//! TRUEOS mediated GPU core.
//!
//! `physical` is the kernel/driver boundary. `vgpu` owns principals, opaque
//! handles, quotas, per-client GPUVMs, queues, and virtual timelines.

pub(crate) mod app_shaders;
pub(crate) mod executor;
pub(crate) mod native_xelp;
pub(crate) mod physical;
// DECONSTRUCT AFTER THE CATCH: temporary Render0 freeze capture and recovery.
pub(crate) mod render0_lock_watchdog;
pub(crate) mod render0_watchdog_runtime;
pub(crate) mod resident;
pub(crate) mod vgpu;
pub(crate) mod vram;

pub(crate) use physical::register_physical_device;
