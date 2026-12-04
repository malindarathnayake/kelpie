//! Fork: settings › usage (spec 0.3.1 §7.3, §15.3–15.5, §15.9; owner
//! answer 7: an on/off toggle with a note that it reads the Claude Code
//! login).
//!
//! The panel is drawn only while it is open, from a copy of the active
//! endpoint's document taken at compose time.

use super::render::{display_width, put_text};
use super::usage::{freshness, glyph, is_reached, short_time, Freshness, MeterTier, Styles};
use super::*;
use crate::config::UsageGlyphs;
use crate::protocol::account_usage::{
    CollectingReason, UsageDocument, UsageForecast, UsageSource, UsageSourceAgent, UsageState,
    UsageStatus, UsageVia, UsageWindow, UsageWindowKind,
};

const MINUTE_MS: u64 = 60_000;
const HOUR_MS: u64 = 60 * MINUTE_MS;
const DAY_MS: u64 = 24 * HOUR_MS;
const LABEL_CELLS: usize = 10;
const BAR_CELLS: usize = 20;
const MIN_BAR_CELLS: usize = 4;
/// Below this many cells the sentence moves under the bar.
const MIN_SENTENCE_CELLS: usize = 30;
/// The sparkline shows only when the sentence keeps this much room.
const SPARK_SENTENCE_CELLS: usize = 40;

pub(super) const TOGGLE_NOTE: &str = "reads Claude Code's login read-only and never refreshes it";

/// What the usage section shows; refreshed at compose while it is open.
#[derive(Clone, Debug, Default)]
pub(crate) struct UsagePanelState {
    pub(crate) scroll: usize,
    pub(crate) document: Option<UsageDocument>,
    pub(crate) supported: bool,
    /// `Some(label)` when the active endpoint is not this machine.
    pub(crate) remote_label: Option<String>,
    /// `[usage] enabled` in this machine's config.
    pub(crate) local_enabled: bool,
    /// This machine's Codex sessions folder, for `no_sessions` (never on the wire).
    pub(crate) codex_sessions: Option<String>,
    pub(crate) glyphs: UsageGlyphs,
    pub(crate) offset_ms: i64,
    /// A toggle written to config whose result the server has not reported yet.
    pub(crate) pending: Option<bool>,
    /// Largest scroll offset at the last render.
    pub(crate) max_scroll: std::cell::Cell<usize>,
}

impl UsagePanelState {
    /// Whether usage is on for the endpoint shown (a pending toggle wins).
    pub(crate) fn enabled(&self) -> bool {
        if let Some(pending) = self.pending {
            return pending;
        }
        match &self.document {
            Some(document) => document.state == UsageState::On,
            None => self.remote_label.is_none() && self.local_enabled,
        }
    }

    /// `t` works only on this machine's server, and only when it reports usage.
    pub(crate) fn can_toggle(&self) -> bool {
        self.remote_label.is_none() && self.supported
    }
}

impl ClientShellState {
    /// Copies the active endpoint's usage into an open settings › usage view.
    pub(super) fn sync_settings_usage(&mut self, now_ms: u64) {
        let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_ref() else {
            return;
        };
        if settings.section != ClientSettingsSection::Usage {
            return;
        }
        let endpoint = self.active_endpoint_id.clone();
        let remote_label = self.usage_remote_label();
        let document = self.usage.document(&endpoint).cloned();
        let supported = self.usage.supported(&endpoint);
        let local_enabled = self.config.usage_enabled;
        let glyphs = self.config.usage_glyphs;
        let codex_sessions = remote_label.is_none().then(|| {
            crate::integration::codex_dir()
                .map(|dir| dir.join("sessions").display().to_string())
                .unwrap_or_else(|_| "~/.codex/sessions".into())
        });
        let offset_ms = super::usage::local_offset_ms(now_ms);
        if let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() {
            let scroll = settings.usage.scroll;
            let max_scroll = settings.usage.max_scroll.get();
            let reported = document
                .as_ref()
                .map(|document| document.state == UsageState::On);
            // The server reported the toggled state (or the view moved elsewhere).
            let pending = settings
                .usage
                .pending
                .filter(|pending| remote_label.is_none() && reported != Some(*pending));
            *settings.usage = UsagePanelState {
                scroll,
                document,
                supported,
                remote_label,
                local_enabled,
                codex_sessions,
                glyphs,
                offset_ms,
                pending,
                max_scroll: std::cell::Cell::new(max_scroll),
            };
        }
    }

    /// `Some(label)` when the server shown is not this machine: another endpoint,
    /// or a direct `kelpie --remote` attach.
    fn usage_remote_label(&self) -> Option<String> {
        let endpoint = &self.active_endpoint_id;
        if !endpoint.is_local() {
            return Some(self.endpoint_label(endpoint).to_owned());
        }
        self.config.direct_remote_target.clone()
    }

    /// `r` refresh, `t` on/off, ↑↓ scroll. Returns whether the key was used.
    pub(super) fn route_settings_usage_key(
        &mut self,
        key: &crate::input::TerminalKey,
        outcome: &mut ClientShellInput,
    ) -> bool {
        use crossterm::event::KeyModifiers;
        let usage_section = matches!(
            self.overlay.as_ref(),
            Some(ClientShellOverlay::Settings(settings))
                if settings.section == ClientSettingsSection::Usage
        );
        if !usage_section || !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
            return false;
        }
        match key.code {
            KeyCode::Char('r') => {
                let endpoint = self.active_endpoint_id.clone();
                if self.usage.supported(&endpoint) {
                    let subscribe =
                        crate::protocol::account_usage::AccountUsageSubscribe { refresh: true };
                    match subscribe.message() {
                        Ok(message) => outcome.requests.push(message),
                        Err(error) => self.set_endpoint_error(error.to_string()),
                    }
                }
                outcome.repaint = true;
                true
            }
            KeyCode::Char('t') => {
                self.toggle_usage(outcome);
                true
            }
            KeyCode::Up
            | KeyCode::Char('k')
            | KeyCode::Down
            | KeyCode::Char('j')
            | KeyCode::PageUp
            | KeyCode::PageDown => {
                if let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() {
                    let max = settings.usage.max_scroll.get();
                    let scroll = &mut settings.usage.scroll;
                    let current = (*scroll).min(max);
                    *scroll = match key.code {
                        KeyCode::Up | KeyCode::Char('k') => current.saturating_sub(1),
                        KeyCode::PageUp => current.saturating_sub(8),
                        KeyCode::PageDown => current.saturating_add(8),
                        _ => current.saturating_add(1),
                    }
                    .min(max);
                }
                outcome.repaint = true;
                true
            }
            _ => false,
        }
    }

    /// Writes `[usage] enabled` to this machine's config and reloads; only
    /// when this machine's server is the one shown and it reports usage (a
    /// remote server reads its own config).
    pub(super) fn toggle_usage(&mut self, outcome: &mut ClientShellInput) {
        outcome.repaint = true;
        let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_ref() else {
            return;
        };
        let current = settings.usage.enabled();
        // Decide from live state, not the copy taken at the last compose.
        if self.usage_remote_label().is_some() || !self.usage.supported(&self.active_endpoint_id) {
            return;
        }
        let enabled = !current;
        if self.save_settings_edit(crate::config::ConfigEdit::Usage(enabled), outcome) {
            self.config.usage_enabled = enabled;
            if let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() {
                settings.usage.pending = Some(enabled);
            }
        }
    }
}

/// `{T_long}`: same day `HH:MM`, within 6 days `Ddd HH:MM`, else `MM-DD HH:MM`.
pub(super) fn long_time(at_ms: u64, now_ms: u64, offset_ms: i64) -> String {
    let local = |ms: u64| {
        i64::try_from(ms)
            .unwrap_or(i64::MAX)
            .saturating_add(offset_ms)
    };
    let (at, now) = (local(at_ms), local(now_ms));
    let day_ms = DAY_MS as i64;
    let (day, today) = (at.div_euclid(day_ms), now.div_euclid(day_ms));
    let minutes = at.rem_euclid(day_ms) / MINUTE_MS as i64;
    let clock = format!("{:02}:{:02}", minutes / 60, minutes % 60);
    if day == today {
        clock
    } else if day > today && day - today <= 6 {
        format!("{} {clock}", short_time(at_ms, now_ms, offset_ms))
    } else {
        let (month, date) = month_day(day);
        format!("{month:02}-{date:02} {clock}")
    }
}

/// Month and day of a day number since 1970-01-01 (civil calendar).
fn month_day(days: i64) -> (i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (month, day)
}

/// §15.9 panel durations: `{m}m`, `{h}h{m}m` under 3 h, then rounded hours,
/// `{d}d {h}h` from a day.
pub(super) fn panel_duration(ms: u64) -> String {
    let minutes = (ms + MINUTE_MS / 2) / MINUTE_MS;
    if ms < HOUR_MS {
        format!("{minutes}m")
    } else if ms < 3 * HOUR_MS {
        match minutes % 60 {
            0 => format!("{}h", minutes / 60),
            m => format!("{}h{m}m", minutes / 60),
        }
    } else {
        let hours = (ms + HOUR_MS / 2) / HOUR_MS;
        if hours >= 24 {
            format!("{}d {}h", hours / 24, hours % 24)
        } else {
            format!("{hours}h")
        }
    }
}

fn panel_label(window: &UsageWindow) -> String {
    match window.id.as_str() {
        "5h" => "5-hour".into(),
        "wk" => "weekly".into(),
        "fable" => "Fable wk".into(),
        _ if window.panel_only => window.label.clone(),
        _ => super::usage::window_label(window),
    }
}

fn rate_text(value: f64) -> String {
    if value >= 10.0 {
        format!("{}", value.floor() as i64)
    } else {
        format!("{:.1}", (value * 10.0).floor() / 10.0)
    }
}

fn agent_name(agent: UsageSourceAgent) -> &'static str {
    match agent {
        UsageSourceAgent::Claude => "Claude",
        UsageSourceAgent::Codex => "Codex",
        UsageSourceAgent::Agy => "agy",
        UsageSourceAgent::Unknown => "?",
    }
}

fn age_text(ms: u64) -> String {
    super::usage_sidebar::age(ms)
}

fn status_text(source: &UsageSource, state: &UsagePanelState, now_ms: u64) -> String {
    let next = || {
        source
            .next_check_at_ms
            .map(|at| long_time(at, now_ms, state.offset_ms))
            .unwrap_or_else(|| "later".into())
    };
    let detail = source.detail.as_deref().unwrap_or("unknown");
    let since = |at: Option<u64>| at.map(|at| age_text(now_ms.saturating_sub(at)));
    if source.inactive {
        let last = match since(source.observed_at_ms) {
            Some(age) => format!("last reading {age}"),
            None => "no reading yet".into(),
        };
        return format!("not running in Kelpie · not checked · {last}");
    }
    let text = status_only(source, state, &next, detail, &since);
    if super::usage_sidebar::collects(source.status) {
        let newest_window = source.windows.iter().map(|w| w.observed_at_ms).max();
        let last = match since(newest_window.or(source.observed_at_ms)) {
            Some(age) => format!("last reading {age}"),
            None => "no reading yet".into(),
        };
        return format!("{text} · {last}");
    }
    text
}

fn status_only(
    source: &UsageSource,
    state: &UsagePanelState,
    next: &dyn Fn() -> String,
    detail: &str,
    since: &dyn Fn(Option<u64>) -> Option<String>,
) -> String {
    match source.status {
        UsageStatus::Ok if source.agent == UsageSourceAgent::Codex => format!(
            "from last session {}",
            since(source.observed_at_ms).unwrap_or_else(|| "unknown".into())
        ),
        UsageStatus::Ok if source.via == Some(UsageVia::Saved) => format!(
            "from Claude Code's last usage check, {}",
            since(source.observed_at_ms).unwrap_or_else(|| "unknown".into())
        ),
        UsageStatus::Ok if source.via == Some(UsageVia::Statusline) => format!(
            "from the Claude Code statusline cache, {}",
            since(source.observed_at_ms).unwrap_or_else(|| "unknown".into())
        ),
        UsageStatus::Ok => format!(
            "updated {}",
            since(source.checked_at_ms).unwrap_or_else(|| "unknown".into())
        ),
        UsageStatus::Checking => "checking...".into(),
        UsageStatus::NotSignedIn => match since(source.observed_at_ms) {
            Some(age) => format!(
                "not signed in · last reading {age} · sign in with Claude Code on this machine"
            ),
            None => "not signed in · sign in with Claude Code on this machine".into(),
        },
        UsageStatus::LoginExpired => match since(source.observed_at_ms) {
            Some(age) => {
                format!("login expired · open Claude Code to refresh it (last reading {age})")
            }
            None => "login expired · open Claude Code to refresh it".into(),
        },
        UsageStatus::AuthRejected => format!("login rejected ({detail}) · open Claude Code"),
        UsageStatus::KeychainDenied => {
            "macOS Keychain denied or locked · unlock it or allow Kelpie".into()
        }
        UsageStatus::RateLimited => format!(
            "check paused · next try {} · Claude's usage service asked Kelpie to wait; your plan is not affected",
            next()
        ),
        UsageStatus::Unavailable => {
            format!("usage service unavailable ({detail}) · next try {}", next())
        }
        UsageStatus::Offline => format!("offline · next try {}", next()),
        UsageStatus::FormatChanged => "usage format not recognised · Kelpie needs an update".into(),
        UsageStatus::NoSessions => format!(
            "no Codex sessions found in {}",
            state
                .codex_sessions
                .as_deref()
                .unwrap_or("{CODEX_HOME or ~/.codex}/sessions")
        ),
        UsageStatus::NotInstalled => "agy not found on PATH".into(),
        UsageStatus::SpentTokens => "agy /usage started a model turn, so Kelpie turned the agy source off; reload config to retry".into(),
        UsageStatus::Error | UsageStatus::Unknown => format!("could not read usage ({detail})"),
    }
}

fn sentence(
    source: &UsageSource,
    window: &UsageWindow,
    fresh: Freshness,
    now_ms: u64,
    offset_ms: i64,
) -> String {
    let t_long = |at: u64| long_time(at, now_ms, offset_ms);
    let reset = t_long(window.resets_at_ms);
    match fresh {
        Freshness::Expired if source.agent == UsageSourceAgent::Codex => {
            return format!("reset at {reset}; no Codex turn since");
        }
        Freshness::Expired => return format!("reset at {reset}; waiting for a new reading"),
        Freshness::Stale => {
            let age = age_text(now_ms.saturating_sub(window.observed_at_ms));
            return format!("last reading {age}; no forecast · resets {reset}");
        }
        Freshness::Fresh => {}
    }
    if is_reached(window) {
        let left = panel_duration(window.resets_at_ms.saturating_sub(now_ms));
        return format!("limit reached, resets {reset} (in {left})");
    }
    let budget = window
        .budget_per_day
        .filter(|_| window.surge.is_none())
        .map(rate_text);
    match window.forecast {
        UsageForecast::Hit { at_ms, .. } if window.capped_by.is_some() => {
            match window.own_percent_at_reset {
                Some(own) => format!(
                    "on pace for {own}% of its own limit, but the weekly limit runs out first ({})",
                    t_long(at_ms)
                ),
                None => format!(
                    "the weekly limit runs out first ({}), before this window's own limit",
                    t_long(at_ms)
                ),
            }
        }
        UsageForecast::Hit { at_ms, early_ms } => {
            let mut text = format!(
                "hits 100% at {}, {} before reset ({reset})",
                t_long(at_ms),
                panel_duration(early_ms)
            );
            if let Some(budget) = budget {
                text.push_str(&format!(" · {budget}% a day would last"));
            }
            text
        }
        UsageForecast::OnPace { percent_at_reset } => {
            let mut text = format!("on pace for {percent_at_reset}% at reset ({reset})");
            if let Some(budget) = budget {
                text.push_str(&format!(" · up to {budget}% a day would last"));
            }
            text
        }
        UsageForecast::Collecting { reason } => match reason {
            CollectingReason::EarlyWindow if window.kind == UsageWindowKind::Session => {
                format!("collecting, forecast after 15m of the window · resets {reset}")
            }
            CollectingReason::EarlyWindow => {
                format!("collecting, forecast once 1% is used · resets {reset}")
            }
            CollectingReason::MovingReset => {
                format!("reset time keeps moving; no forecast · resets {reset}")
            }
            _ => format!("collecting more readings · resets {reset}"),
        },
        _ => format!("resets {reset}"),
    }
}

/// Text cut to `cells` terminal cells, ending in `…` when cut.
pub(super) fn ellipsize(text: &str, cells: usize) -> String {
    if display_width(text) as usize <= cells {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let width = display_width(ch.encode_utf8(&mut [0; 4])) as usize;
        if used + width + 1 > cells {
            break;
        }
        out.push(ch);
        used += width;
    }
    if cells > 0 {
        out.push('…');
    }
    out
}

/// Text cut at a character boundary and padded to exactly `cells` cells.
fn fit_cells(text: &str, cells: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let width = display_width(ch.encode_utf8(&mut [0; 4])) as usize;
        if used + width > cells {
            break;
        }
        out.push(ch);
        used += width;
    }
    out.push_str(&" ".repeat(cells - used));
    out
}

/// Extra lines under a window: surge, even pace, first day (§15.3–15.4).
fn detail_lines(
    window: &UsageWindow,
    fresh: Freshness,
    now_ms: u64,
    offset_ms: i64,
) -> Vec<String> {
    if fresh != Freshness::Fresh || is_reached(window) {
        return Vec::new();
    }
    let mut out = Vec::new();
    if let Some(surge) = window.surge {
        out.push(format!(
            "last hour {}%/h, runs out {} at that rate",
            super::usage_sidebar::rate_text(surge.per_hour),
            long_time(surge.at_ms, now_ms, offset_ms)
        ));
    }
    if window.first_day {
        out.push(format!(
            "{}% so far, counted as a whole day's use.",
            window.used_percent.round() as i64
        ));
    }
    match window.even_diff {
        Some(diff) if diff.abs() <= 1 => out.push("on pace".into()),
        Some(diff) if diff > 0 => out.push(format!("{diff} points over pace")),
        Some(diff) => out.push(format!("{} under pace", -diff)),
        None => {}
    }
    out
}

fn window_line(
    source: &UsageSource,
    window: &UsageWindow,
    width: usize,
    state: &UsagePanelState,
    now_ms: u64,
    styles: &Styles,
    palette: &Palette,
) -> Vec<MeterTier> {
    let fresh = freshness(source, window, now_ms);
    let used = window.used_percent.clamp(0.0, 100.0);
    // Indent, label, percent field and the two-cell gap before the sentence.
    let fixed = 3 + LABEL_CELLS + 5 + 2;
    let bar_cells = width
        .saturating_sub(fixed + MIN_SENTENCE_CELLS)
        .clamp(MIN_BAR_CELLS, BAR_CELLS);
    let filled = if fresh == Freshness::Expired {
        0
    } else {
        (((used / 100.0) * bar_cells as f64).round() as usize).min(bar_cells)
    };
    let tone = styles.percent(used, fresh);
    let mut line = MeterTier::default();
    line.push(
        format!("   {}", fit_cells(&panel_label(window), LABEL_CELLS)),
        styles.plain,
    );
    line.push(
        "█".repeat(filled),
        if fresh == Freshness::Fresh {
            tone
        } else {
            styles.dim
        },
    );
    line.push(
        "░".repeat(bar_cells - filled),
        Style::default().fg(palette.surface1).bg(palette.panel_bg),
    );
    let percent = match fresh {
        Freshness::Expired => "--".to_string(),
        Freshness::Stale => format!("~{}%", used.round() as i64),
        Freshness::Fresh => format!("{}%", used.round() as i64),
    };
    line.push(format!(" {percent:>4}"), tone);
    let mut prefix = fixed - 2 + bar_cells;
    // §6.4: session 20 cells (5 h), weekly 28 (7 d), only where it fits.
    let spark_cells = if window.kind == UsageWindowKind::Weekly {
        28
    } else {
        20
    };
    if width >= prefix + 2 + spark_cells + 2 + SPARK_SENTENCE_CELLS {
        line.push("  ", styles.plain);
        line.push(
            super::usage_sidebar::spark_text(&window.spark, spark_cells, state.glyphs),
            styles.plain,
        );
        prefix += 2 + spark_cells;
    }
    let text = sentence(source, window, fresh, now_ms, state.offset_ms);
    let room = width.saturating_sub(prefix + 2);
    let mut lines = Vec::new();
    let indent = if room >= MIN_SENTENCE_CELLS {
        line.push("  ", styles.plain);
        line.push(ellipsize(&text, room), styles.plain);
        lines.push(line);
        prefix + 2
    } else {
        // Narrow panel: the sentence wraps under the bar.
        lines.push(line);
        for piece in wrap(&text, width.saturating_sub(5).max(10)) {
            let mut next = MeterTier::default();
            next.push(format!("     {piece}"), styles.plain);
            lines.push(next);
        }
        5
    };
    for extra in detail_lines(window, fresh, now_ms, state.offset_ms) {
        let mut line = MeterTier::default();
        line.push(" ".repeat(indent), styles.plain);
        line.push(ellipsize(&extra, width.saturating_sub(indent)), styles.dim);
        lines.push(line);
    }
    lines
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in text.split(' ') {
        let candidate = if current.is_empty() {
            word.len()
        } else {
            display_width(&current) as usize + 1 + display_width(word) as usize
        };
        if candidate > width && !current.is_empty() {
            lines.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// Header line (toggle) and body lines for content width `width`.
pub(super) fn panel_lines(
    state: &UsagePanelState,
    width: usize,
    now_ms: u64,
    palette: &Palette,
) -> (MeterTier, Vec<MeterTier>) {
    let styles = Styles::new(palette);
    let bold = Style::default()
        .fg(palette.text)
        .bg(palette.panel_bg)
        .add_modifier(Modifier::BOLD);
    let mut header = MeterTier::default();
    match &state.remote_label {
        Some(label) => header.push(format!(" usage on {label}"), bold),
        None => header.push(" usage meter ", bold),
    }
    let on = state.enabled();
    header.push(
        if on { " on " } else { " off " },
        if on {
            Style::default()
                .fg(palette.accent_foreground())
                .bg(palette.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            styles.plain
        },
    );
    if state.can_toggle() {
        header.push(
            format!(
                "  t turns it {}; {TOGGLE_NOTE}",
                if on { "off" } else { "on" }
            ),
            styles.dim,
        );
    }

    let mut body = Vec::new();
    let text_line = |text: String, style: Style, body: &mut Vec<MeterTier>| {
        // One-cell indent on every wrapped line.
        for piece in wrap(text.trim_start(), width.max(20).saturating_sub(1)) {
            let mut line = MeterTier::default();
            line.push(format!(" {piece}"), style);
            body.push(line);
        }
    };
    if !state.supported {
        text_line(
            " this server does not report usage (needs Kelpie 0.3.1 or later)".into(),
            styles.plain,
            &mut body,
        );
        return (header, body);
    }
    let document = match &state.document {
        Some(document) if document.state == UsageState::On => document,
        None if state.enabled() => {
            text_line(
                " waiting for the server's first reading".into(),
                styles.plain,
                &mut body,
            );
            return (header, body);
        }
        _ => {
            text_line(
                " usage meter is off. Set [usage] enabled = true in config.toml, then prefix+shift+r. It reads Claude Code's login read-only and never refreshes it.".into(),
                styles.plain,
                &mut body,
            );
            return (header, body);
        }
    };
    for agent in [
        UsageSourceAgent::Claude,
        UsageSourceAgent::Codex,
        UsageSourceAgent::Agy,
    ] {
        let sources: Vec<&UsageSource> = document
            .sources
            .iter()
            .filter(|source| source.agent == agent)
            .collect();
        for source in &sources {
            // A source that is not checked always gets its heading.
            let unused = agent == UsageSourceAgent::Agy
                && source.windows.is_empty()
                && source.scope.is_some()
                && source.status == UsageStatus::Ok
                && !source.inactive;
            if unused {
                continue;
            }
            let mut head = MeterTier::default();
            let name = match &source.scope {
                Some(scope) => format!("{} · {scope}", agent_name(agent)),
                None => agent_name(agent).to_string(),
            };
            head.push(format!(" {} {name}  ", glyph(agent, state.glyphs)), bold);
            head.push(status_text(source, state, now_ms), styles.dim);
            body.push(head);
            let mut windows: Vec<&UsageWindow> = source.windows.iter().collect();
            let order = |w: &UsageWindow| match w.id.as_str() {
                "5h" => 0,
                "wk" => 1,
                "fable" => 2,
                _ if w.panel_only => 4,
                _ => 3,
            };
            windows.sort_by_key(|w| order(w));
            for window in windows {
                body.extend(window_line(
                    source, window, width, state, now_ms, &styles, palette,
                ));
            }
        }
        if agent == UsageSourceAgent::Agy {
            for source in sources.iter().filter(|s| {
                s.windows.is_empty()
                    && s.scope.is_some()
                    && s.status == UsageStatus::Ok
                    && !s.inactive
            }) {
                let mut line = MeterTier::default();
                line.push(
                    format!("   {}: not used", source.scope.as_deref().unwrap_or("")),
                    styles.dim,
                );
                body.push(line);
            }
        }
    }
    body.push(MeterTier::default());
    text_line(
        "Claude: the statusline cache or Claude Code's last usage check when fresh, else the plan usage endpoint, rarely (usage.poll_interval_secs). Codex: its session logs. agy: agy /usage (free, no quota). Collected by the server, shown only in your Kelpie windows.".into(),
        styles.dim,
        &mut body,
    );
    text_line(
        "↗ hits limit before reset · → on pace at reset · ! limit reached · ~ stale. Fable % is as Claude reports it; whether it is a share of the Fable cap is unverified.".into(),
        styles.dim,
        &mut body,
    );
    if state.remote_label.is_some() {
        text_line(
            "Times of day for weekly pace use that machine's time zone.".into(),
            styles.dim,
            &mut body,
        );
    }
    (header, body)
}

/// Popup size for the usage section: wide enough for the sentence column,
/// tall enough for the lines (within the screen).
pub(super) fn popup_size(
    area: Rect,
    state: &UsagePanelState,
    now_ms: u64,
    palette: &Palette,
) -> (u16, u16) {
    let width = area
        .width
        .saturating_sub(4)
        .clamp(settings_min_width().min(124), 124)
        // The popup never outgrows the screen, so wrap for what is drawn.
        .min(area.width.saturating_sub(4).max(20));
    let content = usize::from(width.saturating_sub(4));
    let (_, body) = panel_lines(state, content, now_ms, palette);
    let height = u16::try_from(body.len())
        .unwrap_or(u16::MAX)
        .saturating_add(11)
        .clamp(14, area.height.saturating_sub(2).max(14));
    (width, height)
}

/// Draws the spans left to right; empty spans are skipped, not the end.
fn draw(buffer: &mut Buffer, rect: Rect, y: u16, line: &MeterTier) -> Vec<(u16, u16)> {
    let mut x = rect.x;
    let mut placed = Vec::with_capacity(line.spans.len());
    for (text, style) in &line.spans {
        if x >= rect.right() {
            break;
        }
        let width = display_width(text).min(rect.right() - x);
        placed.push((x, width));
        if width == 0 {
            continue;
        }
        put_text(buffer, x, y, width, text, *style);
        x = x.saturating_add(width);
    }
    placed
}

pub(super) fn render_usage_section(
    buffer: &mut Buffer,
    content: Rect,
    hint: Rect,
    state: &UsagePanelState,
    now_ms: u64,
    palette: &Palette,
) -> Option<Rect> {
    if content.is_empty() {
        return None;
    }
    let (header, body) = panel_lines(state, usize::from(content.width), now_ms, palette);
    let placed = draw(buffer, content, content.y, &header);
    // The on/off pill is the header's second span.
    let toggle = placed
        .get(1)
        .filter(|(_, width)| *width > 0 && state.can_toggle())
        .map(|(x, width)| Rect::new(*x, content.y, *width, 1));
    if content.height > 1 {
        put_text(
            buffer,
            content.x,
            content.y + 1,
            content.width,
            &"─".repeat(usize::from(content.width)),
            Style::default().fg(palette.surface0).bg(palette.panel_bg),
        );
    }
    let visible = usize::from(content.height.saturating_sub(2));
    state.max_scroll.set(body.len().saturating_sub(visible));
    let scroll = state.scroll.min(state.max_scroll.get());
    for (offset, line) in body.iter().skip(scroll).take(visible).enumerate() {
        let y = content.y + 2 + u16::try_from(offset).unwrap_or(u16::MAX);
        draw(buffer, content, y, line);
    }
    let hint_text = if !state.can_toggle() {
        " r check now  ↑↓ scroll  tab section"
    } else {
        " r check now  t on/off  ↑↓ scroll  tab section"
    };
    put_text(
        buffer,
        hint.x,
        hint.y,
        hint.width,
        hint_text,
        Style::default().fg(palette.overlay1).bg(palette.panel_bg),
    );
    toggle
}

/// Popup width that shows every section tab (and the integrations badge)
/// on one row: the tab labels, a gap after each, and the border.
pub(super) fn settings_min_width() -> u16 {
    let tabs: u16 = ClientSettingsSection::ALL
        .iter()
        .map(|section| display_width(&format!(" {} ", section.label())).saturating_add(1))
        .sum();
    // The badge adds "● " to one tab; the border and padding take 4 cells.
    tabs.saturating_add(2).saturating_add(4).max(76)
}
