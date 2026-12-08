use std::time::{Duration, Instant};

use super::{App, SESSION_SAVE_DEBOUNCE};

enum SessionSaveJob {
    Clear,
    Save {
        snapshot: crate::persist::SessionSnapshot,
        history: Option<crate::persist::SessionHistorySnapshot>,
    },
}

impl App {
    pub(super) fn schedule_session_save(&mut self) {
        if self.policy.persist_session {
            self.pane_exit_checkpoint_pending = false;
            self.session_save_deadline = Some(Instant::now() + SESSION_SAVE_DEBOUNCE);
        }
    }

    pub(crate) fn sync_session_save_schedule(&mut self) {
        if self.state.session_dirty {
            self.state.session_dirty = false;
            self.schedule_session_save();
        }
    }

    fn reap_finished_session_save(&mut self) {
        if self
            .session_save_thread
            .as_ref()
            .is_some_and(std::thread::JoinHandle::is_finished)
        {
            if let Some(thread) = self.session_save_thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn capture_session_save_job(&self) -> SessionSaveJob {
        if self.state.workspaces.is_empty() {
            SessionSaveJob::Clear
        } else {
            let mut snapshot = crate::persist::capture(
                &self.state.workspaces,
                &self.state.terminals,
                &self.terminal_runtimes,
                self.state.active,
                self.state.selected,
            );
            crate::persist::record_delegations(&mut snapshot, &self.state.supervisor.delegations);
            let history = self.persist_pane_history.then(|| {
                crate::persist::capture_history(
                    &snapshot,
                    &self.state.workspaces,
                    &self.terminal_runtimes,
                )
            });
            SessionSaveJob::Save { snapshot, history }
        }
    }

    pub(crate) fn start_background_session_save(&mut self) {
        if !self.policy.persist_session {
            self.session_save_deadline = None;
            return;
        }

        if self.pane_exit_checkpoint_pending && !self.state.session_dirty {
            self.session_save_deadline = None;
            return;
        }

        self.reap_finished_session_save();
        if self.session_save_thread.is_some() {
            self.session_save_deadline = Some(Instant::now() + Duration::from_millis(250));
            return;
        }

        let job = self.capture_session_save_job();
        self.pane_exit_checkpoint_pending = false;
        self.session_save_deadline = None;
        let writer = self.session_writer.clone();
        match std::thread::Builder::new()
            .name("kelpie-session-save".into())
            .spawn(move || run_session_save_job(job, &writer))
        {
            Ok(thread) => self.session_save_thread = Some(thread),
            Err(err) => {
                tracing::warn!(err = %err, "failed to spawn session save thread; saving inline");
                run_session_save_job(self.capture_session_save_job(), &self.session_writer);
            }
        }
    }

    pub(crate) fn save_session_now(&mut self) {
        if let Some(thread) = self.session_save_thread.take() {
            let _ = thread.join();
        }

        if !self.policy.persist_session {
            self.session_save_deadline = None;
            return;
        }

        run_session_save_job(self.capture_session_save_job(), &self.session_writer);
        self.pane_exit_checkpoint_pending = false;
        self.session_save_deadline = None;
    }

    /// Persist the sleeping-agent record before stopping any owned runtime.
    /// This deliberately does not turn a persistence failure into a successful
    /// autosave: the caller must leave the live session running on Err.
    pub(crate) fn checkpoint_agent_sleep(&mut self) -> Result<(), String> {
        if !self.policy.persist_session {
            return Err("Cannot put an agent to sleep without session persistence.".into());
        }
        if let Some(thread) = self.session_save_thread.take() {
            thread
                .join()
                .map_err(|_| "The preceding session save did not finish normally.".to_string())?;
        }
        let SessionSaveJob::Save { snapshot, history } = self.capture_session_save_job() else {
            return Err("Cannot save a sleeping agent without its workspace.".into());
        };
        self.session_writer
            .lock()
            .map_err(|_| "The session writer is unavailable.".to_string())?
            .save_checkpoint(&snapshot, history.as_ref())
            .map_err(|err| format!("Could not save the agent before sleep: {err}"))?;
        self.pane_exit_checkpoint_pending = false;
        self.session_save_deadline = None;
        Ok(())
    }

    pub(crate) fn checkpoint_session_before_pane_exit(&mut self) {
        if !self.policy.persist_session
            || (self.pane_exit_checkpoint_pending && !self.state.session_dirty)
        {
            return;
        }
        self.save_session_now();
        self.pane_exit_checkpoint_pending = true;
        self.pane_exit_replaced_session = false;
        self.state.session_dirty = false;
    }

    pub(crate) fn finish_checkpointed_pane_exit(&mut self) {
        if self.pane_exit_checkpoint_pending {
            self.state.session_dirty = false;
            self.session_save_deadline = None;
        }
    }

    /// An explicit `server stop` is not the host taking panes down, so the live
    /// session is newer than a pane-exit checkpoint: surviving panes keep their
    /// current cwd and history, and the dead pane stays gone. The checkpoint
    /// still stands when no pane survived, because then the live session is only
    /// an empty or automatic replacement for the layout it holds.
    pub(crate) fn release_pane_exit_checkpoint_for_api_stop(&mut self) {
        if !self.pane_exit_replaced_session && !self.state.workspaces.is_empty() {
            self.pane_exit_checkpoint_pending = false;
        }
    }

    pub(crate) fn save_session_on_shutdown(&mut self) {
        if self.pane_exit_checkpoint_pending && !self.state.session_dirty {
            self.session_save_deadline = None;
            return;
        }
        self.save_session_now();
    }
}

fn run_session_save_job(
    job: SessionSaveJob,
    writer: &std::sync::Mutex<crate::persist::SessionWriter>,
) {
    let mut writer = match writer.lock() {
        Ok(writer) => writer,
        Err(err) => {
            tracing::warn!(err = %err, "session writer is poisoned; refusing to modify session");
            return;
        }
    };
    match job {
        SessionSaveJob::Clear => writer.clear(),
        SessionSaveJob::Save { snapshot, history } => writer.save(&snapshot, history.as_ref()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_sleep_checkpoint_keeps_the_live_terminal_and_reports_failure() {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![crate::workspace::Workspace::test_new("sleep")];
        app.state.ensure_test_terminals();
        app.state.active = Some(0);
        let pane = app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = app.state.workspaces[0].tabs[0]
            .terminal_id(pane)
            .unwrap()
            .clone();
        let (runtime, _rx) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
        app.terminal_runtimes.insert(terminal_id.clone(), runtime);
        let terminal = app.state.terminals.get_mut(&terminal_id).unwrap();
        terminal.sleeping_agent = Some(crate::agent_sleep::SleepingAgent {
            source: "kelpie:codex".into(),
            agent: "codex".into(),
            session_ref: crate::agent_resume::AgentSessionRef::id("keep-conversation").unwrap(),
            resume_argv: vec!["codex".into(), "resume".into(), "keep-conversation".into()],
            slept_at_ms: 1,
            terminal_title: Some("Keep this task".into()),
            cleanup_processes: Vec::new(),
            protected_processes: Vec::new(),
            cleanup_uncertain: false,
            next_cleanup_scan: None,
            screen_text: "Still here".into(),
        });
        let path = std::env::temp_dir().join(format!(
            "kelpie-sleep-checkpoint-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&path).unwrap();
        let target = path.join("session.json");
        std::fs::create_dir(&target).unwrap();
        app.session_writer = std::sync::Arc::new(std::sync::Mutex::new(
            crate::persist::SessionWriter::at_path_for_test(target.clone()),
        ));
        app.policy.persist_session = true;

        let error = app.checkpoint_agent_sleep().unwrap_err();
        assert!(error.contains("Could not save the agent before sleep"));
        assert!(app.terminal_runtimes.get(&terminal_id).is_some());
        assert!(app.state.terminals[&terminal_id].sleeping_agent.is_some());

        std::fs::remove_dir(&target).unwrap();
        app.checkpoint_agent_sleep().unwrap();
        let written = std::fs::read_to_string(&target).unwrap();
        assert!(written.contains("keep-conversation"));
        assert!(!written.contains("Still here"));
        assert!(app.terminal_runtimes.get(&terminal_id).is_some());
        app.state.assert_invariants_for_test();
        std::fs::remove_dir_all(path).unwrap();
    }
}
