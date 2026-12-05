//! System meter (spec 0.3.5): whole-machine CPU, RAM and GPU load and per-pane
//! figures, served on the JSON API as `host.stats`. The sampling worker lands
//! in a later unit; until it runs, every call answers that the meter is off.

// Interim: normalize() and the bounds are used by the control lane from S2/S7.
#[allow(dead_code)]
pub(crate) mod model;

use crate::api::schema::host::HostStatsParams;
use crate::api::schema::{ResponseResult, SuccessResponse};

use model::HostStatsReport;

/// Answers `host.stats` on the API connection thread, never on the App thread.
pub(crate) fn api_response(id: String, _params: &HostStatsParams) -> String {
    serde_json::to_string(&SuccessResponse {
        id,
        result: ResponseResult::HostStats(Box::new(HostStatsReport::disabled())),
    })
    .unwrap_or_else(|_| {
        r#"{"id":"","error":{"code":"internal_error","message":"failed to encode response"}}"#
            .to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_response_reports_the_meter_off_until_the_worker_runs() {
        let response: serde_json::Value = serde_json::from_str(&api_response(
            "r1".into(),
            &HostStatsParams { detail: true },
        ))
        .unwrap();
        assert_eq!(response["id"], "r1");
        assert_eq!(response["result"]["type"], "host_stats");
        assert_eq!(response["result"]["enabled"], false);
        assert!(response["result"].get("host").is_none());
    }
}
