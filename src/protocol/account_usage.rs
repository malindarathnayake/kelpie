//! Fork: wire types for owner-private account usage (spec 0.3.1 §4.1, §15).
//!
//! The server pushes a whole [`UsageDocument`] to subscribed shell clients on
//! the endpoint control lane (`endpoint.account-usage.update.v1`); clients ask
//! for it with [`AccountUsageSubscribe`]. These types never appear in the JSON
//! API, pane env, host facts or snapshots.
//!
//! Compatibility: every field added after generation 1 is optional or
//! defaulted and accepts `null`, every enum has an `Unknown` fallback, and a
//! source or window that does not decode is skipped instead of failing the
//! document, so an older client ignores what it does not know. Both ends run
//! [`UsageDocument::normalize`], so numbers are finite and clamped and every
//! string is stripped of control, bidi and line-separator characters before it
//! can reach a terminal ([CWE-150]).

use serde::{Deserialize, Deserializer, Serialize};

use super::endpoint::{ACCOUNT_USAGE_SUBSCRIBE_KIND, ACCOUNT_USAGE_UPDATE_KIND};
use super::ServerMessage;

/// Largest subscribe payload the server accepts.
pub const SUBSCRIBE_MAX_BYTES: usize = 256;
/// Largest serialized document on the wire, either direction. It also bounds
/// how many sources and windows a document can carry.
pub const DOCUMENT_MAX_BYTES: usize = 16 * 1024;
/// Most sparkline buckets kept per window.
pub const SPARK_MAX_BUCKETS: usize = 28;
const MAX_DETAIL_CHARS: usize = 80;
const MAX_SCOPE_CHARS: usize = 40;
const MAX_LABEL_CHARS: usize = 16;
const MAX_WINDOW_ID_CHARS: usize = 40;
const MAX_CAPPED_BY_CHARS: usize = 8;
/// §6.2 step 10: an on-pace forecast never reads 100 %.
pub const ON_PACE_MAX_PERCENT: u8 = 99;

/// `endpoint.account-usage.subscribe.v1` payload (client → server).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AccountUsageSubscribe {
    /// Ask for an out-of-cycle check (rate-limited by the server).
    #[serde(default, deserialize_with = "null_as_default")]
    pub refresh: bool,
}

impl AccountUsageSubscribe {
    /// Server side: `None` for an oversized or malformed payload, which the
    /// server ignores without disconnecting the client.
    pub fn parse(data: &str) -> Option<Self> {
        if data.len() > SUBSCRIBE_MAX_BYTES || !is_json_object(data) {
            return None;
        }
        serde_json::from_str(data).ok()
    }

    pub fn message(self) -> serde_json::Result<super::ClientMessage> {
        Ok(super::ClientMessage::EndpointControl {
            kind: ACCOUNT_USAGE_SUBSCRIBE_KIND.into(),
            data: serde_json::to_string(&self)?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageDocument {
    pub revision: u64,
    /// Server clock at send time (stamped by [`UsageDocument::update_message`]);
    /// the client shifts every `*_ms` timestamp by `client_now - server_now_ms`.
    pub server_now_ms: u64,
    pub state: UsageState,
    #[serde(default, deserialize_with = "skip_undecodable")]
    pub sources: Vec<UsageSource>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageState {
    On,
    Off,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageSource {
    pub agent: UsageSourceAgent,
    pub status: UsageStatus,
    /// Kelpie's own fixed text plus numbers (e.g. `HTTP 503`), never source data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// agy group name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// Network-free source in use, e.g. `statusline` (§15.8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<UsageVia>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_check_at_ms: Option<u64>,
    /// Age after which a reading is stale; a duration, not a timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_after_ms: Option<u64>,
    /// No Kelpie pane runs this agent (`usage.active_agents_only`): it is
    /// not checked, and only settings › usage lists it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inactive: bool,
    #[serde(default, deserialize_with = "skip_undecodable")]
    pub windows: Vec<UsageWindow>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageSourceAgent {
    Claude,
    Codex,
    Agy,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageVia {
    Network,
    Statusline,
    /// The last reading Claude Code saved in `.claude.json`.
    Saved,
    #[serde(other)]
    Unknown,
}

/// Closed status set (spec §7.3, §8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageStatus {
    Ok,
    Checking,
    NotSignedIn,
    LoginExpired,
    AuthRejected,
    KeychainDenied,
    RateLimited,
    Unavailable,
    Offline,
    FormatChanged,
    NoSessions,
    NotInstalled,
    SpentTokens,
    Error,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageWindow {
    /// `5h`, `wk`, `fable`, `agy:<bucket>` or `codex:<limit id>`: lowercase
    /// ASCII letters, digits, `:`, `_` and `-` only.
    pub id: String,
    pub label: String,
    pub kind: UsageWindowKind,
    pub window_secs: u64,
    pub used_percent: f64,
    pub resets_at_ms: u64,
    pub observed_at_ms: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub forecast: UsageForecast,
    /// Window whose limit runs out first (`wk` for Fable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capped_by: Option<String>,
    /// With `capped_by`: the window's own on-pace percent at reset, when its
    /// own projection was on pace (§7.3 "Fable capped").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_percent_at_reset: Option<u8>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub bucket_secs: u64,
    /// Oldest first, percent `0..=100` (rounded) or `null` for no data.
    #[serde(default, deserialize_with = "lenient_spark")]
    pub spark: Vec<Option<u8>>,
    /// Recent burn rate that runs out before the reset (§15.4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surge: Option<UsageSurge>,
    /// Weekly: percent a day that would last until the reset (§15.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_per_day: Option<f64>,
    /// Weekly: the first 16 usable hours of the window (§15.3).
    #[serde(
        default,
        deserialize_with = "null_as_default",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub first_day: bool,
    /// Points over (+) or under (−) even pace (§15.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub even_diff: Option<i16>,
    /// Shown only in the detail panel. Always true for `codex:<id>` windows
    /// (model-specific Codex limits, §15.1).
    #[serde(
        default,
        deserialize_with = "null_as_default",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub panel_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageWindowKind {
    Session,
    Weekly,
    ScopedWeekly,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UsageForecast {
    /// Runs out at `at_ms`, `early_ms` before the reset.
    Hit {
        at_ms: u64,
        early_ms: u64,
    },
    OnPace {
        percent_at_reset: u8,
    },
    Reached,
    Collecting {
        reason: CollectingReason,
    },
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectingReason {
    EarlyWindow,
    FewSamples,
    MovingReset,
    Stale,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct UsageSurge {
    pub per_hour: f64,
    pub at_ms: u64,
}

impl UsageDocument {
    /// Encodes the update control, stamped with the server clock at send time.
    /// The sent copy is normalized first, so anything the receiver would drop or
    /// clean is dropped or cleaned here and every successful encoding decodes.
    /// Fails when the result is over [`DOCUMENT_MAX_BYTES`]; the producer trims
    /// before sending.
    pub fn update_message(&self, server_now_ms: u64) -> Result<ServerMessage, String> {
        let mut outbound = self.clone();
        outbound.server_now_ms = server_now_ms;
        outbound.normalize(server_now_ms);
        let data = serde_json::to_string(&outbound).map_err(|error| error.to_string())?;
        if data.len() > DOCUMENT_MAX_BYTES {
            return Err(format!(
                "account usage document is {} bytes, over {DOCUMENT_MAX_BYTES}",
                data.len()
            ));
        }
        Ok(ServerMessage::EndpointControl {
            kind: ACCOUNT_USAGE_UPDATE_KIND.into(),
            data: data.into(),
        })
    }

    /// Client side: `None` for an oversized or malformed document. A decoded
    /// document is normalized to the client clock.
    pub fn decode(data: &str, client_now_ms: u64) -> Option<Self> {
        if data.len() > DOCUMENT_MAX_BYTES || !is_json_object(data) {
            return None;
        }
        let mut document: Self = serde_json::from_str(data).ok()?;
        document.normalize(client_now_ms);
        Some(document)
    }

    /// Drops what cannot be shown, clamps numbers, cleans strings, applies the
    /// per-kind field rules and moves timestamps from `server_now_ms` onto
    /// `now_ms` (no shift when they are equal).
    pub fn normalize(&mut self, now_ms: u64) {
        let offset = i128::from(now_ms) - i128::from(self.server_now_ms);
        let shift = |stamp: u64| -> u64 {
            u64::try_from((i128::from(stamp) + offset).clamp(0, i128::from(u64::MAX)))
                .unwrap_or(u64::MAX)
        };
        self.server_now_ms = now_ms;
        if self.state != UsageState::On {
            self.sources.clear();
        }
        self.sources
            .retain(|source| source.agent != UsageSourceAgent::Unknown);
        for source in &mut self.sources {
            source.detail = source
                .detail
                .as_deref()
                .and_then(|text| sanitize_text(text, MAX_DETAIL_CHARS));
            source.scope = source
                .scope
                .as_deref()
                .and_then(|text| sanitize_text(text, MAX_SCOPE_CHARS));
            for stamp in [
                &mut source.observed_at_ms,
                &mut source.checked_at_ms,
                &mut source.next_check_at_ms,
            ]
            .into_iter()
            .flatten()
            {
                *stamp = shift(*stamp);
            }
            source.windows.retain(|window| {
                window.used_percent.is_finite()
                    && window.kind != UsageWindowKind::Unknown
                    && is_valid_window_id(&window.id)
            });
            for window in &mut source.windows {
                window.normalize(&shift);
            }
        }
    }
}

impl UsageWindow {
    fn normalize(&mut self, shift: &impl Fn(u64) -> u64) {
        let label = sanitize_text(&self.label, MAX_LABEL_CHARS).unwrap_or_else(|| self.id.clone());
        self.label = label.chars().take(MAX_LABEL_CHARS).collect();
        self.capped_by = self
            .capped_by
            .as_deref()
            .filter(|id| is_valid_window_id(id))
            .and_then(|text| sanitize_text(text, MAX_CAPPED_BY_CHARS));
        self.used_percent = self.used_percent.clamp(0.0, 100.0);
        self.resets_at_ms = shift(self.resets_at_ms);
        self.observed_at_ms = shift(self.observed_at_ms);
        match &mut self.forecast {
            UsageForecast::Hit { at_ms, .. } => *at_ms = shift(*at_ms),
            UsageForecast::OnPace { percent_at_reset } => {
                *percent_at_reset = (*percent_at_reset).min(ON_PACE_MAX_PERCENT);
            }
            _ => {}
        }
        if self.spark.len() > SPARK_MAX_BUCKETS {
            self.spark.drain(..self.spark.len() - SPARK_MAX_BUCKETS);
        }
        for value in self.spark.iter_mut().flatten() {
            *value = (*value).min(100);
        }
        self.surge = self.surge.and_then(|mut surge| {
            (surge.per_hour.is_finite() && surge.per_hour > 0.0).then(|| {
                surge.at_ms = shift(surge.at_ms);
                surge
            })
        });
        let weekly = matches!(
            self.kind,
            UsageWindowKind::Weekly | UsageWindowKind::ScopedWeekly
        );
        self.budget_per_day = self
            .budget_per_day
            .filter(|budget| weekly && budget.is_finite())
            .map(|budget| budget.clamp(0.0, 100.0));
        self.first_day &= weekly;
        self.panel_only |= self.id.starts_with("codex:");
    }
}

/// Lowercase ASCII letters, digits, `:`, `_` and `-`, at most 40 chars.
pub(crate) fn is_valid_window_id(id: &str) -> bool {
    (1..=MAX_WINDOW_ID_CHARS).contains(&id.len())
        && id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b':' | b'_' | b'-')
        })
}

/// Strips C0/C1 controls (ESC, DEL included) and Unicode format controls such
/// as bidi overrides, turns every other whitespace (line and paragraph
/// separators included) into a plain space, trims, and caps the length in
/// chars. `None` when nothing printable is left.
pub fn sanitize_text(value: &str, max_chars: usize) -> Option<String> {
    let text: String = value
        .chars()
        .filter(|character| {
            !character.is_control() && !crate::app::is_unicode_format_control(*character)
        })
        .map(|character| {
            if character.is_whitespace() {
                ' '
            } else {
                character
            }
        })
        .collect();
    let text: String = text.trim().chars().take(max_chars).collect();
    (!text.is_empty()).then_some(text)
}

/// Cheap shape check so a top-level array or scalar never decodes into a
/// struct (serde accepts a sequence for a struct).
fn is_json_object(data: &str) -> bool {
    data.trim_start().starts_with('{')
}

fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// A list whose elements decode one by one: an element a newer server added in
/// a shape this client cannot read is skipped instead of failing the document.
fn skip_undecodable<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Element<T> {
        Decoded(T),
        Skipped(serde::de::IgnoredAny),
    }
    Ok(Option::<Vec<Element<T>>>::deserialize(deserializer)?
        .unwrap_or_default()
        .into_iter()
        .filter_map(|element| match element {
            Element::Decoded(value) => Some(value),
            Element::Skipped(_) => None,
        })
        .collect())
}

/// Sparkline buckets: any number is rounded and clamped to `0..=100`; `null`,
/// a non-finite number or anything else is a bucket with no data.
fn lenient_spark<'de, D>(deserializer: D) -> Result<Vec<Option<u8>>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Bucket {
        Percent(f64),
        Other(serde::de::IgnoredAny),
    }
    Ok(Option::<Vec<Bucket>>::deserialize(deserializer)?
        .unwrap_or_default()
        .into_iter()
        .map(|bucket| match bucket {
            Bucket::Percent(value) if value.is_finite() => {
                Some(value.round().clamp(0.0, 100.0) as u8)
            }
            _ => None,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Spec §4.1 example, plus every §15 optional field.
    fn sample_json() -> &'static str {
        r#"{
          "revision": 42,
          "server_now_ms": 1796164800000,
          "state": "on",
          "sources": [
            {
              "agent": "claude",
              "status": "ok",
              "detail": null,
              "scope": null,
              "observed_at_ms": 1796164700000,
              "checked_at_ms": 1796164700000,
              "next_check_at_ms": 1796165000000,
              "stale_after_ms": 660000,
              "windows": [
                {
                  "id": "5h", "label": "5-hour", "kind": "session", "window_secs": 18000,
                  "used_percent": 62.4, "resets_at_ms": 1796172000000, "observed_at_ms": 1796164700000,
                  "forecast": {"kind": "hit", "at_ms": 1796169600000, "early_ms": 2400000},
                  "capped_by": null,
                  "bucket_secs": 900,
                  "spark": [12, 18, 25, 31, 40, 47, 55, 62, null, 62],
                  "surge": {"per_hour": 9.0, "at_ms": 1796170000000}
                },
                {
                  "id": "wk", "label": "weekly", "kind": "weekly", "window_secs": 604800,
                  "used_percent": 41, "resets_at_ms": 1796400000000, "observed_at_ms": 1796164700000,
                  "forecast": {"kind": "on_pace", "percent_at_reset": 68},
                  "bucket_secs": 21600, "spark": [],
                  "budget_per_day": 12.5, "first_day": true, "even_diff": -3
                }
              ]
            }
          ]
        }"#
    }

    #[test]
    fn account_usage_wire_decodes_spec_example_onto_client_clock() {
        let client_now = 1_796_164_800_000 + 5_000;
        let document = UsageDocument::decode(sample_json(), client_now).unwrap();
        assert_eq!(document.revision, 42);
        assert_eq!(document.server_now_ms, client_now);
        assert_eq!(document.state, UsageState::On);
        let source = &document.sources[0];
        assert_eq!(source.agent, UsageSourceAgent::Claude);
        assert_eq!(source.status, UsageStatus::Ok);
        assert_eq!(source.observed_at_ms, Some(1_796_164_705_000));
        assert_eq!(
            source.stale_after_ms,
            Some(660_000),
            "a duration is not shifted"
        );
        let session = &source.windows[0];
        assert_eq!(session.resets_at_ms, 1_796_172_005_000);
        assert_eq!(
            session.forecast,
            UsageForecast::Hit {
                at_ms: 1_796_169_605_000,
                early_ms: 2_400_000
            }
        );
        assert_eq!(session.spark[8], None);
        assert_eq!(session.surge.unwrap().at_ms, 1_796_170_005_000);
        let weekly = &source.windows[1];
        assert_eq!(
            weekly.forecast,
            UsageForecast::OnPace {
                percent_at_reset: 68
            }
        );
        assert!(weekly.first_day);
        assert_eq!(weekly.even_diff, Some(-3));
        assert_eq!(weekly.budget_per_day, Some(12.5));
        assert!(!weekly.panel_only);
    }

    #[test]
    fn account_usage_wire_round_trips_through_the_update_control() {
        let document: UsageDocument = serde_json::from_str(sample_json()).unwrap();
        let ServerMessage::EndpointControl { kind, data } =
            document.update_message(document.server_now_ms).unwrap()
        else {
            panic!("expected an endpoint control");
        };
        assert_eq!(kind, ACCOUNT_USAGE_UPDATE_KIND);
        let decoded =
            UsageDocument::decode(&data, document.server_now_ms).expect("round trip decodes");
        assert_eq!(decoded, document);
        assert!(!data.contains("first_day\":false"));
        assert!(!data.contains("panel_only"));
    }

    #[test]
    fn account_usage_wire_unknown_values_fall_back_and_are_dropped() {
        let data = r#"{
          "revision": 1, "server_now_ms": 1000, "state": "on", "future": 1,
          "sources": [
            {"agent": "future_agent", "status": "ok", "windows": []},
            {"agent": "codex", "status": "future_status", "via": "future_via", "windows": [
              {"id": "5h", "label": "5h", "kind": "future_kind", "window_secs": 1,
               "used_percent": 1, "resets_at_ms": 2, "observed_at_ms": 1},
              {"id": "wk", "label": "wk", "kind": "weekly", "window_secs": 1,
               "used_percent": 1, "resets_at_ms": 2, "observed_at_ms": 1,
               "forecast": {"kind": "future_forecast", "x": 1}},
              {"id": "wk2", "label": "wk", "kind": "weekly", "window_secs": 1,
               "used_percent": 1, "resets_at_ms": 2, "observed_at_ms": 1,
               "forecast": {"kind": "collecting", "reason": "future_reason"}}
            ]}
          ]
        }"#;
        let document = UsageDocument::decode(data, 1000).unwrap();
        assert_eq!(document.sources.len(), 1);
        let source = &document.sources[0];
        assert_eq!(source.agent, UsageSourceAgent::Codex);
        assert_eq!(source.status, UsageStatus::Unknown);
        assert_eq!(source.via, Some(UsageVia::Unknown));
        assert_eq!(source.windows.len(), 2);
        assert_eq!(source.windows[0].forecast, UsageForecast::Unknown);
        assert_eq!(
            source.windows[1].forecast,
            UsageForecast::Collecting {
                reason: CollectingReason::Unknown
            }
        );
        let state: UsageState = serde_json::from_str("\"paused\"").unwrap();
        assert_eq!(state, UsageState::Unknown);
    }

    #[test]
    fn account_usage_wire_bounds_numbers_lists_and_text() {
        let mut document: UsageDocument = serde_json::from_str(sample_json()).unwrap();
        let source = &mut document.sources[0];
        source.detail = Some("HTTP 503\u{1b}[31m\u{202e}evil".into());
        source.scope = Some(format!("\u{7}{}", "g".repeat(100)));
        let window = &mut source.windows[0];
        window.used_percent = 250.0;
        window.label = "\u{1b}]0;title\u{7}5-hour".into();
        window.spark = (0..40)
            .map(|index| Some((index * 10).min(255) as u8))
            .collect();
        window.surge = Some(UsageSurge {
            per_hour: f64::NAN,
            at_ms: 1,
        });
        source.windows[1].budget_per_day = Some(f64::INFINITY);
        let mut nan_window = source.windows[1].clone();
        nan_window.id = "nan".into();
        nan_window.used_percent = f64::NAN;
        source.windows.push(nan_window);
        let mut blank_id = source.windows[1].clone();
        blank_id.id = "\u{1b}\u{200f}".into();
        source.windows.push(blank_id);

        document.normalize(document.server_now_ms);
        let source = &document.sources[0];
        assert_eq!(source.detail.as_deref(), Some("HTTP 503[31mevil"));
        assert_eq!(source.scope.as_deref().map(str::len), Some(MAX_SCOPE_CHARS));
        assert_eq!(source.windows.len(), 2, "NaN and blank-id windows dropped");
        let window = &source.windows[0];
        assert_eq!(window.used_percent, 100.0);
        assert_eq!(window.label, "]0;title5-hour");
        assert_eq!(window.spark.len(), SPARK_MAX_BUCKETS);
        assert!(window.spark.iter().flatten().all(|value| *value <= 100));
        assert_eq!(window.spark.last(), Some(&Some(100)));
        assert_eq!(window.surge, None);
        assert_eq!(source.windows[1].budget_per_day, None);
    }

    #[test]
    fn account_usage_wire_off_state_and_size_limits() {
        let off = r#"{"revision":3,"server_now_ms":1,"state":"off","sources":[
            {"agent":"claude","status":"ok","windows":[]}]}"#;
        let document = UsageDocument::decode(off, 1).unwrap();
        assert_eq!(document.state, UsageState::Off);
        assert!(document.sources.is_empty());

        let padded = format!("{off}{}", " ".repeat(DOCUMENT_MAX_BYTES));
        assert!(UsageDocument::decode(&padded, 1).is_none());
        assert!(UsageDocument::decode("not json", 1).is_none());

        let mut big: UsageDocument = serde_json::from_str(sample_json()).unwrap();
        let window = big.sources[0].windows[0].clone();
        big.sources[0].windows = vec![window; 200];
        assert!(big.update_message(big.server_now_ms).is_err());
    }

    #[test]
    fn account_usage_wire_subscribe_is_bounded_and_lenient() {
        assert_eq!(
            AccountUsageSubscribe::parse(r#"{"refresh":true,"future":[1]}"#),
            Some(AccountUsageSubscribe { refresh: true })
        );
        assert_eq!(
            AccountUsageSubscribe::parse("{}"),
            Some(AccountUsageSubscribe::default())
        );
        assert_eq!(AccountUsageSubscribe::parse("[true]"), None);
        assert_eq!(AccountUsageSubscribe::parse("nope"), None);
        let oversized = format!(r#"{{"refresh":false,"pad":"{}"}}"#, "x".repeat(300));
        assert_eq!(AccountUsageSubscribe::parse(&oversized), None);
        let super::super::ClientMessage::EndpointControl { kind, data } =
            AccountUsageSubscribe { refresh: true }.message().unwrap()
        else {
            panic!("expected an endpoint control");
        };
        assert_eq!(kind, ACCOUNT_USAGE_SUBSCRIBE_KIND);
        assert_eq!(data, r#"{"refresh":true}"#);
    }

    fn window_json(id: &str, kind: &str, extra: &str) -> String {
        format!(
            r#"{{"id":"{id}","label":"","kind":"{kind}","window_secs":18000,"used_percent":10,
                "resets_at_ms":2000,"observed_at_ms":1000{extra}}}"#
        )
    }

    fn decode_windows(windows: &[String]) -> Vec<UsageWindow> {
        let data = format!(
            r#"{{"revision":1,"server_now_ms":1000,"state":"on","sources":[
                {{"agent":"codex","status":"ok","windows":[{}]}}]}}"#,
            windows.join(",")
        );
        UsageDocument::decode(&data, 1000)
            .expect("document decodes")
            .sources
            .remove(0)
            .windows
    }

    #[test]
    fn account_usage_wire_spark_accepts_any_number() {
        let windows = decode_windows(&[window_json(
            "5h",
            "session",
            r#","spark":[null, 62.4, "x", 1000, -5, 99.5, {"a":1}]"#,
        )]);
        assert_eq!(
            windows[0].spark,
            vec![None, Some(62), None, Some(100), Some(0), Some(100), None]
        );
    }

    #[test]
    fn account_usage_wire_skips_only_what_it_cannot_decode() {
        let data = r#"{"revision":1,"server_now_ms":1000,"state":"on","sources":[
            {"agent":"future_agent","status":"ok","windows":[{"id":"life","kind":"lifetime"}]},
            {"agent":"codex","status":"ok","windows":[
              {"id":"future","kind":"weekly","label":"x"},
              {"id":"5h","label":"5h","kind":"session","window_secs":18000,"used_percent":1,
               "resets_at_ms":2000,"observed_at_ms":1000}]},
            "not a source"
        ]}"#;
        let document = UsageDocument::decode(data, 1000).unwrap();
        assert_eq!(document.sources.len(), 1);
        assert_eq!(document.sources[0].windows.len(), 1);
        assert_eq!(document.sources[0].windows[0].id, "5h");
    }

    #[test]
    fn account_usage_wire_accepts_null_for_optional_fields() {
        let data = r#"{"revision":1,"server_now_ms":1000,"state":"on","sources":[
            {"agent":"claude","status":"ok","detail":null,"windows":[
              {"id":"wk","label":"weekly","kind":"weekly","window_secs":604800,"used_percent":1,
               "resets_at_ms":2000,"observed_at_ms":1000,"forecast":null,"spark":null,
               "first_day":null,"panel_only":null,"bucket_secs":null,"surge":null}]},
            {"agent":"codex","status":"ok","windows":null}
        ]}"#;
        let document = UsageDocument::decode(data, 1000).unwrap();
        let window = &document.sources[0].windows[0];
        assert_eq!(window.forecast, UsageForecast::Unknown);
        assert!(window.spark.is_empty());
        assert!(!window.first_day);
        assert!(document.sources[1].windows.is_empty());
        let null_sources = r#"{"revision":1,"server_now_ms":1,"state":"on","sources":null}"#;
        assert!(UsageDocument::decode(null_sources, 1)
            .unwrap()
            .sources
            .is_empty());
        assert_eq!(
            AccountUsageSubscribe::parse(r#"{"refresh":null}"#),
            Some(AccountUsageSubscribe::default())
        );
    }

    #[test]
    fn account_usage_wire_applies_field_rules_per_window() {
        let windows = decode_windows(&[
            window_json("agy:UPPER space", "session", ""),
            window_json("codex:bengalfox-spark-limit", "weekly", ""),
            window_json(
                "5h",
                "session",
                r#","first_day":true,"budget_per_day":3,"forecast":{"kind":"on_pace","percent_at_reset":110}"#,
            ),
            window_json("wk", "weekly", "").replace(r#""label":"""#, r#""label":" we ek ly""#),
        ]);
        assert_eq!(windows.len(), 3, "invalid id dropped");
        assert!(windows[0].panel_only);
        assert_eq!(windows[0].label, "codex:bengalfox-");
        assert_eq!(windows[0].label.chars().count(), MAX_LABEL_CHARS);
        assert!(!windows[1].first_day);
        assert_eq!(windows[1].budget_per_day, None);
        assert_eq!(
            windows[1].forecast,
            UsageForecast::OnPace {
                percent_at_reset: ON_PACE_MAX_PERCENT
            }
        );
        assert_eq!(windows[2].label, "we ek ly");
        assert!(!windows[2].panel_only);
    }

    #[test]
    fn account_usage_wire_keeps_every_window_that_fits() {
        let windows: Vec<String> = (0..20)
            .map(|index| window_json(&format!("codex:limit-{index}"), "weekly", ""))
            .collect();
        assert_eq!(decode_windows(&windows).len(), 20);
    }

    #[test]
    fn account_usage_wire_encoder_stamps_send_time_and_cleans_output() {
        let mut document: UsageDocument = serde_json::from_str(sample_json()).unwrap();
        let built_at = document.server_now_ms;
        let reset = document.sources[0].windows[0].resets_at_ms;
        document.sources[0].scope = Some("Gemini\u{1b}[2J\u{202e} Models".into());
        let mut broken = document.sources[0].windows[1].clone();
        broken.id = "nan".into();
        broken.used_percent = f64::NAN;
        document.sources[0].windows.push(broken);
        document.sources[0].windows[0].surge = Some(UsageSurge {
            per_hour: f64::INFINITY,
            at_ms: 1,
        });

        let sent_at = built_at + 600_000;
        let ServerMessage::EndpointControl { data, .. } = document.update_message(sent_at).unwrap()
        else {
            panic!("expected an endpoint control");
        };
        assert!(
            !data.contains('\u{1b}') && !data.contains('\u{202e}') && !data.contains("\\u001b")
        );
        assert!(!data.contains("null,\"resets_at_ms\"") && !data.contains("\"nan\""));
        let decoded = UsageDocument::decode(&data, sent_at).expect("every encoding decodes");
        let source = &decoded.sources[0];
        assert_eq!(source.scope.as_deref(), Some("Gemini[2J Models"));
        assert_eq!(source.windows.len(), 2);
        assert_eq!(
            source.windows[0].resets_at_ms, reset,
            "a resend never shifts times"
        );
        assert_eq!(source.windows[0].surge, None);
    }

    #[test]
    fn account_usage_wire_ignores_huge_unknown_numbers() {
        let data = r#"{"revision":1,"server_now_ms":1,"state":"off","future_metric":1e400}"#;
        assert!(UsageDocument::decode(data, 1).is_some());
        assert_eq!(
            AccountUsageSubscribe::parse(r#"{"refresh":true,"future_metric":1e400}"#),
            Some(AccountUsageSubscribe { refresh: true })
        );
    }
}
