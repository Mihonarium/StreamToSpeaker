// Changed in the copy of eframe kept with Stream To Speaker: adds
// `gl_recovery` and `awaited_redraws`, and re-exports `drawing_stalled`
// (see glow_integration.rs).

mod app_icon;
mod awaited_redraws;
mod epi_integration;
mod event_loop_context;
pub mod run;

/// File storage which can be used by native backends.
#[cfg(feature = "persistence")]
pub mod file_storage;

pub(crate) mod winit_integration;

#[cfg(feature = "glow")]
mod gl_recovery;

#[cfg(feature = "glow")]
mod glow_integration;

#[cfg(feature = "glow")]
pub use glow_integration::{drawing_stalled, DrawingStalled};

#[cfg(feature = "wgpu")]
mod wgpu_integration;
