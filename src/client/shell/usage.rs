//! Fork: account usage store and tab bar meter (spec 0.3.1 §3 client side,
//! §7, §7.1; owner answers 2, 4, 5, 6).
//!
//! Documents arrive on the private endpoint lane. The meter's four tiers are
//! built when a document arrives, at a minute tick or when the glyphs, theme
//! or active endpoint change; rendering only measures the budget and copies
//! the first tier that fits.

use std::time::{Duration, Instant};

use super::render::display_width;
use super::*;
use crate::config::UsageGlyphs;
use crate::protocol::account_usage::{
    UsageDocument, UsageForecast, UsageSource, UsageSourceAgent, UsageState, UsageStatus,
    UsageWindow, UsageWindowKind,
};

/// Narrow terminals get no meter (owner answer 6).
pub(super) const METER_MIN_COLS: u16 = 65;
const MINUTE_MS: u64 = 60_000;
const HOUR_MS: u64 = 60 * MINUTE_MS;
const DAY_MS: u64 = 24 * HOUR_MS;

/// One prepared tier: styled spans and their display width.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct MeterTier {
    pub(crate) spans: Vec<(String, Style)>,
    pub(crate) width: u16,
}

impl MeterTier {
    pub(super) fn push(&mut self, text: impl Into<String>, style: Style) {
        let text = text.into();
        self.width = self.width.saturating_add(display_width(&text));
        self.spans.push((text, style));
    }

    fn extend(&mut self, other: &MeterTier) {
        for (text, style) in &other.spans {
            self.push(text.clone(), *style);
        }
    }

    fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    /// Plain text, for tests.
    #[cfg(test)]
    pub(crate) fn text(&self) -> String {
        self.spans.iter().map(|(text, _)| text.as_str()).collect()
    }
}

/// Tiers 1–4, widest first.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct UsageMeter {
    pub(crate) tiers: Vec<MeterTier>,
}

impl UsageMeter {
    /// The first tier whose width fits `budget`.
    pub(crate) fn fit(&self, budget: u16) -> Option<&MeterTier> {
        self.tiers.iter().find(|tier| tier.width <= budget)
    }
}

#[derive(Clone, Debug, PartialEq)]
struct MeterKey {
    endpoint: ClientEndpointId,
    revision: u64,
    minute: u64,
    glyphs: UsageGlyphs,
    tab_bar: bool,
    sidebar_width: u16,
    palette: [ratatui::style::Color; 9],
}

/// Per-endpoint documents plus the active endpoint's prepared meter.
#[derive(Debug, Default)]
pub(crate) struct UsageStore {
    supported: HashSet<ClientEndpointId>,
    documents: HashMap<ClientEndpointId, UsageDocument>,
    meter: Option<UsageMeter>,
    sidebar: Option<super::usage_sidebar::UsageSidebar>,
    key: Option<MeterKey>,
    next_tick: Option<Instant>,
}

impl UsageStore {
    pub(crate) fn document(&self, endpoint: &ClientEndpointId) -> Option<&UsageDocument> {
        self.documents.get(endpoint)
    }

    pub(crate) fn supported(&self, endpoint: &ClientEndpointId) -> bool {
        self.supported.contains(endpoint)
    }

    pub(crate) fn meter(&self) -> Option<&UsageMeter> {
        self.meter.as_ref()
    }

    pub(crate) fn sidebar(&self) -> Option<&super::usage_sidebar::UsageSidebar> {
        self.sidebar.as_ref()
    }
}

impl ClientShellState {
    pub(crate) fn set_endpoint_account_usage_supported(
        &mut self,
        endpoint_id: &ClientEndpointId,
        supported: bool,
    ) {
        if supported {
            self.usage.supported.insert(endpoint_id.clone());
        } else {
            self.usage.supported.remove(endpoint_id);
            self.usage.documents.remove(endpoint_id);
            self.usage.key = None;
        }
    }

    /// Stores a document; true when the active endpoint's view changed.
    pub(crate) fn receive_account_usage(
        &mut self,
        endpoint_id: &ClientEndpointId,
        document: UsageDocument,
    ) -> bool {
        if !self.usage.supported.contains(endpoint_id) {
            return false;
        }
        // One ordered stream per endpoint: the newest arrival wins, so a
        // restarted server with a lower revision is still taken.
        self.usage.documents.insert(endpoint_id.clone(), document);
        let active = *endpoint_id == self.active_endpoint_id;
        if active {
            self.usage.key = None;
            // A meter appearing narrows the tab strip.
            self.reveal_focused_tab = true;
        }
        active
    }

    /// Whether the tab bar must stay visible for the meter (D13, owner answer 4).
    pub(super) fn usage_forces_tab_bar(&self) -> bool {
        self.config.usage_tab_bar
            && self
                .usage
                .documents
                .get(&self.active_endpoint_id)
                .is_some_and(|document| document.state == UsageState::On)
    }

    /// Rebuilds the meter when its inputs changed; cheap when they did not.
    /// Nothing to show or clear: compose can skip the usage work.
    pub(super) fn usage_idle(&self) -> bool {
        self.usage.key.is_none()
            && self.usage.meter.is_none()
            && self.usage.sidebar.is_none()
            && !self.usage.documents.contains_key(&self.active_endpoint_id)
    }

    pub(super) fn refresh_usage_meter(&mut self, sidebar_width: u16) {
        let (now, now_ms) = self.sidebar_clock();
        let document = self.usage.documents.get(&self.active_endpoint_id);
        let palette = &self.config.palette;
        let key = document.map(|document| MeterKey {
            endpoint: self.active_endpoint_id.clone(),
            revision: document.revision,
            minute: now_ms / MINUTE_MS,
            glyphs: self.config.usage_glyphs,
            tab_bar: self.config.usage_tab_bar,
            sidebar_width,
            palette: [
                palette.text,
                palette.overlay0,
                palette.peach,
                palette.red,
                palette.surface_dim,
                palette.panel_bg,
                palette.overlay1,
                palette.surface1,
                palette.sidebar_bg,
            ],
        });
        if key.is_some() && key == self.usage.key {
            return;
        }
        self.usage.meter = document
            .filter(|_| self.config.usage_tab_bar)
            .and_then(|document| {
                build_meter(
                    document,
                    now_ms,
                    local_offset_ms(now_ms),
                    self.config.usage_glyphs,
                    palette,
                )
            });
        self.usage.sidebar = document.and_then(|document| {
            // The sidebar border and a possible scrollbar column.
            super::usage_sidebar::build_sidebar(
                document,
                sidebar_width.saturating_sub(2),
                now_ms,
                local_offset_ms(now_ms),
                self.config.usage_glyphs,
                palette,
            )
        });
        let change = document.and_then(|document| next_change_ms(document, now_ms));
        self.usage.next_tick =
            (self.usage.meter.is_some() || self.usage.sidebar.is_some()).then(|| {
                let minute = MINUTE_MS - now_ms % MINUTE_MS;
                let until = change.map_or(minute, |at| (at - now_ms).min(minute));
                now + Duration::from_millis(until)
            });
        self.usage.key = key;
    }

    /// Minute tick: ages, stale marks and expiry change with time.
    pub(crate) fn tick_usage(&mut self, now: Instant) -> bool {
        if self.usage.next_tick.is_some_and(|due| now >= due) {
            self.usage.next_tick = None;
            self.usage.key = None;
            return true;
        }
        false
    }
}

pub(super) fn local_offset_ms(now_ms: u64) -> i64 {
    let secs = i64::try_from(now_ms / 1000).unwrap_or(i64::MAX);
    crate::platform::local_offset_secs_at(secs).map_or(0, |offset| offset.saturating_mul(1000))
}

pub(super) fn glyph(agent: UsageSourceAgent, glyphs: UsageGlyphs) -> &'static str {
    match (agent, glyphs) {
        (UsageSourceAgent::Claude, UsageGlyphs::Unicode) => "✻",
        (UsageSourceAgent::Codex, UsageGlyphs::Unicode) => "⌬",
        (UsageSourceAgent::Agy, UsageGlyphs::Unicode) => "↥",
        (UsageSourceAgent::Claude, UsageGlyphs::Ascii) => "*",
        (UsageSourceAgent::Codex, UsageGlyphs::Ascii) => "x",
        (UsageSourceAgent::Agy, UsageGlyphs::Ascii) => "^",
        (UsageSourceAgent::Unknown, _) => "?",
    }
}

/// `5h`, `wk`, `Fb`, else from the window length.
pub(super) fn window_label(window: &UsageWindow) -> String {
    match window.id.as_str() {
        "5h" => return "5h".into(),
        "wk" => return "wk".into(),
        "fable" => return "Fb".into(),
        _ => {}
    }
    let secs = window.window_secs;
    if secs == 7 * 86_400 {
        "wk".into()
    } else if secs >= 86_400 && secs.is_multiple_of(86_400) {
        format!("{}d", secs / 86_400)
    } else if secs >= 3_600 && secs.is_multiple_of(3_600) {
        format!("{}h", secs / 3_600)
    } else {
        format!("{}m", (secs / 60).max(1))
    }
}

const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];

/// `{T}`: `HH:MM` on the same local day, else the weekday.
pub(super) fn short_time(at_ms: u64, now_ms: u64, offset_ms: i64) -> String {
    let local = |ms: u64| {
        i64::try_from(ms)
            .unwrap_or(i64::MAX)
            .saturating_add(offset_ms)
    };
    let (at, now) = (local(at_ms), local(now_ms));
    let day = at.div_euclid(DAY_MS as i64);
    if day == now.div_euclid(DAY_MS as i64) {
        let minutes = at.rem_euclid(DAY_MS as i64) / MINUTE_MS as i64;
        format!("{:02}:{:02}", minutes / 60, minutes % 60)
    } else {
        WEEKDAYS[day.rem_euclid(7) as usize].to_string()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Freshness {
    Fresh,
    Stale,
    Expired,
}

pub(super) fn freshness(source: &UsageSource, window: &UsageWindow, now_ms: u64) -> Freshness {
    if now_ms >= window.resets_at_ms {
        Freshness::Expired
    } else if !healthy(source)
        || source
            .stale_after_ms
            .is_some_and(|after| now_ms.saturating_sub(window.observed_at_ms) > after)
    {
        Freshness::Stale
    } else {
        Freshness::Fresh
    }
}

pub(super) fn is_reached(window: &UsageWindow) -> bool {
    matches!(window.forecast, UsageForecast::Reached) || window.used_percent >= 100.0
}

/// The worker treats a Codex source that has not seen a new event yet as
/// healthy: its restored readings stay valid.
fn healthy(source: &UsageSource) -> bool {
    source.status == UsageStatus::Ok
        || (source.agent == UsageSourceAgent::Codex && source.status == UsageStatus::Checking)
}

/// D10: Fable shows when reached or binding (a projected run-out, its own or
/// the weekly cap's); the sidebar also shows it from 70 %.
pub(super) fn fable_shown(window: &UsageWindow, sidebar: bool) -> bool {
    window.id != "fable"
        || is_reached(window)
        || matches!(window.forecast, UsageForecast::Hit { .. })
        || (sidebar && window.used_percent >= 70.0)
}

/// The next instant a shown value expires or turns stale.
fn next_change_ms(document: &UsageDocument, now_ms: u64) -> Option<u64> {
    document
        .sources
        .iter()
        .flat_map(|source| {
            source.windows.iter().flat_map(move |window| {
                [
                    Some(window.resets_at_ms),
                    source.stale_after_ms.map(|after| {
                        window
                            .observed_at_ms
                            .saturating_add(after)
                            .saturating_add(1)
                    }),
                ]
            })
        })
        .flatten()
        .filter(|at| *at > now_ms)
        .min()
}

pub(super) struct Styles {
    pub(super) text: Style,
    pub(super) dim: Style,
    peach: Style,
    pub(super) red: Style,
    red_bold: Style,
    separator: Style,
    pub(super) plain: Style,
}

impl Styles {
    pub(super) fn new(palette: &Palette) -> Self {
        Self::with_bg(palette, palette.panel_bg)
    }

    /// The same colours on another background (the sidebar's own).
    pub(super) fn with_bg(palette: &Palette, bg: ratatui::style::Color) -> Self {
        let base = Style::default().bg(bg);
        Self {
            text: base.fg(palette.text),
            dim: base.fg(palette.overlay0).add_modifier(Modifier::DIM),
            peach: base.fg(palette.peach),
            red: base.fg(palette.red),
            red_bold: base.fg(palette.red).add_modifier(Modifier::BOLD),
            separator: base.fg(palette.surface_dim),
            plain: base.fg(palette.overlay0),
        }
    }

    pub(super) fn percent(&self, used: f64, freshness: Freshness) -> Style {
        if freshness != Freshness::Fresh {
            self.dim
        } else if used >= 90.0 {
            self.red_bold
        } else if used >= 70.0 {
            self.peach
        } else {
            self.text
        }
    }
}

/// One window as the meter sees it.
struct Shown<'a> {
    window: &'a UsageWindow,
    freshness: Freshness,
}

fn percent_text(shown: &Shown<'_>) -> String {
    let value = format!("{}%", shown.window.used_percent.round() as i64);
    if shown.freshness == Freshness::Stale {
        format!("~{value}")
    } else {
        value
    }
}

/// The lead window first (§7 lead rules), then the rest in document order.
fn order_windows<'a>(mut shown: Vec<Shown<'a>>) -> Vec<Shown<'a>> {
    let rank = |s: &Shown<'_>| {
        let window = s.window;
        let reached = is_reached(window);
        // A stale forecast never outranks a fresh one.
        let fresh = s.freshness == Freshness::Fresh;
        let reached = reached && fresh;
        let hit_at = match window.forecast {
            UsageForecast::Hit { at_ms, .. } if fresh => Some(at_ms),
            _ => None,
        };
        (
            u8::from(!reached),
            if reached {
                window.resets_at_ms
            } else {
                u64::MAX
            },
            u8::from(hit_at.is_none()),
            hit_at.unwrap_or(u64::MAX),
            std::cmp::Reverse((window.used_percent * 1000.0) as i64),
            u8::from(window.kind != UsageWindowKind::Session),
        )
    };
    if let Some(lead) = shown
        .iter()
        .enumerate()
        .filter(|(_, s)| s.freshness != Freshness::Expired)
        .min_by_key(|(_, s)| rank(s))
        .map(|(index, _)| index)
    {
        let lead = shown.remove(lead);
        shown.insert(0, lead);
    }
    shown
}

/// Worst-agent rank for tier 4: reached > red hit > peach hit > highest u.
type Worst = (u8, i64);

struct AgentForms {
    tier1: MeterTier,
    tier2: MeterTier,
    tier3: MeterTier,
    worst: Worst,
}

fn mark(
    shown: &Shown<'_>,
    now_ms: u64,
    offset_ms: i64,
    glyphs: UsageGlyphs,
    styles: &Styles,
) -> Option<(String, Style, Worst)> {
    if shown.freshness != Freshness::Fresh {
        return None;
    }
    let window = shown.window;
    let used = (window.used_percent * 10.0) as i64;
    let unicode = glyphs == UsageGlyphs::Unicode;
    if is_reached(window) {
        let text = format!("!{}", short_time(window.resets_at_ms, now_ms, offset_ms));
        return Some((text, styles.red_bold, (4, used)));
    }
    match window.forecast {
        UsageForecast::Hit { at_ms, early_ms } => {
            let red = early_ms.saturating_mul(5) >= window.window_secs.saturating_mul(1000);
            let arrow = if unicode { "↗" } else { ">" };
            let text = format!("{arrow}{}", short_time(at_ms, now_ms, offset_ms));
            let (style, rank) = if red {
                (styles.red, 3)
            } else {
                (styles.peach, 2)
            };
            Some((text, style, (rank, used)))
        }
        UsageForecast::OnPace { percent_at_reset } => {
            let arrow = if unicode { "→" } else { "=" };
            let style = if percent_at_reset >= 90 {
                styles.peach
            } else {
                styles.plain
            };
            Some((format!("{arrow}{percent_at_reset}%"), style, (1, used)))
        }
        _ => None,
    }
}

fn agent_forms(
    agent: UsageSourceAgent,
    sources: &[&UsageSource],
    now_ms: u64,
    offset_ms: i64,
    glyphs: UsageGlyphs,
    styles: &Styles,
) -> Option<AgentForms> {
    let g = glyph(agent, glyphs);
    let status = sources.first()?.status;
    let simple = |text: &str, style: Style, tier2: bool| {
        let mut tier1 = MeterTier::default();
        tier1.push(format!("{g} "), styles.plain);
        tier1.push(text, style);
        Some(AgentForms {
            tier2: if tier2 {
                tier1.clone()
            } else {
                MeterTier::default()
            },
            tier1,
            tier3: MeterTier::default(),
            worst: (0, 0),
        })
    };
    if status == UsageStatus::SpentTokens {
        return simple("off!", styles.red, true);
    }
    if status == UsageStatus::NotInstalled {
        // §7.1: zero cells, even with an old reading kept.
        return None;
    }
    let shown: Vec<Shown<'_>> = sources
        .iter()
        .flat_map(|source| source.windows.iter().map(move |window| (source, window)))
        .filter(|(_, window)| !window.panel_only)
        .filter(|(_, window)| fable_shown(window, false))
        .map(|(source, window)| Shown {
            window,
            freshness: freshness(source, window, now_ms),
        })
        .collect();
    if shown.is_empty() {
        return match status {
            UsageStatus::Ok | UsageStatus::NotInstalled => None,
            UsageStatus::Checking => simple("...", styles.plain, true),
            UsageStatus::NotSignedIn => simple("sign in", styles.plain, false),
            UsageStatus::NoSessions => simple("no sessions", styles.plain, false),
            UsageStatus::LoginExpired | UsageStatus::AuthRejected => {
                simple("login?", styles.peach, true)
            }
            _ => simple("?", styles.plain, true),
        };
    }
    let shown = order_windows(shown);
    let mut tier1 = MeterTier::default();
    let mut tier2 = MeterTier::default();
    let mut tier3 = MeterTier::default();
    let lead = &shown[0];
    if lead.freshness == Freshness::Expired {
        tier1.push(format!("{g} "), styles.plain);
        tier1.push(format!("{} ", window_label(lead.window)), styles.plain);
        tier1.push("--", styles.dim);
        tier2.push(format!("{g} "), styles.plain);
        tier2.push("--", styles.dim);
        tier3.push(g, styles.plain);
        tier3.push("--", styles.dim);
        return Some(AgentForms {
            tier1,
            tier2,
            tier3,
            worst: (0, 0),
        });
    }
    let lead_mark = mark(lead, now_ms, offset_ms, glyphs, styles);
    let lead_percent = styles.percent(lead.window.used_percent, lead.freshness);
    let mut head = MeterTier::default();
    head.push(format!("{g} "), styles.plain);
    head.push(format!("{} ", window_label(lead.window)), styles.plain);
    head.push(percent_text(lead), lead_percent);
    if let Some((text, style, _)) = &lead_mark {
        head.push(" ", styles.plain);
        head.push(text.clone(), *style);
    }
    tier1.extend(&head);
    tier2.extend(&head);
    for other in shown
        .iter()
        .skip(1)
        .filter(|other| other.freshness != Freshness::Expired)
    {
        tier1.push("  ", styles.plain);
        tier1.push(format!("{} ", window_label(other.window)), styles.plain);
        tier1.push(
            percent_text(other),
            styles.percent(other.window.used_percent, other.freshness),
        );
    }
    tier3.push(g, styles.plain);
    tier3.push(percent_text(lead), lead_percent);
    let worst = match &lead_mark {
        Some((_, style, rank)) if rank.0 >= 2 => {
            let symbol = match (rank.0, glyphs) {
                (4, _) => "!",
                (_, UsageGlyphs::Unicode) => "↗",
                (_, UsageGlyphs::Ascii) => ">",
            };
            tier3.push(symbol, *style);
            *rank
        }
        _ => (0, (lead.window.used_percent * 10.0) as i64),
    };
    Some(AgentForms {
        tier1,
        tier2,
        tier3,
        worst,
    })
}

/// Joins agent forms; `pad` blanks each side of a `│` separator, or one
/// blank and no bar when `pad` is 0.
fn join(parts: &[&MeterTier], pad: usize, styles: &Styles) -> MeterTier {
    let mut out = MeterTier::default();
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            if pad == 0 {
                out.push(" ", styles.plain);
            } else {
                out.push(" ".repeat(pad), styles.plain);
                out.push("│", styles.separator);
                out.push(" ".repeat(pad), styles.plain);
            }
        }
        out.extend(part);
    }
    out
}

/// The four tiers for one document; `None` when nothing is shown.
pub(super) fn build_meter(
    document: &UsageDocument,
    now_ms: u64,
    offset_ms: i64,
    glyphs: UsageGlyphs,
    palette: &Palette,
) -> Option<UsageMeter> {
    if document.state != UsageState::On {
        return None;
    }
    let styles = Styles::new(palette);
    let mut agents: Vec<AgentForms> = Vec::new();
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
        if let Some(forms) = agent_forms(agent, &sources, now_ms, offset_ms, glyphs, &styles) {
            agents.push(forms);
        }
    }
    let pick = |tier: fn(&AgentForms) -> &MeterTier| -> Vec<&MeterTier> {
        agents
            .iter()
            .map(tier)
            .filter(|tier| !tier.is_empty())
            .collect()
    };
    let tier1 = join(&pick(|a| &a.tier1), 2, &styles);
    let tier2 = join(&pick(|a| &a.tier2), 1, &styles);
    let tier3_parts = pick(|a| &a.tier3);
    let tier3 = join(&tier3_parts, 0, &styles);
    let mut tier4 = MeterTier::default();
    if let Some(worst) = agents
        .iter()
        .filter(|a| !a.tier3.is_empty())
        .max_by_key(|a| a.worst)
    {
        tier4.extend(&worst.tier3);
        if tier3_parts.len() > 1 {
            tier4.push(format!(" +{}", tier3_parts.len() - 1), styles.plain);
        }
    }
    let tiers: Vec<MeterTier> = [tier1, tier2, tier3, tier4]
        .into_iter()
        .filter(|tier| !tier.is_empty())
        .collect();
    (!tiers.is_empty()).then_some(UsageMeter { tiers })
}
