//! Fork: draws the "restart agents" review dialog. State and rules live in `agent_restart`.

use super::*;
use crate::client::shell::agent_restart::{
    reason_label, AgentRestartRow, ClientAgentRestartOverlay,
};

const WIDTH: u16 = 78;
const NAME_COLUMN: usize = 24;
const PANE_COLUMN: usize = 10;
const AGENT_COLUMN: usize = 8;

fn truncate(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > width {
            break;
        }
        used += w;
        out.push(ch);
    }
    out
}

fn pad(text: &str, width: usize) -> String {
    let text = truncate(text, width);
    let used = UnicodeWidthStr::width(text.as_str());
    format!("{text}{}", " ".repeat(width.saturating_sub(used)))
}

/// One row: tick, workspace, pane, agent, then the plan or run status.
fn row_text(row: &AgentRestartRow, status: Option<String>) -> String {
    let tick = match (row.restartable(), row.ticked) {
        (false, _) => "   ",
        (true, true) => "[x]",
        (true, false) => "[ ]",
    };
    let status = status.unwrap_or_else(|| match row.skip {
        None if row.delegated => "restart · ends delegation".to_owned(),
        None => "restart".to_owned(),
        Some(reason) => format!("skip · {}", reason_label(reason)),
    });
    format!(
        "{tick} {}{}{}{status}",
        pad(&row.workspace_label, NAME_COLUMN),
        pad(&row.pane_id, PANE_COLUMN),
        pad(&row.agent, AGENT_COLUMN),
    )
}

pub(super) fn render_agent_restart_overlay(
    b: &mut Buffer,
    dialog: &ClientAgentRestartOverlay,
    p: &Palette,
) -> Option<OverlayRender> {
    let body_lines = (dialog.rows.len() as u16).max(1);
    // title, 2 intro lines, blank, column header, body, blank, summary, buttons, hint
    let wanted = 4 + 1 + body_lines + 5 + 2;
    let q = popup(b.area, WIDTH, wanted)?;
    let i = panel(b, q, p.peach, p.panel_bg)?;
    let base = Style::default().bg(p.panel_bg);
    let dim = base.fg(p.overlay0);
    put_text(
        b,
        i.x,
        i.y,
        i.width,
        " Restart agents",
        base.fg(p.peach).add_modifier(Modifier::BOLD),
    );
    put_text(
        b,
        i.x,
        i.y + 1,
        i.width,
        " Each ticked pane gets its agent's exit command, then resumes its session.",
        dim,
    );
    put_text(
        b,
        i.x,
        i.y + 2,
        i.width,
        " Busy, blocked or edited panes are skipped; one pane at a time.",
        dim,
    );
    put_text(
        b,
        i.x,
        i.y + 4,
        i.width,
        &format!(
            "    {}{}{}status",
            pad("workspace", NAME_COLUMN),
            pad("pane", PANE_COLUMN),
            pad("agent", AGENT_COLUMN)
        ),
        base.fg(p.overlay1),
    );

    let hint_y = i.bottom().saturating_sub(1);
    let buttons_y = hint_y.saturating_sub(1);
    let summary_y = buttons_y.saturating_sub(1);
    let body_top = i.y + 5;
    let body_bottom = summary_y.saturating_sub(1);
    let visible = usize::from(body_bottom.saturating_sub(body_top));
    let first = dialog
        .cursor
        .saturating_sub(visible.saturating_sub(1))
        .min(dialog.rows.len());
    for (offset, (index, row)) in dialog
        .rows
        .iter()
        .enumerate()
        .skip(first)
        .take(visible)
        .enumerate()
    {
        let y = body_top + offset as u16;
        let selected = index == dialog.cursor;
        let row_bg = if selected { p.surface0 } else { p.panel_bg };
        if selected {
            b.set_style(Rect::new(i.x, y, i.width, 1), base.bg(row_bg));
        }
        put_text(
            b,
            i.x,
            y,
            2,
            if selected { " ›" } else { "  " },
            base.bg(row_bg).fg(p.accent),
        );
        let fg = if row.restartable() {
            p.text
        } else {
            p.subtext0
        };
        put_text(
            b,
            i.x + 2,
            y,
            i.width.saturating_sub(2),
            &row_text(row, dialog.run_status(&row.pane_id)),
            Style::default().bg(row_bg).fg(fg),
        );
    }

    let (summary, summary_style) = match dialog.notice.as_deref() {
        Some(notice) => (notice.to_owned(), base.fg(p.peach)),
        None => (dialog.summary(), base.fg(p.text)),
    };
    put_text(
        b,
        i.x,
        summary_y,
        i.width,
        &format!(" {summary}"),
        summary_style,
    );
    let rs = row(Rect::new(i.x, buttons_y, i.width, 1), &[22, 12], 2, 0);
    let [ok, cancel] = rs.as_slice() else {
        return None;
    };
    button(
        b,
        *ok,
        " ↵ restart selected ",
        Style::default()
            .fg(p.fill_foreground())
            .bg(p.peach)
            .add_modifier(Modifier::BOLD),
    );
    button(
        b,
        *cancel,
        " esc close ",
        Style::default()
            .fg(p.text)
            .bg(p.surface0)
            .add_modifier(Modifier::BOLD),
    );
    put_text(
        b,
        i.x,
        hint_y,
        i.width,
        " space tick · r refresh · ↑↓ move · nothing restarts until ↵",
        dim,
    );
    Some(OverlayRender {
        area: q,
        primary: *ok,
        cancel: *cancel,
        ..OverlayRender::default()
    })
}
