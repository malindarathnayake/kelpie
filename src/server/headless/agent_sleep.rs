use super::*;

pub(super) enum SleepingInput {
    Event(ServerEvent),
    Clipboard {
        client_id: u64,
        target: protocol::ClientClipboardImageTarget,
        path: String,
    },
}

impl SleepingInput {
    fn without_pointer_input(mut self) -> Option<Self> {
        match &mut self {
            Self::Event(ServerEvent::ClientShellPaneInput { events, .. }) => {
                events
                    .retain(|event| !matches!(event, protocol::ClientPaneInputEvent::Mouse { .. }));
                if events.is_empty() {
                    return None;
                }
            }
            Self::Event(ServerEvent::ClientInput { data, .. }) if !data.is_empty() => {}
            Self::Clipboard { .. } => {}
            _ => return None,
        }
        Some(self)
    }

    fn client_id(&self) -> u64 {
        match self {
            Self::Event(
                ServerEvent::ClientInput { client_id, .. }
                | ServerEvent::ClientShellPaneInput { client_id, .. },
            )
            | Self::Clipboard { client_id, .. } => *client_id,
            _ => 0,
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Self::Event(ServerEvent::ClientInput { data, .. }) => data.len(),
            Self::Event(ServerEvent::ClientShellPaneInput { events, .. }) => events
                .iter()
                .map(|e| match e {
                    protocol::ClientPaneInputEvent::Paste(s)
                    | protocol::ClientPaneInputEvent::TextCommit(s) => s.len(),
                    protocol::ClientPaneInputEvent::Key { generated_text, .. } => {
                        64 + generated_text.as_ref().map_or(0, String::len)
                    }
                    _ => 64,
                })
                .sum(),
            Self::Clipboard { path, .. } => path.len(),
            _ => 0,
        }
    }
}

impl HeadlessServer {
    pub(super) fn visible_agent_terminals(&self) -> HashSet<crate::terminal::TerminalId> {
        let mut visible = HashSet::new();
        for (client_id, client) in &self.clients {
            match &client.mode {
                ClientConnectionMode::ClientShell if client.shell_surface_active => {
                    for (wi, workspace) in self.app.state.workspaces.iter().enumerate() {
                        for tab in &workspace.tabs {
                            for (pane_id, pane) in &tab.panes {
                                if self.shell_client_views_pane(*client_id, wi, *pane_id) {
                                    visible.insert(pane.attached_terminal_id.clone());
                                }
                            }
                        }
                    }
                }
                ClientConnectionMode::TerminalAttach { terminal_id }
                | ClientConnectionMode::TerminalObserve { terminal_id } => {
                    if let Some(id) = self.terminal_id_by_string(terminal_id) {
                        visible.insert(id);
                    }
                }
                _ => {}
            }
        }
        visible
    }

    pub(super) fn poll_agent_sleep(&mut self, now: Instant) -> bool {
        let wake_changed = self.app.finish_agent_wakes();
        let mut visible = self.visible_agent_terminals();
        // Interactive history reads send wheel events and must finish restoring
        // the screen before a local status query can begin.
        visible.extend(
            self.pending_alt_screen_reads
                .iter()
                .map(|read| read.terminal_id.clone()),
        );
        let mut changed = self.app.check_agent_sleep(now, &visible) | wake_changed;
        let ready: Vec<_> = self
            .sleep_input_queue
            .keys()
            .filter(|id| {
                self.app
                    .state
                    .terminals
                    .get(*id)
                    .is_some_and(|t| t.sleep_phase.is_none())
            })
            .cloned()
            .collect();
        for id in ready {
            if let Some(events) = self.sleep_input_queue.remove(&id) {
                if let Some([root, frontend]) = self.sleep_input_roots.remove(&id) {
                    let same_runtime = self.app.terminal_runtimes.get(&id).is_some_and(|runtime| {
                        runtime.child_pid() == Some(root.0)
                            && crate::platform::process_start_token(root.0) == Some(root.1)
                            && crate::platform::process_start_token(frontend.0) == Some(frontend.1)
                            && crate::platform::foreground_job(root.0)
                                .and_then(|job| crate::detect::identify_agent_process_in_job(&job))
                                .is_some_and(|(agent, _, pid)| {
                                    agent == crate::detect::Agent::Codex && pid == frontend.0
                                })
                    });
                    if !same_runtime {
                        let clients: HashSet<_> =
                            events.iter().map(SleepingInput::client_id).collect();
                        for client in clients {
                            self.send_to_client(client, ServerMessage::Notify {
                                kind: protocol::NotifyKind::Toast,
                                message: "Held input was not sent: the agent exited or restarted".into(),
                                body: Some("Return to the saved conversation before sending your prompt again.".into()),
                            });
                        }
                        continue;
                    }
                }
                for event in events {
                    changed |= self.deliver_agent_sleep_input(&id, event);
                }
            }
        }
        self.sleep_input_queue
            .retain(|id, _| self.app.state.terminals.contains_key(id));
        self.sleep_input_roots
            .retain(|id, _| self.sleep_input_queue.contains_key(id));
        changed
    }

    /// Input was authorized while this client viewed the original terminal.
    /// Navigation during resume must not discard it or retarget it to a different
    /// pane. Resolve only that terminal's now-verified runtime; current pane IDs
    /// are used solely for release tracking and render hints.
    fn deliver_agent_sleep_input(
        &mut self,
        id: &crate::terminal::TerminalId,
        input: SleepingInput,
    ) -> bool {
        let client_id = input.client_id();
        if !self.clients.contains_key(&client_id)
            || !self.app.state.terminals.get(id).is_some_and(|terminal| {
                terminal.sleep_phase.is_none() && terminal.sleeping_agent.is_none()
            })
        {
            return false;
        }
        let current_pane = self.app.state.workspaces.iter().enumerate().find_map(
            |(workspace_index, workspace)| {
                workspace.tabs.iter().find_map(|tab| {
                    tab.panes.iter().find_map(|(pane_id, pane)| {
                        (&pane.attached_terminal_id == id)
                            .then(|| {
                                self.app
                                    .public_pane_id(workspace_index, *pane_id)
                                    .map(|public| (*pane_id, public))
                            })
                            .flatten()
                    })
                })
            },
        );
        let Some(runtime) = self.app.terminal_runtimes.get(id) else {
            return false;
        };
        let activity = runtime.supervisor_activity();
        let mut keyboard_forwarded = false;
        let result = match input {
            SleepingInput::Event(ServerEvent::ClientInput { data, .. }) => {
                let owner_input = !data.is_empty();
                if owner_input {
                    activity.trip_submit_fences();
                }
                let result = apply_terminal_attach_input(runtime, data);
                if result.is_ok() && owner_input {
                    activity.record_owner_input();
                }
                result
            }
            SleepingInput::Event(ServerEvent::ClientShellPaneInput { mut events, .. }) => {
                // Defense in depth for any older queued entry: never replay coordinates.
                events
                    .retain(|event| !matches!(event, protocol::ClientPaneInputEvent::Mouse { .. }));
                if let (Some((_, pane_id)), Some(client)) =
                    (&current_pane, self.clients.get_mut(&client_id))
                {
                    client
                        .track_shell_input(ClientShellInputTarget::Pane(pane_id.clone()), &events);
                }
                apply_client_terminal_input_events(
                    runtime,
                    &events,
                    true,
                    &mut keyboard_forwarded,
                    &mut || activity.before_owner_bytes(),
                )
            }
            SleepingInput::Clipboard {
                target: protocol::ClientClipboardImageTarget::DirectTerminal,
                path,
                ..
            } => {
                let payload = paste_payload_for_runtime(runtime, &path);
                activity.trip_submit_fences();
                let result = runtime
                    .try_send_bytes(Bytes::from(payload))
                    .map_err(|error| error.to_string());
                if result.is_ok() {
                    activity.record_owner_input();
                }
                result
            }
            SleepingInput::Clipboard {
                target: protocol::ClientClipboardImageTarget::Pane(_),
                path,
                ..
            } => apply_client_terminal_input_events(
                runtime,
                &[protocol::ClientPaneInputEvent::Paste(path)],
                true,
                &mut keyboard_forwarded,
                &mut || activity.before_owner_bytes(),
            ),
            _ => return false,
        };
        if let Some((pane_id, _)) = current_pane.filter(|_| keyboard_forwarded) {
            self.note_interactive_input(pane_id, Instant::now());
        }
        if let Err(error) = result {
            warn!(client_id, terminal_id = %id, %error, "held agent input could not be delivered after resume");
            self.send_to_client(
                client_id,
                ServerMessage::Notify {
                    kind: protocol::NotifyKind::Toast,
                    message: "Some held input could not be sent after resume".into(),
                    body: Some(
                        "Check the saved conversation before sending the prompt again.".into(),
                    ),
                },
            );
            return false;
        }
        true
    }

    pub(super) fn agent_needs_wake(&self, id: &crate::terminal::TerminalId) -> bool {
        self.app
            .state
            .terminals
            .get(id)
            .is_some_and(|t| t.sleep_phase.is_some())
    }

    /// Hold input until native resume confirms the saved conversation, so the first
    /// keystrokes cannot land in a new chat or in a shell during startup.
    pub(super) fn hold_agent_sleep_input(
        &mut self,
        id: crate::terminal::TerminalId,
        event: ServerEvent,
        client_id: u64,
    ) {
        self.queue_agent_sleep_input(id, SleepingInput::Event(event), client_id);
    }

    pub(super) fn discard_sleep_input_for_client(&mut self, client_id: u64) {
        self.sleep_input_queue.retain(|_, queued| {
            queued.retain(|input| input.client_id() != client_id);
            !queued.is_empty()
        });
    }

    pub(super) fn queue_agent_sleep_input(
        &mut self,
        id: crate::terminal::TerminalId,
        event: SleepingInput,
        client_id: u64,
    ) -> bool {
        let Some(event) = event.without_pointer_input() else {
            return false;
        };
        if let Some(crate::agent_sleep::SleepPhase::Checking { root, frontend, .. }) = self
            .app
            .state
            .terminals
            .get(&id)
            .and_then(|t| t.sleep_phase)
        {
            self.sleep_input_roots
                .entry(id.clone())
                .or_insert([root, frontend]);
        }
        self.app.cancel_agent_sleep_check(&id);
        self.app.wake_sleeping_agent(&id);
        let queued = self.sleep_input_queue.entry(id).or_default();
        // Bound both event count and memory, including a single oversized paste.
        if queued.len() < 4096
            && queued
                .iter()
                .map(SleepingInput::bytes)
                .sum::<usize>()
                .saturating_add(event.bytes())
                <= 1_048_576
        {
            queued.push(event);
            true
        } else {
            self.send_to_client(
                client_id,
                ServerMessage::Notify {
                    kind: protocol::NotifyKind::Toast,
                    message: "Agent is still resuming; further input was not sent".into(),
                    body: Some(
                        "Wait for the saved conversation to reopen before typing more.".into(),
                    ),
                },
            );
            false
        }
    }
}
