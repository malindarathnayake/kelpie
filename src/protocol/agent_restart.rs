//! Fork: "restart agents" on the client control lane (0.3.5 spec 04, D4).
//!
//! An attached shell asks for the plan with `PLAN_REQUEST_KIND` and confirms a run with
//! `RUN_KIND`; the server answers both, and reports run progress, with `PLAN_KIND`. The
//! server accepts these only from an active attached shell client, which is what keeps a
//! restart owner-only: the JSON API carries no caller identity and offers only the
//! read-only `agent.restart_plan`. Unknown kinds are ignored by older peers.

use serde::{Deserialize, Serialize};

use crate::api::schema::restart::AgentRestartPlan;

pub const PLAN_REQUEST_KIND: &str = "fork.agent-restart.plan-request.v1";
pub const RUN_KIND: &str = "fork.agent-restart.run.v1";
pub const PLAN_KIND: &str = "fork.agent-restart.plan.v1";

/// Largest request payload accepted from a client.
pub const MAX_REQUEST_BYTES: usize = 8 * 1024;
/// Most agent labels or pane ids in one request.
const MAX_ITEMS: usize = 32;
/// Longest agent label or pane id in a request.
const MAX_ITEM_BYTES: usize = 128;

/// Payload of `PLAN_REQUEST_KIND`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanRequest {
    #[serde(default)]
    pub agents: Vec<String>,
}

/// Payload of `RUN_KIND`: restart these panes if they are still eligible.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRequest {
    #[serde(default)]
    pub agents: Vec<String>,
    pub pane_ids: Vec<String>,
}

/// Payload of `PLAN_KIND`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanDocument {
    pub plan: AgentRestartPlan,
    /// Answer to a run request: `started`, or why it did not start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

fn bounded(items: &[String]) -> bool {
    items.len() <= MAX_ITEMS
        && items
            .iter()
            .all(|item| !item.is_empty() && item.len() <= MAX_ITEM_BYTES)
}

impl PlanRequest {
    /// None for oversized or malformed input.
    pub fn parse(data: &str) -> Option<Self> {
        if data.len() > MAX_REQUEST_BYTES {
            return None;
        }
        let request: Self = serde_json::from_str(data).ok()?;
        bounded(&request.agents).then_some(request)
    }
}

impl RunRequest {
    /// None for oversized or malformed input, or an empty pane list.
    pub fn parse(data: &str) -> Option<Self> {
        if data.len() > MAX_REQUEST_BYTES {
            return None;
        }
        let request: Self = serde_json::from_str(data).ok()?;
        (bounded(&request.agents) && bounded(&request.pane_ids) && !request.pane_ids.is_empty())
            .then_some(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_parse_and_reject_garbage() {
        assert_eq!(
            PlanRequest::parse(r#"{"agents":["claude"]}"#),
            Some(PlanRequest {
                agents: vec!["claude".into()]
            })
        );
        assert_eq!(PlanRequest::parse("{}"), Some(PlanRequest::default()));
        assert!(PlanRequest::parse("not json").is_none());
        assert!(PlanRequest::parse(&format!(r#"{{"agents":["{}"]}}"#, "x".repeat(200))).is_none());
        assert!(PlanRequest::parse(&" ".repeat(MAX_REQUEST_BYTES + 1)).is_none());

        let run = RunRequest::parse(r#"{"agents":["claude"],"pane_ids":["w1:p1"]}"#).unwrap();
        assert_eq!(run.pane_ids, vec!["w1:p1".to_string()]);
        assert!(RunRequest::parse(r#"{"pane_ids":[]}"#).is_none());
        assert!(RunRequest::parse(r#"{"agents":["claude"]}"#).is_none());
        let many = (0..=MAX_ITEMS)
            .map(|i| format!("\"w1:p{i}\""))
            .collect::<Vec<_>>()
            .join(",");
        assert!(RunRequest::parse(&format!(r#"{{"pane_ids":[{many}]}}"#)).is_none());
    }
}
