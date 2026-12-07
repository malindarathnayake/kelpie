//! Fork (0.3.5): the sidebar filter row. Search spaces by text and narrow them with
//! agent and activity chips. Presentation state only: per client, never persisted.
//!
//! Matching is [`crate::workspace_filter`], shared with Go To and `workspace.search`.
//! The visible set is rebuilt only when a snapshot, the filter, the cutoff setting or
//! a stale boundary changes, never per frame. With the row closed and no filter set,
//! hit-testing of spaces and navigation take exactly the unfiltered path.
//!
//! The activity chips are pinned: while the search row is closed they stay on the
//! spacer line under the header, so the owner can filter by activity with one click.

use super::render::{display_width, put_text};
use super::text_editor::TextEditor;
use super::*;
use crate::detect::Agent;
use crate::workspace_filter::{
    self as filter, ActivityGroup, ActivityRule, AgentSet, PaneAgentFact, TextQuery,
    WorkspaceFacts, WorkspaceFilter,
};

/// Rows the open filter adds above the space list: the search text, then the chips.
/// The first one reuses the spacer under the header, so the list moves down by one.
pub(super) const FILTER_ROWS: u16 = 2;
/// Rows of the pinned activity chips while the search row is closed. They take the
/// spacer under the header, so the list does not move.
pub(super) const PINNED_ROWS: u16 = 1;
const NO_MATCHES: &str = "no matching spaces";
/// Only while the row has focus does Esc reach the filter, so only then is it offered.
const NO_MATCHES_FOCUSED: &str = "no matching spaces · esc to reset";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FilterFocus {
    Text,
    /// Held by identity: the chip list changes as agents come and go, and Space must
    /// toggle the chip the owner focused, never whatever moved into its place.
    Chip(FilterChip),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FilterChip {
    Agent(Agent),
    /// Any agent label outside the built-in list. Custom labels never become chip text.
    Other,
    Activity(ActivityGroup),
}

/// Hidden and dimmed spaces of one endpoint while a filter is set.
#[derive(Debug, Default)]
pub(super) struct EndpointFilterView {
    hidden: HashSet<String>,
    /// The focused space when it does not match: still drawn, dimmed, not counted.
    dimmed: HashSet<String>,
    /// Sort key of each matching space while the `recent` chip is set. `None` keeps
    /// the sidebar order.
    rank: Option<HashMap<String, ActivityRank>>,
}

/// Lower sorts first: working and waiting spaces (0) before idle ones (1), then the
/// newest published activity. Equal keys keep the sidebar order.
type ActivityRank = (u8, std::cmp::Reverse<Option<u64>>);
/// A drawn row that does not match (a parent kept for a member, the dimmed focused
/// space) goes after every match.
const UNRANKED: ActivityRank = (2, std::cmp::Reverse(None));

impl EndpointFilterView {
    pub(super) fn hidden(&self, workspace_id: &str) -> bool {
        self.hidden.contains(workspace_id)
    }

    pub(super) fn dimmed(&self, workspace_id: &str) -> bool {
        self.dimmed.contains(workspace_id)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ViewKey {
    endpoint_id: ClientEndpointId,
    snapshot: usize,
    revision: u64,
    online: bool,
    active: bool,
}

#[derive(Debug)]
struct FilterView {
    generation: u64,
    rule: ActivityRule,
    keys: Vec<ViewKey>,
    /// A space crosses the stale cutoff at this unix ms; rebuild then.
    valid_until_ms: Option<u64>,
    endpoints: HashMap<ClientEndpointId, EndpointFilterView>,
    hidden_count: usize,
    visible_count: usize,
    /// Visible rows that match (or are a matching group's parent), not dimmed ones.
    matched_count: usize,
    present_agents: AgentSet,
    present_other: bool,
}

#[derive(Debug, Default)]
pub(super) struct SidebarFilter {
    open: bool,
    pub(super) focus: Option<FilterFocus>,
    text: TextEditor,
    query: TextQuery,
    agents: AgentSet,
    other_agents: bool,
    activity: Option<ActivityGroup>,
    /// The layout has no expanded sidebar (mobile, collapsed), so nothing is drawn.
    pub(super) suppressed: bool,
    generation: u64,
    view: Option<FilterView>,
    /// Visible-set rebuilds so far, for tests that pin the no-per-frame-work rule.
    #[cfg(test)]
    pub(super) builds: usize,
}

impl SidebarFilter {
    /// Any dimension is set.
    pub(super) fn is_active(&self) -> bool {
        !self.query.is_empty()
            || !self.agents.is_empty()
            || self.other_agents
            || self.activity.is_some()
    }

    pub(super) fn row_visible(&self) -> bool {
        self.open || self.is_active()
    }

    /// The search text and every chip are shown, not only the pinned activity chips.
    /// An activity chip alone leaves the row pinned: it needs no second line.
    pub(super) fn expanded(&self) -> bool {
        self.open
            || self.focus.is_some()
            || !self.query.is_empty()
            || !self.agents.is_empty()
            || self.other_agents
    }

    /// Rows the filter draws under the header when `spare` rows are left for the
    /// space list after the header. The search form needs room for its extra line;
    /// when it does not fit, the pinned chips still do, down to a one-line list.
    pub(super) fn rows(&self, spare: u16) -> u16 {
        if self.suppressed {
            0
        } else if self.expanded() && spare >= FILTER_ROWS + 2 {
            FILTER_ROWS
        } else if spare > PINNED_ROWS {
            PINNED_ROWS
        } else {
            0
        }
    }

    #[cfg(test)]
    pub(super) fn text_value(&self) -> &str {
        &self.text
    }

    pub(super) fn text_focused(&self) -> bool {
        self.focus == Some(FilterFocus::Text)
    }

    fn workspace_filter(&self) -> WorkspaceFilter {
        WorkspaceFilter {
            text: self.query.clone(),
            agents: self.agents,
            other_agents: self.other_agents,
            activity: self.activity,
        }
    }

    /// The hidden set of one endpoint while a filter is set.
    pub(super) fn view_for(&self, endpoint_id: &ClientEndpointId) -> Option<&EndpointFilterView> {
        if !self.is_active() {
            return None;
        }
        self.view.as_ref()?.endpoints.get(endpoint_id)
    }

    /// A filter is set and no space matches (a dimmed focused row may remain).
    pub(super) fn matches_nothing(&self) -> bool {
        self.is_active()
            && self
                .view
                .as_ref()
                .is_some_and(|view| view.matched_count == 0)
    }

    pub(super) fn hidden_count(&self) -> usize {
        self.view.as_ref().map_or(0, |view| view.hidden_count)
    }

    /// Chips in display order: agents seen in any online snapshot (or still selected)
    /// in `Agent::ALL` order, `other`, then the activity groups.
    pub(super) fn chips(&self) -> Vec<FilterChip> {
        let (present, present_other) = self
            .view
            .as_ref()
            .map_or((AgentSet::default(), false), |view| {
                (view.present_agents, view.present_other)
            });
        let mut shown = present;
        shown.extend(self.agents);
        let mut chips = shown.iter().map(FilterChip::Agent).collect::<Vec<_>>();
        if present_other || self.other_agents {
            chips.push(FilterChip::Other);
        }
        chips.extend(ActivityGroup::ALL.into_iter().map(FilterChip::Activity));
        chips
    }

    pub(super) fn chip_selected(&self, chip: FilterChip) -> bool {
        match chip {
            FilterChip::Agent(agent) => self.agents.contains(agent),
            FilterChip::Other => self.other_agents,
            FilterChip::Activity(group) => self.activity == Some(group),
        }
    }

    /// A selected agent chip whose agent left every snapshot is drawn greyed.
    fn chip_present(&self, chip: FilterChip) -> bool {
        let Some(view) = self.view.as_ref() else {
            return true;
        };
        match chip {
            FilterChip::Agent(agent) => view.present_agents.contains(agent),
            FilterChip::Other => view.present_other,
            FilterChip::Activity(_) => true,
        }
    }

    fn toggle(&mut self, chip: FilterChip) {
        match chip {
            FilterChip::Agent(agent) if self.agents.contains(agent) => self.agents.remove(agent),
            FilterChip::Agent(agent) => self.agents.insert(agent),
            FilterChip::Other => self.other_agents = !self.other_agents,
            FilterChip::Activity(group) => {
                self.activity = (self.activity != Some(group)).then_some(group);
            }
        }
        self.generation = self.generation.wrapping_add(1);
    }

    fn text_changed(&mut self) {
        // The editor keeps no more than the matcher reads, so what is shown is searched.
        self.text.truncate_to(filter::MAX_TEXT_BYTES);
        let query = TextQuery::new(&self.text);
        if query != self.query {
            self.query = query;
            self.generation = self.generation.wrapping_add(1);
        }
    }

    /// Clears every dimension and closes the row.
    fn reset(&mut self) {
        let was_active = self.is_active();
        self.text.clear();
        self.query = TextQuery::default();
        self.agents = AgentSet::default();
        self.other_agents = false;
        self.activity = None;
        self.open = false;
        self.focus = None;
        if was_active {
            self.generation = self.generation.wrapping_add(1);
        }
    }

    /// The cached view stops matching at this unix ms (a space crosses the activity
    /// cutoff). The repaint timer wakes then so the rows change on an idle screen.
    pub(super) fn rebuild_due_at_ms(&self) -> Option<u64> {
        if !self.is_active() {
            return None;
        }
        self.view.as_ref()?.valid_until_ms
    }

    /// After a frame: a focused row the frame could not draw (`row` is its drawn area;
    /// the space list was too short or the sidebar hidden) releases focus, so typing
    /// reaches the pane instead of an invisible field.
    pub(super) fn release_if_undrawn(&mut self, row: Rect) {
        if self.focus.is_some() && row.is_empty() {
            self.blur();
        }
    }

    /// Leaves the row. The search form closes unless text or an agent chip keeps it
    /// open; an activity chip alone goes back to the pinned row.
    fn blur(&mut self) {
        self.focus = None;
        self.open = false;
        if !self.is_active() {
            self.text.clear();
        }
    }
}

fn snapshot_key(snapshot: &ClientShellSnapshot) -> (usize, u64) {
    (
        snapshot as *const ClientShellSnapshot as usize,
        snapshot.revision,
    )
}

impl ClientShellState {
    /// The filter that applies to sidebar rows and workspace navigation, if any.
    /// The mobile layout has no filter row yet, so it never filters.
    pub(super) fn applied_sidebar_filter(&self) -> Option<&SidebarFilter> {
        (self.sidebar_filter.is_active() && !self.mobile_layout_active())
            .then_some(&self.sidebar_filter)
    }

    /// True when the applied filter hides this space.
    pub(super) fn workspace_hidden_by_filter(
        filter: Option<&SidebarFilter>,
        endpoint_id: &ClientEndpointId,
        workspace_id: &str,
    ) -> bool {
        filter
            .and_then(|filter| filter.view_for(endpoint_id))
            .is_some_and(|view| view.hidden(workspace_id))
    }

    /// Each filtered snapshot: the active endpoint reads `self.snapshot`, which is the
    /// copy the single-machine sidebar draws. Iterates without allocating, so a frame
    /// that reuses the cached view does no heap work.
    fn filter_snapshots(
        &self,
    ) -> impl Iterator<Item = (&ClientEndpointId, Option<&ClientShellSnapshot>, bool)> {
        let active_listed = self
            .endpoints
            .iter()
            .any(|endpoint| endpoint.endpoint_id == self.active_endpoint_id);
        self.endpoints
            .iter()
            .map(|endpoint| {
                let snapshot = if endpoint.endpoint_id == self.active_endpoint_id {
                    self.snapshot.as_deref().or(endpoint.snapshot.as_deref())
                } else {
                    endpoint.snapshot.as_deref()
                };
                (
                    &endpoint.endpoint_id,
                    snapshot,
                    endpoint.status == ClientEndpointStatus::Online,
                )
            })
            .chain((!active_listed).then_some((
                &self.active_endpoint_id,
                self.snapshot.as_deref(),
                true,
            )))
    }

    fn view_key(
        &self,
        endpoint_id: &ClientEndpointId,
        snapshot: Option<&ClientShellSnapshot>,
        online: bool,
    ) -> (usize, u64, bool, bool) {
        let (snapshot, revision) = snapshot.map_or((0, 0), snapshot_key);
        (
            snapshot,
            revision,
            online,
            *endpoint_id == self.active_endpoint_id,
        )
    }

    /// The cached view still describes the current snapshots.
    fn filter_inputs_unchanged(&self, keys: &[ViewKey]) -> bool {
        let mut count = 0;
        for (endpoint_id, snapshot, online) in self.filter_snapshots() {
            let Some(key) = keys.get(count) else {
                return false;
            };
            let (snapshot, revision, online, active) = self.view_key(endpoint_id, snapshot, online);
            if key.endpoint_id != *endpoint_id
                || key.snapshot != snapshot
                || key.revision != revision
                || key.online != online
                || key.active != active
            {
                return false;
            }
            count += 1;
        }
        count == keys.len()
    }

    /// Rebuilds the cached visible set when its inputs changed. Called before each
    /// compose and after each filter edit; a no-op while the row is closed and unused.
    pub(super) fn refresh_sidebar_filter(&mut self, now_ms: u64) {
        if !self.sidebar_filter.row_visible() {
            self.sidebar_filter.view = None;
            return;
        }
        let rule = ActivityRule {
            stale_after_ms: self.config.filter_stale_after_ms,
            agentless_stale: self.config.filter_agentless_stale,
        };
        let generation = self.sidebar_filter.generation;
        let previous = self
            .sidebar_filter
            .view
            .as_ref()
            .map(|view| (view.generation, view.valid_until_ms));
        if self.sidebar_filter.view.as_ref().is_some_and(|view| {
            view.generation == generation
                && view.rule == rule
                && view.valid_until_ms.is_none_or(|until| now_ms < until)
                && self.filter_inputs_unchanged(&view.keys)
        }) {
            return;
        }
        let snapshots = self.filter_snapshots().collect::<Vec<_>>();
        let keys = snapshots
            .iter()
            .map(|(endpoint_id, snapshot, online)| {
                let (snapshot, revision, online, active) =
                    self.view_key(endpoint_id, *snapshot, *online);
                ViewKey {
                    endpoint_id: (*endpoint_id).clone(),
                    snapshot,
                    revision,
                    online,
                    active,
                }
            })
            .collect::<Vec<_>>();
        let workspace_filter = self.sidebar_filter.workspace_filter();
        let filtering = workspace_filter.is_active();
        let mut view = FilterView {
            generation,
            rule,
            keys: Vec::new(),
            valid_until_ms: None,
            endpoints: HashMap::new(),
            hidden_count: 0,
            visible_count: 0,
            matched_count: 0,
            present_agents: AgentSet::default(),
            present_other: false,
        };
        for (endpoint_id, snapshot, online) in &snapshots {
            let Some(snapshot) = snapshot else {
                continue;
            };
            let mut endpoint_view = EndpointFilterView::default();
            if !online {
                // Offline machines are neither shown nor counted while filtering.
                if filtering {
                    endpoint_view.hidden.extend(
                        snapshot
                            .workspaces
                            .iter()
                            .map(|workspace| workspace.workspace_id.clone()),
                    );
                }
                view.endpoints.insert((*endpoint_id).clone(), endpoint_view);
                continue;
            }
            build_endpoint_view(
                snapshot,
                &workspace_filter,
                rule,
                now_ms,
                **endpoint_id == self.active_endpoint_id,
                &mut endpoint_view,
                &mut view,
            );
            view.endpoints.insert((*endpoint_id).clone(), endpoint_view);
        }
        view.keys = keys;
        let valid_until_ms = view.valid_until_ms;
        if previous.map(|(generation, _)| generation) != Some(generation) {
            // Counts only: the search text is never logged.
            tracing::debug!(
                visible = view.visible_count,
                hidden = view.hidden_count,
                chips_selected = workspace_filter.selection_count(),
                "sidebar filter applied"
            );
        }
        self.sidebar_filter.view = Some(view);
        if previous.map(|(_, until)| until) != Some(valid_until_ms) {
            // The repaint timer recomputes its wake-up with the new cutoff.
            self.sidebar_label_deadline = None;
        }
        #[cfg(test)]
        {
            self.sidebar_filter.builds += 1;
        }
    }

    /// Gives the text field (or a chip) focus. Navigate, resize and prefix modes end
    /// first, so their bindings cannot run on keys typed into the field.
    fn focus_sidebar_filter(&mut self, focus: FilterFocus) {
        if matches!(
            self.mode,
            ClientShellMode::Navigate | ClientShellMode::Resize | ClientShellMode::Prefix
        ) {
            self.mode = self.copy_or_terminal_mode();
            self.navigate_workspace_id = None;
        }
        self.sidebar_filter.focus = Some(focus);
    }

    /// True when the next key belongs to the focused filter row. A row that cannot be
    /// drawn (mobile layout, compact sidebar) gives focus back instead of eating keys.
    pub(super) fn sidebar_filter_takes_keys(&mut self) -> bool {
        if self.sidebar_filter.focus.is_none() || self.mode == ClientShellMode::Prefix {
            return false;
        }
        if self.mobile_layout_active() || self.sidebar_collapsed {
            self.sidebar_filter.blur();
            return false;
        }
        true
    }

    fn sidebar_filter_edited(&mut self, outcome: &mut ClientShellInput) {
        let (_, now_ms) = self.sidebar_clock();
        self.refresh_sidebar_filter(now_ms);
        self.workspace_scroll = 0;
        self.reveal_focused_workspace = true;
        outcome.repaint = true;
    }

    /// `search_workspaces`: open the row and focus its text. The mobile layout has no
    /// row yet; a collapsed sidebar expands so the row can be seen.
    pub(super) fn open_sidebar_filter(&mut self, outcome: &mut ClientShellInput) {
        if self.mobile_layout_active() {
            return;
        }
        if self.sidebar_collapsed {
            self.sidebar_collapsed = false;
            self.invalidate_pane_surface();
            outcome.resize = true;
        }
        self.sidebar_filter.open = true;
        self.focus_sidebar_filter(FilterFocus::Text);
        self.sidebar_filter_edited(outcome);
    }

    pub(super) fn reset_sidebar_filter(&mut self, outcome: &mut ClientShellInput) {
        self.sidebar_filter.reset();
        self.sidebar_filter_edited(outcome);
    }

    /// Keys while the row has focus. Every key is consumed; the prefix key leaves the
    /// row so bindings still work.
    pub(super) fn route_sidebar_filter_key(
        &mut self,
        key: &crate::input::TerminalKey,
        outcome: &mut ClientShellInput,
    ) {
        use crossterm::event::{KeyCode, KeyModifiers};

        let Some(focus) = self.sidebar_filter.focus else {
            return;
        };
        if self.config.keybinds.matches_prefix(key) {
            self.sidebar_filter.blur();
            self.mode = ClientShellMode::Prefix;
            self.sidebar_filter_edited(outcome);
            return;
        }
        let (code, modifiers) = crate::config::normalize_key_combo((key.code, key.modifiers));
        if code == KeyCode::Esc {
            self.reset_sidebar_filter(outcome);
            return;
        }
        let chips = self.sidebar_filter.chips();
        let backward =
            code == KeyCode::BackTab || code == KeyCode::Tab && modifiers == KeyModifiers::SHIFT;
        let focused_index = match focus {
            FilterFocus::Text => None,
            FilterFocus::Chip(chip) => chips.iter().position(|candidate| *candidate == chip),
        };
        if code == KeyCode::Tab || code == KeyCode::BackTab {
            let next = match (focus, focused_index, backward) {
                (FilterFocus::Text, _, false) => (!chips.is_empty()).then_some(0),
                (FilterFocus::Text, _, true) => chips.len().checked_sub(1),
                (FilterFocus::Chip(_), Some(index), false) => {
                    (index + 1 < chips.len()).then_some(index + 1)
                }
                (FilterFocus::Chip(_), Some(index), true) => index.checked_sub(1),
                (FilterFocus::Chip(_), None, _) => None,
            };
            self.sidebar_filter.focus = Some(
                next.and_then(|index| chips.get(index).copied())
                    .map_or(FilterFocus::Text, FilterFocus::Chip),
            );
            outcome.repaint = true;
            return;
        }
        match focus {
            FilterFocus::Text => {
                if code == KeyCode::Enter {
                    self.sidebar_filter.blur();
                    self.sidebar_filter_edited(outcome);
                    return;
                }
                if let Some(changed) = self.sidebar_filter.text.handle_key(key) {
                    if changed {
                        self.sidebar_filter.text_changed();
                        self.sidebar_filter_edited(outcome);
                    }
                    outcome.repaint = true;
                }
            }
            FilterFocus::Chip(chip) => {
                let Some(index) = focused_index else {
                    // The focused chip left the list (its agent is gone): focus goes
                    // back to the text and the key does nothing else.
                    self.sidebar_filter.focus = Some(FilterFocus::Text);
                    outcome.repaint = true;
                    return;
                };
                match code {
                    KeyCode::Left if modifiers.is_empty() => {
                        self.sidebar_filter.focus =
                            Some(FilterFocus::Chip(chips[index.saturating_sub(1)]));
                        outcome.repaint = true;
                    }
                    KeyCode::Right if modifiers.is_empty() => {
                        let next = (index + 1).min(chips.len().saturating_sub(1));
                        self.sidebar_filter.focus = Some(FilterFocus::Chip(chips[next]));
                        outcome.repaint = true;
                    }
                    KeyCode::Enter | KeyCode::Char(' ') => {
                        self.sidebar_filter.toggle(chip);
                        self.sidebar_filter_edited(outcome);
                    }
                    KeyCode::Backspace => {
                        self.sidebar_filter.focus = Some(FilterFocus::Text);
                        outcome.repaint = true;
                    }
                    _ => {}
                }
            }
        }
    }

    /// Committed text or a paste while the row has focus. Returns false when the row
    /// does not have focus.
    pub(super) fn insert_sidebar_filter_text(
        &mut self,
        text: &str,
        outcome: &mut ClientShellInput,
    ) -> bool {
        match self.sidebar_filter.focus {
            None => false,
            Some(FilterFocus::Text) => {
                if self.sidebar_filter.text.insert(text) {
                    self.sidebar_filter.text_changed();
                    self.sidebar_filter_edited(outcome);
                }
                true
            }
            Some(FilterFocus::Chip(chip)) => {
                if text == " " && self.sidebar_filter.chips().contains(&chip) {
                    self.sidebar_filter.toggle(chip);
                    self.sidebar_filter_edited(outcome);
                }
                true
            }
        }
    }

    /// A left click: the filter row, a chip or "reset". A click anywhere else takes
    /// focus away from the row and is handled as usual.
    pub(super) fn handle_sidebar_filter_click(
        &mut self,
        point: (u16, u16),
        outcome: &mut ClientShellInput,
    ) -> bool {
        if super::contains(self.hits.sidebar_filter_reset, point) {
            self.reset_sidebar_filter(outcome);
            return true;
        }
        if let Some(index) = self
            .hits
            .sidebar_filter_chips
            .iter()
            .position(|(rect, _)| super::contains(*rect, point))
        {
            let chip = self.hits.sidebar_filter_chips[index].1;
            if self.hits.sidebar_filter_row.is_empty() && matches!(chip, FilterChip::Activity(_)) {
                // The pinned form drew this chip: it filters on a click and leaves
                // the keyboard with the pane.
                self.sidebar_filter.toggle(chip);
                self.sidebar_filter_edited(outcome);
                return true;
            }
            self.sidebar_filter.toggle(chip);
            let focus = if self.sidebar_filter.chips().contains(&chip) {
                FilterFocus::Chip(chip)
            } else {
                FilterFocus::Text
            };
            self.focus_sidebar_filter(focus);
            self.sidebar_filter_edited(outcome);
            return true;
        }
        if super::contains(self.hits.sidebar_filter_row, point) {
            self.focus_sidebar_filter(FilterFocus::Text);
            outcome.repaint = true;
            return true;
        }
        if self.sidebar_filter.focus.is_some() {
            self.sidebar_filter.blur();
            self.sidebar_filter_edited(outcome);
        }
        false
    }
}

#[cfg(test)]
impl ClientShellState {
    /// Ids the current filter hides, across every endpoint.
    pub(super) fn sidebar_filter_hidden_ids_for_test(&self) -> HashSet<String> {
        self.sidebar_filter
            .view
            .iter()
            .flat_map(|view| view.endpoints.values())
            .flat_map(|endpoint| endpoint.hidden.iter().cloned())
            .collect()
    }

    /// When the cached view next needs a rebuild for a cutoff crossing.
    pub(super) fn sidebar_filter_valid_until_for_test(&self) -> Option<u64> {
        self.sidebar_filter
            .view
            .as_ref()
            .and_then(|view| view.valid_until_ms)
    }
}

fn build_endpoint_view(
    snapshot: &ClientShellSnapshot,
    workspace_filter: &WorkspaceFilter,
    rule: ActivityRule,
    now_ms: u64,
    active_endpoint: bool,
    endpoint_view: &mut EndpointFilterView,
    view: &mut FilterView,
) {
    let mut panes = HashMap::<&str, Vec<PaneAgentFact>>::new();
    for agent in &snapshot.agents {
        panes
            .entry(agent.workspace_id.as_str())
            .or_default()
            .push(PaneAgentFact {
                status: agent.agent_status,
                agent: agent.agent.as_deref(),
                background_jobs: agent
                    .tokens
                    .iter()
                    .find(|(key, _)| key == "background_jobs")
                    .map(|(_, value)| value.as_str()),
            });
    }
    let watch_cutoff = workspace_filter.activity.is_some();
    // The `recent` chip also lists working and waiting spaces. Sidebar only:
    // `workspace.search` and `workspace list --activity recent` keep the exclusive group.
    let recent_with_active =
        (workspace_filter.activity == Some(ActivityGroup::Recent)).then(|| WorkspaceFilter {
            activity: None,
            ..workspace_filter.clone()
        });
    let (matched, active): (Vec<bool>, Vec<bool>) = snapshot
        .workspaces
        .iter()
        .map(|workspace| {
            let facts = WorkspaceFacts {
                label: &workspace.label,
                cwd: &workspace.new_workspace_cwd,
                branch: workspace.branch.as_deref(),
                idle_ms: workspace
                    .last_activity_ms
                    .map(|last| now_ms.saturating_sub(last)),
                ..WorkspaceFacts::default()
            }
            .with_panes(
                workspace.agent_status,
                workspace.open_questions,
                panes
                    .get(workspace.workspace_id.as_str())
                    .into_iter()
                    .flatten()
                    .copied(),
            );
            view.present_agents.extend(facts.agents);
            view.present_other |= facts.has_other_agent;
            // A space the agentless rule already calls stale has no cutoff to cross.
            if watch_cutoff && (facts.has_agent_pane || !rule.agentless_stale) {
                if let Some(last) = workspace.last_activity_ms {
                    let boundary = last.saturating_add(rule.stale_after_ms).saturating_add(1);
                    if boundary > now_ms {
                        view.valid_until_ms = Some(
                            view.valid_until_ms
                                .map_or(boundary, |until| until.min(boundary)),
                        );
                    }
                }
            }
            match &recent_with_active {
                Some(other_dimensions) => {
                    let group = filter::activity_group(&facts, rule);
                    (
                        matches!(group, Some(ActivityGroup::Active | ActivityGroup::Recent))
                            && filter::matches(&facts, other_dimensions, rule),
                        group == Some(ActivityGroup::Active),
                    )
                }
                None => (filter::matches(&facts, workspace_filter, rule), false),
            }
        })
        .unzip();
    if !workspace_filter.is_active() {
        view.visible_count += snapshot.workspaces.len();
        return;
    }
    if recent_with_active.is_some() {
        endpoint_view.rank = Some(
            snapshot
                .workspaces
                .iter()
                .enumerate()
                .filter(|(index, _)| matched[*index])
                .map(|(index, workspace)| {
                    (
                        workspace.workspace_id.clone(),
                        (
                            u8::from(!active[index]),
                            std::cmp::Reverse(workspace.last_activity_ms),
                        ),
                    )
                })
                .collect(),
        );
    }
    // A worktree group's parent row stays while a linked member matches. Same rule as
    // the renderer: a group needs a linked worktree, so primaries that only share a
    // repository key are separate rows and each is counted on its own.
    let matched_groups = snapshot
        .workspaces
        .iter()
        .zip(&matched)
        .filter(|(_, matched)| **matched)
        .filter_map(|(workspace, _)| workspace.worktree.as_ref())
        .filter(|worktree| worktree.is_linked_worktree)
        .map(|worktree| worktree.key.as_str())
        .collect::<HashSet<_>>();
    for (workspace, matched) in snapshot.workspaces.iter().zip(matched) {
        let group_parent = workspace.worktree.as_ref().is_some_and(|worktree| {
            !worktree.is_linked_worktree && matched_groups.contains(worktree.key.as_str())
        });
        if matched || group_parent {
            view.visible_count += 1;
            view.matched_count += 1;
        } else if active_endpoint && workspace.focused {
            endpoint_view.dimmed.insert(workspace.workspace_id.clone());
            view.visible_count += 1;
        } else {
            endpoint_view.hidden.insert(workspace.workspace_id.clone());
            view.hidden_count += 1;
        }
    }
}

/// Drops entries the filter hides. Without a view the entries are unchanged.
pub(super) fn retain_visible(
    entries: &mut Vec<WorkspaceEntry>,
    snapshot: &ClientShellSnapshot,
    view: Option<&EndpointFilterView>,
) {
    let Some(view) = view else {
        return;
    };
    entries.retain(|entry| {
        snapshot
            .workspaces
            .get(entry.index)
            .is_none_or(|workspace| !view.hidden(&workspace.workspace_id))
    });
}

/// [`retain_visible`] for the expanded sidebar, which draws the `recent` chip's rows
/// in activity order. The icon-only sidebar keeps the sidebar order.
pub(super) fn retain_visible_in_drawn_order(
    entries: &mut Vec<WorkspaceEntry>,
    snapshot: &ClientShellSnapshot,
    view: Option<&EndpointFilterView>,
) {
    retain_visible(entries, snapshot, view);
    if let Some(rank) = view.and_then(|view| view.rank.as_ref()) {
        order_by_rank(entries, snapshot, rank);
    }
}

/// Reorders the visible entries by `rank`. A worktree group moves as one block, placed
/// by its best-ranked member, drawn or folded away; inside it the parents, then the
/// linked rows, are ordered the same way. Runs per sidebar walk, over spaces only, and only for
/// the `recent` chip.
fn order_by_rank(
    entries: &mut Vec<WorkspaceEntry>,
    snapshot: &ClientShellSnapshot,
    rank: &HashMap<String, ActivityRank>,
) {
    let rank_of = |workspace: &ClientShellWorkspace| {
        rank.get(&workspace.workspace_id)
            .copied()
            .unwrap_or(UNRANKED)
    };
    let mut linked = HashSet::<&str>::new();
    let mut primary = HashSet::<&str>::new();
    let mut best_in_group = HashMap::<&str, ActivityRank>::new();
    for workspace in &snapshot.workspaces {
        let Some(worktree) = &workspace.worktree else {
            continue;
        };
        if worktree.is_linked_worktree {
            linked.insert(&worktree.key);
        } else {
            primary.insert(&worktree.key);
        }
        let workspace_rank = rank_of(workspace);
        best_in_group
            .entry(&worktree.key)
            .and_modify(|best| *best = (*best).min(workspace_rank))
            .or_insert(workspace_rank);
    }
    // Same rule as the renderer: a group needs a linked worktree and a primary.
    let group_key = |entry: &WorkspaceEntry| {
        snapshot
            .workspaces
            .get(entry.index)?
            .worktree
            .as_ref()
            .map(|worktree| worktree.key.as_str())
            .filter(|key| linked.contains(key) && primary.contains(key))
    };
    let entry_rank = |entry: &WorkspaceEntry| {
        snapshot
            .workspaces
            .get(entry.index)
            .map_or(UNRANKED, rank_of)
    };
    let mut blocks = Vec::<(ActivityRank, Vec<WorkspaceEntry>)>::new();
    let mut previous_key = None;
    for entry in entries.drain(..) {
        let key = group_key(&entry);
        match blocks.last_mut() {
            Some((_, block)) if key.is_some() && key == previous_key => block.push(entry),
            _ => blocks.push((
                key.and_then(|key| best_in_group.get(key).copied())
                    .unwrap_or_else(|| entry_rank(&entry)),
                vec![entry],
            )),
        }
        previous_key = key;
    }
    blocks.sort_by_key(|(best, _)| *best);
    for (_, mut block) in blocks {
        block.sort_by_key(|entry| (entry.indented, entry_rank(entry)));
        let last_linked = block.iter().rposition(|entry| entry.indented);
        for (position, entry) in block.iter_mut().enumerate() {
            if entry.indented {
                entry.last_child = Some(position) == last_linked;
            }
        }
        entries.extend(block);
    }
}

/// Draws the header title, plus ` · N hidden · reset` while a filter is set. A narrow
/// sidebar drops the title first so "reset" stays clickable.
pub(super) fn render_header(
    buffer: &mut Buffer,
    area: Rect,
    title: &str,
    filter: &SidebarFilter,
    palette: &Palette,
    hits: &mut ShellHitMap,
) {
    let title_style = Style::default()
        .fg(palette.overlay0)
        .add_modifier(Modifier::BOLD);
    if !filter.is_active() || area.height == 0 {
        put_text(buffer, area.x, area.y, area.width, title, title_style);
        return;
    }
    let count = filter.hidden_count();
    let full = display_width(&format!("{title} · {count} hidden · reset"));
    let (title, hidden) = if full <= area.width {
        (title, format!(" · {count} hidden · "))
    } else {
        ("", format!(" {count} hidden · "))
    };
    put_text(buffer, area.x, area.y, area.width, title, title_style);
    let mut x = area.x.saturating_add(display_width(title));
    let width = area.right().saturating_sub(x);
    put_text(
        buffer,
        x,
        area.y,
        width,
        &hidden,
        Style::default().fg(palette.overlay0),
    );
    x = x.saturating_add(display_width(&hidden));
    let reset_width = display_width("reset").min(area.right().saturating_sub(x));
    if reset_width > 0 {
        put_text(
            buffer,
            x,
            area.y,
            reset_width,
            "reset",
            Style::default().fg(palette.accent),
        );
        hits.sidebar_filter_reset = Rect::new(x, area.y, reset_width, 1);
    }
}

/// Short and full chip text. Agent chips lead with the agent's glyph when glyphs are on.
fn chip_text(chip: FilterChip, config: &ClientShellConfig, compact: bool) -> String {
    match chip {
        FilterChip::Agent(agent) => {
            let label = crate::detect::agent_label(agent);
            match (config.agent_glyph(Some(label)), compact) {
                (Some(glyph), true) => glyph.to_owned(),
                (Some(glyph), false) => format!("{glyph}{label}"),
                (None, true) => label.chars().take(3).collect(),
                (None, false) => label.to_owned(),
            }
        }
        FilterChip::Other => if compact { "oth" } else { "other" }.to_owned(),
        FilterChip::Activity(group) => {
            if compact {
                group.label().chars().take(3).collect()
            } else {
                group.label().to_owned()
            }
        }
    }
}

/// Draws the filter under the header. Two rows high: `/ text`, then every chip. One
/// row high: the pinned activity chips alone.
pub(super) fn render_rows(
    buffer: &mut Buffer,
    area: Rect,
    filter: &SidebarFilter,
    config: &ClientShellConfig,
    hits: &mut ShellHitMap,
) {
    let palette = &config.palette;
    if area.height == 0 || area.width < 4 {
        return;
    }
    if area.height < FILTER_ROWS {
        let chips = ActivityGroup::ALL.map(FilterChip::Activity);
        render_chips(buffer, area, area.y, &chips, filter, config, hits);
        return;
    }
    hits.sidebar_filter_row = area;
    let text_y = area.y;
    put_text(
        buffer,
        area.x.saturating_add(1),
        text_y,
        2,
        "/ ",
        Style::default().fg(palette.accent),
    );
    let text_area = Rect::new(
        area.x.saturating_add(3),
        text_y,
        area.width.saturating_sub(4),
        1,
    );
    let text_style = Style::default().fg(palette.text);
    if filter.text_focused() {
        hits.sidebar_filter_cursor =
            super::text_editor::render(buffer, text_area, &filter.text, text_style);
    } else if filter.text.is_empty() {
        put_text(
            buffer,
            text_area.x,
            text_area.y,
            text_area.width,
            "search",
            Style::default().fg(palette.overlay0),
        );
    } else {
        let (visible, _) = filter.text.viewport(text_area.width);
        put_text(
            buffer,
            text_area.x,
            text_area.y,
            text_area.width,
            visible,
            text_style,
        );
    }

    render_chips(
        buffer,
        area,
        area.y.saturating_add(1),
        &filter.chips(),
        filter,
        config,
        hits,
    );
}

/// Draws one line of chips, compact when they do not fit and scrolled so a focused
/// chip stays in view.
fn render_chips(
    buffer: &mut Buffer,
    area: Rect,
    chip_y: u16,
    chips: &[FilterChip],
    filter: &SidebarFilter,
    config: &ClientShellConfig,
    hits: &mut ShellHitMap,
) {
    let palette = &config.palette;
    let left = area.x.saturating_add(1);
    let right = area.right().saturating_sub(1);
    let room = right.saturating_sub(left);
    let full = chips
        .iter()
        .map(|chip| chip_text(*chip, config, false))
        .collect::<Vec<_>>();
    let full_width = full.iter().map(|text| display_width(text) + 1).sum::<u16>();
    let texts = if full_width <= room.saturating_add(1) {
        full
    } else {
        let compact = chips
            .iter()
            .map(|chip| chip_text(*chip, config, true))
            .collect::<Vec<_>>();
        let compact_width = compact
            .iter()
            .map(|text| display_width(text) + 1)
            .sum::<u16>();
        let pinned = chips
            .iter()
            .all(|chip| matches!(chip, FilterChip::Activity(_)));
        if pinned && compact_width > room.saturating_add(1) {
            // The narrowest sidebar: one letter each keeps all three clickable.
            compact
                .iter()
                .map(|text| text.chars().take(1).collect())
                .collect()
        } else {
            compact
        }
    };
    let widths = texts
        .iter()
        .map(|text| display_width(text))
        .collect::<Vec<_>>();
    // Scroll the chips so the focused one stays in view.
    let cursor = match filter.focus {
        Some(FilterFocus::Chip(focused)) => {
            chips.iter().position(|chip| *chip == focused).unwrap_or(0)
        }
        _ => 0,
    };
    let mut start = 0;
    while start < cursor {
        let used = widths[start..=cursor]
            .iter()
            .map(|width| width + 1)
            .sum::<u16>()
            + u16::from(start > 0) * 2;
        if used <= room.saturating_add(1) {
            break;
        }
        start += 1;
    }
    let mut x = left;
    if start > 0 {
        put_text(
            buffer,
            x,
            chip_y,
            1,
            "‹",
            Style::default().fg(palette.overlay0),
        );
        x = x.saturating_add(2);
    }
    for (index, (chip, text)) in chips.iter().zip(&texts).enumerate().skip(start) {
        let width = widths[index];
        if x.saturating_add(width) > right {
            if x < right {
                put_text(
                    buffer,
                    x,
                    chip_y,
                    1,
                    "›",
                    Style::default().fg(palette.overlay0),
                );
            }
            break;
        }
        let selected = filter.chip_selected(*chip);
        let focused = filter.focus == Some(FilterFocus::Chip(*chip));
        let mut style = if selected {
            Style::default()
                .fg(palette.sidebar_bg)
                .bg(palette.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(palette.overlay1)
        };
        if selected && !filter.chip_present(*chip) {
            style = style.add_modifier(Modifier::DIM);
        }
        if focused {
            style = style.add_modifier(Modifier::UNDERLINED);
        }
        put_text(buffer, x, chip_y, width, text, style);
        hits.sidebar_filter_chips
            .push((Rect::new(x, chip_y, width, 1), *chip));
        x = x.saturating_add(width + 1);
    }
}

/// The body text shown when no space matches; two lines when the sidebar is narrow.
/// "esc to reset" appears only while the row has focus, the only time Esc clears it.
pub(super) fn render_no_matches(
    buffer: &mut Buffer,
    body: Rect,
    filter: &SidebarFilter,
    palette: &Palette,
) {
    if body.is_empty() {
        return;
    }
    let text = if filter.focus.is_some() {
        NO_MATCHES_FOCUSED
    } else {
        NO_MATCHES
    };
    let width = body.width.saturating_sub(1);
    let style = Style::default().fg(palette.overlay0);
    let x = body.x.saturating_add(1);
    if display_width(text) <= width || body.height < 2 {
        put_text(buffer, x, body.y, width, text, style);
        return;
    }
    let (first, second) = text.split_once(" · ").unwrap_or((text, ""));
    put_text(buffer, x, body.y, width, first, style);
    put_text(buffer, x, body.y.saturating_add(1), width, second, style);
}

/// Dims a drawn row of the focused space that does not match.
pub(super) fn dim_row(buffer: &mut Buffer, rect: Rect) {
    buffer.set_style(rect, Style::default().add_modifier(Modifier::DIM));
}
