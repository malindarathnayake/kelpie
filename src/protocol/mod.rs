//! Shared wire protocol and presentation encoding code.

pub mod account_usage;
pub mod endpoint;
pub(crate) mod render_ansi;
pub(crate) mod surface_delta;
pub(crate) mod surface_reuse;
pub(crate) mod surface_scroll;
// Interim: the system meter worker and client (spec 0.3.5 S2, S6, S7) use these.
#[allow(dead_code)]
pub mod system_stats;
mod wire;

pub use wire::*;
