//! Fork: the owner-private public IP lane (spec 0.3.5 §3, unit S6).

use super::*;
use crate::protocol::endpoint::SYSTEM_IP_UPDATE_KIND;
use crate::protocol::system_stats::{SystemIpDocument, SystemStatsInterest};
use crate::system_stats::worker::tests::{wait_until, FakeReaders};

/// An address (TEST-NET-2) that must never leave the private lane.
const SENTINEL: &str = "198.51.100.77";

/// Every frame a connection received in the last moment, raw.
fn frames(receiver: &std::sync::mpsc::Receiver<Vec<u8>>) -> Vec<Vec<u8>> {
    // The test writer drains on its own thread: wait briefly for frames.
    let mut frames = Vec::new();
    while let Ok(bytes) = receiver.recv_timeout(Duration::from_millis(300)) {
        frames.push(bytes);
    }
    frames
}

fn ip_documents(frames: &[Vec<u8>]) -> Vec<SystemIpDocument> {
    frames
        .iter()
        .filter_map(|bytes| match read_server_message(bytes.clone()) {
            ServerMessage::EndpointControl { kind, data } if kind == SYSTEM_IP_UPDATE_KIND => {
                Some(SystemIpDocument::decode(&data).expect("valid ip document"))
            }
            _ => None,
        })
        .collect()
}

fn contains_sentinel(frames: &[Vec<u8>]) -> bool {
    frames
        .iter()
        .any(|bytes| String::from_utf8_lossy(bytes).contains(SENTINEL))
}

fn subscribe_ip(server: &mut HeadlessServer, client_id: u64) {
    server.handle_server_event(ServerEvent::ClientShellSystemIpSubscribe {
        client_id,
        subscribed: true,
    });
}

/// Turns the meter and the public IP on with fake readers that know
/// [`SENTINEL`].
fn meter_with_ip(server: &mut HeadlessServer) -> FakeReaders {
    let fake = FakeReaders::default();
    fake.set_cpu(12.0);
    fake.set_ip(Some(SENTINEL));
    let factory_fake = fake.clone();
    server.system_stats_readers = Box::new(move || Box::new(factory_fake.clone()));
    server.app.system_config.enabled = true;
    server.app.system_config.public_ip = true;
    server.reconcile_system_stats();
    fake
}

/// Waits for the worker's own `SystemIpChanged` event and handles it.
fn pump_ip_changed(server: &mut HeadlessServer) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match server.server_event_rx.try_recv() {
            Ok(event @ ServerEvent::SystemIpChanged) => {
                server.handle_server_event(event);
                return;
            }
            Ok(other) => {
                server.handle_server_event(other);
            }
            Err(_) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("no system ip event: {error}"),
        }
    }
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

fn ip_subscribers(server: &HeadlessServer) -> usize {
    server
        .clients
        .values()
        .filter(|client| client.is_active_shell_client() && client.system_ip_subscribed)
        .count()
}

#[tokio::test]
async fn system_ip_reaches_only_subscribed_shells_and_opt_out_clears_it() {
    let mut server = test_headless_server();
    let fake = meter_with_ip(&mut server);
    let (subscribed, _r1) = connect_matching_test_shell(&mut server, 1);
    let (stats_only, _r2) = connect_matching_test_shell(&mut server, 2);
    let terminal = connect_terminal_client(&mut server, 3);

    subscribe_ip(&mut server, 1);
    subscribe_ip(&mut server, 3);
    server.handle_server_event(ServerEvent::ClientShellSystemStatsSubscribe {
        client_id: 2,
        interest: SystemStatsInterest::Detail,
    });
    let first = ip_documents(&frames(&subscribed));
    assert_eq!(first.len(), 1, "the current document is sent at once");

    pump_ip_changed(&mut server);
    let found = ip_documents(&frames(&subscribed));
    let last = found.last().expect("an ip update");
    assert_eq!(last.ip, Some(SENTINEL.parse().unwrap()));
    assert_eq!(last.checked_at_ms, Some(1));
    assert!(!contains_sentinel(&frames(&stats_only)));
    assert!(frames(&terminal).is_empty(), "terminal clients get nothing");
    assert!(fake.ip_calls.load(std::sync::atomic::Ordering::SeqCst) >= 1);

    // Opt-out: cleared at once, under a newer generation.
    server.app.system_config.public_ip = false;
    server.reconcile_system_stats();
    let cleared = ip_documents(&frames(&subscribed));
    let cleared = cleared.last().expect("cleared document");
    assert_eq!(cleared.ip, None);
    assert!(cleared.generation > last.generation);
    wait_until("lookup forgotten", || {
        fake.ip_forgets.load(std::sync::atomic::Ordering::SeqCst) == 1
    });

    // Meter off: subscribers are told again; nothing more is looked up.
    server.app.system_config.public_ip = true;
    server.reconcile_system_stats();
    pump_ip_changed(&mut server);
    let _ = frames(&subscribed);
    server.app.system_config.enabled = false;
    server.reconcile_system_stats();
    let off = ip_documents(&frames(&subscribed));
    assert_eq!(off.last().map(|document| document.ip), Some(None));
    shutdown_test_runtimes(&mut server);
}

#[tokio::test]
async fn system_ip_inactive_shell_gets_the_clear_from_a_restarted_meter() {
    let mut server = test_headless_server();
    let _fake = meter_with_ip(&mut server);
    let (control, _render) = connect_matching_test_shell(&mut server, 1);
    subscribe_ip(&mut server, 1);
    pump_ip_changed(&mut server);
    let held = ip_documents(&frames(&control));
    let held = held.last().expect("address sent");
    assert!(held.ip.is_some());

    // Away while the meter restarts with the address off.
    server.set_client_shell_surface_active(1, false);
    server.app.system_config.enabled = false;
    server.reconcile_system_stats();
    server.app.system_config.enabled = true;
    server.app.system_config.public_ip = false;
    server.reconcile_system_stats();
    assert!(ip_documents(&frames(&control)).is_empty());

    server.set_client_shell_surface_active(1, true);
    let back = ip_documents(&frames(&control));
    let back = back.last().expect("document on return");
    assert_eq!(back.ip, None);
    assert!(
        back.generation > held.generation,
        "the client accepts the clear"
    );
    shutdown_test_runtimes(&mut server);
}

#[tokio::test]
async fn system_ip_off_answers_a_subscribe_without_an_address() {
    let mut server = test_headless_server();
    assert!(server.system_stats.is_none());
    let (control, _render) = connect_matching_test_shell(&mut server, 1);
    subscribe_ip(&mut server, 1);
    let documents = ip_documents(&frames(&control));
    assert_eq!(documents.len(), 1);
    assert_eq!(documents[0].ip, None);
    assert!(documents[0].generation > 0);
    shutdown_test_runtimes(&mut server);
}

#[tokio::test]
async fn system_ip_counts_active_surfaces_and_forgets_disconnects() {
    let mut server = test_headless_server();
    let fake = meter_with_ip(&mut server);
    // Due again at once, so the worker keeps polling while subscribed.
    *fake.ip.lock().unwrap() = Some(crate::system_stats::public_ip::IpPoll::Done {
        reading: Some(crate::system_stats::public_ip::IpReading {
            ip: SENTINEL.parse().unwrap(),
            checked_at_ms: 1,
        }),
        next: std::time::Instant::now(),
    });
    let (control, _render) = connect_matching_test_shell(&mut server, 1);
    subscribe_ip(&mut server, 1);
    subscribe_ip(&mut server, 1);
    assert_eq!(ip_subscribers(&server), 1);
    pump_ip_changed(&mut server);
    let _ = frames(&control);

    server.set_client_shell_surface_active(1, false);
    assert_eq!(ip_subscribers(&server), 0);
    server.handle_server_event(ServerEvent::SystemIpChanged);
    assert!(frames(&control).is_empty(), "inactive gets nothing");

    server.set_client_shell_surface_active(1, true);
    let back = ip_documents(&frames(&control));
    assert_eq!(
        back.last().and_then(|document| document.ip),
        Some(SENTINEL.parse().unwrap()),
        "current document on return"
    );

    // A withdrawal (meter hidden) stops delivery and is not answered.
    server.handle_server_event(ServerEvent::ClientShellSystemIpSubscribe {
        client_id: 1,
        subscribed: false,
    });
    assert_eq!(ip_subscribers(&server), 0);
    server.handle_server_event(ServerEvent::SystemIpChanged);
    assert!(frames(&control).is_empty(), "withdrawn gets nothing");
    subscribe_ip(&mut server, 1);
    assert_eq!(ip_subscribers(&server), 1);
    let _ = frames(&control);

    let polling = fake.ip_calls.load(std::sync::atomic::Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        fake.ip_calls.load(std::sync::atomic::Ordering::SeqCst) > polling,
        "a subscriber keeps the lookup polled"
    );
    server.handle_server_event(ServerEvent::ClientDisconnected { client_id: 1 });
    std::thread::sleep(Duration::from_millis(80));
    let settled = fake.ip_calls.load(std::sync::atomic::Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        fake.ip_calls.load(std::sync::atomic::Ordering::SeqCst),
        settled,
        "no lookup without a subscriber"
    );
    shutdown_test_runtimes(&mut server);
}

/// Collects formatted log lines from the server thread.
#[derive(Clone, Default)]
struct LogBuffer(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn system_ip_leak_sentinel_stays_on_the_private_lane() {
    let logs = LogBuffer::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _log_guard = tracing::subscriber::set_default(subscriber);
    // tracing-core treats a lone registered dispatcher like a global one:
    // callsites first hit on other test threads would then cache "never"
    // from those threads' (empty) default. A second live dispatcher makes it
    // consult every dispatcher, this one included.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    tracing::callsite::rebuild_interest_cache();

    let mut server = test_headless_server();
    let _fake = meter_with_ip(&mut server);
    let (subscribed, _r1) = connect_matching_test_shell(&mut server, 1);
    let (stats_panel, _r2) = connect_matching_test_shell(&mut server, 2);
    subscribe_ip(&mut server, 1);
    server.handle_server_event(ServerEvent::ClientShellSystemStatsSubscribe {
        client_id: 2,
        interest: SystemStatsInterest::Detail,
    });
    pump_ip_changed(&mut server);
    wait_until("a stats sample", || {
        server
            .system_stats
            .as_ref()
            .is_some_and(|worker| worker.report().host.is_some())
    });
    server.handle_server_event(ServerEvent::SystemStatsChanged);

    // A shell connecting now gets a snapshot taken while the address is known.
    let (quiet, _r3) = connect_matching_test_shell(&mut server, 3);

    // Positive: the subscribed shell received the address.
    assert!(
        contains_sentinel(&frames(&subscribed)),
        "the sentinel is real"
    );

    // The stats feed (detail included) and an unsubscribed shell's whole
    // lane, snapshot included.
    assert!(!contains_sentinel(&frames(&stats_panel)));
    let quiet_frames = frames(&quiet);
    assert!(!quiet_frames.is_empty());
    assert!(!contains_sentinel(&quiet_frames));

    // The JSON API: host.stats (with detail) and host facts.
    crate::system_stats::register(server.system_stats.as_ref().unwrap());
    let stats = crate::system_stats::api_response(
        "1".into(),
        &crate::api::schema::host::HostStatsParams { detail: true },
    );
    assert!(stats.contains("host_stats"));
    assert!(!stats.contains(SENTINEL), "{stats}");
    let facts = crate::host_facts::api_response("1".into(), false);
    assert!(!facts.contains(SENTINEL));

    // Session persistence.
    let session = serde_json::to_string(&server.app.session_snapshot()).unwrap();
    assert!(!session.contains(SENTINEL));

    // Pane base env: every variable the pane gets.
    let mut command = portable_pty::CommandBuilder::new("x");
    crate::integration::apply_pane_base_env(&mut command);
    for (key, value) in command.iter_extra_env_as_str() {
        assert!(
            !key.contains(SENTINEL) && !value.contains(SENTINEL),
            "{key}"
        );
    }

    // Debug output of the update message and of the worker handle.
    let document = server.system_stats.as_ref().unwrap().ip_document();
    assert_eq!(document.ip, Some(SENTINEL.parse().unwrap()));
    let message = document.update_message().unwrap();
    let debug = format!("{message:?} {document:?} {:?}", server.system_stats);
    assert!(!debug.contains(SENTINEL), "{debug}");

    // Logs at every level, through an opt-out.
    server.app.system_config.public_ip = false;
    server.reconcile_system_stats();
    let _ = frames(&subscribed);
    let logged = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
    assert!(logged.contains("system_ip.subscribe"), "logs were captured");
    assert!(!logged.contains(SENTINEL), "logs leaked the address");
    shutdown_test_runtimes(&mut server);
}
