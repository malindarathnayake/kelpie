//! Fork: the sidebar `agents | usage` tabs (spec 0.3.1 §7.2, §15.4).
//!
//! The usage tab's rows are prepared with the meter (document arrival,
//! minute tick, width or theme change); rendering copies them.

use serde::{Deserialize, Serialize};

use super::render::{display_width, put_text};
use super::usage::{
    freshness, glyph, is_reached, short_time, window_label, Freshness, MeterTier, Styles,
};
use super::*;
use crate::config::UsageGlyphs;
use crate::protocol::account_usage::{
    UsageDocument, UsageForecast, UsageSource, UsageSourceAgent, UsageState, UsageStatus,
    UsageWindow,
};

const MINUTE_MS: u64 = 60_000;
const HOUR_MS: u64 = 60 * MINUTE_MS;
const DAY_MS: u64 = 24 * HOUR_MS;
const SPARK_CELLS: usize = 8;
const SPARK: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// Which list the sidebar's bottom section shows; kept in the chrome
/// preferences.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum SidebarBottomTab {
    #[default]
    Agents,
    Usage,
}

/// Prepared usage tab: one item per window (2 lines) or agent message (1).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct UsageSidebar {
    pub(crate) age: Option<String>,
    pub(crate) items: Vec<Vec<MeterTier>>,
}

/// What the sidebar renderer gets while usage is on.
#[derive(Clone, Copy, Debug)]
pub(crate) struct UsageSidebarView<'a> {
    pub(crate) prepared: &'a UsageSidebar,
    pub(crate) usage_tab: bool,
}

/// `{E}`/`{D}` (§7): `{m}m`, `{h}h{m}m`, `{h}h`, `{d.d}d`.
pub(super) fn duration(ms: u64) -> String {
    let minutes = ms / MINUTE_MS;
    if ms < HOUR_MS {
        format!("{minutes}m")
    } else if ms < 10 * HOUR_MS {
        match minutes % 60 {
            0 => format!("{}h", minutes / 60),
            m => format!("{}h{m}m", minutes / 60),
        }
    } else if ms < DAY_MS {
        format!("{}h", minutes / 60)
    } else {
        format!("{:.1}d", ms as f64 / DAY_MS as f64)
    }
}

/// Ages (§7): `now`, `{m}m ago`, `{h}h ago`, `{d}d ago`.
pub(super) fn age(ms: u64) -> String {
    if ms < MINUTE_MS {
        "now".into()
    } else if ms < HOUR_MS {
        format!("{}m ago", ms / MINUTE_MS)
    } else if ms < DAY_MS {
        format!("{}h ago", ms / HOUR_MS)
    } else {
        format!("{}d ago", ms / DAY_MS)
    }
}

/// §6.4: the last `cells` buckets, `idx = clamp(ceil(8u/100) − 1, 0, 7)`,
/// `null` → `·` (ASCII `_`), padded on the left when history is short.
pub(super) fn spark_text(spark: &[Option<u8>], cells: usize, glyphs: UsageGlyphs) -> String {
    const ASCII: [char; 8] = [' ', '.', ':', '-', '=', '+', '*', '#'];
    let (levels, missing) = match glyphs {
        UsageGlyphs::Ascii => (&ASCII, '_'),
        _ => (&SPARK, '·'),
    };
    let tail = &spark[spark.len().saturating_sub(cells)..];
    let mut out: String = " ".repeat(cells - tail.len());
    for value in tail {
        out.push(match value {
            Some(percent) => {
                let level = (usize::from((*percent).min(100)) * 8).div_ceil(100);
                levels[level.saturating_sub(1).min(7)]
            }
            None => missing,
        });
    }
    out
}

/// Surge rate as shown on every surface: whole numbers from 10.
pub(super) fn rate_text(per_hour: f64) -> String {
    if per_hour >= 10.0 {
        format!("{}", per_hour.round() as i64)
    } else {
        format!("{per_hour:.1}")
    }
}

/// Row-2 candidates, widest first (§7.2 table, §15.4 surge first).
fn candidates(
    agent: UsageSourceAgent,
    window: &UsageWindow,
    fresh: Freshness,
    now_ms: u64,
    offset_ms: i64,
    glyphs: UsageGlyphs,
) -> Vec<String> {
    let t = |at: u64| short_time(at, now_ms, offset_ms);
    let reset = t(window.resets_at_ms);
    let unicode = glyphs == UsageGlyphs::Unicode;
    match fresh {
        Freshness::Expired => {
            let tail = if agent == UsageSourceAgent::Codex {
                "no turn since"
            } else {
                "waiting"
            };
            return vec![
                format!("reset {reset} · {tail}"),
                format!("reset {reset}"),
                "--".into(),
            ];
        }
        Freshness::Stale => {
            let ago = age(now_ms.saturating_sub(window.observed_at_ms));
            return vec![
                format!("stale {ago} · resets {reset}"),
                format!("stale {ago}"),
                "~".into(),
            ];
        }
        Freshness::Fresh => {}
    }
    let mut out = Vec::new();
    if let Some(surge) = window.surge.filter(|_| !is_reached(window)) {
        let arrow = if unicode { "→" } else { "->" };
        out.push(format!(
            "surge {}%/h {arrow} {}",
            rate_text(surge.per_hour),
            t(surge.at_ms)
        ));
    }
    let up = if unicode { "↗" } else { ">" };
    if is_reached(window) {
        out.extend([
            format!("limit reached · resets {reset}"),
            format!("resets {reset}"),
            format!("!{reset}"),
        ]);
        return out;
    }
    match window.forecast {
        UsageForecast::Hit { at_ms, .. } if window.capped_by.is_some() => {
            out.extend([
                format!("weekly hits first {}", t(at_ms)),
                format!("capped {}", t(at_ms)),
                format!("{up}{}", t(at_ms)),
            ]);
        }
        UsageForecast::Hit { at_ms, early_ms } => {
            let early = duration(early_ms);
            out.extend([
                format!("hits 100% {} · {early} early", t(at_ms)),
                format!("hits {} · {early} early", t(at_ms)),
                format!("hits {}", t(at_ms)),
                format!("{up}{}", t(at_ms)),
            ]);
        }
        UsageForecast::OnPace { percent_at_reset } => {
            let arrow = if unicode { "→" } else { "=" };
            out.extend([
                format!("on pace {percent_at_reset}% · resets {reset}"),
                format!("on pace {percent_at_reset}%"),
                format!("{arrow}{percent_at_reset}%"),
            ]);
        }
        _ => out.extend([
            format!("collecting · resets {reset}"),
            format!("resets {reset}"),
            String::new(),
        ]),
    }
    out
}

fn message(agent: UsageSourceAgent, status: UsageStatus) -> Option<&'static str> {
    Some(match status {
        UsageStatus::Ok => return None,
        UsageStatus::Checking => "checking...",
        UsageStatus::NotSignedIn => "not signed in",
        UsageStatus::LoginExpired => "login expired",
        UsageStatus::AuthRejected => "login rejected",
        UsageStatus::NoSessions => "no Codex sessions",
        UsageStatus::NotInstalled if agent == UsageSourceAgent::Agy => "agy not found",
        UsageStatus::SpentTokens => "agy spent tokens; off",
        _ => "usage unavailable",
    })
}

fn window_rows(
    agent: UsageSourceAgent,
    source: &UsageSource,
    window: &UsageWindow,
    width: u16,
    now_ms: u64,
    offset_ms: i64,
    glyphs: UsageGlyphs,
    styles: &Styles,
    palette: &Palette,
) -> Vec<MeterTier> {
    let fresh = freshness(source, window, now_ms);
    let bar = width.saturating_sub(10).clamp(4, 20) as usize;
    let used = window.used_percent.clamp(0.0, 100.0);
    let filled = if fresh == Freshness::Expired {
        0
    } else {
        ((used / 100.0) * bar as f64).round() as usize
    };
    let tone = styles.percent(used, fresh);
    let mut row1 = MeterTier::default();
    row1.push(format!("{} ", glyph(agent, glyphs)), styles.plain);
    row1.push(format!("{} ", window_label(window)), styles.plain);
    let fill_style = if fresh == Freshness::Fresh {
        tone
    } else {
        styles.dim
    };
    row1.push("█".repeat(filled.min(bar)), fill_style);
    row1.push(
        "░".repeat(bar - filled.min(bar)),
        Style::default().fg(palette.surface1).bg(palette.panel_bg),
    );
    let percent = match fresh {
        Freshness::Expired => "--".to_string(),
        Freshness::Stale => format!("~{}%", used.round() as i64),
        Freshness::Fresh => format!("{}%", used.round() as i64),
    };
    row1.push(format!(" {percent:>4}"), tone);

    let mut row2 = MeterTier::default();
    row2.push("  ", styles.plain);
    row2.push(spark_text(&window.spark, SPARK_CELLS, glyphs), styles.plain);
    let room = width.saturating_sub(11);
    if let Some(text) = candidates(agent, window, fresh, now_ms, offset_ms, glyphs)
        .into_iter()
        .find(|text| display_width(text) <= room)
        .filter(|text| !text.is_empty())
    {
        row2.push(" ", styles.plain);
        row2.push(text, styles.plain);
    }
    vec![row1, row2]
}

/// The usage tab for `document` at content width `width`.
pub(super) fn build_sidebar(
    document: &UsageDocument,
    width: u16,
    now_ms: u64,
    offset_ms: i64,
    glyphs: UsageGlyphs,
    palette: &Palette,
) -> Option<UsageSidebar> {
    if document.state != UsageState::On {
        return None;
    }
    let styles = Styles::new(palette);
    let mut items = Vec::new();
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
        let Some(first) = sources.first() else {
            continue;
        };
        let mut rows = 0;
        // agy gone from PATH: its message, not an old reading.
        let installed = first.status != UsageStatus::NotInstalled;
        for source in sources.iter().filter(|_| installed) {
            let mut windows: Vec<&UsageWindow> = source
                .windows
                .iter()
                // §15.1: model-specific limits only once reached.
                .filter(|w| !w.panel_only || super::usage::is_reached(w))
                .filter(|w| super::usage::fable_shown(w, true))
                .collect();
            let order = |w: &UsageWindow| match w.id.as_str() {
                "5h" => 0,
                "wk" => 1,
                "fable" => 2,
                _ => 3,
            };
            windows.sort_by_key(|w| order(w));
            for window in windows {
                items.push(window_rows(
                    agent, source, window, width, now_ms, offset_ms, glyphs, &styles, palette,
                ));
                rows += 1;
            }
        }
        if rows == 0 {
            let status = first.status;
            if let Some(text) = message(agent, status) {
                if status == UsageStatus::NotInstalled && agent != UsageSourceAgent::Agy {
                    continue;
                }
                let mut line = MeterTier::default();
                line.push(format!("{} ", glyph(agent, glyphs)), styles.plain);
                let style = if status == UsageStatus::SpentTokens {
                    styles.red
                } else {
                    styles.plain
                };
                line.push(text, style);
                items.push(vec![line]);
            }
        }
    }
    // Last good reading: a failed check keeps the age of the one before it.
    let newest = document
        .sources
        .iter()
        .filter_map(|source| match source.status {
            UsageStatus::Ok => source.checked_at_ms,
            _ if source.agent != UsageSourceAgent::Codex => source.observed_at_ms,
            _ => None,
        })
        .max();
    Some(UsageSidebar {
        age: newest.map(|at| age(now_ms.saturating_sub(at))),
        items,
    })
}

/// Header row 1 with tabs; returns false when the area is too small.
pub(super) fn render_tabs_header(
    buffer: &mut Buffer,
    area: Rect,
    view: UsageSidebarView<'_>,
    config: &ClientShellConfig,
    hits: &mut ShellHitMap,
) {
    let palette = &config.palette;
    let y = area.y + 1;
    let active = Style::default()
        .fg(palette.accent_foreground())
        .bg(palette.accent)
        .add_modifier(Modifier::BOLD);
    let idle = Style::default()
        .fg(palette.overlay0)
        .add_modifier(Modifier::BOLD);
    let both = display_width(" agents │ usage") + 1;
    hits.sidebar_tab_agents = Rect::default();
    hits.sidebar_tab_usage = Rect::default();
    if area.width >= both {
        put_text(buffer, area.x, y, 1, " ", idle);
        let agents = Rect::new(area.x + 1, y, 6, 1);
        let usage = Rect::new(area.x + 10, y, 5, 1);
        put_text(
            buffer,
            agents.x,
            y,
            agents.width,
            "agents",
            if view.usage_tab { idle } else { active },
        );
        put_text(
            buffer,
            area.x + 7,
            y,
            3,
            " │ ",
            Style::default().fg(palette.surface_dim),
        );
        put_text(
            buffer,
            usage.x,
            y,
            usage.width,
            "usage",
            if view.usage_tab { active } else { idle },
        );
        if config.mouse_capture {
            hits.sidebar_tab_agents = agents;
            hits.sidebar_tab_usage = usage;
        }
    } else {
        let name = if view.usage_tab { " usage" } else { " agents" };
        put_text(buffer, area.x, y, area.width, name, idle);
    }
}

/// Usage tab right side: the newest successful check's age.
pub(super) fn render_age(
    buffer: &mut Buffer,
    area: Rect,
    view: UsageSidebarView<'_>,
    palette: &Palette,
) {
    let Some(age) = view.prepared.age.as_deref() else {
        return;
    };
    let width = display_width(age).min(area.width);
    let min_x = area.x + display_width(" agents │ usage") + 1;
    let x = area.right().saturating_sub(width);
    if x < min_x {
        return;
    }
    put_text(
        buffer,
        x,
        area.y + 1,
        width,
        age,
        Style::default().fg(palette.overlay0),
    );
}

/// The usage tab body, scrolled like the agent list.
pub(super) fn render_usage_list(
    buffer: &mut Buffer,
    area: Rect,
    view: UsageSidebarView<'_>,
    config: &ClientShellConfig,
    agent_scroll: &mut usize,
    hits: &mut ShellHitMap,
) {
    super::agent_sidebar::render_agent_list(
        buffer,
        area,
        &view.prepared.items,
        Some(" no usage to show"),
        config,
        agent_scroll,
        hits,
        |item| item.len(),
        |buffer, rect, item, _hits| {
            for (offset, line) in item.iter().enumerate() {
                let y = rect.y.saturating_add(offset as u16);
                if y >= rect.bottom() {
                    break;
                }
                let mut x = rect.x;
                for (text, style) in &line.spans {
                    if x >= rect.right() {
                        break;
                    }
                    let width = display_width(text).min(rect.right() - x);
                    if width == 0 {
                        continue;
                    }
                    put_text(buffer, x, y, width, text, *style);
                    x = x.saturating_add(width);
                }
            }
        },
    );
}
