use super::*;
use crossterm::event::{KeyCode, KeyModifiers};

pub(super) const AGENT_SLEEP_HOURS: &[u32] = &[0, 1, 3, 6, 12, 24, 48, 72];

const AGENT_SLEEP_HELP: &[&str] = &[
    "Kelpie keeps the conversation and its place in your workspace.",
    "It stops inactive agents and their owned tool processes. Select the existing pane to resume the same conversation.",
    "Shared tools stay running while other conversations use them. Resource release can take a little longer after an agent sleeps.",
    "During resume, text waits until the saved conversation is ready. You can press Esc to dismiss a visible startup notice.",
    "Tools reconnect. Browser page state and in-memory variables restart. Files, saved conversations, and saved browser profiles remain.",
    "Active work, approvals, and unsent drafts prevent sleep. Unsupported or uncertain sessions stay awake.",
];

pub(super) fn agent_sleep_help_lines(width: u16) -> Vec<String> {
    let width = usize::from(width.max(1));
    let mut lines = Vec::new();
    for paragraph in AGENT_SLEEP_HELP {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        let mut line = String::new();
        for word in paragraph.split_whitespace() {
            if !line.is_empty() && line.len() + 1 + word.len() > width {
                lines.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
        if !line.is_empty() {
            lines.push(line);
        }
    }
    lines
}

fn agent_sleep_index(hours: u32) -> usize {
    AGENT_SLEEP_HOURS
        .iter()
        .position(|h| *h == hours)
        .unwrap_or(5)
}

/// Canonical built-in name for a configured theme, so aliases (`tokyonight`, `latte`,
/// `catppuccin-mocha`) select and mark the theme they resolve to.
pub(super) fn normalized_theme_name(name: &str) -> String {
    crate::config::canonical_theme_name(name)
        .map(str::to_owned)
        .unwrap_or_else(|| name.to_lowercase().replace([' ', '_'], "-"))
}

fn theme_index(name: &str) -> usize {
    let normalized = normalized_theme_name(name);
    crate::config::THEME_NAMES
        .iter()
        .position(|candidate| normalized_theme_name(candidate) == normalized)
        .unwrap_or(0)
}

fn indicator_index(style: crate::config::StatusIndicatorStyle) -> usize {
    crate::config::StatusIndicatorStyle::ALL
        .iter()
        .position(|candidate| *candidate == style)
        .unwrap_or(0)
}

fn glyph_mode_index(mode: crate::config::AgentGlyphMode) -> usize {
    crate::config::AgentGlyphMode::ALL
        .iter()
        .position(|candidate| *candidate == mode)
        .unwrap_or(0)
}

fn toast_index(delivery: crate::config::ToastDelivery) -> usize {
    match delivery {
        crate::config::ToastDelivery::Off => 0,
        crate::config::ToastDelivery::Kelpie => 1,
        crate::config::ToastDelivery::Terminal => 2,
        crate::config::ToastDelivery::System => 3,
    }
}

pub(super) fn integration_needs_install(info: &crate::api::schema::IntegrationInfo) -> bool {
    info.state == crate::api::schema::IntegrationState::Outdated
        || info.available && info.state == crate::api::schema::IntegrationState::NotInstalled
}

impl ClientShellState {
    pub(super) fn open_settings_overlay(&mut self) {
        self.overlay = Some(ClientShellOverlay::Settings(ClientSettingsOverlay {
            section: ClientSettingsSection::Theme,
            selected: theme_index(&self.config.theme_name),
            original_theme_name: self.config.theme_name.clone(),
            original_palette: self.config.palette.clone(),
            theme_preview: None,
            integrations: Vec::new(),
            integration_messages: Vec::new(),
            loading_integrations: false,
            installing_integrations: false,
            theme_picker: false,
            host: None,
            access: self.config.access,
            handover_keys: super::delegate::handover_keys(&self.config.keybinds),
            usage: Default::default(),
            system: Default::default(),
            filter: self.filter_settings(),
            agent_sleep: Box::default(),
        }));
    }

    pub(super) fn filter_settings(&self) -> FilterSettings {
        FilterSettings {
            agentless_stale: self.config.filter_agentless_stale,
            stale_after_ms: self.config.filter_stale_after_ms,
        }
    }

    /// Settings -> filter: row 0 flips the agentless rule, row 1 steps the cutoff
    /// to the next preset.
    fn apply_filter_setting(&mut self, row: usize, outcome: &mut ClientShellInput) {
        let current = self.filter_settings();
        // The reload inside the save reads the global config path; record the one
        // value just written so the section and the sidebar use it even before the
        // reload lands. The other value keeps whatever the reload read.
        match row {
            0 => {
                let enabled = !current.agentless_stale;
                let edit = crate::config::ConfigEdit::FilterAgentlessStale(enabled);
                if self.save_settings_edit(edit, outcome) {
                    self.config.filter_agentless_stale = enabled;
                }
            }
            1 => {
                let preset = crate::config::next_filter_stale_after_preset(current.stale_after_ms);
                let Some(value) = crate::config::StaleAfterConfig::parse(preset) else {
                    return;
                };
                let edit = crate::config::ConfigEdit::FilterStaleAfter(preset);
                if self.save_settings_edit(edit, outcome) {
                    self.config.filter_stale_after_ms = value.as_millis();
                }
            }
            _ => return,
        }
        self.sync_settings_filter();
    }

    /// Copies the current filter settings into the open settings overlay, so the
    /// section follows a live config reload as well as its own saves.
    pub(super) fn sync_settings_filter(&mut self) {
        let current = self.filter_settings();
        if let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() {
            settings.filter = current;
        }
    }

    /// Theme picker: the settings theme list on its own, grouped dark then light.
    /// Moving the cursor previews the palette; Enter saves `theme.name`; Esc reverts.
    pub(super) fn open_theme_picker_overlay(&mut self) {
        self.open_settings_overlay();
        if let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() {
            settings.theme_picker = true;
        }
    }

    fn selected_index_for_settings_section(&self, section: ClientSettingsSection) -> usize {
        match section {
            ClientSettingsSection::Theme => theme_index(&self.config.theme_name),
            ClientSettingsSection::Indicators => indicator_index(self.config.status_indicators),
            ClientSettingsSection::Glyphs => glyph_mode_index(self.config.agent_glyphs),
            ClientSettingsSection::Sound => usize::from(!self.config.sound_enabled),
            ClientSettingsSection::Toast => toast_index(self.config.toast_delivery),
            ClientSettingsSection::Agents => match self.overlay.as_ref() {
                Some(ClientShellOverlay::Settings(settings)) => {
                    agent_sleep_index(settings.agent_sleep.hours.unwrap_or(24))
                }
                _ => agent_sleep_index(24),
            },
            ClientSettingsSection::Integrations
            | ClientSettingsSection::Access
            | ClientSettingsSection::Host
            | ClientSettingsSection::Usage
            | ClientSettingsSection::System
            | ClientSettingsSection::Filter => 0,
        }
    }

    pub(super) fn select_settings_section(
        &mut self,
        section: ClientSettingsSection,
        outcome: &mut ClientShellInput,
    ) {
        let selected = self.selected_index_for_settings_section(section);
        let request_integrations = matches!(section, ClientSettingsSection::Integrations)
            && matches!(
                self.overlay,
                Some(ClientShellOverlay::Settings(ClientSettingsOverlay {
                    loading_integrations: false,
                    installing_integrations: false,
                    ..
                }))
            );
        if let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() {
            settings.section = section;
            settings.selected = selected;
        }
        if request_integrations {
            self.queue_integration_list(outcome, true);
        }
        if section == ClientSettingsSection::Host {
            self.ensure_settings_host_facts(outcome);
        }
        if section == ClientSettingsSection::Usage {
            let (_, now_ms) = self.sidebar_clock();
            self.sync_settings_usage(now_ms);
        }
        if section == ClientSettingsSection::System {
            self.sync_settings_system();
        }
        if section == ClientSettingsSection::Filter {
            self.sync_settings_filter();
        }
        if section == ClientSettingsSection::Agents {
            self.request_agent_sleep_settings(None, outcome);
        }
        outcome.repaint = true;
    }

    fn move_settings_section(&mut self, delta: isize, outcome: &mut ClientShellInput) {
        let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_ref() else {
            return;
        };
        let current = ClientSettingsSection::ALL
            .iter()
            .position(|section| *section == settings.section)
            .unwrap_or(0);
        let next = (current as isize + delta).rem_euclid(ClientSettingsSection::ALL.len() as isize)
            as usize;
        self.select_settings_section(ClientSettingsSection::ALL[next], outcome);
    }

    fn settings_choice_count(&self) -> usize {
        match self.overlay.as_ref() {
            Some(ClientShellOverlay::Settings(settings)) => match settings.section {
                ClientSettingsSection::Theme => crate::config::THEME_NAMES.len(),
                ClientSettingsSection::Indicators => crate::config::StatusIndicatorStyle::ALL.len(),
                ClientSettingsSection::Glyphs => crate::config::AgentGlyphMode::ALL.len(),
                ClientSettingsSection::Sound => 2,
                ClientSettingsSection::Toast => 4,
                ClientSettingsSection::Agents => {
                    if settings.agent_sleep.help {
                        let popup = self.hits.settings_popup;
                        let lines = agent_sleep_help_lines(popup.width.saturating_sub(2));
                        let visible = usize::from(popup.height.saturating_sub(12));
                        lines.len().saturating_sub(visible).saturating_add(1)
                    } else {
                        AGENT_SLEEP_HOURS.len() + 1
                    }
                }
                ClientSettingsSection::Integrations => settings.integrations.len(),
                ClientSettingsSection::Access => crate::config::AccessSetting::SHOWN.len(),
                ClientSettingsSection::Host | ClientSettingsSection::Usage => 0,
                ClientSettingsSection::System | ClientSettingsSection::Filter => 2,
            },
            _ => 0,
        }
    }

    pub(super) fn move_settings_selection(&mut self, delta: isize) {
        let count = self.settings_choice_count();
        let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() else {
            return;
        };
        if count == 0 {
            settings.selected = 0;
            return;
        }
        if settings.theme_picker && settings.section == ClientSettingsSection::Theme {
            // Step through the grouped display order, not THEME_NAMES order.
            let order: Vec<usize> = crate::config::grouped_theme_names()
                .map(theme_index)
                .collect();
            let position = order
                .iter()
                .position(|index| *index == settings.selected)
                .unwrap_or(0);
            let next = (position as isize + delta).clamp(0, order.len() as isize - 1) as usize;
            settings.selected = order.get(next).copied().unwrap_or(settings.selected);
        } else {
            settings.selected = (settings.selected as isize + delta)
                .clamp(0, count.saturating_sub(1) as isize)
                as usize;
        }
        if settings.section == ClientSettingsSection::Theme {
            self.preview_selected_theme();
        }
    }

    pub(super) fn select_settings_choice(&mut self, index: usize) {
        let count = self.settings_choice_count();
        if let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() {
            if count > 0 {
                settings.selected = index.min(count - 1);
            }
        }
        if matches!(
            self.overlay,
            Some(ClientShellOverlay::Settings(ClientSettingsOverlay {
                section: ClientSettingsSection::Theme,
                ..
            }))
        ) {
            self.preview_selected_theme();
        }
    }

    fn preview_selected_theme(&mut self) {
        let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() else {
            return;
        };
        let Some(name) = crate::config::THEME_NAMES.get(settings.selected) else {
            return;
        };
        settings.theme_preview = Some((*name).to_owned());
        self.config.theme_name = (*name).to_owned();
        self.config.palette = crate::app::client_palette_for_theme(
            &self.config.theme_runtime,
            name,
            &self.host_theme,
        );
    }

    pub(super) fn cancel_settings_overlay(&mut self) {
        let Some(ClientShellOverlay::Settings(settings)) = self.overlay.take() else {
            return;
        };
        self.config.theme_name = settings.original_theme_name;
        self.config.palette = settings.original_palette;
    }

    pub(super) fn save_settings_edit(
        &mut self,
        edit: crate::config::ConfigEdit<'_>,
        outcome: &mut ClientShellInput,
    ) -> bool {
        if let Err(error) = crate::config::write_edit_at(&self.config.local_config_path, edit) {
            self.set_endpoint_error(error);
            outcome.repaint = true;
            return false;
        }
        self.reload_client_config();
        self.push_endpoint_method_with_kind(
            crate::api::schema::Method::ServerReloadConfig(
                crate::api::schema::EmptyParams::default(),
            ),
            PendingEndpointKind::ReloadConfig,
            outcome,
        );
        outcome.repaint = true;
        true
    }

    pub(super) fn apply_settings_choice(&mut self, outcome: &mut ClientShellInput) {
        let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_ref() else {
            return;
        };
        let section = settings.section;
        let selected = settings.selected;
        match section {
            ClientSettingsSection::Theme => {
                let Some(name) = crate::config::THEME_NAMES.get(selected).copied() else {
                    return;
                };
                if self.save_settings_edit(crate::config::ConfigEdit::Theme(name), outcome) {
                    self.overlay = None;
                }
            }
            ClientSettingsSection::Indicators => {
                let Some(style) = crate::config::StatusIndicatorStyle::ALL
                    .get(selected)
                    .copied()
                else {
                    return;
                };
                self.save_settings_edit(
                    crate::config::ConfigEdit::StatusIndicators(style),
                    outcome,
                );
            }
            ClientSettingsSection::Glyphs => {
                let Some(mode) = crate::config::AgentGlyphMode::ALL.get(selected).copied() else {
                    return;
                };
                self.save_settings_edit(crate::config::ConfigEdit::AgentGlyphs(mode), outcome);
            }
            ClientSettingsSection::Sound => {
                self.save_settings_edit(crate::config::ConfigEdit::Sound(selected == 0), outcome);
            }
            ClientSettingsSection::Toast => {
                let delivery = match selected {
                    0 => crate::config::ToastDelivery::Off,
                    1 => crate::config::ToastDelivery::Kelpie,
                    2 => crate::config::ToastDelivery::Terminal,
                    _ => crate::config::ToastDelivery::System,
                };
                self.save_settings_edit(
                    crate::config::ConfigEdit::ToastDelivery(delivery),
                    outcome,
                );
            }
            ClientSettingsSection::Integrations => self.install_recommended_integrations(outcome),
            ClientSettingsSection::Agents => {
                let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() else {
                    return;
                };
                if settings.agent_sleep.help || selected == AGENT_SLEEP_HOURS.len() {
                    settings.agent_sleep.help = !settings.agent_sleep.help;
                    settings.selected = if settings.agent_sleep.help {
                        0
                    } else {
                        agent_sleep_index(settings.agent_sleep.hours.unwrap_or(24))
                    };
                    outcome.repaint = true;
                } else if settings.agent_sleep.endpoint.as_ref() != Some(&self.active_endpoint_id) {
                    // The visible value belongs to another server. Load this server's
                    // policy before allowing an edit; never apply an old selection to it.
                    self.request_agent_sleep_settings(None, outcome);
                } else if !settings.agent_sleep.loading && settings.agent_sleep.hours.is_some() {
                    if let Some(hours) = AGENT_SLEEP_HOURS.get(selected).copied() {
                        self.request_agent_sleep_settings(Some(hours), outcome);
                    }
                }
            }
            ClientSettingsSection::Access => {
                let Some(setting) = crate::config::AccessSetting::SHOWN.get(selected).copied()
                else {
                    return;
                };
                let enabled = !self.config.access.get(setting);
                if self.save_settings_edit(
                    crate::config::ConfigEdit::Access(setting, enabled),
                    outcome,
                ) {
                    // The reload reads the global config path; record the value just
                    // written so the section shows it even before the reload lands.
                    self.config.access.set(setting, enabled);
                    let access = self.config.access;
                    if let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() {
                        settings.access = access;
                    }
                    if setting == crate::config::AccessSetting::Supervisor && enabled {
                        // Fork: bots cannot write to a pane the owner typed in until the
                        // owner hands it over; say how, once, when the switch goes on.
                        let keys = super::delegate::handover_keys(&self.config.keybinds)
                            .unwrap_or_else(|| "the supervisor_handoff key".into());
                        self.copy_feedback = Some(crate::app::state::CopyFeedback {
                            // Key first: the toast is one unwrapped line.
                            message: format!(
                                "press {keys} in a pane to hand it to bots (after restart)"
                            ),
                        });
                        self.copy_feedback_deadline =
                            Some(std::time::Instant::now() + std::time::Duration::from_secs(10));
                    }
                }
            }
            // Read-only: nothing to apply.
            ClientSettingsSection::Host => {}
            ClientSettingsSection::Usage => self.toggle_usage(outcome),
            ClientSettingsSection::System => {
                let selected = match self.overlay.as_ref() {
                    Some(ClientShellOverlay::Settings(settings)) => settings.selected,
                    _ => return,
                };
                self.toggle_system(selected, outcome);
            }
            ClientSettingsSection::Filter => self.apply_filter_setting(selected, outcome),
        }
    }

    fn request_agent_sleep_settings(&mut self, hours: Option<u32>, outcome: &mut ClientShellInput) {
        let endpoint = self.active_endpoint_id.clone();
        if let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() {
            if settings.agent_sleep.loading
                && settings.agent_sleep.endpoint.as_ref() == Some(&endpoint)
            {
                return;
            }
            if settings.agent_sleep.endpoint.as_ref() != Some(&endpoint) {
                settings.agent_sleep.hours = None;
            }
            settings.agent_sleep.endpoint = Some(endpoint);
            settings.agent_sleep.loading = true;
            settings.agent_sleep.error = None;
            settings.agent_sleep.request_id = None;
        } else {
            return;
        }
        let method = match hours {
            Some(after_hours) => crate::api::schema::Method::SessionSleepSettingsSet(
                crate::api::schema::AgentSleepSettingsParams { after_hours },
            ),
            None => crate::api::schema::Method::SessionSleepSettingsGet(
                crate::api::schema::EmptyParams::default(),
            ),
        };
        let action_index = outcome.actions.len();
        if self.push_endpoint_method_with_kind(
            method,
            PendingEndpointKind::AgentSleepSettings,
            outcome,
        ) {
            if let (
                Some(ClientShellOverlay::Settings(settings)),
                Some(ClientShellAction::Endpoint { request, .. }),
            ) = (self.overlay.as_mut(), outcome.actions.get(action_index))
            {
                settings.agent_sleep.request_id = Some(request.id.clone());
            }
        } else if let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() {
            settings.agent_sleep.loading = false;
            settings.agent_sleep.error =
                Some("Sleep settings are unavailable on this server.".into());
        }
    }

    fn queue_integration_list(&mut self, outcome: &mut ClientShellInput, clear_messages: bool) {
        if let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() {
            settings.loading_integrations = true;
            if clear_messages {
                settings.integration_messages.clear();
            }
        }
        if !self.push_endpoint_method_with_kind(
            crate::api::schema::Method::IntegrationList(crate::api::schema::EmptyParams::default()),
            PendingEndpointKind::IntegrationList,
            outcome,
        ) {
            if let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() {
                settings.loading_integrations = false;
            }
        }
    }

    fn install_recommended_integrations(&mut self, outcome: &mut ClientShellInput) {
        if self.pending_integration_installs > 0 {
            return;
        }
        let targets = match self.overlay.as_ref() {
            Some(ClientShellOverlay::Settings(settings)) => settings
                .integrations
                .iter()
                .filter(|integration| integration_needs_install(integration))
                .map(|integration| integration.target)
                .collect::<Vec<_>>(),
            _ => return,
        };
        if targets.is_empty() {
            return;
        }
        if let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() {
            settings.installing_integrations = true;
            settings.integration_messages.clear();
        }
        self.pending_integration_installs = 0;
        for target in targets {
            if self.push_endpoint_method_with_kind(
                crate::api::schema::Method::IntegrationInstall(
                    crate::api::schema::IntegrationInstallParams { target },
                ),
                PendingEndpointKind::IntegrationInstall,
                outcome,
            ) {
                self.pending_integration_installs += 1;
            }
        }
        if self.pending_integration_installs == 0 {
            if let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() {
                settings.installing_integrations = false;
            }
        }
        outcome.repaint = true;
    }

    pub(super) fn handle_settings_endpoint_result(
        &mut self,
        kind: PendingEndpointKind,
        result: Result<crate::api::schema::ResponseResult, ClientShellEndpointError>,
        request_id: &str,
    ) -> (bool, Vec<ClientShellAction>) {
        match kind {
            PendingEndpointKind::AgentSleepSettings => {
                if let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() {
                    if settings.agent_sleep.request_id.as_deref() != Some(request_id)
                        || settings.agent_sleep.endpoint.as_ref() != Some(&self.active_endpoint_id)
                    {
                        return (false, Vec::new());
                    }
                    settings.agent_sleep.loading = false;
                    settings.agent_sleep.request_id = None;
                    match result {
                        Ok(crate::api::schema::ResponseResult::AgentSleepSettings {
                            after_hours,
                        }) => {
                            settings.agent_sleep.hours = Some(after_hours);
                            if settings.section == ClientSettingsSection::Agents
                                && !settings.agent_sleep.help
                            {
                                settings.selected = agent_sleep_index(after_hours);
                            }
                            settings.agent_sleep.error = None;
                        }
                        Ok(_) => {
                            settings.agent_sleep.error =
                                Some("The server returned an unexpected settings response.".into())
                        }
                        Err(error) => settings.agent_sleep.error = Some(error.message),
                    }
                }
                (true, Vec::new())
            }
            PendingEndpointKind::IntegrationList => {
                if let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() {
                    settings.loading_integrations = false;
                    match result {
                        Ok(crate::api::schema::ResponseResult::IntegrationList {
                            integrations,
                        }) => {
                            settings.integrations = integrations;
                            settings.selected = settings
                                .selected
                                .min(settings.integrations.len().saturating_sub(1));
                        }
                        Ok(_) => {
                            self.set_endpoint_error(
                                "endpoint returned an unexpected integration list result",
                            );
                        }
                        Err(_) => {}
                    }
                }
                (true, Vec::new())
            }
            PendingEndpointKind::IntegrationInstall => {
                let cancelled = result
                    .as_ref()
                    .is_err_and(|error| error.code.as_deref() == Some("endpoint_cancelled"));
                self.pending_integration_installs =
                    self.pending_integration_installs.saturating_sub(1);
                if let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() {
                    match result {
                        Ok(crate::api::schema::ResponseResult::IntegrationInstall {
                            details,
                            ..
                        }) => settings.integration_messages.extend(details.messages),
                        Ok(_) => settings
                            .integration_messages
                            .push("endpoint returned an unexpected integration result".into()),
                        Err(error) => settings.integration_messages.push(error.message),
                    }
                    settings.installing_integrations = self.pending_integration_installs > 0;
                }
                let actions = if !cancelled
                    && self.pending_integration_installs == 0
                    && matches!(self.overlay, Some(ClientShellOverlay::Settings(_)))
                {
                    let mut deferred = ClientShellInput::default();
                    self.queue_integration_list(&mut deferred, false);
                    deferred.actions
                } else {
                    Vec::new()
                };
                (true, actions)
            }
            _ => (false, Vec::new()),
        }
    }

    pub(super) fn route_settings_key(
        &mut self,
        key: &crate::input::TerminalKey,
        outcome: &mut ClientShellInput,
    ) -> bool {
        if !matches!(self.overlay, Some(ClientShellOverlay::Settings(_))) {
            return false;
        }
        let (code, modifiers) = crate::config::normalize_key_combo((key.code, key.modifiers));
        if code == KeyCode::Esc {
            if let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() {
                if settings.section == ClientSettingsSection::Agents && settings.agent_sleep.help {
                    settings.agent_sleep.help = false;
                    settings.selected = agent_sleep_index(settings.agent_sleep.hours.unwrap_or(24));
                    outcome.repaint = true;
                    return true;
                }
            }
            if !matches!(
                self.overlay,
                Some(ClientShellOverlay::Settings(ClientSettingsOverlay {
                    installing_integrations: true,
                    ..
                }))
            ) {
                self.cancel_settings_overlay();
                outcome.repaint = true;
            }
            return true;
        }
        let theme_picker = matches!(
            self.overlay,
            Some(ClientShellOverlay::Settings(ClientSettingsOverlay {
                theme_picker: true,
                ..
            }))
        );
        if theme_picker
            && matches!(
                code,
                KeyCode::Tab
                    | KeyCode::BackTab
                    | KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Char('h')
                    | KeyCode::Char('l')
            )
        {
            return true;
        }
        if matches!(code, KeyCode::Tab | KeyCode::Right | KeyCode::Char('l'))
            && modifiers.is_empty()
        {
            self.move_settings_section(1, outcome);
            return true;
        }
        if matches!(code, KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h'))
            && modifiers.difference(KeyModifiers::SHIFT).is_empty()
        {
            self.move_settings_section(-1, outcome);
            return true;
        }
        if self.route_settings_host_key(key, outcome) {
            return true;
        }
        if self.route_settings_usage_key(key, outcome) {
            return true;
        }
        if self.route_settings_system_key(key, outcome) {
            return true;
        }
        if code == KeyCode::Char('r')
            && modifiers.is_empty()
            && matches!(self.overlay.as_ref(), Some(ClientShellOverlay::Settings(settings))
                if settings.section == ClientSettingsSection::Agents && !settings.agent_sleep.help)
        {
            self.request_agent_sleep_settings(None, outcome);
            outcome.repaint = true;
            return true;
        }
        if matches!(code, KeyCode::Up | KeyCode::Char('k')) && modifiers.is_empty() {
            self.move_settings_selection(-1);
            outcome.repaint = true;
            return true;
        }
        if matches!(code, KeyCode::Down | KeyCode::Char('j')) && modifiers.is_empty() {
            self.move_settings_selection(1);
            outcome.repaint = true;
            return true;
        }
        if matches!(code, KeyCode::Enter | KeyCode::Char(' ')) && modifiers.is_empty() {
            self.apply_settings_choice(outcome);
            return true;
        }
        true
    }
}
