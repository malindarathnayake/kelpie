//! Fork: account usage lane (spec 0.3.1 §10 seams 1 and 2).

use super::*;
use crate::account_usage::worker::tests::{settings, temp_usage_dir, wait_for, FakeSources};
use crate::account_usage::AccountUsageWorker;
use crate::config::UsageAgent;
use crate::protocol::account_usage::{UsageDocument, UsageState};
use crate::protocol::endpoint::ACCOUNT_USAGE_UPDATE_KIND;

/// A sentinel percentage that must never leave the private lane.
const SENTINEL: f64 = 73.123;

fn usage_updates(receiver: &std::sync::mpsc::Receiver<Vec<u8>>) -> Vec<UsageDocument> {
    // The test writer drains on its own thread: wait briefly for frames.
    let mut documents = Vec::new();
    while let Ok(bytes) = receiver.recv_timeout(Duration::from_millis(300)) {
        if let ServerMessage::EndpointControl { kind, data } = read_server_message(bytes) {
            if kind == ACCOUNT_USAGE_UPDATE_KIND {
                documents.push(UsageDocument::decode(&data, 0).expect("valid usage document"));
            }
        }
    }
    documents
}

fn fake_worker(fake: &FakeSources) -> (AccountUsageWorker, std::path::PathBuf) {
    let dir = temp_usage_dir("lane");
    let worker = AccountUsageWorker::start(
        settings(&[UsageAgent::Claude]),
        dir.clone(),
        Box::new(fake.clone()),
        Box::new(|| true),
    )
    .expect("start worker");
    (worker, dir)
}

fn subscribe(server: &mut HeadlessServer, client_id: u64) {
    server.handle_server_event(ServerEvent::ClientShellAccountUsageSubscribe {
        client_id,
        refresh: false,
    });
}

fn connect_terminal_client(
    server: &mut HeadlessServer,
    client_id: u64,
) -> std::sync::mpsc::Receiver<Vec<u8>> {
    let (writer, control, _render) = test_client_writer();
    server.handle_server_event(ServerEvent::ClientConnected {
        client_id,
        cols: 80,
        rows: 24,
        cell_width_px: 0,
        cell_height_px: 0,
        pixel_mouse: false,
        writer,
    });
    control
}

fn sentinel_used(document: &UsageDocument) -> bool {
    document
        .sources
        .iter()
        .flat_map(|s| &s.windows)
        .any(|w| (w.used_percent - SENTINEL).abs() < 1e-9)
}

#[tokio::test]
async fn account_usage_lane_reaches_only_subscribed_shells() {
    let mut server = test_headless_server();
    let fake = FakeSources::default();
    fake.set(
        UsageAgent::Claude,
        crate::account_usage::worker::tests::claude_reading(SENTINEL),
    );
    let (worker, dir) = fake_worker(&fake);
    server.account_usage = Some(worker);
    let (subscribed, _r1) = connect_matching_test_shell(&mut server, 1);
    let (unsubscribed, _r2) = connect_matching_test_shell(&mut server, 2);
    let terminal = connect_terminal_client(&mut server, 3);

    subscribe(&mut server, 1);
    subscribe(&mut server, 3);
    let first = usage_updates(&subscribed);
    assert_eq!(first.len(), 1, "the current document is sent at once");
    assert_eq!(first[0].state, UsageState::On);

    wait_for(
        server.account_usage.as_ref().unwrap(),
        "sentinel",
        sentinel_used,
    );
    server.handle_server_event(ServerEvent::AccountUsageChanged);
    let updates = usage_updates(&subscribed);
    assert!(updates.iter().any(sentinel_used), "{updates:?}");
    assert!(usage_updates(&unsubscribed).is_empty());
    assert!(usage_updates(&terminal).is_empty());

    // Turning usage off tells subscribers.
    server.app.usage_config.enabled = false;
    server.reconcile_account_usage(false);
    let off = usage_updates(&subscribed);
    assert_eq!(off.last().map(|d| d.state), Some(UsageState::Off));
    assert!(off.last().is_some_and(|d| d.sources.is_empty()));
    shutdown_test_runtimes(&mut server);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn account_usage_lane_off_answers_a_subscribe_with_off() {
    let mut server = test_headless_server();
    assert!(server.account_usage.is_none());
    let (control, _render) = connect_matching_test_shell(&mut server, 1);
    subscribe(&mut server, 1);
    let documents = usage_updates(&control);
    assert_eq!(documents.len(), 1);
    assert_eq!(documents[0].state, UsageState::Off);
    assert!(documents[0].sources.is_empty());
    shutdown_test_runtimes(&mut server);
}

#[tokio::test]
async fn account_usage_lane_counts_subscribers_and_forgets_disconnects() {
    let mut server = test_headless_server();
    let fake = FakeSources::default();
    let (worker, dir) = fake_worker(&fake);
    server.account_usage = Some(worker);
    let (_control, _render) = connect_matching_test_shell(&mut server, 1);
    subscribe(&mut server, 1);
    subscribe(&mut server, 1);
    assert!(server.clients[&1].account_usage_subscribed);
    server.handle_server_event(ServerEvent::ClientDisconnected { client_id: 1 });
    assert!(!server.clients.contains_key(&1));
    shutdown_test_runtimes(&mut server);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn account_usage_leak_sentinel_stays_on_the_private_lane() {
    let mut server = test_headless_server();
    let fake = FakeSources::default();
    fake.set(
        UsageAgent::Claude,
        crate::account_usage::worker::tests::claude_reading(SENTINEL),
    );
    let (worker, dir) = fake_worker(&fake);
    server.account_usage = Some(worker);
    wait_for(
        server.account_usage.as_ref().unwrap(),
        "sentinel",
        sentinel_used,
    );
    let sentinel = "73.123";

    // ClientShellSnapshot sent to a shell that never subscribed.
    let (control, _render) = connect_matching_test_shell(&mut server, 1);
    let mut seen = String::new();
    while let Ok(bytes) = control.recv_timeout(Duration::from_millis(300)) {
        if let ServerMessage::EndpointControl { data, .. } = read_server_message(bytes) {
            seen.push_str(&data);
        }
    }
    assert!(!seen.is_empty());
    assert!(
        !seen.contains(sentinel),
        "snapshot or control lane leaked usage"
    );

    // Session persistence.
    let session = serde_json::to_string(&server.app.session_snapshot()).unwrap();
    assert!(!session.contains(sentinel));

    // Host facts API response.
    let facts = crate::host_facts::api_response("1".into(), false);
    assert!(!facts.contains(sentinel));

    // Pane base env.
    let mut command = portable_pty::CommandBuilder::new("x");
    crate::integration::apply_pane_base_env(&mut command);
    // Every variable the pane gets, not only the ones Kelpie names today.
    for (key, value) in command.iter_extra_env_as_str() {
        assert!(
            !key.contains(sentinel) && !value.contains(sentinel),
            "{key}"
        );
    }
    shutdown_test_runtimes(&mut server);
    let _ = std::fs::remove_dir_all(&dir);
}
