//! Fork: owner-private account usage collector (spec 0.3.1 §3–§6, §15).
//!
//! Everything here runs in the server worker, never on the render path. The
//! readings, forecasts and history stay inside the server and reach clients
//! only as a [`crate::protocol::account_usage::UsageDocument`] on the endpoint
//! control lane.

pub mod forecast;
pub mod history;
pub mod lease;
pub mod sources;
pub mod statusline;
pub mod worker;

pub use worker::{off_document, AccountUsageWorker, UsageSettings};
