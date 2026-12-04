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

/// Prepared usage tab: one item per display line, so it scrolls by line.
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

/// A forecast line: the main text in normal colour and an optional detail
/// in dim, widest first.
type Forecast = (String, String);

/// Forecast candidates for the line under a bar, widest first.
fn candidates(
    agent: UsageSourceAgent,
    window: &UsageWindow,
    fresh: Freshness,
    now_ms: u64,
    offset_ms: i64,
    glyphs: UsageGlyphs,
) -> Vec<Forecast> {
    let t = |at: u64| short_time(at, now_ms, offset_ms);
    let reset = t(window.resets_at_ms);
    let unicode = glyphs == UsageGlyphs::Unicode;
    let main = |text: String| (text, String::new());
    match fresh {
        Freshness::Expired if agent == UsageSourceAgent::Codex => {
            return vec![main("no turn since reset".into()), main("reset".into())];
        }
        Freshness::Expired => {
            return vec![main("awaiting reading".into()), main("reset".into())];
        }
        Freshness::Stale => {
            let ago = age(now_ms.saturating_sub(window.observed_at_ms));
            return vec![main(format!("stale {ago}")), main("stale".into())];
        }
        Freshness::Fresh => {}
    }
    if is_reached(window) {
        return vec![
            ("! reached".into(), format!(", resets {reset}")),
            main("! reached".into()),
        ];
    }
    let mut out = Vec::new();
    if let Some(surge) = window.surge {
        let arrow = if unicode { "→" } else { "->" };
        out.push((
            format!("surge {}%/h", rate_text(surge.per_hour)),
            format!(" {arrow} {}", t(surge.at_ms)),
        ));
    }
    match window.forecast {
        UsageForecast::Hit { at_ms, .. } if window.capped_by.is_some() => {
            out.push(main(format!("wk hits first {}", t(at_ms))));
            out.push(main(format!("wk first {}", t(at_ms))));
        }
        UsageForecast::Hit { at_ms, early_ms } => {
            out.push((
                format!("hits {}", t(at_ms)),
                format!(", {} early", duration(early_ms)),
            ));
            out.push(main(format!("hits {}", t(at_ms))));
        }
        UsageForecast::OnPace { percent_at_reset } => {
            out.push(main(format!("{percent_at_reset}% at reset")));
            out.push(main(format!("{percent_at_reset}% at end")));
        }
        UsageForecast::Collecting { .. } => {
            out.push(("collecting".into(), format!(", resets {reset}")));
            out.push(main("collecting".into()));
        }
        _ => out.push(main(format!("resets {reset}"))),
    }
    out
}

/// A retry time: the clock time when it is within a day, so a check just
/// past midnight still reads `00:05`, not a weekday.
fn retry_time(at_ms: u64, now_ms: u64, offset_ms: i64) -> String {
    if at_ms.saturating_sub(now_ms) < DAY_MS {
        let local = i64::try_from(at_ms)
            .unwrap_or(i64::MAX)
            .saturating_add(offset_ms);
        let minutes = local.rem_euclid(DAY_MS as i64) / MINUTE_MS as i64;
        format!("{:02}:{:02}", minutes / 60, minutes % 60)
    } else {
        short_time(at_ms, now_ms, offset_ms)
    }
}

/// A failed check on a source that has readings to lose: its state is
/// shown with when the last good reading was collected.
pub(super) fn collects(status: UsageStatus) -> bool {
    matches!(
        status,
        UsageStatus::RateLimited
            | UsageStatus::Unavailable
            | UsageStatus::Offline
            | UsageStatus::Error
            | UsageStatus::Unknown
            | UsageStatus::FormatChanged
            | UsageStatus::AuthRejected
            | UsageStatus::KeychainDenied
    )
}

fn agent_name(agent: UsageSourceAgent) -> &'static str {
    match agent {
        UsageSourceAgent::Claude => "Claude",
        UsageSourceAgent::Codex => "Codex",
        UsageSourceAgent::Agy => "agy",
        UsageSourceAgent::Unknown => "?",
    }
}

/// What a source with no reading to show says, and the time of its next
/// check when one is set.
fn status_text(agent: UsageSourceAgent, status: UsageStatus) -> Option<&'static str> {
    Some(match status {
        UsageStatus::Ok => return None,
        UsageStatus::Checking => "checking...",
        UsageStatus::NotSignedIn => "not signed in",
        UsageStatus::LoginExpired => "login expired",
        UsageStatus::AuthRejected => "login rejected",
        UsageStatus::KeychainDenied => "Keychain locked",
        // Kelpie's own checks are paused, not the account's tokens.
        UsageStatus::RateLimited => "check paused",
        UsageStatus::Unavailable => "service unavailable",
        UsageStatus::Offline => "offline",
        UsageStatus::FormatChanged => "format changed",
        UsageStatus::NoSessions => "no Codex sessions",
        UsageStatus::NotInstalled if agent == UsageSourceAgent::Agy => "not found on PATH",
        UsageStatus::NotInstalled => return None,
        UsageStatus::SpentTokens => "spent tokens; off",
        UsageStatus::Error | UsageStatus::Unknown => "check failed",
    })
}

/// Lines in prepared order; each is one list item so the tab scrolls by line.
struct Lines<'a> {
    items: Vec<Vec<MeterTier>>,
    width: usize,
    styles: &'a Styles,
    separator: &'static str,
}

impl Lines<'_> {
    fn push(&mut self, line: MeterTier) {
        self.items.push(vec![line]);
    }

    fn spacer(&mut self) {
        if !self.items.is_empty() {
            self.items.push(vec![MeterTier::default()]);
        }
    }

    /// `left` with the first of `rights` that fits beside it flush right;
    /// when none fits whole, the last is kept and the left text is cut.
    fn header(&mut self, left: Vec<(String, Style)>, rights: Vec<String>) {
        let left_cells: usize = left.iter().map(|(t, _)| display_width(t) as usize).sum();
        let right = rights
            .iter()
            .find(|r| left_cells + 1 + display_width(r) as usize <= self.width)
            .or(rights.last())
            .cloned();
        let reserve = right
            .as_ref()
            .map_or(0, |right| display_width(right) as usize + 1);
        let mut line = MeterTier::default();
        for (index, (text, style)) in left.into_iter().enumerate() {
            let mut room = self.width.saturating_sub(line.width as usize);
            // The agent name itself is never cut for the age.
            if index > 0 {
                room = room.saturating_sub(reserve);
            }
            line.push(super::usage_panel::ellipsize(&text, room), style);
        }
        if let Some(right) = right {
            let gap = self
                .width
                .saturating_sub(line.width as usize + display_width(&right) as usize);
            if gap >= 1 {
                line.push(" ".repeat(gap), self.styles.plain);
                line.push(right, self.styles.dim);
            }
        }
        self.push(line);
    }

    /// An indented status: one line when it fits, else the next check below.
    fn status(&mut self, text: &str, next: Option<String>, style: Style) {
        match next {
            Some(next) if 2 + display_width(text) as usize + 3 + 5 + next.len() <= self.width => {
                let mut line = MeterTier::default();
                line.push(format!("  {text} {} next {next}", self.separator), style);
                self.push(line);
            }
            Some(next) => {
                let mut line = MeterTier::default();
                let text = super::usage_panel::ellipsize(text, self.width.saturating_sub(2));
                line.push(format!("  {text}"), style);
                self.push(line);
                let mut line = MeterTier::default();
                line.push(format!("  next check {next}"), self.styles.text);
                self.push(line);
            }
            None => {
                let mut line = MeterTier::default();
                let text = super::usage_panel::ellipsize(text, self.width.saturating_sub(2));
                line.push(format!("  {text}"), style);
                self.push(line);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn window_lines(
    lines: &mut Lines<'_>,
    agent: UsageSourceAgent,
    source: &UsageSource,
    window: &UsageWindow,
    now_ms: u64,
    offset_ms: i64,
    glyphs: UsageGlyphs,
    palette: &Palette,
) {
    let styles = lines.styles;
    let fresh = freshness(source, window, now_ms);
    let label = window_label(window);
    let label_cells = (display_width(&label) as usize).max(2);
    // The label shows the rounded reading; bar and colour follow it.
    let used = window.used_percent.clamp(0.0, 100.0).round();
    let percent = match fresh {
        Freshness::Expired => "--".to_string(),
        Freshness::Stale => format!("~{used}%"),
        Freshness::Fresh => format!("{used}%"),
    };
    let percent_cells = percent.len().max(4);
    // Indent, label, a space, the bar, a space and the percent.
    let bar = lines
        .width
        .saturating_sub(2 + label_cells + 1 + 1 + percent_cells)
        .clamp(4, 30);
    let mut filled = if fresh == Freshness::Expired {
        0
    } else {
        ((used / 100.0) * bar as f64).round() as usize
    };
    // Under 100% one track cell stays, so 99% never looks full.
    if used < 100.0 {
        filled = filled.min(bar - 1);
    }
    let tone = styles.percent(used, fresh);
    let (fill, track) = match glyphs {
        UsageGlyphs::Ascii => ("#", "-"),
        _ => ("█", "─"),
    };
    let mut row = MeterTier::default();
    row.push(format!("  {label:<label_cells$} "), styles.text);
    // The owner's warning colours mark the percent only.
    row.push(
        fill.repeat(filled),
        if fresh == Freshness::Fresh {
            styles.text
        } else {
            styles.dim
        },
    );
    row.push(
        track.repeat(bar - filled),
        Style::default()
            .fg(palette.surface1)
            .bg(styles.plain.bg.unwrap_or(ratatui::style::Color::Reset)),
    );
    row.push(format!(" {percent:>percent_cells$}"), tone);
    lines.push(row);

    let room = lines.width.saturating_sub(2);
    if let Some((main, detail)) = candidates(agent, window, fresh, now_ms, offset_ms, glyphs)
        .into_iter()
        .find(|(main, detail)| {
            display_width(main) as usize + display_width(detail) as usize <= room
        })
    {
        let mut line = MeterTier::default();
        let style = if fresh == Freshness::Fresh {
            styles.text
        } else {
            styles.dim
        };
        line.push(format!("  {main}"), style);
        if !detail.is_empty() {
            line.push(detail, styles.dim);
        }
        lines.push(line);
    }
}

/// The usage tab for `document` at content width `width`: one block per
/// agent (agy: per group), a bold heading, a bar row and a forecast line per
/// window, and a blank line between blocks.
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
    let styles = Styles::with_bg(palette, palette.sidebar_bg);
    let bold = styles.text.add_modifier(Modifier::BOLD);
    let mut lines = Lines {
        items: Vec::new(),
        width: usize::from(width),
        styles: &styles,
        separator: if glyphs == UsageGlyphs::Ascii {
            "-"
        } else {
            "·"
        },
    };
    let mut agy_missing_shown = false;
    for agent in [
        UsageSourceAgent::Claude,
        UsageSourceAgent::Codex,
        UsageSourceAgent::Agy,
    ] {
        // Agents with no Kelpie pane open are listed only in settings.
        for source in document
            .sources
            .iter()
            .filter(|s| s.agent == agent && !s.inactive)
        {
            // agy groups reported unused show only in settings › usage.
            let unused = agent == UsageSourceAgent::Agy
                && source.windows.is_empty()
                && source.scope.is_some()
                && source.status == UsageStatus::Ok;
            // agy gone from PATH: every group says so; show it once.
            let repeat = agent == UsageSourceAgent::Agy
                && source.status == UsageStatus::NotInstalled
                && agy_missing_shown;
            if unused || repeat {
                continue;
            }
            let status = status_text(agent, source.status);
            // agy gone from PATH: its message, not an old reading.
            let installed = source.status != UsageStatus::NotInstalled;
            let mut windows: Vec<&UsageWindow> = source
                .windows
                .iter()
                .filter(|_| installed)
                // §15.1: model-specific limits only once reached.
                // The Fable weekly limit always shows here, beside the weekly
                // one; the tab bar keeps it for when it matters.
                .filter(|w| !w.panel_only || is_reached(w))
                .collect();
            if windows.is_empty() && status.is_none() {
                continue;
            }
            let order = |w: &UsageWindow| match w.id.as_str() {
                "5h" => 0,
                "wk" => 1,
                "fable" => 2,
                _ => 3,
            };
            windows.sort_by_key(|w| order(w));

            lines.spacer();
            let mut left = vec![(
                format!("{} {}", glyph(agent, glyphs), agent_name(agent)),
                bold,
            )];
            if let Some(scope) = source.scope.as_ref().filter(|_| installed) {
                left.push((format!("  {scope}"), styles.text));
            }
            agy_missing_shown |= agent == UsageSourceAgent::Agy && !installed;
            // When this agent's numbers were last collected: the newest good
            // reading, kept through failed checks; `never` before the first.
            // The shown windows' own times first: an agy group keeps its
            // reading time when another group of the same agent is newer.
            let collected = windows
                .iter()
                .map(|w| w.observed_at_ms)
                .max()
                .or(source.observed_at_ms)
                .or(match source.status {
                    UsageStatus::Ok => source.checked_at_ms,
                    _ => None,
                });
            // Widest first: `5m ago`, then `5m` before the group name is cut.
            let right = match collected {
                Some(at) => {
                    let full = age(now_ms.saturating_sub(at));
                    let short = full.trim_end_matches(" ago").to_string();
                    vec![full, short]
                }
                None if installed && source.status != UsageStatus::Checking => {
                    vec!["never".to_string()]
                }
                None => Vec::new(),
            };
            lines.header(left, right);
            if let Some(text) =
                status.filter(|_| source.status != UsageStatus::Checking || windows.is_empty())
            {
                let next = matches!(
                    source.status,
                    UsageStatus::RateLimited | UsageStatus::Unavailable | UsageStatus::Offline
                )
                .then_some(source.next_check_at_ms)
                .flatten()
                .map(|at| retry_time(at, now_ms, offset_ms));
                let style = if source.status == UsageStatus::SpentTokens {
                    styles.red
                } else {
                    styles.text
                };
                lines.status(text, next, style);
            }
            for window in windows {
                window_lines(
                    &mut lines, agent, source, window, now_ms, offset_ms, glyphs, palette,
                );
            }
        }
    }
    // Last good reading: a failed check keeps the age of the one before it.
    let newest = document
        .sources
        .iter()
        // When the newest numbers were collected, as each heading shows it;
        // hidden agents do not count.
        .filter(|source| !source.inactive)
        .filter_map(|source| {
            source
                .windows
                .iter()
                .map(|w| w.observed_at_ms)
                .max()
                .or(source.observed_at_ms)
                .or(match source.status {
                    UsageStatus::Ok => source.checked_at_ms,
                    _ => None,
                })
        })
        .max();
    Some(UsageSidebar {
        age: newest.map(|at| age(now_ms.saturating_sub(at))),
        items: lines.items,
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
        0,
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
