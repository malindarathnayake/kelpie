//! Fork: system meter lane (spec 0.3.5 §4, unit S2).

use std::sync::atomic::AtomicUsize;

use super::*;
use crate::protocol::endpoint::SYSTEM_STATS_UPDATE_KIND;
use crate::protocol::system_stats::{SystemStatsInterest, SystemStatsUpdate};
use crate::system_stats::worker::tests::{fast_settings, wait_until, FakeReaders};
use crate::system_stats::worker::SystemStatsWorker;

fn stats_updates(receiver: &std::sync::mpsc::Receiver<Vec<u8>>) -> Vec<SystemStatsUpdate> {
    // The test writer drains on its own thread: wait briefly for frames.
    let mut updates = Vec::new();
    while let Ok(bytes) = receiver.recv_timeout(Duration::from_millis(300)) {
        if let ServerMessage::EndpointControl { kind, data } = read_server_message(bytes) {
            if kind == SYSTEM_STATS_UPDATE_KIND {
                updates.push(SystemStatsUpdate::decode(&data, 0).expect("valid stats update"));
            }
        }
    }
    updates
}

fn subscribe(server: &mut HeadlessServer, client_id: u64, interest: SystemStatsInterest) {
    server.handle_server_event(ServerEvent::ClientShellSystemStatsSubscribe {
        client_id,
        interest,
    });
}

/// Puts a fake-reader worker with a fast interval on the server.
fn fake_worker(server: &mut HeadlessServer, fake: &FakeReaders) {
    let worker =
        SystemStatsWorker::start(fast_settings(), Box::new(fake.clone()), Box::new(|| true))
            .expect("start worker");
    server.system_stats = Some(worker);
}

fn counts(server: &HeadlessServer) -> (usize, usize) {
    server.system_stats.as_ref().unwrap().subscriber_counts()
}

#[tokio::test]
async fn system_stats_off_starts_nothing_and_answers_disabled() {
    let mut server = test_headless_server();
    let fake = FakeReaders::default();
    let made = Arc::new(AtomicUsize::new(0));
    let (factory_fake, factory_made) = (fake.clone(), made.clone());
    server.system_stats_readers = Box::new(move || {
        factory_made.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::new(factory_fake.clone())
    });
    assert!(!server.app.system_config.enabled);
    server.reconcile_system_stats();
    assert!(server.system_stats.is_none(), "no worker thread while off");

    let (control, _render) = connect_matching_test_shell(&mut server, 1);
    subscribe(&mut server, 1, SystemStatsInterest::Detail);
    let updates = stats_updates(&control);
    assert_eq!(updates.len(), 1);
    assert!(!updates[0].report.enabled);
    assert!(updates[0].report.host.is_none());
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(made.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(fake.counts(), (0, 0, 0), "zero probe calls while off");

    // On: a worker starts, and samples for the waiting subscriber.
    server.app.system_config.enabled = true;
    server.reconcile_system_stats();
    assert_eq!(made.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(counts(&server), (1, 1));
    wait_until("first reading", || fake.counts().0 >= 1);

    // Off again: the worker goes and the subscriber is told.
    server.app.system_config.enabled = false;
    server.reconcile_system_stats();
    assert!(server.system_stats.is_none());
    let off = stats_updates(&control);
    assert!(
        off.last().is_some_and(|update| !update.report.enabled),
        "{off:?}"
    );
    shutdown_test_runtimes(&mut server);
}

#[tokio::test]
async fn system_stats_reach_only_interested_shells_with_detail_for_the_panel() {
    let mut server = test_headless_server();
    let fake = FakeReaders::default();
    fake.set_cpu(42.0);
    fake_worker(&mut server, &fake);
    let (summary, _r1) = connect_matching_test_shell(&mut server, 1);
    let (panel, _r2) = connect_matching_test_shell(&mut server, 2);
    let (quiet, _r3) = connect_matching_test_shell(&mut server, 3);

    subscribe(&mut server, 1, SystemStatsInterest::Summary);
    subscribe(&mut server, 2, SystemStatsInterest::Detail);
    assert_eq!(counts(&server), (2, 1));
    assert_eq!(stats_updates(&summary).len(), 1, "current report at once");
    assert_eq!(stats_updates(&panel).len(), 1);

    wait_until("cpu and pane scan", || {
        let report = server.system_stats.as_ref().unwrap().report();
        report.server.is_some()
            && report
                .host
                .as_ref()
                .is_some_and(|host| host.cpu_percent == Some(42.0))
    });
    server.handle_server_event(ServerEvent::SystemStatsChanged);
    let to_summary = stats_updates(&summary);
    let to_panel = stats_updates(&panel);
    let summary_last = to_summary.last().expect("summary update");
    let panel_last = to_panel.last().expect("panel update");
    assert_eq!(
        summary_last.report.host.as_ref().unwrap().cpu_percent,
        Some(42.0)
    );
    assert!(
        summary_last.report.server.is_none(),
        "no detail for the tab bar"
    );
    assert!(panel_last.report.server.is_some(), "detail for the panel");
    assert_ne!(panel_last.revision, summary_last.revision);
    assert!(stats_updates(&quiet).is_empty());

    // Unknown interest counts as summary; Off drops it.
    subscribe(&mut server, 3, SystemStatsInterest::Unknown);
    assert_eq!(counts(&server), (3, 1));
    assert_eq!(
        server.clients[&3].system_stats_interest,
        SystemStatsInterest::Summary
    );
    subscribe(&mut server, 2, SystemStatsInterest::Off);
    assert_eq!(counts(&server), (2, 0));
    let _ = stats_updates(&panel);
    server.handle_server_event(ServerEvent::SystemStatsChanged);
    assert!(stats_updates(&panel).is_empty(), "off gets nothing");

    // Disconnects drop interest; the last one stops sampling.
    server.handle_server_event(ServerEvent::ClientDisconnected { client_id: 1 });
    assert_eq!(counts(&server), (1, 0));
    server.handle_server_event(ServerEvent::ClientDisconnected { client_id: 3 });
    assert_eq!(counts(&server), (0, 0));
    std::thread::sleep(Duration::from_millis(80));
    let settled = fake.counts();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(fake.counts(), settled, "no reading without interest");
    shutdown_test_runtimes(&mut server);
}

#[tokio::test]
async fn system_stats_ignore_terminal_clients() {
    let mut server = test_headless_server();
    let fake = FakeReaders::default();
    fake_worker(&mut server, &fake);
    let (writer, control, _render) = test_client_writer();
    server.handle_server_event(ServerEvent::ClientConnected {
        client_id: 9,
        cols: 80,
        rows: 24,
        cell_width_px: 0,
        cell_height_px: 0,
        pixel_mouse: false,
        writer,
    });
    subscribe(&mut server, 9, SystemStatsInterest::Detail);
    assert_eq!(counts(&server), (0, 0));
    assert!(stats_updates(&control).is_empty());
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(fake.counts(), (0, 0, 0));
    shutdown_test_runtimes(&mut server);
}

/// Waits for the worker's own `SystemStatsChanged` event and handles it.
fn pump_stats_changed(server: &mut HeadlessServer) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match server.server_event_rx.try_recv() {
            Ok(event @ ServerEvent::SystemStatsChanged) => {
                server.handle_server_event(event);
                return;
            }
            Ok(other) => {
                server.handle_server_event(other);
            }
            Err(_) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("no system stats event: {error}"),
        }
    }
}

#[tokio::test]
async fn system_stats_worker_events_reach_subscribers_across_a_reload() {
    let mut server = test_headless_server();
    let fake = FakeReaders::default();
    fake.set_cpu(33.0);
    let factory_fake = fake.clone();
    server.system_stats_readers = Box::new(move || Box::new(factory_fake.clone()));
    server.app.system_config.enabled = true;
    server.app.system_config.interval_secs = 1;
    server.reconcile_system_stats();
    let identity = server.system_stats.as_ref().unwrap().identity();
    let (control, _render) = connect_matching_test_shell(&mut server, 1);
    subscribe(&mut server, 1, SystemStatsInterest::Summary);

    pump_stats_changed(&mut server);
    let host = stats_updates(&control)
        .into_iter()
        .rev()
        .find_map(|update| update.report.host)
        .expect("a sampled report");
    assert_eq!(host.cpu_percent, Some(33.0));
    assert_eq!(host.interval_ms, 1_000);

    server.app.system_config.interval_secs = 10;
    server.reconcile_system_stats();
    assert_eq!(
        server.system_stats.as_ref().unwrap().identity(),
        identity,
        "a reload keeps the worker"
    );
    pump_stats_changed(&mut server);
    let host = stats_updates(&control)
        .into_iter()
        .rev()
        .find_map(|update| update.report.host)
        .expect("a report after reload");
    assert_eq!(host.interval_ms, 10_000);
    shutdown_test_runtimes(&mut server);
}

#[tokio::test]
async fn system_stats_inactive_surface_stops_counting() {
    let mut server = test_headless_server();
    let fake = FakeReaders::default();
    fake_worker(&mut server, &fake);
    let (control, _render) = connect_matching_test_shell(&mut server, 1);
    subscribe(&mut server, 1, SystemStatsInterest::Detail);
    assert_eq!(counts(&server), (1, 1));
    let _ = stats_updates(&control);

    server.set_client_shell_surface_active(1, false);
    assert_eq!(counts(&server), (0, 0));
    server.handle_server_event(ServerEvent::SystemStatsChanged);
    assert!(stats_updates(&control).is_empty(), "inactive gets nothing");

    server.set_client_shell_surface_active(1, true);
    assert_eq!(counts(&server), (1, 1));
    assert!(
        !stats_updates(&control).is_empty(),
        "current report on return"
    );
    shutdown_test_runtimes(&mut server);
}
