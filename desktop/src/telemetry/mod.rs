// Copyright (c) 2026 Sotto
// Staging-only local telemetry & dataset recorder (`--features local-telemetry`).
// Default / release builds compile `noop` so zero telemetry logs or WAV recordings
// can be produced and `recorder.rs` can be omitted on release branches.

mod resources;
pub use resources::{
    capture_process_resource_snapshot, capture_resource_snapshot, capture_resource_snapshot_fast,
    ResourceSnapshot,
};

#[cfg(feature = "local-telemetry")]
mod recorder;
#[cfg(feature = "local-telemetry")]
pub use recorder::*;

#[cfg(not(feature = "local-telemetry"))]
mod noop;
#[cfg(not(feature = "local-telemetry"))]
pub use noop::*;
