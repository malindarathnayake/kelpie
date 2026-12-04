//! Provider readers behind one shape (spec 0.3.1 §5, core-vs-plugin
//! amendment): each reader turns its agent's data into [`SourceReading`]s and
//! knows nothing about forecasts, history or the wire.

pub mod agy;
pub mod claude;
pub mod codex;

use crate::protocol::account_usage::{UsageStatus, UsageVia, UsageWindowKind};

use super::forecast::Reading;

/// One observation of one window.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowReading {
    /// `5h`, `wk`, `fable`, `agy:<bucket>` or `codex:<limit id>`.
    pub id: String,
    pub label: String,
    pub kind: UsageWindowKind,
    pub window_ms: i64,
    pub reading: Reading,
    /// The provider says this limit is reached, whatever the percentage.
    pub reached: bool,
    /// Shown only in the detail panel (model-specific Codex limits).
    pub panel_only: bool,
    /// agy group the window belongs to.
    pub scope: Option<String>,
}

/// What one poll of a source found.
#[derive(Clone, Debug, PartialEq)]
pub struct SourceReading {
    pub status: UsageStatus,
    /// Short closed-set detail such as `HTTP 500`; never a body or a path.
    pub detail: Option<String>,
    /// New observations, oldest first; one id can appear more than once.
    pub windows: Vec<WindowReading>,
    /// Claude: network call or statusline cache.
    pub via: Option<UsageVia>,
    /// A 429's `Retry-After`, in seconds.
    pub retry_after_secs: Option<u64>,
    /// agy groups that were never used (listed as `not used` in the panel).
    pub unused_groups: Vec<String>,
    /// Claude: another account signed in since the last reading; the shown
    /// figures belong to the old account and are dropped first.
    pub account_changed: bool,
}

impl SourceReading {
    pub fn status(status: UsageStatus) -> Self {
        Self {
            status,
            detail: None,
            windows: Vec::new(),
            via: None,
            retry_after_secs: None,
            unused_groups: Vec::new(),
            account_changed: false,
        }
    }

    pub fn ok(windows: Vec<WindowReading>) -> Self {
        Self {
            windows,
            ..Self::status(UsageStatus::Ok)
        }
    }
}

/// Parses a reset time: Unix seconds, Unix milliseconds above 10^12, or an
/// RFC 3339 string with an offset.
pub fn parse_reset_ms(value: &serde_json::Value) -> Option<i64> {
    match value {
        serde_json::Value::Number(number) => {
            let raw = number.as_f64().filter(|v| v.is_finite() && *v > 0.0)?;
            let ms = if raw > 1e12 { raw } else { raw * 1000.0 };
            (ms < 1e15).then_some(ms.round() as i64)
        }
        serde_json::Value::String(text) => parse_rfc3339_ms(text).filter(|ms| *ms > 0),
        _ => None,
    }
}

pub fn parse_rfc3339_ms(text: &str) -> Option<i64> {
    let parsed =
        time::OffsetDateTime::parse(text.trim(), &time::format_description::well_known::Rfc3339)
            .ok()?;
    i64::try_from(parsed.unix_timestamp_nanos() / 1_000_000).ok()
}

/// A percentage clamped to `0..=100`; `None` when absent or not a number.
pub fn percent(value: Option<&serde_json::Value>) -> Option<f64> {
    value
        .and_then(serde_json::Value::as_f64)
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(0.0, 100.0))
}
