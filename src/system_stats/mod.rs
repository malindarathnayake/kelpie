//! System meter (spec 0.3.5): whole-machine CPU, RAM and GPU load and per-pane
//! figures, served on the JSON API as `host.stats` and to subscribed shell
//! clients on the endpoint control lane.

pub(crate) mod gpu;
pub(crate) mod host;
pub(crate) mod model;
pub(crate) mod panes;
pub(crate) mod public_ip;
pub(crate) mod worker;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Instant;

use crate::api::schema::host::HostStatsParams;
use crate::api::schema::{ResponseResult, SuccessResponse};

use model::HostStatsReport;
use worker::{Shared, SystemStatsWorker};

/// The running server's worker, for API connection threads. Weak, so the
/// server's handle alone decides when the worker stops.
static SERVICE: Mutex<Option<Weak<Shared>>> = Mutex::new(None);

/// Makes `worker` the one `host.stats` answers from.
pub(crate) fn register(worker: &SystemStatsWorker) {
    *SERVICE.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::downgrade(worker.shared()));
}

/// Called when a worker stops: `host.stats` answers "off" at once, even while
/// the old thread finishes a reading it will discard.
fn unregister(shared: &Arc<Shared>) {
    let mut slot = SERVICE.lock().unwrap_or_else(PoisonError::into_inner);
    if slot
        .as_ref()
        .is_some_and(|registered| std::ptr::eq(registered.as_ptr(), Arc::as_ptr(shared)))
    {
        *slot = None;
    }
}

/// The first `stem` program on the server's PATH (absolute entries only). On
/// Windows only `stem.exe` counts: a `.cmd` or `.bat` wrapper would run under
/// cmd.exe, and killing that on timeout can leave the real tool running. The
/// search stops at the first hit.
pub(super) fn find_on_path(stem: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let name = if cfg!(windows) {
        format!("{stem}.exe")
    } else {
        stem.to_owned()
    };
    crate::host_facts::path_dirs(&path, cfg!(windows))
        .into_iter()
        .map(|dir| dir.join(&name))
        .find(|candidate| runnable(candidate))
}

/// A regular file (after links) that may be run.
fn runnable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

fn service() -> Option<Arc<Shared>> {
    SERVICE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(Weak::upgrade)
}

/// Answers `host.stats` on the API connection thread, never on the App thread.
pub(crate) fn api_response(id: String, params: &HostStatsParams) -> String {
    let report = respond(service().as_deref(), params, Instant::now());
    serde_json::to_string(&SuccessResponse {
        id,
        result: ResponseResult::HostStats(Box::new(report)),
    })
    .unwrap_or_else(|_| {
        r#"{"id":"","error":{"code":"internal_error","message":"failed to encode response"}}"#
            .to_string()
    })
}

/// The cached report, without pane rows unless `detail` was asked. The call
/// keeps the worker sampling for [`worker::API_INTEREST`]; the first call
/// after a quiet spell answers before the first sample lands.
fn respond(shared: Option<&Shared>, params: &HostStatsParams, now: Instant) -> HostStatsReport {
    let Some(shared) = shared else {
        return HostStatsReport::disabled();
    };
    shared.note_api_call(params.detail, now);
    report_for(&shared.report(), params.detail)
}

/// The report a shell connection receives: pane rows only for `detail`.
pub(crate) fn report_for(report: &HostStatsReport, detail: bool) -> HostStatsReport {
    if detail {
        return report.clone();
    }
    // Built from the host fields alone: pane rows are never copied for a
    // summary.
    HostStatsReport {
        schema_version: report.schema_version,
        enabled: report.enabled,
        host: report.host.clone(),
        server: None,
        panes: Vec::new(),
        panes_sampled_at_ms: None,
    }
}

#[cfg(test)]
mod tests {
    use super::worker::tests::{counting_notify, fast_settings, wait_until, FakeReaders};
    use super::*;

    #[test]
    fn api_response_reports_the_meter_off_without_a_worker() {
        let report = respond(None, &HostStatsParams { detail: true }, Instant::now());
        assert_eq!(report, HostStatsReport::disabled());
    }

    #[test]
    fn api_response_has_the_host_stats_shape() {
        let response: serde_json::Value = serde_json::from_str(&api_response(
            "r1".into(),
            &HostStatsParams { detail: false },
        ))
        .unwrap();
        assert_eq!(response["id"], "r1");
        assert_eq!(response["result"]["type"], "host_stats");
    }

    #[test]
    fn api_call_starts_sampling_and_detail_adds_pane_rows() {
        let fake = FakeReaders::default();
        fake.set_cpu(20.0);
        let (notify, _count) = counting_notify();
        let worker =
            SystemStatsWorker::start(fast_settings(), Box::new(fake.clone()), notify).unwrap();
        worker.set_panes(vec![worker::PaneRoot {
            pane_id: "w1-1".into(),
            pid: Some(1),
        }]);
        let shared = worker.shared().clone();

        let first = respond(
            Some(&shared),
            &HostStatsParams { detail: false },
            Instant::now(),
        );
        assert!(first.enabled);
        wait_until("summary sample", || {
            shared
                .report()
                .host
                .as_ref()
                .is_some_and(|host| host.cpu_percent == Some(20.0))
        });
        assert_eq!(fake.counts().2, 0, "summary calls never scan panes");
        let summary = respond(
            Some(&shared),
            &HostStatsParams { detail: false },
            Instant::now(),
        );
        assert_eq!(summary.host.unwrap().cpu_percent, Some(20.0));

        respond(
            Some(&shared),
            &HostStatsParams { detail: true },
            Instant::now(),
        );
        wait_until("pane rows", || !shared.report().panes.is_empty());
        let detail = respond(
            Some(&shared),
            &HostStatsParams { detail: true },
            Instant::now(),
        );
        assert_eq!(detail.panes[0].pane_id, "w1-1");
        assert!(detail.server.is_some());
        let summary = respond(
            Some(&shared),
            &HostStatsParams { detail: false },
            Instant::now(),
        );
        assert!(summary.panes.is_empty() && summary.server.is_none());
        assert!(summary.panes_sampled_at_ms.is_none());
    }

    #[test]
    fn a_stopped_worker_no_longer_answers_the_api() {
        let (notify, _count) = counting_notify();
        let worker =
            SystemStatsWorker::start(fast_settings(), Box::new(FakeReaders::default()), notify)
                .unwrap();
        register(&worker);
        let shared = worker.shared().clone();
        drop(worker);
        // Other tests may register their own worker meanwhile; never this one.
        assert!(service().is_none_or(|current| !Arc::ptr_eq(&current, &shared)));
    }

    #[test]
    fn report_for_strips_detail() {
        let report = HostStatsReport {
            enabled: true,
            panes: vec![model::PaneStats {
                pane_id: "p".into(),
                ..model::PaneStats::default()
            }],
            server: Some(model::ServerStats::default()),
            panes_sampled_at_ms: Some(1),
            ..HostStatsReport::default()
        };
        assert_eq!(report_for(&report, true), report);
        let summary = report_for(&report, false);
        assert!(summary.panes.is_empty() && summary.server.is_none());
        assert!(summary.panes_sampled_at_ms.is_none());
    }
}
