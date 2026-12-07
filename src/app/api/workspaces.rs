use std::path::PathBuf;

use crate::api::schema::{
    EventData, EventEnvelope, EventKind, ResponseResult, WorkspaceCloseParams,
    WorkspaceCreateParams, WorkspaceMoveBlockParams, WorkspaceMoveParams, WorkspaceRenameParams,
    WorkspaceReportMetadataParams, WorkspaceSearchParams, WorkspaceTarget,
};
use crate::app::App;

use super::super::api_helpers::{normalize_metadata_source, normalize_metadata_ttl};
use super::responses::{encode_error, encode_success};

impl App {
    pub(super) fn handle_workspace_list(&mut self, id: String) -> String {
        encode_success(
            id,
            ResponseResult::WorkspaceList {
                workspaces: self.workspace_list_info(),
            },
        )
    }

    /// `workspace.search`: the `workspace.list` entries that match the filter, in list
    /// order. Facts come from the same sources as the client-shell snapshot, so the
    /// sidebar filter and this method agree.
    pub(super) fn handle_workspace_search(
        &mut self,
        id: String,
        params: WorkspaceSearchParams,
    ) -> String {
        use crate::workspace_filter as filter;

        let text = match params
            .text
            .as_deref()
            .map(filter::validate_text)
            .transpose()
        {
            Ok(text) => text,
            Err(message) => return encode_error(id, "invalid_request", message),
        };
        let (agents, other_agents) = match filter::parse_agent_names(&params.agents) {
            Ok(agents) => agents,
            Err(message) => return encode_error(id, "invalid_request", message),
        };
        let stale_after_ms = params
            .stale_after_ms
            .unwrap_or(filter::DEFAULT_STALE_AFTER_MS);
        if !(filter::MIN_STALE_AFTER_MS..=filter::MAX_STALE_AFTER_MS).contains(&stale_after_ms) {
            return encode_error(
                id,
                "invalid_request",
                format!(
                    "stale_after_ms must be between {} and {}",
                    filter::MIN_STALE_AFTER_MS,
                    filter::MAX_STALE_AFTER_MS
                ),
            );
        }
        let rule = filter::ActivityRule {
            stale_after_ms,
            agentless_stale: params.agentless_stale.unwrap_or(true),
        };
        let workspace_filter = filter::WorkspaceFilter {
            text: text.map(filter::TextQuery::new).unwrap_or_default(),
            agents,
            other_agents,
            activity: params.activity.map(|activity| match activity {
                crate::api::schema::WorkspaceActivityFilter::Active => {
                    filter::ActivityGroup::Active
                }
                crate::api::schema::WorkspaceActivityFilter::Recent => {
                    filter::ActivityGroup::Recent
                }
                crate::api::schema::WorkspaceActivityFilter::Stale => filter::ActivityGroup::Stale,
            }),
        };
        if !workspace_filter.is_active() {
            // Nothing narrows the list: answer exactly as workspace.list does.
            return self.handle_workspace_list(id);
        }
        // Collect only what the requested dimensions read. The directory is the
        // workspace's server-side active tab; a TUI sidebar searches the tab that client
        // shows, so the two can differ while clients look at different tabs.
        let needs_text = !workspace_filter.text.is_empty();
        let needs_activity = workspace_filter.activity.is_some();
        let needs_agents = needs_activity || !agents.is_empty() || other_agents;
        let activity_facts = needs_activity.then(|| self.supervisor_activity_facts());
        let now_ms = crate::supervisor::now_ms();
        let workspaces = self
            .state
            .workspaces
            .iter()
            .enumerate()
            .filter_map(|(ws_idx, workspace)| {
                // The full row (its label may need a process directory lookup) is built
                // only for a match; the label is read before that only for text.
                let label = needs_text.then(|| {
                    workspace.display_name_from(&self.state.terminals, &self.terminal_runtimes)
                });
                let (aggregate, seen) = workspace.aggregate_state(&self.state.terminals);
                let agent_status = super::super::api_helpers::pane_agent_status(aggregate, seen);
                let branch = needs_text.then(|| workspace.branch()).flatten();
                let cwd = if needs_text {
                    self.resolved_new_workspace_cwd_from_tab(ws_idx, Some(workspace.active_tab))
                        .display()
                        .to_string()
                } else {
                    String::new()
                };
                let (last_activity_ms, open_questions) =
                    activity_facts.as_ref().map_or((None, 0), |facts| {
                        let activity = self.workspace_activity(ws_idx, facts);
                        (activity.last_activity_ms, activity.open_questions)
                    });
                let panes = if needs_agents {
                    self.workspace_agent_facts(ws_idx)
                } else {
                    Vec::new()
                };
                let facts = filter::WorkspaceFacts {
                    label: label.as_deref().unwrap_or_default(),
                    cwd: &cwd,
                    branch: branch.as_deref(),
                    idle_ms: last_activity_ms.map(|last| now_ms.saturating_sub(last)),
                    ..filter::WorkspaceFacts::default()
                }
                .with_panes(agent_status, open_questions, panes);
                filter::matches(&facts, &workspace_filter, rule)
                    .then(|| self.workspace_info(ws_idx))
            })
            .collect::<Vec<_>>();
        encode_success(id, ResponseResult::WorkspaceList { workspaces })
    }

    /// The agent panes of one workspace as the filter sees them: status, agent label
    /// and the `background_jobs` token. The same values `agent.list` reports, read
    /// straight from terminal state, with no directory or process lookups.
    fn workspace_agent_facts(
        &self,
        ws_idx: usize,
    ) -> Vec<crate::workspace_filter::PaneAgentFact<'_>> {
        let Some(workspace) = self.state.workspaces.get(ws_idx) else {
            return Vec::new();
        };
        workspace
            .tabs
            .iter()
            .flat_map(|tab| tab.layout.pane_ids())
            .filter_map(|pane_id| {
                let pane = workspace.pane_state(pane_id)?;
                let terminal = self.state.terminals.get(&pane.attached_terminal_id)?;
                terminal
                    .is_agent_terminal()
                    .then(|| crate::workspace_filter::PaneAgentFact {
                        status: super::super::api_helpers::pane_agent_status(
                            terminal.state,
                            pane.seen,
                        ),
                        agent: terminal.effective_agent_label(),
                        background_jobs: terminal.metadata_tokens.get("background_jobs"),
                    })
            })
            .collect()
    }

    pub(super) fn handle_workspace_get(&mut self, id: String, target: WorkspaceTarget) -> String {
        let Some(index) = self.parse_workspace_id(&target.workspace_id) else {
            return workspace_not_found(id, &target.workspace_id);
        };
        let Some(_) = self.state.workspaces.get(index) else {
            return workspace_not_found(id, &target.workspace_id);
        };

        encode_success(
            id,
            ResponseResult::WorkspaceInfo {
                workspace: self.workspace_info(index),
            },
        )
    }

    pub(super) fn handle_workspace_create(
        &mut self,
        id: String,
        params: WorkspaceCreateParams,
    ) -> String {
        let source_workspace_index = if params.cwd.is_some() {
            None
        } else {
            match params.source_workspace_id.as_deref() {
                Some(workspace_id) => match self
                    .parse_workspace_id(workspace_id)
                    .filter(|index| self.state.workspaces.get(*index).is_some())
                {
                    Some(index) => Some(index),
                    None => return workspace_not_found(id, workspace_id),
                },
                None => self.workspace_creation_source(),
            }
        };
        let cwd = params.cwd.map(PathBuf::from).unwrap_or_else(|| {
            source_workspace_index.map_or_else(
                || self.resolve_new_terminal_cwd(None),
                |index| self.resolved_new_workspace_cwd_from(index),
            )
        });
        let extra_env = match super::env::normalize_launch_env(params.env) {
            Ok(env) => env,
            Err((code, message)) => return encode_error(id, &code, message),
        };
        match self.create_workspace_with_launch_env(cwd, params.focus, extra_env) {
            Ok(index) => {
                if let Some(label) = params.label {
                    if let Some(workspace) = self.state.workspaces.get_mut(index) {
                        workspace.set_custom_name(label);
                        crate::logging::workspace_renamed(&workspace.id);
                    }
                }
                self.emit_workspace_open_events(index);
                encode_success(
                    id,
                    self.workspace_created_result(index)
                        .expect("new workspace should produce a complete create response"),
                )
            }
            Err(err) => encode_error(id, "workspace_create_failed", err.to_string()),
        }
    }

    pub(super) fn handle_workspace_focus(&mut self, id: String, target: WorkspaceTarget) -> String {
        let Some(index) = self.parse_workspace_id(&target.workspace_id) else {
            return workspace_not_found(id, &target.workspace_id);
        };
        if self.state.workspaces.get(index).is_none() {
            return workspace_not_found(id, &target.workspace_id);
        }
        self.state.switch_workspace(index);

        encode_success(
            id,
            ResponseResult::WorkspaceInfo {
                workspace: self.workspace_info(index),
            },
        )
    }

    pub(super) fn handle_workspace_rename(
        &mut self,
        id: String,
        params: WorkspaceRenameParams,
    ) -> String {
        let Some(index) = self.parse_workspace_id(&params.workspace_id) else {
            return workspace_not_found(id, &params.workspace_id);
        };
        let Some(ws) = self.state.workspaces.get_mut(index) else {
            return workspace_not_found(id, &params.workspace_id);
        };
        ws.set_custom_name(params.label.clone());
        crate::logging::workspace_renamed(&ws.id);
        self.schedule_session_save();
        self.emit_event(EventEnvelope {
            event: EventKind::WorkspaceRenamed,
            data: EventData::WorkspaceRenamed {
                workspace_id: self.public_workspace_id(index),
                label: params.label,
            },
        });

        encode_success(
            id,
            ResponseResult::WorkspaceInfo {
                workspace: self.workspace_info(index),
            },
        )
    }

    pub(super) fn handle_workspace_move(
        &mut self,
        id: String,
        params: WorkspaceMoveParams,
    ) -> String {
        let Some(index) = self.parse_workspace_id(&params.workspace_id) else {
            return workspace_not_found(id, &params.workspace_id);
        };
        if self.state.workspaces.get(index).is_none() {
            return workspace_not_found(id, &params.workspace_id);
        }
        if params.insert_index > self.state.workspaces.len() {
            return encode_error(
                id,
                "workspace_move_failed",
                format!("insert_index {} is out of bounds", params.insert_index),
            );
        }

        let workspace_id = self.public_workspace_id(index);
        let insert_index = params.insert_index;
        let moved = self.state.move_workspace(index, insert_index);
        let workspaces = self.workspace_list_info();
        if moved {
            self.emit_event(EventEnvelope {
                event: EventKind::WorkspaceMoved,
                data: EventData::WorkspaceMoved {
                    workspace_id,
                    insert_index,
                    workspaces: workspaces.clone(),
                },
            });
        }

        encode_success(id, ResponseResult::WorkspaceList { workspaces })
    }

    pub(super) fn handle_workspace_move_block(
        &mut self,
        id: String,
        params: WorkspaceMoveBlockParams,
    ) -> String {
        if params.workspace_ids.is_empty() {
            return encode_error(
                id,
                "workspace_move_block_failed",
                "workspace_ids must not be empty",
            );
        }

        let mut workspace_ids = Vec::with_capacity(params.workspace_ids.len());
        let mut seen_ids = std::collections::HashSet::new();
        for requested_id in &params.workspace_ids {
            let Some(index) = self.parse_workspace_id(requested_id) else {
                return workspace_not_found(id, requested_id);
            };
            let Some(workspace) = self.state.workspaces.get(index) else {
                return workspace_not_found(id, requested_id);
            };
            if !seen_ids.insert(workspace.id.clone()) {
                return encode_error(
                    id,
                    "workspace_move_block_failed",
                    format!("workspace {requested_id} appears more than once"),
                );
            }
            workspace_ids.push(workspace.id.clone());
        }

        let before_workspace_id = match params.before_workspace_id {
            Some(requested_id) => {
                let Some(index) = self.parse_workspace_id(&requested_id) else {
                    return workspace_not_found(id, &requested_id);
                };
                let Some(workspace) = self.state.workspaces.get(index) else {
                    return workspace_not_found(id, &requested_id);
                };
                if seen_ids.contains(&workspace.id) {
                    return encode_error(
                        id,
                        "workspace_move_block_failed",
                        "before_workspace_id must not be part of workspace_ids",
                    );
                }
                Some(workspace.id.clone())
            }
            None => None,
        };

        let moved = self
            .state
            .move_workspace_block(&workspace_ids, before_workspace_id.as_deref());
        let workspaces = self.workspace_list_info();
        if moved {
            self.emit_event(EventEnvelope {
                event: EventKind::WorkspaceReordered,
                data: EventData::WorkspaceReordered {
                    workspace_ids,
                    before_workspace_id,
                    workspaces: workspaces.clone(),
                },
            });
        }

        encode_success(id, ResponseResult::WorkspaceList { workspaces })
    }

    pub(super) fn handle_workspace_report_metadata(
        &mut self,
        id: String,
        params: WorkspaceReportMetadataParams,
    ) -> String {
        let Some(index) = self.parse_workspace_id(&params.workspace_id) else {
            return workspace_not_found(id, &params.workspace_id);
        };
        let source = match normalize_metadata_source(params.source) {
            Ok(source) => source,
            Err(message) => return encode_error(id, "invalid_metadata_source", message),
        };
        let ttl = match normalize_metadata_ttl(params.ttl_ms) {
            Ok(ttl) => ttl,
            Err(message) => return encode_error(id, "invalid_metadata_ttl", message),
        };
        let tokens = match super::super::api_helpers::normalize_metadata_tokens(params.tokens) {
            Ok(tokens) => tokens,
            Err(message) => return encode_error(id, "invalid_metadata_token", message),
        };
        let Some(workspace) = self.state.workspaces.get_mut(index) else {
            return workspace_not_found(id, &params.workspace_id);
        };
        if !crate::metadata_tokens::sequence_is_fresh(
            &workspace.metadata_token_sequences,
            &source,
            params.seq,
        ) {
            return encode_success(id, ResponseResult::Ok {});
        }
        if workspace.metadata_tokens.key_count_after_patch(&tokens)
            > super::super::api_helpers::MAX_METADATA_TOKEN_KEYS_PER_RESOURCE
        {
            return encode_error(
                id,
                "metadata_token_limit",
                format!(
                    "workspace metadata may contain at most {} tokens",
                    super::super::api_helpers::MAX_METADATA_TOKEN_KEYS_PER_RESOURCE
                ),
            );
        }
        match crate::metadata_tokens::accept_sequence(
            &mut workspace.metadata_token_sequences,
            &source,
            params.seq,
        ) {
            Ok(true) => {}
            Ok(false) => return encode_success(id, ResponseResult::Ok {}),
            Err(()) => {
                return encode_error(
                    id,
                    "metadata_sequence_source_limit",
                    format!(
                        "workspace metadata may track at most {} sequenced sources",
                        crate::metadata_tokens::MAX_SEQUENCE_SOURCES
                    ),
                );
            }
        }
        let changed = workspace
            .metadata_tokens
            .patch(tokens, ttl, std::time::Instant::now());
        if changed {
            self.sync_agent_metadata_deadline();
            self.emit_workspace_token_updated(index);
        }
        encode_success(id, ResponseResult::Ok {})
    }

    pub(super) fn handle_workspace_close(
        &mut self,
        id: String,
        params: WorkspaceCloseParams,
    ) -> String {
        let Some(index) = self.parse_workspace_id(&params.workspace_id) else {
            return workspace_not_found(id, &params.workspace_id);
        };
        if self.state.workspaces.get(index).is_none() {
            return workspace_not_found(id, &params.workspace_id);
        }
        let close_indices = if params.close_group {
            self.state.workspace_group_close_indices(index)
        } else {
            self.state.workspace_close_indices(index)
        };
        if let Err(response) = self.require_restored_group_close_ready(&id, &close_indices) {
            return response;
        }
        if close_indices.len() >= 2 && !params.close_group {
            return encode_error(
                id,
                "workspace_group_close_required",
                "workspace has linked worktree workspaces; use --group (close_group=true in the API) to close the group",
            );
        }
        let closed_workspaces = close_indices
            .iter()
            .map(|index| {
                (
                    self.public_workspace_id(*index),
                    self.workspace_info(*index),
                )
            })
            .collect::<Vec<_>>();
        self.state.selected = index;
        self.state.close_workspaces(close_indices);
        self.shutdown_detached_terminal_runtimes();
        for (workspace_id, workspace) in closed_workspaces {
            self.emit_event(EventEnvelope {
                event: EventKind::WorkspaceClosed,
                data: EventData::WorkspaceClosed {
                    workspace_id,
                    workspace: Some(workspace),
                },
            });
        }

        encode_success(id, ResponseResult::Ok {})
    }

    fn workspace_list_info(&self) -> Vec<crate::api::schema::WorkspaceInfo> {
        self.state
            .workspaces
            .iter()
            .enumerate()
            .map(|(idx, _)| self.workspace_info(idx))
            .collect()
    }
}

fn workspace_not_found(id: String, workspace_id: &str) -> String {
    encode_error(
        id,
        "workspace_not_found",
        format!("workspace {workspace_id} not found"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::schema::{ErrorResponse, SuccessResponse},
        config::Config,
        workspace::Workspace,
    };

    // `new_cwd = follow` must anchor on the focused pane for every creation
    // surface. Splits and tabs already do; a new workspace must follow the
    // focused pane too, not the source workspace's first-tab root pane.
    #[tokio::test]
    async fn workspace_create_follows_focused_pane_cwd_not_first_tab_root() {
        use super::super::test_support::{exiting_test_command, shutdown_test_runtimes};
        use crate::config::ShellModeConfig;

        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.default_shell = exiting_test_command().into();
        app.state.shell_mode = ShellModeConfig::NonLogin;
        app.state.workspaces = vec![Workspace::test_new("spaces")];
        app.state.active = Some(0);
        app.state.selected = 0;
        app.state.ensure_test_terminals();

        // Second tab becomes the focused pane, away from tab 1's root pane.
        let response = app.handle_tab_create(
            "tab".into(),
            crate::api::schema::TabCreateParams {
                workspace_id: None,
                cwd: None,
                focus: true,
                label: None,
                env: Default::default(),
            },
        );
        let _: SuccessResponse = serde_json::from_str(&response).unwrap();
        // Drop runtimes so cwd resolution deterministically uses cached state.
        shutdown_test_runtimes(&mut app);

        let focused_cwd = std::env::temp_dir().join(format!(
            "kelpie-ws-follow-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&focused_cwd).unwrap();
        let ws = &app.state.workspaces[0];
        let root_cwd = ws.identity_cwd.clone();
        let focused_pane = ws.focused_pane_id().unwrap();
        assert_ne!(focused_pane, ws.tabs[0].root_pane);
        let terminal_id = ws.terminal_id(focused_pane).cloned().unwrap();
        app.state.terminals.get_mut(&terminal_id).unwrap().cwd = focused_cwd.clone();

        let response = app.handle_workspace_create(
            "req".into(),
            WorkspaceCreateParams {
                source_workspace_id: None,
                cwd: None,
                focus: false,
                label: None,
                env: Default::default(),
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert!(matches!(
            success.result,
            ResponseResult::WorkspaceCreated { .. }
        ));
        let created_cwd = &app.state.workspaces[1].identity_cwd;
        assert_eq!(
            crate::worktree::canonical_or_original(created_cwd),
            crate::worktree::canonical_or_original(&focused_cwd)
        );
        assert_ne!(
            crate::worktree::canonical_or_original(created_cwd),
            crate::worktree::canonical_or_original(&root_cwd)
        );
        shutdown_test_runtimes(&mut app);
        let _ = std::fs::remove_dir_all(&focused_cwd);
    }

    #[tokio::test]
    async fn workspace_create_uses_explicit_source_workspace() {
        use super::super::test_support::{exiting_test_command, shutdown_test_runtimes};
        use crate::config::ShellModeConfig;

        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.default_shell = exiting_test_command().into();
        app.state.shell_mode = ShellModeConfig::NonLogin;
        app.state.workspaces = vec![Workspace::test_new("first"), Workspace::test_new("source")];
        app.state.active = Some(0);
        app.state.selected = 0;
        app.state.ensure_test_terminals();
        shutdown_test_runtimes(&mut app);

        let source_cwd =
            std::env::temp_dir().join(format!("kelpie-ws-explicit-source-{}", std::process::id()));
        std::fs::create_dir_all(&source_cwd).unwrap();
        let pane_id = app.state.workspaces[1].focused_pane_id().unwrap();
        let terminal_id = app.state.workspaces[1]
            .terminal_id(pane_id)
            .cloned()
            .unwrap();
        app.state.terminals.get_mut(&terminal_id).unwrap().cwd = source_cwd.clone();
        let source_workspace_id = app.public_workspace_id(1);

        let response = app.handle_workspace_create(
            "req".into(),
            WorkspaceCreateParams {
                source_workspace_id: Some(source_workspace_id),
                cwd: None,
                focus: false,
                label: None,
                env: Default::default(),
            },
        );
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert!(matches!(
            success.result,
            ResponseResult::WorkspaceCreated { .. }
        ));
        assert_eq!(
            crate::worktree::canonical_or_original(&app.state.workspaces[2].identity_cwd),
            crate::worktree::canonical_or_original(&source_cwd)
        );

        let invalid = app.handle_workspace_create(
            "invalid".into(),
            WorkspaceCreateParams {
                source_workspace_id: Some("w_999".into()),
                cwd: None,
                focus: false,
                label: None,
                env: Default::default(),
            },
        );
        let error: ErrorResponse = serde_json::from_str(&invalid).unwrap();
        assert_eq!(error.error.code, "workspace_not_found");

        let captured = app.handle_workspace_create(
            "captured".into(),
            WorkspaceCreateParams {
                source_workspace_id: Some("w_999".into()),
                cwd: Some(source_cwd.display().to_string()),
                focus: false,
                label: None,
                env: Default::default(),
            },
        );
        let success: SuccessResponse = serde_json::from_str(&captured).unwrap();
        assert!(matches!(
            success.result,
            ResponseResult::WorkspaceCreated { .. }
        ));
        assert_eq!(
            crate::worktree::canonical_or_original(&app.state.workspaces[3].identity_cwd),
            crate::worktree::canonical_or_original(&source_cwd)
        );
        shutdown_test_runtimes(&mut app);
        let _ = std::fs::remove_dir_all(&source_cwd);
    }

    fn app_with_linked_worktree() -> App {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![Workspace::test_new("issue")];
        app.state.workspaces[0].worktree_space = Some(crate::workspace::WorktreeSpaceMembership {
            key: "repo-key".into(),
            label: "kelpie".into(),
            repo_root: "/repo/kelpie".into(),
            checkout_path: "/repo/kelpie-issue".into(),
            is_linked_worktree: true,
        });
        app
    }

    fn app_with_worktree_group() -> App {
        let mut app = app_with_linked_worktree();
        let mut parent = Workspace::test_new("parent");
        parent.worktree_space = Some(crate::workspace::WorktreeSpaceMembership {
            key: "repo-key".into(),
            label: "kelpie".into(),
            repo_root: "/repo/kelpie".into(),
            checkout_path: "/repo/kelpie".into(),
            is_linked_worktree: false,
        });
        app.state.workspaces.insert(0, parent);
        app.state.active = Some(1);
        app.state.selected = 1;
        app.state.mode = crate::app::Mode::Terminal;
        app
    }

    #[test]
    fn restored_group_close_waits_for_every_membership_before_mutating_state() {
        for method in ["workspace.close", "pane.close", "tab.close", "group"] {
            for pending_index in [0, 2] {
                for valid in [false, true] {
                    let mut app = app_with_worktree_group();
                    let parent = app.state.workspaces.remove(0);
                    let linked = app.state.workspaces.remove(0);
                    app.state = crate::app::AppState::test_with_adversarial_identity_state();
                    app.state.workspaces.insert(0, parent);
                    app.state.workspaces.push(linked);
                    app.state.confirm_close = false;
                    app.state.ensure_test_terminals();
                    app.state.assert_invariants_for_test();
                    let expected = app.state.workspaces[pending_index]
                        .worktree_space
                        .clone()
                        .unwrap();
                    let pending_id = app.state.workspaces[pending_index].id.clone();
                    app.pending_restored_worktree_spaces
                        .push((pending_id.clone(), expected.clone()));
                    let parent_pane = app.state.workspaces[0].tabs[0].root_pane;
                    let request = serde_json::json!({
                        "id": "req",
                        "method": if method == "group" { "workspace.close" } else { method },
                        "params": match method {
                            "pane.close" => serde_json::json!({"pane_id": app.public_pane_id(0, parent_pane).unwrap()}),
                            "tab.close" => serde_json::json!({"tab_id": app.public_tab_id(0, 0).unwrap()}),
                            _ => serde_json::json!({"workspace_id": app.public_workspace_id(0), "close_group": method == "group"}),
                        }
                    });
                    let before = app.workspace_list_info();
                    let response =
                        app.handle_api_request(serde_json::from_value(request.clone()).unwrap());
                    let response: ErrorResponse = serde_json::from_str(&response).unwrap();
                    assert_eq!(response.error.code, "worktree_operation_in_progress");
                    assert_eq!(app.workspace_list_info(), before);
                    assert!(app.state.terminal_runtime_shutdowns.is_empty());
                    assert!(app.event_hub.events_after(0).is_empty());
                    app.state.assert_invariants_for_test();

                    app.handle_internal_event(
                        crate::events::AppEvent::RestoredWorktreeSpaceChecked {
                            workspace_id: pending_id,
                            expected,
                            valid,
                        },
                    );
                    let response = app.handle_api_request(serde_json::from_value(request).unwrap());
                    if valid && method == "workspace.close" {
                        let response: ErrorResponse = serde_json::from_str(&response).unwrap();
                        assert_eq!(response.error.code, "workspace_group_close_required");
                    } else {
                        let _: SuccessResponse = serde_json::from_str(&response).unwrap();
                        assert_eq!(app.state.workspaces.len(), if valid { 1 } else { 2 });
                    }
                    app.state.assert_invariants_for_test();
                }
            }
        }
    }

    #[test]
    fn restored_linked_workspace_can_close_while_its_validation_is_pending() {
        let mut app = app_with_worktree_group();
        let linked = &app.state.workspaces[1];
        app.pending_restored_worktree_spaces
            .push((linked.id.clone(), linked.worktree_space.clone().unwrap()));
        let response = app.handle_workspace_close(
            "req".into(),
            WorkspaceCloseParams {
                workspace_id: app.public_workspace_id(1),
                close_group: true,
            },
        );
        let _: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(app.state.workspaces.len(), 1);
        assert_eq!(app.state.workspaces[0].display_name(), "parent");
    }

    #[test]
    fn api_workspace_close_parent_group_requires_explicit_group_intent() {
        for confirm_close in [true, false] {
            let mut app = app_with_worktree_group();
            app.state.confirm_close = confirm_close;
            let parent_id = app.public_workspace_id(0);
            let workspace_ids = app
                .state
                .workspaces
                .iter()
                .map(|workspace| workspace.id.clone())
                .collect::<Vec<_>>();

            let request: crate::api::schema::Request = serde_json::from_value(serde_json::json!({
                "id": "req",
                "method": "workspace.close",
                "params": { "workspace_id": parent_id }
            }))
            .unwrap();
            let response = app.handle_api_request(request);

            let response: serde_json::Value = serde_json::from_str(&response).unwrap();
            assert_eq!(response["error"]["code"], "workspace_group_close_required");
            assert!(app.event_hub.events_after(0).is_empty());
            assert_eq!(app.state.mode, crate::app::Mode::Terminal);
            assert_eq!(app.state.active, Some(1));
            assert_eq!(app.state.selected, 1);
            assert_eq!(
                app.state
                    .workspaces
                    .iter()
                    .map(|workspace| workspace.id.clone())
                    .collect::<Vec<_>>(),
                workspace_ids
            );
        }
    }

    #[test]
    fn duplicate_repo_parents_close_independently_unless_group_is_explicit() {
        for method in ["workspace.close", "pane.close", "tab.close", "group"] {
            for target_index in [1, 3] {
                let mut app = app_with_worktree_group();
                let parent = app.state.workspaces.remove(0);
                let linked = app.state.workspaces.remove(0);
                let mut duplicate = Workspace::test_new("duplicate");
                duplicate.worktree_space = parent.worktree_space.clone();
                app.state = crate::app::state::AppState::test_with_adversarial_identity_state();
                let focused_id = app.state.workspaces[0].id.clone();
                app.state.workspaces.extend([parent, linked, duplicate]);
                app.state.ensure_test_terminals();
                app.state.assert_invariants_for_test();
                let target_id = app.public_workspace_id(target_index);
                let target_pane = app.state.workspaces[target_index].tabs[0].root_pane;
                let target_terminal = app
                    .state
                    .terminal_id_for_pane(target_index, target_pane)
                    .unwrap();
                let closed_indices = if method == "group" {
                    vec![1, 2, 3]
                } else {
                    vec![target_index]
                };
                let closed_ids = closed_indices
                    .iter()
                    .map(|index| app.public_workspace_id(*index))
                    .collect::<Vec<_>>();
                let surviving_ids = app
                    .state
                    .workspaces
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| !closed_indices.contains(index))
                    .map(|(_, workspace)| workspace.id.clone())
                    .collect::<Vec<_>>();
                let request = serde_json::json!({
                    "id": "req",
                    "method": if method == "group" { "workspace.close" } else { method },
                    "params": match method {
                        "pane.close" => serde_json::json!({"pane_id": app.public_pane_id(target_index, target_pane).unwrap()}),
                        "tab.close" => serde_json::json!({"tab_id": app.public_tab_id(target_index, 0).unwrap()}),
                        _ => serde_json::json!({"workspace_id": target_id, "close_group": method == "group"}),
                    }
                });

                let response = app.handle_api_request(serde_json::from_value(request).unwrap());
                let _: SuccessResponse = serde_json::from_str(&response).unwrap();

                assert_eq!(
                    app.state
                        .workspaces
                        .iter()
                        .map(|workspace| workspace.id.clone())
                        .collect::<Vec<_>>(),
                    surviving_ids
                );
                assert_eq!(
                    app.state.workspaces[app.state.active.unwrap()].id,
                    focused_id
                );
                assert!(!app.state.terminals.contains_key(&target_terminal));
                app.state.assert_invariants_for_test();
                let closed_events = app
                    .event_hub
                    .events_after(0)
                    .into_iter()
                    .filter_map(|(_, event)| match event.data {
                        EventData::WorkspaceClosed { workspace_id, .. } => Some(workspace_id),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                assert_eq!(closed_events, closed_ids);
            }
        }
    }

    #[test]
    fn api_workspace_close_noncontiguous_group_preserves_adversarial_identity_state() {
        let mut app = app_with_worktree_group();
        let parent = app.state.workspaces.remove(0);
        let linked = app.state.workspaces.remove(0);
        app.state = crate::app::state::AppState::test_with_adversarial_identity_state();
        let survivor_id = app.state.workspaces[0].id.clone();
        app.state.workspaces.insert(0, parent);
        app.state.workspaces.push(linked);
        app.state.active = Some(1);
        app.state.selected = 1;
        app.state.mode = crate::app::Mode::Terminal;
        app.state.ensure_test_terminals();
        let closed_pane_ids = [0, 2].map(|index| app.state.workspaces[index].tabs[0].root_pane);
        let closed_terminal_ids = [0, 2].map(|index| {
            app.state
                .terminal_id_for_pane(index, app.state.workspaces[index].tabs[0].root_pane)
                .expect("closed workspace pane has a terminal")
        });
        for pane_id in closed_pane_ids {
            app.state.plugin_panes.insert(
                pane_id,
                crate::app::state::PluginPaneRecord {
                    plugin_id: "example.pane".into(),
                    entrypoint: "board".into(),
                },
            );
        }
        app.state.assert_invariants_for_test();

        let parent_id = app.public_workspace_id(0);
        let closed = [0, 2]
            .into_iter()
            .map(|index| (app.public_workspace_id(index), app.workspace_info(index)))
            .collect::<Vec<_>>();

        let response = app.handle_workspace_close(
            "req".into(),
            WorkspaceCloseParams {
                workspace_id: parent_id,
                close_group: true,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(success.id, "req");
        assert_eq!(app.state.workspaces.len(), 1);
        assert_eq!(app.state.workspaces[0].id, survivor_id);
        for terminal_id in closed_terminal_ids {
            assert!(!app.state.terminals.contains_key(&terminal_id));
        }
        for pane_id in closed_pane_ids {
            assert!(!app.state.plugin_panes.contains_key(&pane_id));
        }
        assert!(app.state.terminal_runtime_shutdowns.is_empty());
        app.state.assert_invariants_for_test();
        let events = app.event_hub.events_after(0);
        assert_eq!(events.len(), closed.len());
        for ((_, event), (workspace_id, workspace)) in events.iter().zip(closed) {
            assert!(matches!(event.event, EventKind::WorkspaceClosed));
            assert!(matches!(
                &event.data,
                EventData::WorkspaceClosed {
                    workspace_id: closed_id,
                    workspace: Some(closed_workspace),
                } if closed_id == &workspace_id && closed_workspace == &workspace
            ));
        }
    }

    #[test]
    fn api_workspace_close_closes_linked_worktree_workspace_only() {
        let mut app = app_with_worktree_group();
        let linked_id = app.public_workspace_id(1);

        let response = app.handle_workspace_close(
            "req".into(),
            WorkspaceCloseParams {
                workspace_id: linked_id,
                close_group: true,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(success.id, "req");
        assert_eq!(app.state.workspaces.len(), 1);
        assert_eq!(app.state.workspaces[0].display_name(), "parent");
    }

    #[test]
    fn api_workspace_close_event_includes_final_worktree_snapshot() {
        let event_hub = crate::api::EventHub::default();
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            event_hub.clone(),
        );
        app.state.workspaces = app_with_linked_worktree().state.workspaces;
        let workspace_id = app.state.workspaces[0].id.clone();

        let response = app.handle_workspace_close(
            "req".into(),
            WorkspaceCloseParams {
                workspace_id: workspace_id.clone(),
                close_group: false,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(success.id, "req");
        let events = event_hub.events_after(0);
        assert!(events.iter().any(|(_, event)| {
            matches!(
                &event.data,
                EventData::WorkspaceClosed {
                    workspace_id: closed_id,
                    workspace: Some(workspace),
                } if closed_id == &workspace_id
                    && workspace
                        .worktree
                        .as_ref()
                        .is_some_and(|worktree| worktree.is_linked_worktree)
            )
        }));
    }

    #[test]
    fn workspace_metadata_tokens_patch_clear_and_emit_snapshot() {
        let event_hub = crate::api::EventHub::default();
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            event_hub.clone(),
        );
        app.state.workspaces = vec![Workspace::test_new("one")];
        let workspace_id = app.public_workspace_id(0);

        for (tokens, expected) in [
            (
                std::collections::HashMap::from([
                    ("summary".into(), Some("reviewing auth".into())),
                    ("jj_status".into(), Some("2 changes".into())),
                ]),
                std::collections::HashMap::from([
                    ("summary".into(), "reviewing auth".into()),
                    ("jj_status".into(), "2 changes".into()),
                ]),
            ),
            (
                std::collections::HashMap::from([
                    ("summary".into(), Some("done".into())),
                    ("jj_status".into(), None),
                ]),
                std::collections::HashMap::from([("summary".into(), "done".into())]),
            ),
        ] {
            let response = app.handle_api_request(crate::api::schema::Request {
                id: "req".into(),
                method: crate::api::schema::Method::WorkspaceReportMetadata(
                    WorkspaceReportMetadataParams {
                        workspace_id: workspace_id.clone(),
                        source: "user:test".into(),
                        tokens,
                        seq: None,
                        ttl_ms: None,
                    },
                ),
            });
            let success: SuccessResponse = serde_json::from_str(&response).unwrap();
            assert_eq!(success.result, ResponseResult::Ok {});
            assert_eq!(app.workspace_info(0).tokens, expected);
        }

        assert!(event_hub.events_after(0).iter().any(|(_, event)| matches!(
            &event.data,
            EventData::WorkspaceMetadataUpdated { workspace }
                if workspace.tokens.get("summary").map(String::as_str) == Some("done")
                    && !workspace.tokens.contains_key("jj_status")
        )));
    }

    #[test]
    fn workspace_token_ttl_expires_through_runtime_and_emits_update() {
        let event_hub = crate::api::EventHub::default();
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            event_hub.clone(),
        );
        app.state.workspaces = vec![Workspace::test_new("one")];
        let workspace_id = app.public_workspace_id(0);
        let response = app.handle_workspace_report_metadata(
            "req".into(),
            WorkspaceReportMetadataParams {
                workspace_id,
                source: "user:test".into(),
                tokens: std::collections::HashMap::from([(
                    "summary".into(),
                    Some("temporary".into()),
                )]),
                seq: None,
                ttl_ms: Some(1),
            },
        );
        let _: SuccessResponse = serde_json::from_str(&response).unwrap();
        let deadline = app.agent_metadata_deadline.expect("token deadline");

        app.expire_metadata_at(deadline, deadline);

        assert!(app.workspace_info(0).tokens.is_empty());
        assert!(event_hub.events_after(0).iter().any(|(_, event)| matches!(
            &event.data,
            EventData::WorkspaceMetadataUpdated { workspace } if workspace.tokens.is_empty()
        )));
    }

    #[test]
    fn api_workspace_move_reorders_workspaces() {
        let event_hub = crate::api::EventHub::default();
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            event_hub.clone(),
        );
        app.state.workspaces = vec![
            Workspace::test_new("one"),
            Workspace::test_new("two"),
            Workspace::test_new("three"),
        ];
        app.state.active = Some(0);
        app.state.selected = 0;
        let moved_id = app.public_workspace_id(0);

        let response = app.handle_workspace_move(
            "req".into(),
            WorkspaceMoveParams {
                workspace_id: moved_id.clone(),
                insert_index: 3,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::WorkspaceList { workspaces } = success.result else {
            panic!("expected workspace list");
        };
        assert_eq!(workspaces[2].workspace_id, moved_id);
        assert_eq!(app.state.workspaces[2].display_name(), "one");
        let events = event_hub.events_after(0);
        assert!(events.iter().any(|(_, event)| {
            matches!(
                &event.data,
                EventData::WorkspaceMoved {
                    workspace_id,
                    insert_index: 3,
                    workspaces,
                } if workspace_id == &moved_id
                    && workspaces[2].workspace_id == moved_id
            )
        }));
    }

    #[test]
    fn api_workspace_move_block_reorders_atomically() {
        let event_hub = crate::api::EventHub::default();
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            event_hub.clone(),
        );
        app.state.workspaces = vec![
            Workspace::test_new("child"),
            Workspace::test_new("normal"),
            Workspace::test_new("parent"),
            Workspace::test_new("tail"),
        ];
        let parent_id = app.public_workspace_id(2);
        let child_id = app.public_workspace_id(0);
        let tail_id = app.public_workspace_id(3);

        let response = app.handle_workspace_move_block(
            "req".into(),
            WorkspaceMoveBlockParams {
                workspace_ids: vec![parent_id.clone(), child_id.clone()],
                before_workspace_id: Some(tail_id.clone()),
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::WorkspaceList { workspaces } = success.result else {
            panic!("expected workspace list");
        };
        assert_eq!(
            app.state
                .workspaces
                .iter()
                .map(|workspace| workspace.display_name())
                .collect::<Vec<_>>(),
            ["normal", "parent", "child", "tail"]
        );
        assert_eq!(workspaces[1].workspace_id, parent_id);
        assert_eq!(workspaces[2].workspace_id, child_id);
        let events = event_hub.events_after(0);
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0].1.data,
            EventData::WorkspaceReordered {
                workspace_ids,
                before_workspace_id,
                workspaces,
            } if workspace_ids.first() == Some(&parent_id)
                && workspace_ids.get(1) == Some(&child_id)
                && workspace_ids.len() == 2
                && before_workspace_id.as_deref() == Some(tail_id.as_str())
                && workspaces[1].workspace_id == parent_id
        ));
    }

    #[test]
    fn api_workspace_move_noop_does_not_emit_event() {
        let event_hub = crate::api::EventHub::default();
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            event_hub.clone(),
        );
        app.state.workspaces = vec![Workspace::test_new("one"), Workspace::test_new("two")];
        let moved_id = app.public_workspace_id(0);

        let response = app.handle_workspace_move(
            "req".into(),
            WorkspaceMoveParams {
                workspace_id: moved_id.clone(),
                insert_index: 1,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::WorkspaceList { workspaces } = success.result else {
            panic!("expected workspace list");
        };
        assert_eq!(workspaces[0].workspace_id, moved_id);
        assert!(event_hub.events_after(0).is_empty());
    }

    fn search_app() -> App {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![
            Workspace::test_new("billing-api"),
            Workspace::test_new("telemetry"),
            Workspace::test_new("API docs"),
        ];
        app.state.active = Some(0);
        app.state.selected = 0;
        app
    }

    fn search(app: &mut App, params: serde_json::Value) -> Result<Vec<String>, (String, String)> {
        let request = serde_json::json!({
            "id": "search",
            "method": "workspace.search",
            "params": params,
        });
        let response = app.handle_api_request(serde_json::from_value(request).unwrap());
        if let Ok(success) = serde_json::from_str::<SuccessResponse>(&response) {
            let ResponseResult::WorkspaceList { workspaces } = success.result else {
                panic!("expected a workspace list: {response}");
            };
            return Ok(workspaces
                .into_iter()
                .map(|workspace| workspace.label)
                .collect());
        }
        let error: ErrorResponse = serde_json::from_str(&response).unwrap();
        Err((error.error.code, error.error.message))
    }

    #[test]
    fn workspace_search_without_params_returns_the_list_in_order() {
        let mut app = search_app();
        let list = app.handle_workspace_list("list".into());
        let success: SuccessResponse = serde_json::from_str(&list).unwrap();
        let ResponseResult::WorkspaceList { workspaces } = success.result else {
            panic!("expected workspace list");
        };
        let labels = workspaces
            .into_iter()
            .map(|workspace| workspace.label)
            .collect::<Vec<_>>();
        assert_eq!(search(&mut app, serde_json::json!({})), Ok(labels));
    }

    #[test]
    fn workspace_search_matches_text_words_case_insensitively() {
        let mut app = search_app();
        assert_eq!(
            search(&mut app, serde_json::json!({"text": "api"})),
            Ok(vec!["billing-api".to_owned(), "API docs".to_owned()])
        );
        assert_eq!(
            search(&mut app, serde_json::json!({"text": "DOCS api"})),
            Ok(vec!["API docs".to_owned()])
        );
        assert_eq!(
            search(&mut app, serde_json::json!({"text": "zzz"})),
            Ok(Vec::new())
        );
        assert_eq!(
            search(&mut app, serde_json::json!({"agents": ["claude", "other"]})),
            Ok(Vec::new()),
            "no pane runs an agent"
        );
        assert_eq!(
            search(&mut app, serde_json::json!({"activity": "active"})),
            Ok(Vec::new())
        );
    }

    #[test]
    fn an_empty_workspace_search_is_the_plain_list_response() {
        let mut app = search_app();
        let list = app.handle_workspace_list("same".into());
        for params in [serde_json::json!({}), serde_json::json!({"agents": []})] {
            let request = serde_json::json!({
                "id": "same",
                "method": "workspace.search",
                "params": params,
            });
            let search = app.handle_api_request(serde_json::from_value(request).unwrap());
            assert_eq!(search, list);
        }
    }

    #[test]
    fn workspace_search_reads_agent_facts_from_terminal_state() {
        let mut app = search_app();
        app.state.ensure_test_terminals();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = app.state.workspaces[0]
            .pane_state(pane_id)
            .unwrap()
            .attached_terminal_id
            .clone();
        app.state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_detected_state(
                Some(crate::detect::Agent::Claude),
                crate::detect::AgentState::Working,
            );
        let billing = Ok(vec!["billing-api".to_owned()]);
        assert_eq!(
            search(&mut app, serde_json::json!({"agents": ["claude"]})),
            billing
        );
        assert_eq!(
            search(&mut app, serde_json::json!({"activity": "active"})),
            billing
        );
        assert_eq!(
            search(&mut app, serde_json::json!({"agents": ["codex", "other"]})),
            Ok(Vec::new())
        );
        assert_eq!(
            search(
                &mut app,
                serde_json::json!({"text": "billing", "agents": ["claude"]})
            ),
            billing
        );
    }

    #[test]
    fn workspace_search_counts_a_space_without_an_agent_as_stale_unless_told_otherwise() {
        let mut app = search_app();
        app.state.ensure_test_terminals();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = app.state.workspaces[0]
            .pane_state(pane_id)
            .unwrap()
            .attached_terminal_id
            .clone();
        app.state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_detected_state(
                Some(crate::detect::Agent::Claude),
                crate::detect::AgentState::Idle,
            );
        let agentless = Ok(vec!["telemetry".to_owned(), "API docs".to_owned()]);
        assert_eq!(
            search(&mut app, serde_json::json!({"activity": "stale"})),
            agentless,
            "the default"
        );
        assert_eq!(
            search(
                &mut app,
                serde_json::json!({"activity": "stale", "agentless_stale": true})
            ),
            agentless
        );
        // By time alone nothing in a fresh app is past the cutoff.
        assert_eq!(
            search(
                &mut app,
                serde_json::json!({"activity": "stale", "agentless_stale": false})
            ),
            Ok(Vec::new())
        );
        assert_eq!(
            search(
                &mut app,
                serde_json::json!({"activity": "recent", "agentless_stale": true})
            )
            .map(|labels| labels
                .iter()
                .any(|label| label == "telemetry" || label == "API docs")),
            Ok(false),
            "an agentless space is never recent while the rule is on"
        );
    }

    #[test]
    fn workspace_search_rejects_a_query_with_no_words() {
        let mut app = search_app();
        for text in ["\napi\t", "\u{200b}"] {
            let Err((code, _)) = search(&mut app, serde_json::json!({ "text": text })) else {
                panic!("{text:?} must be rejected");
            };
            assert_eq!(code, "invalid_request");
        }
    }

    #[test]
    fn workspace_search_rejects_out_of_bounds_params() {
        let mut app = search_app();
        let invalid = |result: Result<Vec<String>, (String, String)>| match result {
            Err((code, message)) if code == "invalid_request" => message,
            other => panic!("expected invalid_request, got {other:?}"),
        };
        assert_eq!(
            invalid(search(
                &mut app,
                serde_json::json!({"text": "a".repeat(257)})
            )),
            "text must be 1-256 bytes without control characters"
        );
        assert_eq!(
            invalid(search(&mut app, serde_json::json!({"text": "a\u{7}b"}))),
            "text must be 1-256 bytes without control characters"
        );
        assert_eq!(
            invalid(search(
                &mut app,
                serde_json::json!({"agents": vec!["claude"; 17]})
            )),
            "agents allows at most 16 entries"
        );
        let unknown = invalid(search(&mut app, serde_json::json!({"agents": ["droid"]})));
        assert!(
            unknown.starts_with("unknown agent: droid; known: pi, claude"),
            "{unknown}"
        );
        assert!(invalid(search(
            &mut app,
            serde_json::json!({"agents": ["Claude Code"]})
        ))
        .starts_with("unknown agent: Claude Code"));
        assert!(invalid(search(
            &mut app,
            serde_json::json!({"stale_after_ms": 1000})
        ))
        .starts_with("stale_after_ms must be between"));
    }
}
