//! Fork: endpoint control-lane wire types for the system meter (spec 0.3.5 §3).
//!
//! Two feeds, each with its own capability so an older endpoint loses only the
//! display it lacks:
//! - `system_stats`: the shared [`HostStatsReport`] (the same figures the JSON
//!   API serves as `host.stats`), pushed to subscribed shell clients.
//! - `system_ip`: the owner-private public IP. It travels only here, to shell
//!   clients that subscribed, and is never in the JSON API, pane env, host
//!   facts, snapshots, persisted files, logs or traces (AGENTS.md exception).
//!   [`SystemIpDocument`]'s `Debug` output hides the address for that reason.
//!
//! Compatibility: every field is optional or defaulted; oversized or malformed
//! payloads decode to `None` and are ignored without dropping the connection.

use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use super::endpoint::{
    SYSTEM_IP_SUBSCRIBE_KIND, SYSTEM_IP_UPDATE_KIND, SYSTEM_STATS_SUBSCRIBE_KIND,
    SYSTEM_STATS_UPDATE_KIND,
};
use super::{ClientMessage, ServerMessage};
use crate::system_stats::model::HostStatsReport;

/// Largest subscribe payload the server accepts, either feed.
pub const SUBSCRIBE_MAX_BYTES: usize = 256;
/// Largest serialized stats update. [`crate::system_stats::model::MAX_PANES`]
/// rows fit well inside it.
pub const STATS_UPDATE_MAX_BYTES: usize = 256 * 1024;
/// Largest serialized IP update.
pub const IP_UPDATE_MAX_BYTES: usize = 512;

/// `endpoint.system-stats.subscribe.v1` payload (client → server). Each one
/// replaces the connection's earlier interest; a disconnect drops it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SystemStatsSubscribe {
    #[serde(default)]
    pub interest: SystemStatsInterest,
}

/// What a connection wants from the system meter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemStatsInterest {
    /// Nothing; the client switched away from this endpoint.
    Off,
    /// Whole-machine figures (the tab bar meter).
    #[default]
    Summary,
    /// Summary plus pane rows (the settings panel is open).
    Detail,
    /// A newer client's interest; the server treats it as `Summary`.
    #[serde(other)]
    Unknown,
}

/// `endpoint.system-ip.subscribe.v1` payload (client → server). Each one
/// replaces the connection's earlier choice; `subscribed: false` withdraws it
/// (the meter was hidden). A payload without the field subscribes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemIpSubscribe {
    #[serde(default = "subscribed_default")]
    pub subscribed: bool,
}

impl Default for SystemIpSubscribe {
    fn default() -> Self {
        Self { subscribed: true }
    }
}

fn subscribed_default() -> bool {
    true
}

/// `endpoint.system-stats.update.v1` payload (server → client).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SystemStatsUpdate {
    /// Increases with every update a server sends; a client drops older ones.
    #[serde(default)]
    pub revision: u64,
    /// Server clock at send time; the client moves timestamps onto its clock.
    /// Absent: timestamps are left as sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_now_ms: Option<u64>,
    #[serde(default)]
    pub report: HostStatsReport,
}

/// `endpoint.system-ip.update.v1` payload (server → client).
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemIpDocument {
    /// Bumped on every change, opt-out included; a client drops older ones.
    #[serde(default)]
    pub generation: u64,
    /// Egress address as Cloudflare sees it. Absent while off, unknown or
    /// failing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip: Option<IpAddr>,
    /// Server clock of the last successful lookup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at_ms: Option<u64>,
}

impl std::fmt::Debug for SystemIpDocument {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SystemIpDocument")
            .field("generation", &self.generation)
            .field("ip", &self.ip.map(|_| "<redacted>"))
            .field("checked_at_ms", &self.checked_at_ms)
            .finish()
    }
}

impl SystemStatsSubscribe {
    /// Server side: `None` for an oversized or malformed payload.
    pub fn parse(data: &str) -> Option<Self> {
        parse_small(data)
    }

    pub fn message(self) -> serde_json::Result<ClientMessage> {
        Ok(ClientMessage::EndpointControl {
            kind: SYSTEM_STATS_SUBSCRIBE_KIND.into(),
            data: serde_json::to_string(&self)?,
        })
    }
}

impl SystemIpSubscribe {
    /// Server side: `None` for an oversized or malformed payload.
    pub fn parse(data: &str) -> Option<Self> {
        parse_small(data)
    }

    pub fn message(self) -> serde_json::Result<ClientMessage> {
        Ok(ClientMessage::EndpointControl {
            kind: SYSTEM_IP_SUBSCRIBE_KIND.into(),
            data: serde_json::to_string(&self)?,
        })
    }
}

impl SystemStatsUpdate {
    /// Encodes the update, stamped with the server clock and normalized so that
    /// every successful encoding decodes. Fails over [`STATS_UPDATE_MAX_BYTES`].
    pub fn update_message(&self, server_now_ms: u64) -> Result<ServerMessage, String> {
        let mut outbound = self.clone();
        outbound.server_now_ms = Some(server_now_ms);
        outbound.report.normalize();
        let data = serde_json::to_string(&outbound).map_err(|error| error.to_string())?;
        if data.len() > STATS_UPDATE_MAX_BYTES {
            return Err(format!(
                "system stats update is {} bytes, over {STATS_UPDATE_MAX_BYTES}",
                data.len()
            ));
        }
        Ok(ServerMessage::EndpointControl {
            kind: SYSTEM_STATS_UPDATE_KIND.into(),
            data: data.into(),
        })
    }

    /// Client side: `None` for an oversized or malformed update. A decoded
    /// update is normalized and, when it carries the send time, its sample
    /// timestamps are moved onto the client clock and capped at `client_now_ms`.
    pub fn decode(data: &str, client_now_ms: u64) -> Option<Self> {
        if data.len() > STATS_UPDATE_MAX_BYTES || !is_json_object(data) {
            return None;
        }
        let mut update: Self = serde_json::from_str(data).ok()?;
        update.report.normalize();
        let Some(server_now_ms) = update.server_now_ms else {
            return Some(update);
        };
        let offset = i128::from(client_now_ms) - i128::from(server_now_ms);
        let shift = |stamp: u64| -> u64 {
            u64::try_from((i128::from(stamp) + offset).clamp(0, i128::from(client_now_ms)))
                .unwrap_or(0)
        };
        if let Some(host) = &mut update.report.host {
            host.sampled_at_ms = shift(host.sampled_at_ms);
        }
        update.report.panes_sampled_at_ms = update.report.panes_sampled_at_ms.map(shift);
        update.server_now_ms = Some(client_now_ms);
        Some(update)
    }
}

impl SystemIpDocument {
    pub fn update_message(&self) -> Result<ServerMessage, String> {
        let data = serde_json::to_string(self).map_err(|error| error.to_string())?;
        if data.len() > IP_UPDATE_MAX_BYTES {
            return Err(format!(
                "system ip update is {} bytes, over {IP_UPDATE_MAX_BYTES}",
                data.len()
            ));
        }
        Ok(ServerMessage::EndpointControl {
            kind: SYSTEM_IP_UPDATE_KIND.into(),
            data: data.into(),
        })
    }

    /// Client side: `None` for an oversized or malformed document, an address
    /// that does not parse included.
    pub fn decode(data: &str) -> Option<Self> {
        parse_small_with(data, IP_UPDATE_MAX_BYTES)
    }
}

fn parse_small<T: for<'de> Deserialize<'de>>(data: &str) -> Option<T> {
    parse_small_with(data, SUBSCRIBE_MAX_BYTES)
}

fn parse_small_with<T: for<'de> Deserialize<'de>>(data: &str, max_bytes: usize) -> Option<T> {
    if data.len() > max_bytes || !is_json_object(data) {
        return None;
    }
    serde_json::from_str(data).ok()
}

/// A top-level array or scalar never decodes into a struct.
fn is_json_object(data: &str) -> bool {
    data.trim_start().starts_with('{')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system_stats::model::{HostStats, PaneStats};

    fn control(message: ServerMessage) -> (String, String) {
        match message {
            ServerMessage::EndpointControl { kind, data } => (kind, data.to_string()),
            other => panic!("unexpected message {other:?}"),
        }
    }

    #[test]
    fn subscribe_payloads_parse_and_reject_junk() {
        for (data, interest) in [
            (r#"{"interest":"detail"}"#, SystemStatsInterest::Detail),
            (r#"{"interest":"off"}"#, SystemStatsInterest::Off),
            (r#"{"interest":"summary"}"#, SystemStatsInterest::Summary),
            (r#"{"interest":"someday"}"#, SystemStatsInterest::Unknown),
            ("{}", SystemStatsInterest::Summary),
        ] {
            assert_eq!(
                SystemStatsSubscribe::parse(data),
                Some(SystemStatsSubscribe { interest }),
                "{data}"
            );
        }
        assert_eq!(SystemStatsSubscribe::parse("[true]"), None);
        assert_eq!(SystemStatsSubscribe::parse(r#"{"interest":3}"#), None);
        let oversized = format!(r#"{{"pad":"{}"}}"#, "x".repeat(SUBSCRIBE_MAX_BYTES));
        assert_eq!(SystemStatsSubscribe::parse(&oversized), None);
        assert_eq!(
            SystemIpSubscribe::parse("{}"),
            Some(SystemIpSubscribe { subscribed: true })
        );
        assert_eq!(
            SystemIpSubscribe::parse(r#"{"subscribed":false}"#),
            Some(SystemIpSubscribe { subscribed: false })
        );
        assert_eq!(SystemIpSubscribe::parse("null"), None);
    }

    #[test]
    fn subscribe_messages_use_their_own_kinds() {
        let subscribe = SystemStatsSubscribe {
            interest: SystemStatsInterest::Detail,
        };
        match subscribe.message().unwrap() {
            ClientMessage::EndpointControl { kind, data } => {
                assert_eq!(kind, SYSTEM_STATS_SUBSCRIBE_KIND);
                assert_eq!(data, r#"{"interest":"detail"}"#);
            }
            other => panic!("unexpected message {other:?}"),
        }
        match SystemIpSubscribe::default().message().unwrap() {
            ClientMessage::EndpointControl { kind, .. } => {
                assert_eq!(kind, SYSTEM_IP_SUBSCRIBE_KIND)
            }
            other => panic!("unexpected message {other:?}"),
        }
    }

    #[test]
    fn stats_update_round_trips_onto_the_client_clock() {
        let update = SystemStatsUpdate {
            revision: 7,
            server_now_ms: None,
            report: HostStatsReport {
                enabled: true,
                host: Some(HostStats {
                    cpu_percent: Some(140.0),
                    sampled_at_ms: 9_000,
                    ..HostStats::default()
                }),
                panes: vec![PaneStats {
                    pane_id: "p1".into(),
                    ..PaneStats::default()
                }],
                panes_sampled_at_ms: Some(8_000),
                ..HostStatsReport::default()
            },
        };
        let (kind, data) = control(update.update_message(10_000).unwrap());
        assert_eq!(kind, SYSTEM_STATS_UPDATE_KIND);
        let decoded = SystemStatsUpdate::decode(&data, 15_000).unwrap();
        assert_eq!(decoded.revision, 7);
        assert_eq!(decoded.server_now_ms, Some(15_000));
        let host = decoded.report.host.unwrap();
        assert_eq!(host.cpu_percent, Some(100.0));
        assert_eq!(host.sampled_at_ms, 14_000);
        assert_eq!(decoded.report.panes_sampled_at_ms, Some(13_000));
    }

    #[test]
    fn stats_update_clock_shift_needs_a_send_time_and_never_passes_now() {
        let unstamped =
            SystemStatsUpdate::decode(r#"{"report":{"host":{"sampled_at_ms":9000}}}"#, 10_000)
                .unwrap();
        assert_eq!(unstamped.report.host.unwrap().sampled_at_ms, 9_000);
        let future = SystemStatsUpdate::decode(
            r#"{"server_now_ms":1000,"report":{"host":{"sampled_at_ms":5000},"panes_sampled_at_ms":400}}"#,
            10_000,
        )
        .unwrap();
        assert_eq!(future.report.host.unwrap().sampled_at_ms, 10_000);
        assert_eq!(future.report.panes_sampled_at_ms, Some(9_400));
    }

    #[test]
    fn stats_update_rejects_junk_and_oversize() {
        assert!(SystemStatsUpdate::decode("[]", 0).is_none());
        assert!(SystemStatsUpdate::decode(r#"{"revision":"x"}"#, 0).is_none());
        let oversized = format!(r#"{{"pad":"{}"}}"#, "x".repeat(STATS_UPDATE_MAX_BYTES));
        assert!(SystemStatsUpdate::decode(&oversized, 0).is_none());
        assert_eq!(
            SystemStatsUpdate::decode("{}", 5).unwrap().report,
            HostStatsReport::default()
        );
    }

    #[test]
    fn ip_document_round_trips_and_validates_the_address() {
        let document = SystemIpDocument {
            generation: 3,
            ip: Some("203.0.113.7".parse().unwrap()),
            checked_at_ms: Some(1),
        };
        let (kind, data) = control(document.update_message().unwrap());
        assert_eq!(kind, SYSTEM_IP_UPDATE_KIND);
        assert_eq!(SystemIpDocument::decode(&data), Some(document));
        let v6 = SystemIpDocument::decode(r#"{"generation":1,"ip":"2001:db8::1"}"#).unwrap();
        assert_eq!(v6.ip, Some("2001:db8::1".parse().unwrap()));
        assert!(SystemIpDocument::decode(r#"{"ip":"203.0.113.7\u001b[2J"}"#).is_none());
        assert!(SystemIpDocument::decode(r#"{"ip":"example.com"}"#).is_none());
        assert_eq!(
            SystemIpDocument::decode(r#"{"generation":4}"#).unwrap().ip,
            None
        );
    }

    #[test]
    fn ip_document_debug_hides_the_address() {
        let document = SystemIpDocument {
            generation: 1,
            ip: Some("203.0.113.7".parse().unwrap()),
            checked_at_ms: None,
        };
        let text = format!("{document:?}");
        assert!(!text.contains("203.0.113.7"), "{text}");
        assert!(text.contains("<redacted>"), "{text}");
    }
}
