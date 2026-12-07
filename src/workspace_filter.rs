//! Workspace filter shared by the sidebar filter row, the Go To navigator and the
//! `workspace.search` API method, so the TUI and the CLI agree on what matches.
//!
//! Pure functions only: callers build [`WorkspaceFacts`] from their own state (the
//! client-shell snapshot in the TUI, `AppState` on the server) and ask [`matches`].
//! Pane titles are not searched (owner decision, F2): titles change while agents
//! work and may carry bidi controls.

use crate::api::schema::AgentStatus;
use crate::detect::Agent;

/// Longest search text accepted, in bytes (F1).
pub(crate) const MAX_TEXT_BYTES: usize = 256;
/// Most agent names one search may select (F1).
pub(crate) const MAX_AGENTS: usize = 16;
/// The one name that selects every agent label outside Kelpie's built-in list.
pub(crate) const OTHER_AGENT_LABEL: &str = "other";
/// Idle time after which a quiet workspace counts as stale for filtering.
pub(crate) const DEFAULT_STALE_AFTER_MS: u64 = 24 * 60 * 60 * 1000;
pub(crate) const MIN_STALE_AFTER_MS: u64 = 60_000;
pub(crate) const MAX_STALE_AFTER_MS: u64 = 30 * DEFAULT_STALE_AFTER_MS;

/// Lowercased search words with Unicode format characters (bidi, zero width) removed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TextQuery {
    words: Vec<String>,
}

impl TextQuery {
    /// Builds a query from raw text. Text past [`MAX_TEXT_BYTES`] is ignored.
    pub(crate) fn new(text: &str) -> Self {
        let mut end = text.len().min(MAX_TEXT_BYTES);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let cleaned = text[..end]
            .chars()
            .filter(|character| !crate::app::is_unicode_format_control(*character))
            .collect::<String>()
            .to_lowercase();
        Self {
            words: cleaned.split_whitespace().map(str::to_owned).collect(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    /// Every word occurs in this one value. Go To matches row by row this way.
    pub(crate) fn matches_value(&self, value: &str) -> bool {
        if self.words.is_empty() {
            return true;
        }
        let value = value.to_lowercase();
        self.words.iter().all(|word| value.contains(word.as_str()))
    }

    /// Every word occurs in at least one of the fields, not necessarily the same one.
    pub(crate) fn matches_fields(&self, fields: &[&str]) -> bool {
        if self.words.is_empty() {
            return true;
        }
        let fields = fields
            .iter()
            .map(|field| field.to_lowercase())
            .collect::<Vec<_>>();
        self.words
            .iter()
            .all(|word| fields.iter().any(|field| field.contains(word.as_str())))
    }

    /// Every word occurs in the workspace's name, its new-pane directory or its git
    /// branch. The sidebar filter, Go To and `workspace.search` all match spaces this way.
    pub(crate) fn matches_workspace(&self, label: &str, cwd: &str, branch: Option<&str>) -> bool {
        self.matches_fields(&[label, cwd, branch.unwrap_or_default()])
    }
}

/// Activity groups of the filter. A workspace is in at most one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ActivityGroup {
    /// Working or waiting on the owner now.
    Active,
    /// Not active, idle at most the stale cutoff. With `agentless_stale`, only
    /// workspaces that hold an agent pane.
    Recent,
    /// Not active, idle past the stale cutoff and no background work running. With
    /// `agentless_stale`, also every quiet workspace without an agent pane.
    Stale,
}

impl ActivityGroup {
    pub(crate) const ALL: [Self; 3] = [Self::Active, Self::Recent, Self::Stale];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Recent => "recent",
            Self::Stale => "stale",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|group| group.label() == value)
    }
}

/// A set of built-in agents, one bit per [`Agent::ALL`] position.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub(crate) struct AgentSet(u32);

impl AgentSet {
    fn bit(agent: Agent) -> u32 {
        Agent::ALL
            .iter()
            .position(|candidate| *candidate == agent)
            .map_or(0, |index| 1 << index)
    }

    pub(crate) fn insert(&mut self, agent: Agent) {
        self.0 |= Self::bit(agent);
    }

    pub(crate) fn remove(&mut self, agent: Agent) {
        self.0 &= !Self::bit(agent);
    }

    pub(crate) fn contains(self, agent: Agent) -> bool {
        self.0 & Self::bit(agent) != 0
    }

    pub(crate) fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub(crate) fn extend(&mut self, other: Self) {
        self.0 |= other.0;
    }

    pub(crate) fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    pub(crate) fn len(self) -> usize {
        self.0.count_ones() as usize
    }

    /// Members in [`Agent::ALL`] order.
    pub(crate) fn iter(self) -> impl Iterator<Item = Agent> {
        Agent::ALL
            .into_iter()
            .filter(move |agent| self.contains(*agent))
    }
}

/// What the user filters by. An empty dimension matches everything.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WorkspaceFilter {
    pub(crate) text: TextQuery,
    pub(crate) agents: AgentSet,
    /// Select workspaces running an agent whose label is not built in.
    pub(crate) other_agents: bool,
    pub(crate) activity: Option<ActivityGroup>,
}

impl WorkspaceFilter {
    pub(crate) fn is_active(&self) -> bool {
        !self.text.is_empty()
            || !self.agents.is_empty()
            || self.other_agents
            || self.activity.is_some()
    }

    /// Selected chips and activity, for counts in logs.
    pub(crate) fn selection_count(&self) -> usize {
        self.agents.len() + usize::from(self.other_agents) + usize::from(self.activity.is_some())
    }
}

/// One agent pane of a workspace, as either side knows it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PaneAgentFact<'a> {
    pub(crate) status: AgentStatus,
    pub(crate) agent: Option<&'a str>,
    /// The pane's `background_jobs` metadata token, when reported.
    pub(crate) background_jobs: Option<&'a str>,
}

/// Facts the filter needs about one workspace.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct WorkspaceFacts<'a> {
    pub(crate) label: &'a str,
    pub(crate) cwd: &'a str,
    pub(crate) branch: Option<&'a str>,
    pub(crate) agents: AgentSet,
    pub(crate) has_other_agent: bool,
    /// Any agent pane, including one whose agent is not identified yet.
    pub(crate) has_agent_pane: bool,
    pub(crate) working: bool,
    pub(crate) waiting: bool,
    pub(crate) background_active: bool,
    pub(crate) idle_ms: Option<u64>,
}

impl<'a> WorkspaceFacts<'a> {
    /// Folds a workspace's agent panes into the facts, using the same rules as the
    /// sidebar badges: any working pane makes it working, any blocked pane or open
    /// question makes it waiting, any agent pane with background jobs keeps it busy.
    pub(crate) fn with_panes(
        mut self,
        workspace_status: AgentStatus,
        open_questions: u32,
        panes: impl IntoIterator<Item = PaneAgentFact<'a>>,
    ) -> Self {
        self.working = workspace_status == AgentStatus::Working;
        self.waiting = workspace_status == AgentStatus::Blocked || open_questions > 0;
        for pane in panes {
            self.working |= pane.status == AgentStatus::Working;
            self.waiting |= pane.status == AgentStatus::Blocked;
            self.has_agent_pane = true;
            let Some(label) = pane.agent.map(str::trim).filter(|label| !label.is_empty()) else {
                continue;
            };
            match crate::detect::parse_canonical_agent_label(label) {
                Some(agent) => self.agents.insert(agent),
                None => self.has_other_agent = true,
            }
            if pane
                .background_jobs
                .and_then(|jobs| jobs.trim().parse::<u32>().ok())
                .is_some_and(|jobs| jobs > 0)
            {
                self.background_active = true;
            }
        }
        self
    }
}

/// How quiet workspaces are split into Recent and Stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ActivityRule {
    /// Idle time after which a quiet workspace is stale.
    pub(crate) stale_after_ms: u64,
    /// `[ui] filter_agentless_stale`: a quiet workspace without an agent pane is
    /// stale whatever its idle time.
    pub(crate) agentless_stale: bool,
}

impl Default for ActivityRule {
    fn default() -> Self {
        Self {
            stale_after_ms: DEFAULT_STALE_AFTER_MS,
            agentless_stale: true,
        }
    }
}

/// The activity group of a workspace. Unknown idle time is never Recent, and Stale
/// only through the agentless rule.
pub(crate) fn activity_group(facts: &WorkspaceFacts, rule: ActivityRule) -> Option<ActivityGroup> {
    if facts.working || facts.waiting {
        return Some(ActivityGroup::Active);
    }
    if rule.agentless_stale && !facts.has_agent_pane {
        return Some(ActivityGroup::Stale);
    }
    let idle = facts.idle_ms?;
    if idle <= rule.stale_after_ms {
        Some(ActivityGroup::Recent)
    } else if !facts.background_active {
        Some(ActivityGroup::Stale)
    } else {
        None
    }
}

/// Text AND agents AND activity; an empty dimension matches everything.
pub(crate) fn matches(
    facts: &WorkspaceFacts,
    filter: &WorkspaceFilter,
    rule: ActivityRule,
) -> bool {
    if !filter
        .text
        .matches_workspace(facts.label, facts.cwd, facts.branch)
    {
        return false;
    }
    if (!filter.agents.is_empty() || filter.other_agents)
        && !(facts.agents.intersects(filter.agents) || filter.other_agents && facts.has_other_agent)
    {
        return false;
    }
    filter
        .activity
        .is_none_or(|group| activity_group(facts, rule) == Some(group))
}

/// Validates API search text: no control characters anywhere in the text as sent, at
/// most 256 bytes as sent (the schema's `maxLength` bounds the same string), at least
/// one byte after trimming, and at least one word once format characters (zero width,
/// bidi) are removed, so a supplied query never silently matches everything.
pub(crate) fn validate_text(text: &str) -> Result<&str, &'static str> {
    const MESSAGE: &str = "text must be 1-256 bytes without control characters";
    if text.chars().any(char::is_control) || text.len() > MAX_TEXT_BYTES {
        return Err(MESSAGE);
    }
    let text = text.trim();
    if text.is_empty() || text.len() > MAX_TEXT_BYTES {
        return Err(MESSAGE);
    }
    if TextQuery::new(text).is_empty() {
        return Err("text must contain a word after format characters are removed");
    }
    Ok(text)
}

/// Parses agent names: built-in labels plus [`OTHER_AGENT_LABEL`]. Duplicates collapse.
pub(crate) fn parse_agent_names<S: AsRef<str>>(names: &[S]) -> Result<(AgentSet, bool), String> {
    if names.len() > MAX_AGENTS {
        return Err(format!("agents allows at most {MAX_AGENTS} entries"));
    }
    let mut agents = AgentSet::default();
    let mut other = false;
    for name in names {
        let name = name.as_ref().trim();
        if name == OTHER_AGENT_LABEL {
            other = true;
        } else if let Some(agent) = crate::detect::parse_canonical_agent_label(name) {
            agents.insert(agent);
        } else {
            let shown = name
                .chars()
                .filter(|character| !character.is_control())
                .take(32)
                .collect::<String>();
            return Err(format!(
                "unknown agent: {shown}; known: {}",
                known_agent_names()
            ));
        }
    }
    Ok((agents, other))
}

/// Built-in agent labels and `other`, comma separated, for error messages and help.
pub(crate) fn known_agent_names() -> String {
    Agent::ALL
        .into_iter()
        .map(crate::detect::agent_label)
        .chain(std::iter::once(OTHER_AGENT_LABEL))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: u64 = 60 * 60 * 1000;
    const DAY: u64 = 24 * HOUR;
    /// The cutoff alone decides, as before `filter_agentless_stale`.
    const TIME_ONLY: ActivityRule = ActivityRule {
        stale_after_ms: DAY,
        agentless_stale: false,
    };
    const AGENTLESS_STALE: ActivityRule = ActivityRule {
        stale_after_ms: DAY,
        agentless_stale: true,
    };

    fn facts() -> WorkspaceFacts<'static> {
        WorkspaceFacts {
            label: "api server",
            cwd: "/home/me/src/kelpie",
            branch: Some("feat/Search"),
            idle_ms: Some(HOUR),
            ..WorkspaceFacts::default()
        }
    }

    fn pane(status: AgentStatus, agent: Option<&'static str>) -> PaneAgentFact<'static> {
        PaneAgentFact {
            status,
            agent,
            background_jobs: None,
        }
    }

    fn activity(group: ActivityGroup) -> WorkspaceFilter {
        WorkspaceFilter {
            activity: Some(group),
            ..WorkspaceFilter::default()
        }
    }

    #[test]
    fn empty_filter_matches_everything() {
        let filter = WorkspaceFilter::default();
        assert!(!filter.is_active());
        assert!(matches(&WorkspaceFacts::default(), &filter, TIME_ONLY));
        assert!(matches(&facts(), &filter, TIME_ONLY));
    }

    #[test]
    fn text_words_must_each_match_some_field() {
        let mut filter = WorkspaceFilter {
            text: TextQuery::new("  API  search "),
            ..WorkspaceFilter::default()
        };
        assert!(
            matches(&facts(), &filter, TIME_ONLY),
            "label + branch, any case"
        );
        filter.text = TextQuery::new("kelpie server");
        assert!(matches(&facts(), &filter, TIME_ONLY), "cwd + label");
        filter.text = TextQuery::new("api missing");
        assert!(
            !matches(&facts(), &filter, TIME_ONLY),
            "every word must match"
        );
        filter.text = TextQuery::new("search");
        let no_branch = WorkspaceFacts {
            branch: None,
            ..facts()
        };
        assert!(!matches(&no_branch, &filter, TIME_ONLY));
    }

    #[test]
    fn format_characters_are_stripped_from_the_query() {
        let query = TextQuery::new("ap\u{200b}i\u{202e} ser\u{2066}ver");
        assert_eq!(query, TextQuery::new("api server"));
        assert!(query.matches_value("API Server"));
        assert!(TextQuery::new("\u{200b}\u{feff}").is_empty());
    }

    #[test]
    fn query_text_is_capped_at_the_byte_limit() {
        let long = format!("{}é", "a".repeat(MAX_TEXT_BYTES - 1));
        let query = TextQuery::new(&long);
        assert_eq!(query.words, vec!["a".repeat(MAX_TEXT_BYTES - 1)]);
    }

    #[test]
    fn go_to_semantics_need_every_word_in_one_value() {
        let query = TextQuery::new("api server");
        assert!(query.matches_value("the API server"));
        assert!(!query.matches_value("api only"));
        assert!(TextQuery::new("").matches_value("anything"));
    }

    #[test]
    fn agent_chips_are_or_and_other_covers_custom_labels() {
        let workspace = facts().with_panes(
            AgentStatus::Idle,
            0,
            [
                pane(AgentStatus::Idle, Some("codex")),
                pane(AgentStatus::Idle, Some("my-bot")),
                pane(AgentStatus::Idle, None),
            ],
        );
        assert!(workspace.agents.contains(Agent::Codex));
        assert!(workspace.has_other_agent);
        let (claude, _) = parse_agent_names(&["claude"]).expect("claude");
        let (claude_or_codex, _) = parse_agent_names(&["claude", "codex"]).expect("two");
        let only_claude = WorkspaceFilter {
            agents: claude,
            ..WorkspaceFilter::default()
        };
        assert!(!matches(&workspace, &only_claude, TIME_ONLY));
        let either = WorkspaceFilter {
            agents: claude_or_codex,
            ..WorkspaceFilter::default()
        };
        assert!(matches(&workspace, &either, TIME_ONLY));
        let other = WorkspaceFilter {
            other_agents: true,
            ..WorkspaceFilter::default()
        };
        assert!(matches(&workspace, &other, TIME_ONLY));
        assert!(!matches(&facts(), &other, TIME_ONLY), "no agents, no match");
    }

    #[test]
    fn the_cutoff_itself_is_recent_and_past_it_is_stale() {
        let at_cutoff = WorkspaceFacts {
            idle_ms: Some(DAY),
            ..facts()
        };
        let past = WorkspaceFacts {
            idle_ms: Some(DAY + 1),
            ..facts()
        };
        assert_eq!(
            activity_group(&at_cutoff, TIME_ONLY),
            Some(ActivityGroup::Recent)
        );
        assert_eq!(activity_group(&past, TIME_ONLY), Some(ActivityGroup::Stale));
        assert!(matches(&past, &activity(ActivityGroup::Stale), TIME_ONLY));
        assert!(!matches(&past, &activity(ActivityGroup::Recent), TIME_ONLY));
    }

    #[test]
    fn a_quiet_space_without_an_agent_pane_is_stale_when_the_rule_is_on() {
        let shell = facts();
        assert_eq!(shell.idle_ms, Some(HOUR), "well inside the cutoff");
        assert_eq!(
            activity_group(&shell, AGENTLESS_STALE),
            Some(ActivityGroup::Stale)
        );
        assert_eq!(
            activity_group(&shell, TIME_ONLY),
            Some(ActivityGroup::Recent)
        );
        let unstamped = WorkspaceFacts {
            idle_ms: None,
            ..facts()
        };
        assert_eq!(
            activity_group(&unstamped, AGENTLESS_STALE),
            Some(ActivityGroup::Stale),
            "no stamp is needed to call an agentless space stale"
        );
        assert!(matches(
            &shell,
            &activity(ActivityGroup::Stale),
            AGENTLESS_STALE
        ));
        assert!(!matches(
            &shell,
            &activity(ActivityGroup::Recent),
            AGENTLESS_STALE
        ));
    }

    #[test]
    fn an_agent_pane_keeps_the_time_cutoff_when_the_rule_is_on() {
        let idle_agent = facts().with_panes(
            AgentStatus::Idle,
            0,
            [pane(AgentStatus::Idle, Some("claude"))],
        );
        assert_eq!(
            activity_group(&idle_agent, AGENTLESS_STALE),
            Some(ActivityGroup::Recent)
        );
        // A pane that is an agent terminal but not identified yet (a launch in
        // progress) still counts as an agent pane.
        let launching = facts().with_panes(AgentStatus::Idle, 0, [pane(AgentStatus::Idle, None)]);
        assert!(launching.has_agent_pane);
        assert_eq!(
            activity_group(&launching, AGENTLESS_STALE),
            Some(ActivityGroup::Recent)
        );
        let old_agent = WorkspaceFacts {
            idle_ms: Some(DAY + 1),
            ..facts()
        }
        .with_panes(
            AgentStatus::Idle,
            0,
            [pane(AgentStatus::Idle, Some("claude"))],
        );
        assert_eq!(
            activity_group(&old_agent, AGENTLESS_STALE),
            Some(ActivityGroup::Stale)
        );
    }

    #[test]
    fn working_or_waiting_wins_over_the_agentless_rule() {
        for workspace in [
            facts().with_panes(AgentStatus::Working, 0, []),
            facts().with_panes(AgentStatus::Blocked, 0, []),
            facts().with_panes(AgentStatus::Idle, 1, []),
        ] {
            assert!(!workspace.has_agent_pane);
            assert_eq!(
                activity_group(&workspace, AGENTLESS_STALE),
                Some(ActivityGroup::Active)
            );
        }
    }

    #[test]
    fn unknown_idle_time_is_only_ever_active() {
        let unknown = WorkspaceFacts {
            idle_ms: None,
            ..facts()
        };
        assert_eq!(activity_group(&unknown, TIME_ONLY), None);
        let working = unknown.with_panes(
            AgentStatus::Idle,
            0,
            [pane(AgentStatus::Working, Some("claude"))],
        );
        assert_eq!(
            activity_group(&working, TIME_ONLY),
            Some(ActivityGroup::Active)
        );
    }

    #[test]
    fn working_blocked_and_questions_are_active_whatever_the_stamp() {
        let old = WorkspaceFacts {
            idle_ms: Some(10 * DAY),
            ..facts()
        };
        for workspace in [
            old.with_panes(AgentStatus::Working, 0, []),
            old.with_panes(AgentStatus::Idle, 0, [pane(AgentStatus::Working, None)]),
            old.with_panes(AgentStatus::Idle, 0, [pane(AgentStatus::Blocked, None)]),
            old.with_panes(AgentStatus::Blocked, 0, []),
            old.with_panes(AgentStatus::Idle, 2, []),
        ] {
            assert_eq!(
                activity_group(&workspace, TIME_ONLY),
                Some(ActivityGroup::Active)
            );
        }
    }

    #[test]
    fn background_jobs_keep_an_old_workspace_out_of_stale() {
        let old = WorkspaceFacts {
            idle_ms: Some(2 * DAY),
            ..facts()
        };
        let busy = old.with_panes(
            AgentStatus::Idle,
            0,
            [PaneAgentFact {
                status: AgentStatus::Idle,
                agent: Some("claude"),
                background_jobs: Some(" 2 "),
            }],
        );
        assert!(busy.background_active);
        assert_eq!(activity_group(&busy, TIME_ONLY), None);
        let shell_jobs = old.with_panes(
            AgentStatus::Idle,
            0,
            [PaneAgentFact {
                status: AgentStatus::Idle,
                agent: None,
                background_jobs: Some("2"),
            }],
        );
        assert!(
            !shell_jobs.background_active,
            "only agent panes report jobs"
        );
        assert_eq!(
            activity_group(&shell_jobs, TIME_ONLY),
            Some(ActivityGroup::Stale)
        );
    }

    #[test]
    fn dimensions_combine_with_and() {
        let workspace = facts().with_panes(
            AgentStatus::Idle,
            0,
            [pane(AgentStatus::Idle, Some("claude"))],
        );
        let (claude, _) = parse_agent_names(&["claude"]).expect("claude");
        let mut filter = WorkspaceFilter {
            text: TextQuery::new("api"),
            agents: claude,
            other_agents: false,
            activity: Some(ActivityGroup::Recent),
        };
        assert!(matches(&workspace, &filter, TIME_ONLY));
        filter.activity = Some(ActivityGroup::Stale);
        assert!(!matches(&workspace, &filter, TIME_ONLY));
    }

    #[test]
    fn agent_names_accept_built_ins_and_other_only() {
        let (agents, other) =
            parse_agent_names(&["claude", "agy", "claude", "other"]).expect("valid");
        assert_eq!(
            agents.iter().collect::<Vec<_>>(),
            [Agent::Claude, Agent::Antigravity]
        );
        assert!(other);
        for bad in ["droid", "Claude Code", "claude-code", ""] {
            let error = parse_agent_names(&[bad]).expect_err(bad);
            assert!(error.starts_with("unknown agent: "), "{error}");
            assert!(error.contains("known: pi, claude, codex"), "{error}");
        }
        let too_many = vec!["claude"; MAX_AGENTS + 1];
        assert_eq!(
            parse_agent_names(&too_many).expect_err("too many"),
            "agents allows at most 16 entries"
        );
    }

    #[test]
    fn api_text_rejects_empty_long_and_control_text() {
        assert_eq!(validate_text("  api "), Ok("api"));
        assert!(validate_text("   ").is_err());
        assert!(validate_text(&"a".repeat(MAX_TEXT_BYTES + 1)).is_err());
        assert!(validate_text(&"a".repeat(MAX_TEXT_BYTES)).is_ok());
        assert!(validate_text("a\u{7}b").is_err());
        assert!(validate_text("a\nb").is_err());
    }

    #[test]
    fn api_text_checks_controls_before_trimming_and_needs_a_word() {
        for edged in ["\napi\t", "\tapi", "api\r\n", "\u{85}api"] {
            assert!(validate_text(edged).is_err(), "{edged:?}");
        }
        for empty in ["\u{200b}", " \u{200b}\u{feff} ", "\u{202e}\u{2066}"] {
            assert_eq!(
                validate_text(empty),
                Err("text must contain a word after format characters are removed"),
                "{empty:?}"
            );
        }
        assert_eq!(validate_text("  ap\u{200b}i "), Ok("ap\u{200b}i"));
    }

    #[test]
    fn api_text_is_bounded_as_sent() {
        // LOW 6: the limit applies to the text as sent, as the schema's does.
        let padded = format!("{}x", " ".repeat(300));
        assert!(validate_text(&padded).is_err());
        assert_eq!(validate_text(" x "), Ok("x"));
    }

    #[test]
    fn workspace_words_may_match_different_fields() {
        let query = TextQuery::new("billing api");
        assert!(query.matches_workspace("billing", "/src/web", Some("feature/api")));
        assert!(query.matches_workspace("x", "/src/billing", Some("api")));
        assert!(!query.matches_workspace("billing", "/src/web", None));
    }

    #[test]
    fn activity_labels_round_trip() {
        for group in ActivityGroup::ALL {
            assert_eq!(ActivityGroup::parse(group.label()), Some(group));
        }
        assert_eq!(ActivityGroup::parse("idle"), None);
    }
}
