//! Shared system meter figures (spec 0.3.5 §2–§3): whole-machine CPU, RAM and
//! NVIDIA GPU load, plus per-pane CPU and memory. These are runtime facts: the
//! JSON API serves them as `host.stats`, and the client shell receives the same
//! types on the endpoint control lane. The public IP is not here; it is
//! owner-private and lives in `crate::protocol::system_stats`.
//!
//! Compatibility: every field is optional or defaulted, so an older reader
//! ignores what it does not know. [`HostStatsReport::normalize`] bounds every
//! number and list and strips terminal control characters from pane ids before
//! a client draws them.

use serde::{Deserialize, Serialize};

/// Current `HostStatsReport::schema_version`.
pub const HOST_STATS_SCHEMA_VERSION: u32 = 1;
/// Most GPUs a report carries.
pub const MAX_GPUS: usize = 16;
/// Most pane rows a report carries.
pub const MAX_PANES: usize = 1024;
/// Longest pane id kept, in characters.
pub const MAX_PANE_ID_CHARS: usize = 64;

/// Result of `host.stats`. With the meter off it is only `{ "enabled": false }`
/// plus the schema version.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HostStatsReport {
    #[serde(default)]
    pub schema_version: u32,
    /// `[system] enabled` on the answering server.
    #[serde(default)]
    pub enabled: bool,
    /// Latest whole-machine sample; absent until the first one is taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<HostStats>,
    /// The Kelpie server process itself. Detail only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<ServerStats>,
    /// One row per live pane. Detail only; empty until the first pane sample.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub panes: Vec<PaneStats>,
    /// When the pane rows were sampled, Unix epoch milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panes_sampled_at_ms: Option<u64>,
}

/// Whole-machine figures from one sample.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HostStats {
    /// Busy share of all logical CPUs over the last interval, 0–100. One
    /// saturated core of eight reads 12.5. Absent until two samples exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f32>,
    /// Physical memory in use (total minus available).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ram_used_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ram_total_bytes: Option<u64>,
    /// NVIDIA GPUs only; empty when there is none or `nvidia-smi` failed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpus: Vec<GpuStat>,
    /// Unix epoch milliseconds.
    #[serde(default)]
    pub sampled_at_ms: u64,
    /// Sampling interval in effect.
    #[serde(default)]
    pub interval_ms: u64,
}

/// One GPU. Identified by its `nvidia-smi` index, not by hardware id.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GpuStat {
    #[serde(default)]
    pub index: u32,
    /// Busy share, 0–100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utilization_percent: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_used_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_total_bytes: Option<u64>,
}

/// Summed figures of the processes running under one pane. A sample, not an
/// accounting: short-lived work can be missed and shared pages counted twice.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneStats {
    /// Public pane id, as in `pane.list`.
    #[serde(default)]
    pub pane_id: String,
    /// Same denominator as `HostStats::cpu_percent` (all logical CPUs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f32>,
    /// Resident memory (working set on Windows).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rss_bytes: Option<u64>,
    /// Live processes counted.
    #[serde(default)]
    pub processes: u32,
    /// Some processes could not be read, so the figures are a lower bound.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partial: bool,
}

/// The Kelpie server process.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ServerStats {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rss_bytes: Option<u64>,
}

impl HostStatsReport {
    /// The answer while the meter is off.
    pub fn disabled() -> Self {
        Self {
            schema_version: HOST_STATS_SCHEMA_VERSION,
            ..Self::default()
        }
    }

    /// Bounds the report in place: percentages finite and within 0–100 (else
    /// absent), at most [`MAX_GPUS`] GPUs and [`MAX_PANES`] panes, and pane ids
    /// stripped of control and bidi characters; a row whose id is then empty is
    /// dropped. Both ends run it.
    pub fn normalize(&mut self) {
        if let Some(host) = &mut self.host {
            host.cpu_percent = clamp_percent(host.cpu_percent);
            host.gpus.truncate(MAX_GPUS);
            for gpu in &mut host.gpus {
                gpu.utilization_percent = clamp_percent(gpu.utilization_percent);
            }
        }
        if let Some(server) = &mut self.server {
            server.cpu_percent = clamp_percent(server.cpu_percent);
        }
        self.panes.truncate(MAX_PANES);
        self.panes.retain_mut(|pane| {
            pane.cpu_percent = clamp_percent(pane.cpu_percent);
            match crate::protocol::account_usage::sanitize_text(&pane.pane_id, MAX_PANE_ID_CHARS) {
                Some(id) => {
                    pane.pane_id = id;
                    true
                }
                None => false,
            }
        });
    }
}

fn clamp_percent(value: Option<f32>) -> Option<f32> {
    value
        .filter(|value| value.is_finite())
        .map(|value| value.clamp(0.0, 100.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_report_is_minimal() {
        let json = serde_json::to_value(HostStatsReport::disabled()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "schema_version": HOST_STATS_SCHEMA_VERSION, "enabled": false })
        );
    }

    #[test]
    fn empty_object_decodes_with_defaults() {
        let report: HostStatsReport = serde_json::from_str("{}").unwrap();
        assert_eq!(report, HostStatsReport::default());
        let pane: PaneStats = serde_json::from_str("{}").unwrap();
        assert_eq!(pane, PaneStats::default());
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let report: HostStatsReport = serde_json::from_str(
            r#"{"enabled":true,"future":1,"host":{"cpu_percent":5,"future":[1]},
                "panes":[{"pane_id":"p1","future":"x"}]}"#,
        )
        .unwrap();
        assert!(report.enabled);
        assert_eq!(report.host.unwrap().cpu_percent, Some(5.0));
        assert_eq!(report.panes[0].pane_id, "p1");
    }

    #[test]
    fn full_report_round_trips() {
        let report = HostStatsReport {
            schema_version: HOST_STATS_SCHEMA_VERSION,
            enabled: true,
            host: Some(HostStats {
                cpu_percent: Some(12.5),
                ram_used_bytes: Some(8 << 30),
                ram_total_bytes: Some(32 << 30),
                gpus: vec![GpuStat {
                    index: 0,
                    utilization_percent: Some(40.0),
                    memory_used_bytes: Some(1 << 30),
                    memory_total_bytes: Some(8 << 30),
                }],
                sampled_at_ms: 1_000,
                interval_ms: 3_000,
            }),
            server: Some(ServerStats {
                cpu_percent: Some(0.5),
                rss_bytes: Some(50 << 20),
            }),
            panes: vec![PaneStats {
                pane_id: "w1-1".into(),
                cpu_percent: Some(3.0),
                rss_bytes: Some(200 << 20),
                processes: 4,
                partial: true,
            }],
            panes_sampled_at_ms: Some(1_000),
        };
        let json = serde_json::to_string(&report).unwrap();
        assert_eq!(
            serde_json::from_str::<HostStatsReport>(&json).unwrap(),
            report
        );
    }

    #[test]
    fn normalize_bounds_numbers_lists_and_ids() {
        let mut report = HostStatsReport {
            enabled: true,
            host: Some(HostStats {
                cpu_percent: Some(f32::NAN),
                gpus: (0..20)
                    .map(|index| GpuStat {
                        index,
                        utilization_percent: Some(250.0),
                        ..GpuStat::default()
                    })
                    .collect(),
                ..HostStats::default()
            }),
            server: Some(ServerStats {
                cpu_percent: Some(-3.0),
                rss_bytes: None,
            }),
            panes: vec![
                PaneStats {
                    pane_id: "p\u{1b}[31m1\u{202e}".into(),
                    cpu_percent: Some(f32::INFINITY),
                    ..PaneStats::default()
                },
                PaneStats {
                    pane_id: "\u{7}\u{200f}".into(),
                    ..PaneStats::default()
                },
            ],
            ..HostStatsReport::default()
        };
        report.normalize();
        let host = report.host.as_ref().unwrap();
        assert_eq!(host.cpu_percent, None);
        assert_eq!(host.gpus.len(), MAX_GPUS);
        assert!(host
            .gpus
            .iter()
            .all(|gpu| gpu.utilization_percent == Some(100.0)));
        assert_eq!(report.server.as_ref().unwrap().cpu_percent, Some(0.0));
        assert_eq!(report.panes.len(), 1);
        assert_eq!(report.panes[0].pane_id, "p[31m1");
        assert_eq!(report.panes[0].cpu_percent, None);
    }

    #[test]
    fn normalize_caps_pane_rows() {
        let mut report = HostStatsReport {
            panes: (0..MAX_PANES + 5)
                .map(|index| PaneStats {
                    pane_id: format!("p{index}"),
                    ..PaneStats::default()
                })
                .collect(),
            ..HostStatsReport::default()
        };
        report.normalize();
        assert_eq!(report.panes.len(), MAX_PANES);
    }
}
