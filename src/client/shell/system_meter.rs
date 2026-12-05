//! Fork: the system meter in the tab bar (spec 0.3.5 §5, unit S7).
//!
//! Reports and public IP documents arrive per endpoint on the control lane.
//! The meter shows the active endpoint only. Its tiers are rebuilt when a
//! report or IP document arrives, when freshness runs out, or when the
//! active endpoint, palette or `[system] tab_bar` change; a rebuild that
//! changes nothing visible asks for no repaint. Rendering takes what the
//! usage meter leaves of the shared budget and copies the widest tier that
//! fits; the tab strip is re-centred only when the meter's reserved width
//! changes (see `tabs.rs`):
//!
//! `cpu 23%  ram 41%  gpu 12%  203.0.113.7` → without the IP → `c23 r41 g12`
//! → hidden.

use std::net::IpAddr;
use std::time::{Duration, Instant};

use super::usage::{MeterTier, UsageMeter};
use super::*;
use crate::protocol::system_stats::{
    SystemIpDocument, SystemIpSubscribe, SystemStatsInterest, SystemStatsSubscribe,
    SystemStatsUpdate,
};
use crate::system_stats::model::{HostStats, HostStatsReport};

/// A sample older than this many intervals is shown dimmed.
const STALE_INTERVALS: u64 = 3;
/// Amber at or above this busy share, red at or above [`RED_PERCENT`].
const AMBER_PERCENT: i32 = 75;
const RED_PERCENT: i32 = 90;

/// Per-endpoint reports, the active endpoint's IP document and its meter.
#[derive(Default)]
pub(crate) struct SystemStore {
    stats_supported: HashSet<ClientEndpointId>,
    ip_supported: HashSet<ClientEndpointId>,
    reports: HashMap<ClientEndpointId, (u64, HostStatsReport)>,
    /// Only the active endpoint's, and only while the meter is shown.
    ips: HashMap<ClientEndpointId, SystemIpDocument>,
    /// What each connection was last told this client wants.
    sent: HashMap<ClientEndpointId, Wanted>,
    meter: Option<UsageMeter>,
    /// The inputs the meter was built from, besides the clock.
    key: Option<SystemKey>,
    /// When the shown sample turns stale.
    next_tick: Option<Instant>,
}

/// The meter's tiers can hold the owner-private address, so Debug output
/// shows counts only.
impl std::fmt::Debug for SystemStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SystemStore")
            .field("reports", &self.reports.len())
            .field("ips", &self.ips.len())
            .field("meter", &self.meter.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Wanted {
    interest: SystemStatsInterest,
    ip: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct SystemKey {
    endpoint: ClientEndpointId,
    tab_bar: bool,
    /// Settings › system open: it shows the address too.
    panel: bool,
    palette: [ratatui::style::Color; 5],
}

impl SystemStore {
    pub(crate) fn meter(&self) -> Option<&UsageMeter> {
        self.meter.as_ref()
    }

    pub(crate) fn report(&self, endpoint: &ClientEndpointId) -> Option<&HostStatsReport> {
        self.reports.get(endpoint).map(|(_, report)| report)
    }

    pub(crate) fn ip(&self, endpoint: &ClientEndpointId) -> Option<std::net::IpAddr> {
        self.ips.get(endpoint).and_then(|document| document.ip)
    }

    pub(crate) fn stats_supported(&self, endpoint: &ClientEndpointId) -> bool {
        self.stats_supported.contains(endpoint)
    }
}

impl ClientShellState {
    /// What an endpoint offers after its handshake. A (re)connected endpoint
    /// starts over: its server may have restarted with lower revisions and
    /// generations.
    pub(crate) fn set_endpoint_system_supported(
        &mut self,
        endpoint_id: &ClientEndpointId,
        stats: bool,
        ip: bool,
    ) {
        let store = &mut self.system;
        store.reports.remove(endpoint_id);
        store.ips.remove(endpoint_id);
        store.sent.remove(endpoint_id);
        for (supported, set) in [
            (stats, &mut store.stats_supported),
            (ip, &mut store.ip_supported),
        ] {
            if supported {
                set.insert(endpoint_id.clone());
            } else {
                set.remove(endpoint_id);
            }
        }
        if *endpoint_id == self.active_endpoint_id {
            self.rebuild_system_meter();
        }
    }

    /// Stores a report; true when the active endpoint's meter changed.
    pub(crate) fn receive_system_stats(
        &mut self,
        endpoint_id: &ClientEndpointId,
        update: SystemStatsUpdate,
    ) -> bool {
        if !self.system.stats_supported.contains(endpoint_id) {
            return false;
        }
        // Revisions only grow within one connection; a reconnect clears the
        // held report, so a restarted server's lower revisions are taken.
        if self
            .system
            .reports
            .get(endpoint_id)
            .is_some_and(|(revision, _)| *revision > update.revision)
        {
            return false;
        }
        self.system
            .reports
            .insert(endpoint_id.clone(), (update.revision, update.report));
        if *endpoint_id != self.active_endpoint_id {
            return false;
        }
        // An open settings › system shows every figure and pane row.
        self.rebuild_system_meter() | self.system_panel_open()
    }

    /// Stores an IP document unless it is older than the one held; true when
    /// the active endpoint's meter changed.
    pub(crate) fn receive_system_ip(
        &mut self,
        endpoint_id: &ClientEndpointId,
        document: SystemIpDocument,
    ) -> bool {
        // Not shown (meter and panel hidden, or another endpoint active):
        // not kept.
        if !self.system.ip_supported.contains(endpoint_id)
            || !self.system_ip_shown()
            || *endpoint_id != self.active_endpoint_id
        {
            return false;
        }
        if self
            .system
            .ips
            .get(endpoint_id)
            .is_some_and(|held| held.generation > document.generation)
        {
            return false;
        }
        self.system.ips.insert(endpoint_id.clone(), document);
        self.rebuild_system_meter() | self.system_panel_open()
    }

    /// Whether the tab bar must stay visible for the meter, as for usage.
    pub(super) fn system_forces_tab_bar(&self) -> bool {
        self.config.system_tab_bar && self.system.meter.is_some()
    }

    /// Rebuilds when the endpoint, palette or setting changed since the last
    /// build (compose calls this; arrivals and ticks rebuild directly).
    pub(super) fn refresh_system_meter(&mut self) {
        if self.system.key.as_ref() != Some(&self.system_key()) {
            self.rebuild_system_meter();
        }
    }

    /// The address is held while the tab bar meter or settings › system
    /// can show it.
    fn system_ip_shown(&self) -> bool {
        self.config.system_tab_bar || self.system_panel_open()
    }

    /// Freshness ran out: dim the figures.
    pub(crate) fn tick_system_meter(&mut self, now: Instant) -> bool {
        if self.system.next_tick.is_some_and(|due| now >= due) {
            self.system.next_tick = None;
            return self.rebuild_system_meter();
        }
        false
    }

    fn system_key(&self) -> SystemKey {
        let palette = &self.config.palette;
        SystemKey {
            endpoint: self.active_endpoint_id.clone(),
            tab_bar: self.config.system_tab_bar,
            panel: self.system_panel_open(),
            palette: [
                palette.text,
                palette.overlay0,
                palette.peach,
                palette.red,
                palette.panel_bg,
            ],
        }
    }

    /// Builds the active endpoint's meter. True when what the tab bar shows
    /// changed.
    fn rebuild_system_meter(&mut self) -> bool {
        let (now, now_ms) = self.sidebar_clock();
        let key = self.system_key();
        let endpoint = &self.active_endpoint_id;
        // An address is held only while it can be shown: an endpoint switched
        // away from may opt out unseen, and a hidden meter withdrew the feed.
        let shown = self.system_ip_shown();
        self.system.ips.retain(|id, _| shown && id == endpoint);
        let report = self
            .system
            .reports
            .get(endpoint)
            .map(|(_, report)| report)
            .filter(|_| self.config.system_tab_bar);
        let ip = self
            .system
            .ips
            .get(endpoint)
            .and_then(|document| document.ip);
        let meter =
            report.and_then(|report| build_system_meter(report, ip, now_ms, &self.config.palette));
        self.system.next_tick = report
            .and_then(|report| report.host.as_ref())
            .and_then(stale_at_ms)
            .filter(|at| *at > now_ms)
            .map(|at| now + Duration::from_millis(at - now_ms));
        self.system.key = Some(key);
        if meter == self.system.meter {
            return false;
        }
        self.system.meter = meter;
        true
    }

    /// The subscription messages each connection still needs: the figures
    /// while the tab bar shows the meter (the settings panel adds detail in
    /// S8), the IP feed only then too, withdrawn when the meter is hidden.
    /// Compared with what each connection was last sent, so a reload applied
    /// twice (key, then server notice) still reaches the server once. An
    /// inactive surface already gets nothing, so switching endpoints needs
    /// no message here.
    pub(crate) fn system_subscription_changes(&mut self) -> Vec<(ClientEndpointId, ClientMessage)> {
        let shown = self.config.system_tab_bar;
        let nested = self.config.nested_in_pane;
        // Settings › system asks the endpoint it shows for pane detail.
        let panel = self
            .system_panel_open()
            .then(|| self.active_endpoint_id.clone());
        let store = &mut self.system;
        let endpoints = store
            .stats_supported
            .union(&store.ip_supported)
            .cloned()
            .collect::<Vec<_>>();
        let mut messages = Vec::new();
        for endpoint in endpoints {
            let open = panel.as_ref() == Some(&endpoint);
            let wanted = Wanted {
                interest: if !store.stats_supported.contains(&endpoint) {
                    SystemStatsInterest::Off
                } else if open {
                    SystemStatsInterest::Detail
                } else if shown {
                    SystemStatsInterest::Summary
                } else {
                    SystemStatsInterest::Off
                },
                ip: (shown || open) && !nested && store.ip_supported.contains(&endpoint),
            };
            let sent = store.sent.get(&endpoint).copied();
            if store.stats_supported.contains(&endpoint)
                && sent.map(|sent| sent.interest) != Some(wanted.interest)
            {
                if let Ok(message) = (SystemStatsSubscribe {
                    interest: wanted.interest,
                })
                .message()
                {
                    messages.push((endpoint.clone(), message));
                }
            }
            if store.ip_supported.contains(&endpoint)
                && sent.map_or(wanted.ip, |sent| sent.ip != wanted.ip)
            {
                if let Ok(message) = (SystemIpSubscribe {
                    subscribed: wanted.ip,
                })
                .message()
                {
                    messages.push((endpoint.clone(), message));
                }
            }
            store.sent.insert(endpoint, wanted);
        }
        messages
    }
}

/// When a sample stops being fresh, server clock already moved onto ours.
fn stale_at_ms(host: &HostStats) -> Option<u64> {
    (host.interval_ms > 0).then(|| {
        host.sampled_at_ms
            .saturating_add(host.interval_ms.saturating_mul(STALE_INTERVALS))
    })
}

fn rounded(percent: Option<f32>) -> Option<i32> {
    percent
        .filter(|value| value.is_finite())
        .map(|value| value.round().clamp(0.0, 100.0) as i32)
}

fn ram_percent(host: &HostStats) -> Option<i32> {
    let (used, total) = (host.ram_used_bytes?, host.ram_total_bytes?);
    (total > 0).then(|| {
        ((u128::from(used.min(total)) * 100 + u128::from(total) / 2) / u128::from(total)) as i32
    })
}

/// One figure: its long label, short letter and rounded value (`None`
/// while unknown).
struct Figure {
    label: &'static str,
    letter: &'static str,
    value: Option<i32>,
}

/// The tiers for one report, widest first; `None` while there is nothing
/// to show (meter off, or no sample yet).
pub(super) fn build_system_meter(
    report: &HostStatsReport,
    ip: Option<IpAddr>,
    now_ms: u64,
    palette: &Palette,
) -> Option<UsageMeter> {
    if !report.enabled {
        return None;
    }
    let host = report.host.as_ref()?;
    let stale = stale_at_ms(host).is_some_and(|at| at <= now_ms);
    let base = Style::default().bg(palette.panel_bg);
    let label = base.fg(palette.overlay0);
    let dim = base.fg(palette.overlay0).add_modifier(Modifier::DIM);
    let value_style = |value: Option<i32>| match value {
        _ if stale => dim,
        Some(value) if value >= RED_PERCENT => base.fg(palette.red).add_modifier(Modifier::BOLD),
        Some(value) if value >= AMBER_PERCENT => base.fg(palette.peach),
        _ => base.fg(palette.text),
    };
    let mut figures = vec![Figure {
        label: "cpu",
        letter: "c",
        value: rounded(host.cpu_percent),
    }];
    if let Some(ram) = ram_percent(host) {
        figures.push(Figure {
            label: "ram",
            letter: "r",
            value: Some(ram),
        });
    }
    // The busiest GPU stands for all of them.
    let gpu = host
        .gpus
        .iter()
        .filter_map(|gpu| rounded(gpu.utilization_percent))
        .max();
    if gpu.is_some() {
        figures.push(Figure {
            label: "gpu",
            letter: "g",
            value: gpu,
        });
    }
    let text = |value: Option<i32>, suffix: &str| {
        value.map_or_else(|| "…".to_string(), |value| format!("{value}{suffix}"))
    };

    let mut long = MeterTier::default();
    for (index, figure) in figures.iter().enumerate() {
        if index > 0 {
            long.push("  ", base);
        }
        long.push(format!("{} ", figure.label), label);
        long.push(text(figure.value, "%"), value_style(figure.value));
    }
    let mut short = MeterTier::default();
    for (index, figure) in figures.iter().enumerate() {
        if index > 0 {
            short.push(" ", base);
        }
        short.push(figure.letter, label);
        short.push(text(figure.value, ""), value_style(figure.value));
    }
    let mut tiers = Vec::with_capacity(3);
    if let Some(ip) = ip {
        let mut with_ip = long.clone();
        with_ip.push("  ", base);
        with_ip.push(
            ip.to_string(),
            if stale { dim } else { base.fg(palette.text) },
        );
        tiers.push(with_ip);
    }
    tiers.push(long);
    tiers.push(short);
    Some(UsageMeter { tiers })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system_stats::model::GpuStat;

    fn report(cpu: Option<f32>, sampled_at_ms: u64) -> HostStatsReport {
        HostStatsReport {
            enabled: true,
            host: Some(HostStats {
                cpu_percent: cpu,
                ram_used_bytes: Some(41),
                ram_total_bytes: Some(100),
                gpus: vec![
                    GpuStat {
                        index: 0,
                        utilization_percent: Some(12.0),
                        ..GpuStat::default()
                    },
                    GpuStat {
                        index: 1,
                        utilization_percent: Some(3.0),
                        ..GpuStat::default()
                    },
                ],
                sampled_at_ms,
                interval_ms: 3_000,
            }),
            ..HostStatsReport::default()
        }
    }

    fn texts(meter: &UsageMeter) -> Vec<String> {
        meter.tiers.iter().map(MeterTier::text).collect()
    }

    fn palette() -> Palette {
        Palette::catppuccin()
    }

    #[test]
    fn tiers_go_from_ip_to_long_to_short() {
        let meter = build_system_meter(
            &report(Some(23.4), 10_000),
            Some("203.0.113.7".parse().unwrap()),
            10_000,
            &palette(),
        )
        .unwrap();
        assert_eq!(
            texts(&meter),
            [
                "cpu 23%  ram 41%  gpu 12%  203.0.113.7",
                "cpu 23%  ram 41%  gpu 12%",
                "c23 r41 g12",
            ]
        );
        for tier in &meter.tiers {
            assert_eq!(usize::from(tier.width), tier.text().chars().count());
        }
        assert_eq!(
            meter.fit(25).map(MeterTier::text),
            Some("cpu 23%  ram 41%  gpu 12%".into())
        );
        assert_eq!(
            meter.fit(24).map(MeterTier::text),
            Some("c23 r41 g12".into())
        );
        assert!(
            meter.fit(10).is_none(),
            "hidden when even the short tier does not fit"
        );
    }

    #[test]
    fn unknown_cpu_missing_gpu_and_off_meter() {
        let mut first = report(None, 10_000);
        first.host.as_mut().unwrap().gpus.clear();
        let meter = build_system_meter(&first, None, 10_000, &palette()).unwrap();
        assert_eq!(texts(&meter), ["cpu …  ram 41%", "c… r41"]);

        let mut off = report(Some(5.0), 10_000);
        off.enabled = false;
        assert!(build_system_meter(&off, None, 10_000, &palette()).is_none());
        let unsampled = HostStatsReport {
            enabled: true,
            ..HostStatsReport::default()
        };
        assert!(build_system_meter(&unsampled, None, 0, &palette()).is_none());
    }

    #[test]
    fn colours_follow_the_thresholds_and_staleness() {
        let palette = palette();
        let style_of = |cpu: f32, now_ms: u64| {
            let meter =
                build_system_meter(&report(Some(cpu), 10_000), None, now_ms, &palette).unwrap();
            meter.tiers[0].spans[1].1
        };
        assert_eq!(style_of(74.4, 10_000).fg, Some(palette.text));
        assert_eq!(style_of(75.0, 10_000).fg, Some(palette.peach));
        assert_eq!(style_of(89.4, 10_000).fg, Some(palette.peach));
        assert_eq!(style_of(90.0, 10_000).fg, Some(palette.red));
        // Three intervals after the sample, every figure is dimmed.
        let stale = style_of(95.0, 19_000);
        assert_eq!(stale.fg, Some(palette.overlay0));
        assert!(stale.add_modifier.contains(Modifier::DIM));
        assert_eq!(style_of(95.0, 18_999).fg, Some(palette.red));
    }
}
