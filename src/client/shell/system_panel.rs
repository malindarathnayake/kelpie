//! Fork: settings › system (spec 0.3.5 §5, unit S8).
//!
//! Two switches (`[system] enabled`, `[system] public_ip`) written to this
//! machine's config, then the active endpoint's figures: interval, host
//! summary, GPUs, public IP, the Kelpie server row and one row per pane.
//! While the section is open the client asks that endpoint for pane detail
//! (see `system_subscription_changes`); closing it drops back to summary.
//! A remote endpoint is shown read-only: its server reads its own config.

use std::net::IpAddr;

use super::render::put_text;
use super::*;
use crate::cli::host::{bytes, percent};
use crate::system_stats::model::HostStatsReport;

/// What the system section shows; refreshed at compose while it is open.
#[derive(Clone, Default)]
pub(crate) struct SystemPanelState {
    pub(crate) report: Option<HostStatsReport>,
    /// Owner-private; never in Debug output.
    pub(crate) ip: Option<IpAddr>,
    pub(crate) supported: bool,
    /// `Some(label)` when the active endpoint is not this machine.
    pub(crate) remote_label: Option<String>,
    /// This machine's `[system]` values.
    pub(crate) local_enabled: bool,
    pub(crate) local_public_ip: bool,
    pub(crate) local_interval_secs: u64,
    /// Pane id -> label, from the active snapshot.
    pub(crate) pane_labels: HashMap<String, String>,
    /// First detail line shown (PageUp/PageDown).
    pub(crate) scroll: usize,
    /// Largest scroll offset at the last render.
    pub(crate) max_scroll: std::cell::Cell<usize>,
    /// Detail lines shown at the last render (one page).
    pub(crate) page: std::cell::Cell<usize>,
}

impl std::fmt::Debug for SystemPanelState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SystemPanelState")
            .field("report", &self.report.is_some())
            .field("ip", &self.ip.is_some())
            .field("remote", &self.remote_label.is_some())
            .finish_non_exhaustive()
    }
}

impl SystemPanelState {
    /// Switches work only on this machine's server, and only when it has the meter.
    pub(crate) fn can_toggle(&self) -> bool {
        self.remote_label.is_none() && self.supported
    }

    /// The switch rows, in choice order.
    pub(crate) fn switch_rows(&self) -> [String; 2] {
        let on = |value: bool| if value { "on" } else { "off" };
        if self.remote_label.is_some() {
            let enabled = self.report.as_ref().is_some_and(|report| report.enabled);
            return [
                format!("meter      {}", on(enabled)),
                format!(
                    "public ip  {}",
                    if self.ip.is_some() { "shown" } else { "-" }
                ),
            ];
        }
        [
            format!("meter      {}", on(self.local_enabled)),
            format!("public ip  {}", on(self.local_public_ip)),
        ]
    }

    /// Detail lines under the switches, for `width` cells.
    pub(crate) fn detail_lines(&self, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        if !self.supported {
            lines.push("this server has no system meter (older version)".into());
            return lines;
        }
        if self.remote_label.is_none() && self.local_public_ip && !self.local_enabled {
            lines.push("public ip needs the meter on".into());
        }
        let local_off = self.remote_label.is_none() && !self.local_enabled;
        let Some(report) = self.report.as_ref().filter(|report| report.enabled) else {
            lines.push(match (&self.report, self.remote_label.is_some()) {
                // Nothing received yet: the server has not answered.
                (None, _) if !local_off => "waiting for the server…".into(),
                (_, false) => format!(
                    "meter is off on this server (samples every {}s when on)",
                    self.local_interval_secs
                ),
                (_, true) => "meter is off on this server".into(),
            });
            return lines;
        };
        let Some(host) = report.host.as_ref() else {
            lines.push("waiting for the first sample…".into());
            return lines;
        };
        lines.push(format!(
            "every {}s · cpu {} · ram {} / {}",
            (host.interval_ms / 1_000).max(1),
            percent(host.cpu_percent),
            bytes(host.ram_used_bytes),
            bytes(host.ram_total_bytes),
        ));
        if host.gpus.is_empty() {
            lines.push("gpu  none (NVIDIA only)".into());
        }
        for gpu in &host.gpus {
            lines.push(format!(
                "gpu {}  {} · {} / {}",
                gpu.index,
                percent(gpu.utilization_percent),
                bytes(gpu.memory_used_bytes),
                bytes(gpu.memory_total_bytes),
            ));
        }
        if let Some(ip) = self.ip {
            lines.push(format!("public ip  {ip}"));
        }
        if let Some(server) = &report.server {
            lines.push(format!(
                "kelpie server  {} · {}",
                percent(server.cpu_percent),
                bytes(server.rss_bytes)
            ));
        }
        if report.panes.is_empty() {
            lines.push(if report.panes_sampled_at_ms.is_some() {
                "panes: none".into()
            } else {
                "panes: sampling…".into()
            });
            return lines;
        }
        // The label gives way first so cpu and ram stay visible.
        let label_cells = width.saturating_sub(20).clamp(6, 24);
        lines.push(String::new());
        lines.push(format!(
            "{:<label_cells$} {:>7} {:>11}",
            "pane", "cpu", "ram"
        ));
        for pane in &report.panes {
            let label = self
                .pane_labels
                .get(&pane.pane_id)
                .map_or(pane.pane_id.as_str(), String::as_str);
            lines.push(format!(
                "{:<label_cells$} {:>7} {:>11}{}",
                super::usage_panel::ellipsize(label, label_cells),
                percent(pane.cpu_percent),
                bytes(pane.rss_bytes),
                if pane.partial { "  (partial)" } else { "" },
            ));
        }
        lines
    }
}

impl ClientShellState {
    /// Whether settings › system is open (it asks for pane detail).
    pub(super) fn system_panel_open(&self) -> bool {
        matches!(
            self.overlay.as_ref(),
            Some(ClientShellOverlay::Settings(settings))
                if settings.section == ClientSettingsSection::System
        )
    }

    /// Copies the active endpoint's report into an open settings › system view.
    pub(super) fn sync_settings_system(&mut self) {
        if !self.system_panel_open() {
            // Another section: drop the copy (it can hold the address).
            if let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() {
                if settings.system.report.is_some() || settings.system.ip.is_some() {
                    *settings.system = SystemPanelState::default();
                }
            }
            return;
        }
        let endpoint = self.active_endpoint_id.clone();
        let remote_label = (!endpoint.is_local())
            .then(|| self.endpoint_label(&endpoint).to_owned())
            .or_else(|| self.config.direct_remote_target.clone());
        let pane_labels = self
            .snapshot
            .as_deref()
            .map(|snapshot| {
                snapshot
                    .panes
                    .iter()
                    .map(|pane| {
                        let label = pane
                            .label
                            .clone()
                            .or_else(|| {
                                pane.cwd.as_deref().map(|cwd| {
                                    cwd.rsplit(['/', '\\'])
                                        .find(|part| !part.is_empty())
                                        .unwrap_or(cwd)
                                        .to_owned()
                                })
                            })
                            .unwrap_or_else(|| pane.pane_id.clone());
                        (pane.pane_id.clone(), format!("{} {label}", pane.pane_id))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let (scroll, max_scroll, page) = match self.overlay.as_ref() {
            Some(ClientShellOverlay::Settings(settings)) => (
                settings.system.scroll,
                settings.system.max_scroll.get(),
                settings.system.page.get(),
            ),
            _ => (0, 0, 0),
        };
        let state = SystemPanelState {
            report: self.system.report(&endpoint).cloned(),
            ip: self.system.ip(&endpoint),
            supported: self.system.stats_supported(&endpoint),
            remote_label,
            local_enabled: self.config.system_enabled,
            local_public_ip: self.config.system_public_ip,
            local_interval_secs: self.config.system_interval_secs,
            pane_labels,
            scroll,
            max_scroll: std::cell::Cell::new(max_scroll),
            page: std::cell::Cell::new(page),
        };
        if let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() {
            *settings.system = state;
        }
    }

    /// Flips one switch in this machine's config and reloads. Remote: nothing.
    pub(super) fn toggle_system(&mut self, row: usize, outcome: &mut ClientShellInput) {
        outcome.repaint = true;
        self.sync_settings_system();
        let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_ref() else {
            return;
        };
        if !settings.system.can_toggle() {
            return;
        }
        let edit = match row {
            0 => crate::config::ConfigEdit::System(!self.config.system_enabled),
            1 => crate::config::ConfigEdit::SystemPublicIp(!self.config.system_public_ip),
            _ => return,
        };
        // The reload inside the save sets the switches: a rejected [system]
        // section keeps the last good values (and the diagnostic says so),
        // so the panel never claims a value the server did not take.
        if self.save_settings_edit(edit, outcome) {
            self.sync_settings_system();
        }
    }

    /// PageUp/PageDown scroll the detail lines. Returns whether the key was used.
    pub(super) fn route_settings_system_key(
        &mut self,
        key: &crate::input::TerminalKey,
        outcome: &mut ClientShellInput,
    ) -> bool {
        if !self.system_panel_open() || !key.modifiers.is_empty() {
            return false;
        }
        let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() else {
            return false;
        };
        let max = settings.system.max_scroll.get();
        let page = settings.system.page.get().max(1);
        let scroll = &mut settings.system.scroll;
        *scroll = match key.code {
            KeyCode::PageUp => (*scroll).min(max).saturating_sub(page),
            KeyCode::PageDown => (*scroll).saturating_add(page).min(max),
            _ => return false,
        };
        outcome.repaint = true;
        true
    }
}

/// Draws the detail lines below the switches.
pub(super) fn render_system_details(
    buffer: &mut Buffer,
    area: Rect,
    state: &SystemPanelState,
    palette: &Palette,
) {
    let text = Style::default().fg(palette.text).bg(palette.panel_bg);
    let dim = Style::default().fg(palette.overlay1).bg(palette.panel_bg);
    let lines = state.detail_lines(usize::from(area.width));
    state
        .max_scroll
        .set(lines.len().saturating_sub(usize::from(area.height)));
    state.page.set(usize::from(area.height));
    let scroll = state.scroll.min(state.max_scroll.get());
    for (offset, line) in lines.iter().skip(scroll).enumerate() {
        let Ok(offset) = u16::try_from(offset) else {
            break;
        };
        let y = area.y.saturating_add(offset);
        if y >= area.bottom() {
            break;
        }
        let style = if line.starts_with("pane ") && line.ends_with("ram") {
            dim
        } else {
            text
        };
        put_text(buffer, area.x, y, area.width, line, style);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system_stats::model::{GpuStat, HostStats, PaneStats, ServerStats};

    fn report() -> HostStatsReport {
        HostStatsReport {
            enabled: true,
            host: Some(HostStats {
                cpu_percent: Some(14.3),
                ram_used_bytes: Some(8 << 30),
                ram_total_bytes: Some(32 << 30),
                gpus: vec![GpuStat {
                    index: 0,
                    utilization_percent: Some(40.0),
                    memory_used_bytes: Some(1 << 30),
                    memory_total_bytes: Some(8 << 30),
                }],
                sampled_at_ms: 1,
                interval_ms: 3_000,
            }),
            server: Some(ServerStats {
                cpu_percent: Some(0.5),
                rss_bytes: Some(22 << 20),
            }),
            panes: vec![PaneStats {
                pane_id: "w1:p1".into(),
                cpu_percent: Some(10.0),
                rss_bytes: Some(700 << 20),
                processes: 2,
                partial: true,
            }],
            ..HostStatsReport::default()
        }
    }

    #[test]
    fn detail_lines_show_host_gpu_ip_server_and_panes() {
        let state = SystemPanelState {
            report: Some(report()),
            ip: Some("203.0.113.7".parse().unwrap()),
            supported: true,
            local_enabled: true,
            pane_labels: [("w1:p1".to_string(), "w1:p1 repo".to_string())].into(),
            ..SystemPanelState::default()
        };
        let lines = state.detail_lines(80);
        assert_eq!(lines[0], "every 3s · cpu 14.3% · ram 8.0 GiB / 32.0 GiB");
        assert_eq!(lines[1], "gpu 0  40.0% · 1.0 GiB / 8.0 GiB");
        assert_eq!(lines[2], "public ip  203.0.113.7");
        assert_eq!(lines[3], "kelpie server  0.5% · 22.0 MiB");
        assert!(lines[6].starts_with("w1:p1 repo"), "{lines:?}");
        assert!(lines[6].ends_with("700.0 MiB  (partial)"), "{lines:?}");
        assert!(!format!("{state:?}").contains("203.0.113.7"));
        assert_eq!(state.switch_rows(), ["meter      on", "public ip  off"]);
    }

    #[test]
    fn detail_lines_for_off_unsupported_and_remote() {
        let off = SystemPanelState {
            supported: true,
            local_public_ip: true,
            local_interval_secs: 3,
            report: Some(HostStatsReport::disabled()),
            ..SystemPanelState::default()
        };
        assert_eq!(
            off.detail_lines(80),
            [
                "public ip needs the meter on",
                "meter is off on this server (samples every 3s when on)"
            ]
        );
        assert!(off.can_toggle());
        let old = SystemPanelState::default();
        assert_eq!(
            old.detail_lines(80),
            ["this server has no system meter (older version)"]
        );
        assert!(!old.can_toggle());
        let remote = SystemPanelState {
            supported: true,
            remote_label: Some("box".into()),
            report: Some(report()),
            ..SystemPanelState::default()
        };
        assert!(!remote.can_toggle());
        // Narrow: the label shrinks so ram stays on the line.
        let narrow = SystemPanelState {
            supported: true,
            local_enabled: true,
            report: Some(report()),
            ..SystemPanelState::default()
        };
        let row = narrow.detail_lines(40).last().cloned().unwrap();
        assert!(row.contains("700.0 MiB"), "{row}");
        assert!(row.chars().count() <= 40 + "  (partial)".len(), "{row}");
        // Not answered yet vs off vs sampled with no panes.
        let waiting = SystemPanelState {
            supported: true,
            remote_label: Some("box".into()),
            ..SystemPanelState::default()
        };
        assert_eq!(waiting.detail_lines(80), ["waiting for the server…"]);
        let mut empty = report();
        empty.panes.clear();
        empty.panes_sampled_at_ms = Some(1);
        let none = SystemPanelState {
            supported: true,
            local_enabled: true,
            report: Some(empty),
            ..SystemPanelState::default()
        };
        assert_eq!(none.detail_lines(80).last().unwrap(), "panes: none");
        assert_eq!(remote.switch_rows(), ["meter      on", "public ip  -"]);
    }
}
