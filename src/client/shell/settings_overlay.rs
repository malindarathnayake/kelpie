use super::*;

fn choice_style(selected: bool, palette: &Palette) -> Style {
    if selected {
        Style::default()
            .fg(palette.accent_foreground())
            .bg(palette.accent)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(palette.text).bg(palette.panel_bg)
    }
}

fn draw_choice(
    buffer: &mut Buffer,
    rect: Rect,
    label: &str,
    selected: bool,
    current: bool,
    palette: &Palette,
) {
    let style = choice_style(selected, palette);
    buffer.set_style(rect, style);
    let marker = if selected { "▸" } else { " " };
    let current = if current { " ✓" } else { "" };
    put_text(
        buffer,
        rect.x,
        rect.y,
        rect.width,
        &format!(" {marker} {label}{current}"),
        style,
    );
}

pub(super) fn render_settings_overlay(
    buffer: &mut Buffer,
    settings: &ClientSettingsOverlay,
    integration_updates_available: bool,
    now_ms: u64,
    palette: &Palette,
) -> Option<OverlayRender> {
    if settings.theme_picker {
        return render_theme_picker(buffer, settings, palette);
    }
    let integration_height = 14u16
        .saturating_add(settings.integrations.len().max(1) as u16)
        .saturating_add(settings.integration_messages.len().min(6) as u16);
    let height = if settings.section == ClientSettingsSection::Integrations {
        integration_height.max(22)
    } else if settings.section == ClientSettingsSection::System {
        // Fork: grows with the pane table, within the screen.
        u16::try_from(
            settings
                .system
                .detail_lines(usize::from(buffer.area.width))
                .len(),
        )
        .unwrap_or(u16::MAX)
        .saturating_add(16)
        .clamp(22, buffer.area.height.saturating_sub(2).max(22))
    } else if settings.section == ClientSettingsSection::Agents {
        25
    } else {
        22
    };
    let host = settings
        .host
        .as_ref()
        .filter(|_| settings.section == ClientSettingsSection::Host);
    let usage = (settings.section == ClientSettingsSection::Usage).then_some(&settings.usage);
    let popup = match (host, usage) {
        // Fork: the Host section grows to fit the facts table.
        (Some(host), _) => super::host_facts_overlay::popup_rect(host, buffer.area)?,
        // Fork: so does the Usage section.
        (None, Some(usage)) => {
            let (width, height) =
                super::super::usage_panel::popup_size(buffer.area, usage, now_ms, palette);
            popup(buffer.area, width, height)?
        }
        (None, None) => popup(
            buffer.area,
            super::super::usage_panel::settings_min_width().max(84),
            height,
        )?,
    };
    let inner = panel(buffer, popup, palette.accent, palette.panel_bg)?;
    if inner.width < 20 || inner.height < 8 {
        return None;
    }

    put_text(
        buffer,
        inner.x,
        inner.y,
        inner.width,
        " settings",
        Style::default()
            .fg(palette.text)
            .bg(palette.panel_bg)
            .add_modifier(Modifier::BOLD),
    );

    let integration_badge = integration_updates_available
        || settings
            .integrations
            .iter()
            .any(|integration| integration.state == crate::api::schema::IntegrationState::Outdated);
    let tab_label = |section: ClientSettingsSection| {
        if section == ClientSettingsSection::Integrations && integration_badge {
            format!(" ● {} ", section.label())
        } else {
            format!(" {} ", section.label())
        }
    };
    // When the strip is wider than the popup, drop leading tabs until the
    // active one fits.
    let tab_widths: Vec<u16> = ClientSettingsSection::ALL
        .iter()
        .map(|section| display_width(&tab_label(*section)).saturating_add(1))
        .collect();
    let active_index = ClientSettingsSection::ALL
        .iter()
        .position(|section| *section == settings.section)
        .unwrap_or(0);
    let mut first_tab = 0;
    while first_tab < active_index
        && tab_widths[first_tab..=active_index]
            .iter()
            .fold(0u16, |sum, width| sum.saturating_add(*width))
            > inner.width
    {
        first_tab += 1;
    }
    let mut tab_x = inner.x;
    let mut tab_hits = Vec::new();
    for section in ClientSettingsSection::ALL.iter().skip(first_tab) {
        let badge = *section == ClientSettingsSection::Integrations && integration_badge;
        let label = tab_label(*section);
        let width = display_width(&label).min(inner.right().saturating_sub(tab_x));
        let rect = Rect::new(tab_x, inner.y + 1, width, 1);
        let active = *section == settings.section;
        let style = if active {
            Style::default()
                .fg(palette.accent_foreground())
                .bg(palette.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(palette.overlay1).bg(palette.panel_bg)
        };
        buffer.set_style(rect, style);
        put_text(buffer, rect.x, rect.y, rect.width, &label, style);
        if badge && !active {
            put_text(
                buffer,
                rect.x.saturating_add(1),
                rect.y,
                rect.width.saturating_sub(1).min(2),
                "● ",
                Style::default()
                    .fg(palette.accent)
                    .bg(palette.panel_bg)
                    .add_modifier(Modifier::BOLD),
            );
        }
        tab_hits.push((rect, *section));
        tab_x = tab_x.saturating_add(width.saturating_add(1));
        if tab_x >= inner.right() {
            break;
        }
    }
    put_text(
        buffer,
        inner.x,
        inner.y + 2,
        inner.width,
        &"─".repeat(inner.width as usize),
        Style::default().fg(palette.surface0).bg(palette.panel_bg),
    );

    let content = Rect::new(
        inner.x,
        inner.y + 4,
        inner.width,
        inner.height.saturating_sub(7),
    );
    let mut choice_hits = Vec::new();
    match settings.section {
        ClientSettingsSection::Theme => {
            let visible = usize::from(content.height);
            let scroll = settings.selected.saturating_sub(visible.saturating_sub(1));
            for (visible_index, (index, name)) in crate::config::THEME_NAMES
                .iter()
                .enumerate()
                .skip(scroll)
                .take(visible)
                .enumerate()
            {
                let rect = Rect::new(
                    content.x,
                    content.y + visible_index as u16,
                    content.width,
                    1,
                );
                draw_choice(
                    buffer,
                    rect,
                    name,
                    index == settings.selected,
                    super::super::settings::normalized_theme_name(name)
                        == super::super::settings::normalized_theme_name(
                            &settings.original_theme_name,
                        ),
                    palette,
                );
                choice_hits.push((rect, index));
            }
        }
        ClientSettingsSection::Indicators => {
            render_choice_section(
                buffer,
                content,
                "agent status indicators",
                "agent marks need agent glyphs off; color shows the state",
                // Same order as `StatusIndicatorStyle::ALL`.
                &[
                    "agent marks  ✻ ◎ ⬢ π ●",
                    "agent shapes  ◉ ◎ ⬢ π ●",
                    "agent letters  A X U P ●",
                    "color dots  ● ● ● ○ ·",
                    "distinct symbols  × ◐ ✓ ○ ·",
                ],
                settings.selected,
                palette,
                &mut choice_hits,
            );
        }
        ClientSettingsSection::Glyphs => {
            render_choice_section(
                buffer,
                content,
                "agent glyphs",
                "a glyph after the status dot shows which agent runs there",
                // Same order as `AgentGlyphMode::ALL`.
                &["unicode  ✻ ⌬ ↥ ⌖", "ascii  * x ^ >", "off"],
                settings.selected,
                palette,
                &mut choice_hits,
            );
        }
        ClientSettingsSection::Sound => {
            render_choice_section(
                buffer,
                content,
                "sound alerts",
                "play sounds when agents change state in background",
                &["on", "off"],
                settings.selected,
                palette,
                &mut choice_hits,
            );
        }
        ClientSettingsSection::Toast => {
            render_choice_section(
                buffer,
                content,
                "notification popups",
                "choose where background popup notifications should appear",
                &["off", "inside kelpie", "via terminal", "via system"],
                settings.selected,
                palette,
                &mut choice_hits,
            );
        }
        ClientSettingsSection::Integrations => {
            render_integrations(buffer, content, settings, palette);
        }
        ClientSettingsSection::Agents => {
            let style = Style::default().fg(palette.text).bg(palette.panel_bg);
            if settings.agent_sleep.help {
                put_text(
                    buffer,
                    content.x,
                    content.y,
                    content.width,
                    "Agent sleep saves computer resources",
                    style,
                );
                let lines = super::super::settings::agent_sleep_help_lines(content.width);
                let visible = usize::from(content.height.saturating_sub(3));
                let scroll = settings.selected.min(lines.len().saturating_sub(visible));
                for (i, line) in lines.iter().skip(scroll).take(visible).enumerate() {
                    put_text(
                        buffer,
                        content.x,
                        content.y + 2 + i as u16,
                        content.width,
                        line,
                        style,
                    );
                }
                if content.height > 1 {
                    let rect = Rect::new(content.x, content.bottom() - 1, content.width, 1);
                    draw_choice(buffer, rect, "Back to agent settings", true, false, palette);
                    choice_hits.push((rect, 0));
                }
            } else {
                let label = match settings.agent_sleep.hours {
                    Some(0) => "Agents will stay awake".to_owned(),
                    Some(1) => "Put agents to sleep after 1 hour of inactivity".to_owned(),
                    Some(hours) => format!("Put agents to sleep after {hours} hours of inactivity"),
                    None => "Agent inactivity sleep".to_owned(),
                };
                put_text(buffer, content.x, content.y, content.width, &label, style);
                let status = settings.agent_sleep.error.as_deref().unwrap_or(
                    if settings.agent_sleep.loading {
                        "Loading settings from this server..."
                    } else {
                        "Save computer resources; applies to the connected server"
                    },
                );
                put_text(
                    buffer,
                    content.x,
                    content.y + 1,
                    content.width,
                    status,
                    style.fg(palette.overlay1),
                );
                let hours = super::super::settings::AGENT_SLEEP_HOURS;
                let visible = usize::from(content.height.saturating_sub(3));
                let scroll = settings.selected.saturating_sub(visible.saturating_sub(1));
                for (offset, index) in (0..=hours.len()).skip(scroll).take(visible).enumerate() {
                    let value = hours.get(index).copied();
                    let label = match value {
                        None => "Learn more...".to_owned(),
                        Some(0) => "Never".to_owned(),
                        Some(1) => "1 hour".to_owned(),
                        Some(hours) => format!("{hours} hours"),
                    };
                    let rect =
                        Rect::new(content.x, content.y + 3 + offset as u16, content.width, 1);
                    draw_choice(
                        buffer,
                        rect,
                        &label,
                        index == settings.selected,
                        value.is_some() && settings.agent_sleep.hours == value,
                        palette,
                    );
                    choice_hits.push((rect, index));
                }
            }
        }
        ClientSettingsSection::Access => {
            let rows: Vec<String> = crate::config::AccessSetting::SHOWN
                .iter()
                .map(|setting| {
                    let state = if settings.access.get(*setting) {
                        "on"
                    } else {
                        "off"
                    };
                    format!("{}  {state}", setting.label())
                })
                .collect();
            let rows: Vec<&str> = rows.iter().map(String::as_str).collect();
            render_choice_section(
                buffer,
                content,
                "access",
                "enter toggles; applies after `kelpie server stop` and restart",
                &rows,
                settings.selected,
                palette,
                &mut choice_hits,
            );
            // Fork: the supervisor cannot write to a pane the owner typed in until the owner
            // hands it over; keep the key visible next to the switch.
            if settings.access.supervisor {
                let keys = settings
                    .handover_keys
                    .as_deref()
                    .unwrap_or("the supervisor_handoff key");
                // Below the last choice row, matching `render_choice_section`'s spacing.
                let step = 1 + u16::from(rows.len() > 2);
                let y = content
                    .y
                    .saturating_add(3)
                    .saturating_add((rows.len() as u16).saturating_sub(1) * step)
                    .saturating_add(2);
                if y < content.bottom() {
                    put_text(
                        buffer,
                        content.x,
                        y,
                        content.width,
                        &format!(
                            "bots wait on panes you typed in: press {keys} there to hand over"
                        ),
                        Style::default().fg(palette.peach).bg(palette.panel_bg),
                    );
                }
            }
        }
        ClientSettingsSection::System => {
            let rows = settings.system.switch_rows();
            let rows: Vec<&str> = rows.iter().map(String::as_str).collect();
            let description = match &settings.system.remote_label {
                Some(label) => format!("showing {label}; its server reads its own config"),
                None if settings.system.supported => {
                    "enter toggles; written to this machine's config".into()
                }
                None => "this server has no system meter".into(),
            };
            render_choice_section(
                buffer,
                content,
                "system meter",
                &description,
                &rows,
                settings.selected,
                palette,
                &mut choice_hits,
            );
            if !settings.system.can_toggle() {
                // Read-only: rows are shown but not clickable.
                choice_hits.retain(|_| false);
            }
            let details = Rect {
                y: content.y.saturating_add(6),
                height: content.height.saturating_sub(6),
                ..content
            };
            super::super::system_panel::render_system_details(
                buffer,
                details,
                &settings.system,
                palette,
            );
        }
        ClientSettingsSection::Filter => {
            let rows = [
                format!(
                    "no agent means stale  {}",
                    if settings.filter.agentless_stale {
                        "on"
                    } else {
                        "off"
                    }
                ),
                format!(
                    "stale after  {}",
                    crate::config::format_filter_stale_after(settings.filter.stale_after_ms)
                ),
            ];
            let rows: Vec<&str> = rows.iter().map(String::as_str).collect();
            render_choice_section(
                buffer,
                content,
                "sidebar filter",
                "how the active, recent and stale chips group quiet spaces",
                &rows,
                settings.selected,
                palette,
                &mut choice_hits,
            );
            let notes = [
                format!(
                    "enter steps the cutoff: {}",
                    crate::config::FILTER_STALE_AFTER_PRESETS.join(" ")
                ),
                "other values: [ui] filter_stale_after in the config file".to_owned(),
            ];
            for (offset, note) in (6u16..).zip(&notes) {
                let y = content.y.saturating_add(offset);
                if y < content.bottom() {
                    put_text(
                        buffer,
                        content.x,
                        y,
                        content.width,
                        note,
                        Style::default().fg(palette.overlay1).bg(palette.panel_bg),
                    );
                }
            }
        }
        ClientSettingsSection::Host | ClientSettingsSection::Usage => {}
    }

    let installable = settings
        .integrations
        .iter()
        .any(super::super::settings::integration_needs_install);
    let show_primary = match settings.section {
        ClientSettingsSection::Integrations => installable,
        ClientSettingsSection::Host
        | ClientSettingsSection::Usage
        | ClientSettingsSection::System
        | ClientSettingsSection::Filter => false,
        ClientSettingsSection::Agents => {
            settings.agent_sleep.help
                || settings.selected == super::super::settings::AGENT_SLEEP_HOURS.len()
                || (!settings.agent_sleep.loading && settings.agent_sleep.hours.is_some())
        }
        _ => true,
    };
    let labels = if show_primary { vec![10, 12] } else { vec![12] };
    let buttons = row(inner, &labels, 2, inner.height.saturating_sub(1));
    let (primary, close) = if show_primary {
        let primary = buttons[0];
        button(
            buffer,
            primary,
            if settings.section == ClientSettingsSection::Integrations {
                " ↵ install "
            } else if settings.section == ClientSettingsSection::Agents && settings.agent_sleep.help
            {
                " ↵ back "
            } else if settings.section == ClientSettingsSection::Agents
                && settings.selected == super::super::settings::AGENT_SLEEP_HOURS.len()
            {
                " ↵ details "
            } else {
                " ↵ apply "
            },
            Style::default()
                .fg(palette.accent_foreground())
                .bg(palette.accent)
                .add_modifier(Modifier::BOLD),
        );
        (primary, buttons[1])
    } else {
        (Rect::default(), buttons[0])
    };
    button(
        buffer,
        close,
        if settings.section == ClientSettingsSection::Agents && settings.agent_sleep.help {
            " close "
        } else {
            " esc close "
        },
        Style::default()
            .fg(palette.text)
            .bg(palette.surface0)
            .add_modifier(Modifier::BOLD),
    );
    let hint = Rect::new(inner.x, inner.bottom().saturating_sub(2), inner.width, 1);
    match (host, usage) {
        (Some(host), _) => super::host_facts_overlay::render_host_facts_section(
            buffer, content, hint, host, now_ms, palette,
        ),
        (None, Some(usage)) => {
            if let Some(toggle) = super::super::usage_panel::render_usage_section(
                buffer, content, hint, usage, now_ms, palette,
            ) {
                choice_hits.push((toggle, 0));
            }
        }
        (None, None) => put_text(
            buffer,
            hint.x,
            hint.y,
            hint.width,
            if settings.section == ClientSettingsSection::System && settings.system.can_toggle() {
                " ↑↓ select  ↵ toggle  pgup/pgdn scroll  tab section"
            } else if settings.section == ClientSettingsSection::System {
                " pgup/pgdn scroll  tab section"
            } else if settings.section == ClientSettingsSection::Filter {
                " ↑↓ select  ↵ change  tab section"
            } else if settings.section == ClientSettingsSection::Agents && settings.agent_sleep.help
            {
                " ↑↓ scroll  enter/esc back  tab section"
            } else if settings.section == ClientSettingsSection::Agents {
                " ↑↓ select  enter apply  r refresh  tab section"
            } else {
                " ↑↓ select  tab section"
            },
            Style::default().fg(palette.overlay1).bg(palette.panel_bg),
        ),
    }

    Some(OverlayRender {
        area: popup,
        primary,
        cancel: close,
        settings_popup: popup,
        settings_tabs: tab_hits,
        settings_choices: choice_hits,
        ..OverlayRender::default()
    })
}

fn render_choice_section(
    buffer: &mut Buffer,
    area: Rect,
    title: &str,
    description: &str,
    choices: &[&str],
    selected: usize,
    palette: &Palette,
    hits: &mut Vec<(Rect, usize)>,
) {
    put_text(
        buffer,
        area.x,
        area.y,
        area.width,
        title,
        Style::default()
            .fg(palette.text)
            .bg(palette.panel_bg)
            .add_modifier(Modifier::BOLD),
    );
    put_text(
        buffer,
        area.x,
        area.y + 1,
        area.width,
        description,
        Style::default().fg(palette.overlay1).bg(palette.panel_bg),
    );
    let row_gap = u16::from(choices.len() > 2);
    for (index, choice) in choices.iter().enumerate() {
        let y = area.y + 3 + index as u16 * (1 + row_gap);
        if y >= area.bottom() {
            break;
        }
        let rect = Rect::new(area.x, y, area.width, 1);
        draw_choice(buffer, rect, choice, index == selected, false, palette);
        hits.push((rect, index));
    }
}

fn render_integrations(
    buffer: &mut Buffer,
    area: Rect,
    settings: &ClientSettingsOverlay,
    palette: &Palette,
) {
    put_text(
        buffer,
        area.x,
        area.y,
        area.width,
        "agent integrations",
        Style::default()
            .fg(palette.text)
            .bg(palette.panel_bg)
            .add_modifier(Modifier::BOLD),
    );
    put_text(
        buffer,
        area.x,
        area.y + 1,
        area.width,
        "enable session restore and, where supported, direct status updates",
        Style::default().fg(palette.overlay1).bg(palette.panel_bg),
    );
    if settings.loading_integrations {
        put_text(
            buffer,
            area.x,
            area.y + 3,
            area.width,
            " loading integrations…",
            Style::default().fg(palette.overlay1).bg(palette.panel_bg),
        );
        return;
    }
    if settings.integrations.is_empty() {
        put_text(
            buffer,
            area.x,
            area.y + 3,
            area.width,
            " no integration targets available",
            Style::default().fg(palette.overlay1).bg(palette.panel_bg),
        );
        return;
    }
    for (index, integration) in settings.integrations.iter().enumerate() {
        let y = area.y + 3 + index as u16;
        if y >= area.bottom() {
            break;
        }
        let (marker, color, status) = match integration.state {
            crate::api::schema::IntegrationState::Current => ("✓", palette.green, "installed"),
            crate::api::schema::IntegrationState::Outdated => {
                ("↻", palette.yellow, "update available")
            }
            crate::api::schema::IntegrationState::NotInstalled if integration.available => {
                ("+", palette.accent, "available")
            }
            crate::api::schema::IntegrationState::NotInstalled => {
                ("–", palette.overlay0, "not found")
            }
        };
        put_text(
            buffer,
            area.x,
            y,
            3,
            &format!(" {marker}"),
            Style::default().fg(color).bg(palette.panel_bg),
        );
        put_text(
            buffer,
            area.x + 3,
            y,
            11.min(area.width.saturating_sub(3)),
            &format!("{:<9}", integration.label),
            Style::default().fg(palette.subtext0).bg(palette.panel_bg),
        );
        put_text(
            buffer,
            area.x + 14,
            y,
            area.width.saturating_sub(14),
            status,
            Style::default().fg(palette.overlay1).bg(palette.panel_bg),
        );
    }
    let message_y = area
        .y
        .saturating_add(4)
        .saturating_add(settings.integrations.len() as u16);
    for (offset, message) in settings.integration_messages.iter().take(6).enumerate() {
        let y = message_y.saturating_add(offset as u16);
        if y >= area.bottom() {
            break;
        }
        put_text(
            buffer,
            area.x,
            y,
            area.width,
            &format!(" {message}"),
            Style::default().fg(palette.overlay1).bg(palette.panel_bg),
        );
    }
    if settings.installing_integrations && message_y < area.bottom() {
        put_text(
            buffer,
            area.x,
            message_y,
            area.width,
            " installing…",
            Style::default().fg(palette.overlay1).bg(palette.panel_bg),
        );
    }
}

enum ThemePickerRow {
    Group(&'static str),
    Theme(usize),
}

fn theme_picker_rows() -> Vec<ThemePickerRow> {
    let mut rows = Vec::new();
    let mut group = None;
    for name in crate::config::grouped_theme_names() {
        let label = if crate::config::theme_is_light(name) {
            "light"
        } else {
            "dark"
        };
        if group != Some(label) {
            rows.push(ThemePickerRow::Group(label));
            group = Some(label);
        }
        if let Some(index) = crate::config::THEME_NAMES
            .iter()
            .position(|candidate| *candidate == name)
        {
            rows.push(ThemePickerRow::Theme(index));
        }
    }
    rows
}

fn render_theme_picker(
    buffer: &mut Buffer,
    settings: &ClientSettingsOverlay,
    palette: &Palette,
) -> Option<OverlayRender> {
    let rows = theme_picker_rows();
    let height = (rows.len() as u16).saturating_add(7);
    let popup = popup(buffer.area, 40, height)?;
    let inner = panel(buffer, popup, palette.accent, palette.panel_bg)?;
    if inner.width < 16 || inner.height < 6 {
        return None;
    }
    put_text(
        buffer,
        inner.x,
        inner.y,
        inner.width,
        " theme",
        Style::default()
            .fg(palette.text)
            .bg(palette.panel_bg)
            .add_modifier(Modifier::BOLD),
    );
    put_text(
        buffer,
        inner.x,
        inner.y + 1,
        inner.width,
        &"─".repeat(inner.width as usize),
        Style::default().fg(palette.surface0).bg(palette.panel_bg),
    );

    let list = Rect::new(
        inner.x,
        inner.y + 2,
        inner.width,
        inner.height.saturating_sub(4),
    );
    let visible = usize::from(list.height);
    let selected_row = rows
        .iter()
        .position(|row| matches!(row, ThemePickerRow::Theme(index) if *index == settings.selected))
        .unwrap_or(0);
    let scroll = selected_row.saturating_sub(visible.saturating_sub(1));
    let original = super::super::settings::normalized_theme_name(&settings.original_theme_name);
    let mut choice_hits = Vec::new();
    for (offset, row) in rows.iter().skip(scroll).take(visible).enumerate() {
        let rect = Rect::new(list.x, list.y + offset as u16, list.width, 1);
        match row {
            ThemePickerRow::Group(label) => put_text(
                buffer,
                rect.x,
                rect.y,
                rect.width,
                &format!(" {label}"),
                Style::default()
                    .fg(palette.overlay1)
                    .bg(palette.panel_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            ThemePickerRow::Theme(index) => {
                let Some(name) = crate::config::THEME_NAMES.get(*index) else {
                    continue;
                };
                draw_choice(
                    buffer,
                    rect,
                    name,
                    *index == settings.selected,
                    super::super::settings::normalized_theme_name(name) == original,
                    palette,
                );
                choice_hits.push((rect, *index));
            }
        }
    }

    put_text(
        buffer,
        inner.x,
        inner.bottom().saturating_sub(2),
        inner.width,
        " ↑↓ preview  ✓ current",
        Style::default().fg(palette.overlay1).bg(palette.panel_bg),
    );
    let buttons = row(inner, &[10, 12], 2, inner.height.saturating_sub(1));
    button(
        buffer,
        buttons[0],
        " ↵ save ",
        Style::default()
            .fg(palette.accent_foreground())
            .bg(palette.accent)
            .add_modifier(Modifier::BOLD),
    );
    button(
        buffer,
        buttons[1],
        " esc revert ",
        Style::default()
            .fg(palette.text)
            .bg(palette.surface0)
            .add_modifier(Modifier::BOLD),
    );

    Some(OverlayRender {
        area: popup,
        primary: buttons[0],
        cancel: buttons[1],
        settings_popup: popup,
        settings_choices: choice_hits,
        ..OverlayRender::default()
    })
}
