use std::sync::atomic::AtomicUsize;

use super::*;

/// Canned readings per agent, with a poll counter; shared with the test.
#[derive(Clone, Default)]
pub(crate) struct FakeSources {
    pub readings: Arc<Mutex<HashMap<UsageAgent, SourceReading>>>,
    pub polls: Arc<Mutex<HashMap<UsageAgent, usize>>>,
    pub configured: Arc<AtomicUsize>,
    /// The signed-in Claude account's fingerprint; `None`: no account check.
    pub account: Arc<Mutex<Option<String>>>,
}

impl FakeSources {
    pub(crate) fn set(&self, agent: UsageAgent, reading: SourceReading) {
        lock(&self.readings).insert(agent, reading);
    }

    pub(crate) fn polls(&self, agent: UsageAgent) -> usize {
        lock(&self.polls).get(&agent).copied().unwrap_or(0)
    }
}

impl Sources for FakeSources {
    fn poll(&mut self, agent: UsageAgent, _now_ms: i64, _zone: &dyn LocalZone) -> SourceReading {
        *lock(&self.polls).entry(agent).or_default() += 1;
        lock(&self.readings)
            .get(&agent)
            .cloned()
            .unwrap_or_else(|| SourceReading::status(UsageStatus::Checking))
    }

    fn configure(&mut self, _settings: &UsageSettings) {
        self.configured.fetch_add(1, Ordering::Relaxed);
    }

    fn claude_account_now(&mut self) -> Option<AccountNow> {
        // One fixed account unless a test names another.
        let current = lock(&self.account)
            .clone()
            .unwrap_or_else(|| "0123456789abcdef".into());
        Some(AccountNow {
            known: true,
            current: Some(current),
            switched: false,
            // `.claude.json` was read.
            state_ms: Some(0),
        })
    }
}

pub(crate) fn temp_usage_dir(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    std::env::temp_dir().join(format!(
        "kelpie-usage-worker-{tag}-{}-{}-{}",
        std::process::id(),
        now_ms(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

pub(crate) fn settings(agents: &[UsageAgent]) -> UsageSettings {
    UsageSettings {
        agents: agents.to_vec(),
        poll_interval_ms: 300_000,
        check_now_cooldown_ms: 60_000,
        statusline_cache: true,
        // Mechanics tests check every agent; the option has its own test.
        active_agents_only: false,
    }
}

/// A Claude 5-hour reading at `used`, observed now.
pub(crate) fn claude_reading(used: f64) -> SourceReading {
    let now = now_ms();
    let mut reading = SourceReading::ok(vec![WindowReading {
        id: "5h".into(),
        label: "5-hour".into(),
        kind: UsageWindowKind::Session,
        window_ms: 5 * HOUR_MS,
        reading: Reading {
            t_ms: now,
            used,
            resets_at_ms: now + 2 * HOUR_MS,
        },
        reached: false,
        panel_only: false,
        scope: None,
    }]);
    reading.via = Some(UsageVia::Network);
    reading
}

pub(crate) fn wait_for(
    worker: &AccountUsageWorker,
    what: &str,
    test: impl Fn(&UsageDocument) -> bool,
) -> Arc<UsageDocument> {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let document = worker.document();
        if test(&document) {
            return document;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out: {what}: {document:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn used(document: &UsageDocument, agent: UsageSourceAgent) -> Option<f64> {
    document
        .sources
        .iter()
        .find(|s| s.agent == agent)?
        .windows
        .first()
        .map(|w| w.used_percent)
}

#[test]
fn account_usage_worker_polls_writes_and_a_follower_reads() {
    let dir = temp_usage_dir("follow");
    let fake = FakeSources::default();
    fake.set(UsageAgent::Claude, claude_reading(42.0));
    let notified = Arc::new(AtomicUsize::new(0));
    let counter = notified.clone();
    let holder = AccountUsageWorker::start(
        settings(&[UsageAgent::Claude]),
        dir.clone(),
        Box::new(fake.clone()),
        Box::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
            true
        }),
    )
    .unwrap();
    assert_eq!(holder.document().state, UsageState::On);
    let document = wait_for(&holder, "holder reading", |d| {
        used(d, UsageSourceAgent::Claude) == Some(42.0)
    });
    assert_eq!(document.sources[0].status, UsageStatus::Ok);
    assert!(notified.load(Ordering::Relaxed) >= 1);
    assert!(dir.join(history::LATEST_FILE).is_file());
    assert!(dir.join(history::HISTORY_FILE).is_file());

    // Same directory: the second worker cannot take the lease, so it shows
    // what the holder stored and never reads the source itself.
    let other = FakeSources::default();
    let follower = AccountUsageWorker::start(
        settings(&[UsageAgent::Claude]),
        dir.clone(),
        Box::new(other.clone()),
        Box::new(|| true),
    )
    .unwrap();
    wait_for(&follower, "follower reading", |d| {
        used(d, UsageSourceAgent::Claude) == Some(42.0)
    });
    assert_eq!(other.polls(UsageAgent::Claude), 0);
    drop(follower);
    drop(holder);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn account_usage_worker_refresh_is_rate_limited() {
    let dir = temp_usage_dir("refresh");
    let fake = FakeSources::default();
    fake.set(UsageAgent::Claude, claude_reading(10.0));
    let worker = AccountUsageWorker::start(
        settings(&[UsageAgent::Claude]),
        dir.clone(),
        Box::new(fake.clone()),
        Box::new(|| true),
    )
    .unwrap();
    wait_for(&worker, "first reading", |d| {
        used(d, UsageSourceAgent::Claude) == Some(10.0)
    });
    worker.request_refresh();
    worker.request_refresh();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(fake.polls(UsageAgent::Claude), 1);
    drop(worker);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn account_usage_worker_reload_changes_agents_and_lifts_the_spend_latch() {
    let dir = temp_usage_dir("reload");
    let fake = FakeSources::default();
    fake.set(
        UsageAgent::Agy,
        SourceReading::status(UsageStatus::SpentTokens),
    );
    let mut worker = AccountUsageWorker::start(
        settings(&[UsageAgent::Agy]),
        dir.clone(),
        Box::new(fake.clone()),
        Box::new(|| true),
    )
    .unwrap();
    let spent = wait_for(&worker, "spent", |d| {
        d.sources.first().map(|s| s.status) == Some(UsageStatus::SpentTokens)
    });
    assert_eq!(spent.sources[0].next_check_at_ms, None);
    fake.set(UsageAgent::Claude, claude_reading(5.0));
    worker.reload(settings(&[UsageAgent::Claude, UsageAgent::Agy]));
    let document = wait_for(&worker, "reloaded", |d| {
        used(d, UsageSourceAgent::Claude) == Some(5.0)
    });
    assert_eq!(document.sources.len(), 2);
    assert!(fake.configured.load(Ordering::Relaxed) >= 1);
    // The latched agy source is checked again after the reload.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while fake.polls(UsageAgent::Agy) < 2 {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(worker);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn account_usage_backoff_sequences() {
    let seq = |status, retry| -> Vec<i64> {
        (1..=5)
            .map(|n| backoff_ms(status, n, retry).unwrap() / 1000)
            .collect()
    };
    assert_eq!(
        seq(UsageStatus::RateLimited, None),
        vec![600, 1200, 2400, 3600, 3600]
    );
    assert_eq!(seq(UsageStatus::RateLimited, Some(10))[0], 300);
    assert_eq!(seq(UsageStatus::RateLimited, Some(99_999))[0], 3600);
    assert_eq!(
        seq(UsageStatus::Unavailable, None),
        vec![300, 600, 1200, 1800, 1800]
    );
    assert_eq!(seq(UsageStatus::NotInstalled, None)[0], 1800);
    assert_eq!(seq(UsageStatus::FormatChanged, None)[0], 3600);
    assert_eq!(seq(UsageStatus::NotSignedIn, None)[0], 60);
    assert_eq!(backoff_ms(UsageStatus::Ok, 1, None), None);
    let pace = Pace {
        poll_interval_ms: 600_000,
        watching: true,
        active: u8::MAX,
    };
    // Claude looks at its local readings every minute; agy has its own beat.
    assert_eq!(pace.ok_interval_ms(UsageAgent::Claude), 60_000);
    assert_eq!(pace.ok_interval_ms(UsageAgent::Agy), 300_000);
    assert_eq!(pace.ok_interval_ms(UsageAgent::Codex), 60_000);
    let detached = Pace {
        watching: false,
        ..pace
    };
    assert_eq!(detached.ok_interval_ms(UsageAgent::Claude), 1_800_000);
}

#[test]
fn account_usage_agy_groups_become_scoped_sources() {
    let now = now_ms();
    let mut state = SourceState::new(UsageAgent::Agy);
    let mut reading = SourceReading::ok(vec![WindowReading {
        id: "agy:gemini-5h".into(),
        label: "Gemini 5h".into(),
        kind: UsageWindowKind::Session,
        window_ms: 5 * HOUR_MS,
        reading: Reading {
            t_ms: now,
            used: 20.0,
            resets_at_ms: now + HOUR_MS,
        },
        reached: false,
        panel_only: false,
        scope: Some("Gemini Models".into()),
    }]);
    reading.unused_groups = vec!["Claude and GPT models".into()];
    state.apply(reading, now, 1.0);
    let pace = Pace {
        poll_interval_ms: 300_000,
        watching: true,
        active: u8::MAX,
    };
    let sources = source_documents(&mut state, &pace, now, &forecast_zone());
    let scopes: Vec<(Option<&str>, usize)> = sources
        .iter()
        .map(|s| (s.scope.as_deref(), s.windows.len()))
        .collect();
    assert_eq!(
        scopes,
        vec![
            (Some("Gemini Models"), 1),
            (Some("Claude and GPT models"), 0)
        ]
    );
}

fn forecast_zone() -> crate::account_usage::forecast::FixedZone {
    crate::account_usage::forecast::FixedZone(0)
}

#[test]
fn account_usage_document_stays_under_the_wire_limit() {
    let now = now_ms();
    let mut state = SourceState::new(UsageAgent::Codex);
    let windows = (0..MAX_WINDOWS_PER_SOURCE + 4)
        .map(|i| WindowReading {
            id: format!("codex:model-{i}:5h"),
            label: "x".repeat(16),
            kind: UsageWindowKind::Session,
            window_ms: 5 * HOUR_MS,
            reading: Reading {
                t_ms: now - i as i64,
                used: 33.3,
                resets_at_ms: now + HOUR_MS,
            },
            reached: false,
            panel_only: true,
            scope: None,
        })
        .collect();
    state.apply(SourceReading::ok(windows), now, 1.0);
    assert_eq!(state.windows.len(), MAX_WINDOWS_PER_SOURCE);
    let pace = Pace {
        poll_interval_ms: 300_000,
        watching: true,
        active: u8::MAX,
    };
    let mut sources = Vec::new();
    for _ in 0..6 {
        sources.extend(source_documents(&mut state, &pace, now, &forecast_zone()));
    }
    trim_to_limit(&mut sources);
    let document = UsageDocument {
        revision: 1,
        server_now_ms: wire(now),
        state: UsageState::On,
        sources,
    };
    assert!(document.update_message(wire(now)).is_ok());
}

fn window(id: &str, used: f64, t_ms: i64, resets_at_ms: i64) -> WindowReading {
    WindowReading {
        id: id.into(),
        label: id.into(),
        kind: UsageWindowKind::Session,
        window_ms: 5 * HOUR_MS,
        reading: Reading {
            t_ms,
            used,
            resets_at_ms,
        },
        reached: false,
        panel_only: false,
        scope: None,
    }
}

fn due_after(state: &SourceState, pace: &Pace, now: i64) -> i64 {
    (state.due_ms(pace) - now) / 1000
}

#[test]
fn account_usage_review_failure_families_and_jitter_floors() {
    let now = now_ms();
    let pace = Pace {
        poll_interval_ms: 600_000,
        watching: true,
        active: u8::MAX,
    };
    let mut state = SourceState::new(UsageAgent::Agy);
    for _ in 0..3 {
        state.apply(SourceReading::status(UsageStatus::Unavailable), now, 1.0);
    }
    // A 429 after three 503s starts its own sequence.
    state.apply(SourceReading::status(UsageStatus::RateLimited), now, 1.0);
    assert_eq!(due_after(&state, &pace, now), 600);
    // A non-failure status in between does not restart a sequence.
    let mut state = SourceState::new(UsageAgent::Agy);
    state.apply(SourceReading::status(UsageStatus::Unavailable), now, 1.0);
    state.apply(SourceReading::status(UsageStatus::NotSignedIn), now, 1.0);
    state.apply(SourceReading::status(UsageStatus::Unavailable), now, 1.0);
    assert_eq!(due_after(&state, &pace, now), 600);
    // Jitter never shortens a provider wait or the 30-minute recheck.
    let mut limited = SourceReading::status(UsageStatus::RateLimited);
    limited.retry_after_secs = Some(300);
    state.apply(limited, now, 0.9);
    assert_eq!(due_after(&state, &pace, now), 300);
    let mut agy = SourceState::new(UsageAgent::Agy);
    agy.apply(SourceReading::status(UsageStatus::NotInstalled), now, 0.9);
    assert_eq!(due_after(&agy, &pace, now), 1800);
    let mut checked = SourceState::new(UsageAgent::Agy);
    checked.apply(claude_reading(5.0), now, 0.9);
    assert_eq!(due_after(&checked, &pace, now), 300);
}

#[test]
fn account_usage_review_window_rows_follow_accepted_readings() {
    let now = now_ms();
    // An older reading never changes the shown metadata.
    let mut state = SourceState::new(UsageAgent::Claude);
    state.apply(
        SourceReading::ok(vec![window("5h", 40.0, now, now + HOUR_MS)]),
        now,
        1.0,
    );
    let mut old = window("5h", 100.0, now - MINUTE_MS, now + HOUR_MS);
    old.reached = true;
    state.apply(SourceReading::ok(vec![old]), now, 1.0);
    assert!(!state.windows[0].meta.reached);

    // A model-specific row is forgotten before the main one.
    let mut codex = SourceState::new(UsageAgent::Codex);
    codex.apply(
        SourceReading::ok(vec![window("5h", 30.0, now - HOUR_MS, now + HOUR_MS)]),
        now,
        1.0,
    );
    let rows = (0..MAX_WINDOWS_PER_SOURCE)
        .map(|i| WindowReading {
            panel_only: true,
            ..window(&format!("codex:m{i}:5h"), 10.0, now, now + HOUR_MS)
        })
        .collect();
    codex.apply(SourceReading::ok(rows), now, 1.0);
    assert!(codex.windows.iter().any(|w| w.meta.id == "5h"));
    assert_eq!(codex.windows.len(), MAX_WINDOWS_PER_SOURCE);

    // A group reported unused drops its old reading; names shaped like an
    // address or a path are not kept.
    let mut agy = SourceState::new(UsageAgent::Agy);
    agy.apply(
        SourceReading::ok(vec![WindowReading {
            scope: Some("Gemini Models".into()),
            ..window("agy:gemini-5h", 20.0, now, now + HOUR_MS)
        }]),
        now,
        1.0,
    );
    let mut unused = SourceReading::ok(Vec::new());
    unused.unused_groups = vec!["Gemini Models".into(), "me@example.com".into()];
    agy.apply(unused, now, 1.0);
    assert!(agy.windows.is_empty());
    assert_eq!(agy.unused_groups, vec!["Gemini Models".to_string()]);
}

#[test]
fn account_usage_review_replay_keeps_a_confirmed_reset() {
    let t0 = (now_ms() / 1000) * 1000 - HOUR_MS;
    let reset = t0 + 3 * HOUR_MS;
    let mut state = SourceState::new(UsageAgent::Claude);
    let mut lines = Vec::new();
    for (used, at) in [
        (70.0, t0),
        (10.0, t0 + MINUTE_MS),
        (12.0, t0 + 12 * MINUTE_MS),
    ] {
        lines.extend(state.apply(
            SourceReading::ok(vec![window("5h", used, at, reset)]),
            at,
            1.0,
        ));
    }
    assert_eq!(state.windows[0].tracker.latest().unwrap().used, 12.0);
    let used: Vec<f64> = lines.iter().map(|l| l.u).collect();
    assert_eq!(used, vec![70.0, 10.0, 12.0]);
    let mut replay = WindowTracker::new(5 * HOUR_MS);
    for line in &lines {
        replay.observe(line.reading(), line.reading().t_ms);
    }
    assert_eq!(replay.latest().unwrap().used, 12.0);
}

#[test]
fn account_usage_review_restart_keeps_waits_and_the_spend_latch() {
    let now = now_ms();
    let pace = Pace {
        poll_interval_ms: 300_000,
        watching: true,
        active: u8::MAX,
    };
    let mut spent = SourceState::new(UsageAgent::Agy);
    spent.apply(SourceReading::status(UsageStatus::SpentTokens), now, 1.0);
    let mut limited = SourceState::new(UsageAgent::Agy);
    let mut reading = SourceReading::status(UsageStatus::RateLimited);
    reading.retry_after_secs = Some(1800);
    limited.apply(reading, now, 1.0);
    for state in [spent, limited] {
        let stored = serde_json::to_vec(&LatestSource::from_state(&state, &pace)).unwrap();
        let stored: LatestSource = serde_json::from_slice(&stored).unwrap();
        let mut restored = SourceState::new(state.agent);
        stored.apply_to(&mut restored, now, true);
        assert!(!restored.forced, "{:?}", state.agent);
        assert!(
            restored.due_ms(&pace) >= state.due_ms(&pace).min(now + HOUR_MS),
            "{:?}",
            state.agent
        );
        assert!(restored.due_ms(&pace) > now + 20 * MINUTE_MS);
    }
}

#[test]
fn account_usage_review_u9_backoff_follower_and_replay() {
    let now = now_ms();
    let pace = Pace {
        poll_interval_ms: 300_000,
        watching: true,
        active: u8::MAX,
    };
    // 429 → 503 → 429 continues the 429 sequence.
    let mut state = SourceState::new(UsageAgent::Agy);
    for status in [
        UsageStatus::RateLimited,
        UsageStatus::Unavailable,
        UsageStatus::RateLimited,
    ] {
        state.apply(SourceReading::status(status), now, 1.0);
    }
    assert_eq!(due_after(&state, &pace, now), 1200);

    // A follower takes the holder's window set and its next check.
    let mut holder = SourceState::new(UsageAgent::Agy);
    let mut limited = SourceReading::status(UsageStatus::RateLimited);
    limited.retry_after_secs = Some(1800);
    holder.apply(limited, now, 1.0);
    let mut follower = SourceState::new(UsageAgent::Agy);
    follower.apply(
        SourceReading::ok(vec![window("5h", 10.0, now - MINUTE_MS, now + HOUR_MS)]),
        now,
        1.0,
    );
    let stored = serde_json::to_vec(&LatestSource::from_state(&holder, &pace)).unwrap();
    let stored: LatestSource = serde_json::from_slice(&stored).unwrap();
    stored.apply_to(&mut follower, now, false);
    assert!(follower.windows.is_empty());
    assert_eq!(due_after(&follower, &pace, now), 1800);

    // The stored latest replays at full precision and is not counted twice.
    let mut state = SourceState::new(UsageAgent::Claude);
    let t = (now / 1000) * 1000 + 500;
    let lines = state.apply(
        SourceReading::ok(vec![window("5h", 99.96, t, t + HOUR_MS)]),
        t,
        1.0,
    );
    let stored = serde_json::to_vec(&LatestSource::from_state(&state, &pace)).unwrap();
    let stored: LatestSource = serde_json::from_slice(&stored).unwrap();
    let mut restored = SourceState::new(UsageAgent::Claude);
    stored.apply_to(&mut restored, t, true);
    for window in &mut restored.windows {
        window.tracker = WindowTracker::new(window.meta.window_ms);
        for line in &lines {
            if line.t != window.meta.reading.t_ms.div_euclid(1000) {
                window.tracker.observe(line.reading(), line.reading().t_ms);
            }
        }
        window.tracker.observe(window.meta.reading, t);
    }
    let latest = restored.windows[0].tracker.latest().unwrap();
    assert_eq!((latest.t_ms, latest.used), (t, 99.96));
}

#[test]
fn account_usage_final_review_opt_out_published_readings_and_disk_text() {
    // An opt-out recorded by another server makes the holder let go.
    let dir = temp_usage_dir("opt-out");
    let fake = FakeSources::default();
    fake.set(UsageAgent::Claude, claude_reading(20.0));
    let holder = AccountUsageWorker::start(
        settings(&[UsageAgent::Claude]),
        dir.clone(),
        Box::new(fake.clone()),
        Box::new(|| true),
    )
    .unwrap();
    wait_for(&holder, "holder reading", |d| {
        used(d, UsageSourceAgent::Claude) == Some(20.0)
    });
    history::write_opt_out(&dir, now_ms() + 1).unwrap();
    std::thread::sleep(Duration::from_millis(5));
    holder.request_refresh();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(Some(lease)) = lease::try_acquire(&dir) {
            drop(lease);
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "holder kept the lease"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // The released holder no longer reads the source.
    holder.request_refresh();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(fake.polls(UsageAgent::Claude), 1);
    drop(holder);
    let _ = std::fs::remove_dir_all(&dir);

    // A holder-confirmed drop is applied at once by a follower.
    let t = 1_796_000_000_000_i64;
    let mut tracker = crate::account_usage::forecast::WindowTracker::new(5 * HOUR_MS);
    let reset = t + 3 * HOUR_MS;
    let at = |t_ms, used| Reading {
        t_ms,
        used,
        resets_at_ms: reset,
    };
    assert!(tracker.accept_published(at(t, 80.0)));
    assert!(tracker.accept_published(at(t + 15 * MINUTE_MS, 11.0)));
    assert_eq!(tracker.latest().map(|r| r.used), Some(11.0));
    assert!(!tracker.accept_published(at(t + 15 * MINUTE_MS, 11.0)));

    // History never rounds a near-limit reading up to the limit.
    let line = HistoryLine::new(UsageAgent::Claude, "5h", &at(t, 99.96));
    assert_eq!(line.u, 99.9);

    // Account-like ids never reach latest.json.
    assert_eq!(
        disk_safe_text("team 1b4e28ba-2fa1-11d2-883f-0016d3cca427", 40),
        None
    );
    assert_eq!(disk_safe_text("account 12345678", 40), None);
    assert_eq!(
        disk_safe_text("gemini-4-carbon", 40).as_deref(),
        Some("gemini-4-carbon")
    );
}

#[test]
fn account_usage_claude_network_gate() {
    let now = now_ms();
    let (min, cooldown) = (900_000, 60_000);
    let mut gate = NetworkGate::default();
    assert!(gate.allows(now, min, false, cooldown));
    // A 429 with an hour's Retry-After holds every call, forced or not.
    let mut limited = SourceReading::status(UsageStatus::RateLimited);
    limited.via = Some(UsageVia::Network);
    limited.retry_after_secs = Some(3600);
    gate.record(&limited, now, 0.9);
    assert!(!gate.allows(now + 17 * MINUTE_MS, min, true, cooldown));
    assert_eq!(
        gate.waiting_status(now + MINUTE_MS),
        Some(UsageStatus::RateLimited)
    );
    assert_eq!(gate.waiting_status(now + 61 * MINUTE_MS), None);
    assert!(gate.allows(now + 61 * MINUTE_MS, min, false, cooldown));
    // It survives a restart through latest.json.
    let restored: NetworkGate =
        serde_json::from_slice(&serde_json::to_vec(&gate).unwrap()).unwrap();
    assert!(!restored
        .restored(now)
        .allows(now + MINUTE_MS, min, true, cooldown));
    // After a success: the least interval, or the cooldown when forced.
    let mut ok = claude_reading(10.0);
    ok.via = Some(UsageVia::Network);
    gate.record(&ok, now, 1.0);
    assert_eq!(gate.wait_until_ms, None);
    assert!(!gate.allows(now + 5 * MINUTE_MS, min, false, cooldown));
    assert!(!gate.allows(now + 30_000, min, true, cooldown));
    assert!(gate.allows(now + 61_000, min, true, cooldown));
    assert!(gate.allows(now + 15 * MINUTE_MS, min, false, cooldown));
    assert_eq!(gate.next_ms(min), Some(now + min));
    // A first 503 waits the least interval too, not just its backoff.
    let mut down = SourceReading::status(UsageStatus::Unavailable);
    down.via = Some(UsageVia::Network);
    gate.record(&down, now, 0.9);
    assert!(!gate.allows(now + 6 * MINUTE_MS, min, false, cooldown));

    // The newest reading shown is the floor for local ones.
    let mut state = SourceState::new(UsageAgent::Claude);
    state.apply(claude_reading(30.0), now, 1.0);
    assert!(state.shown_ms().is_some_and(|at| at >= now));
    // agy runs on its own five-minute beat; Claude looks every minute.
    let pace = Pace {
        poll_interval_ms: 900_000,
        watching: true,
        active: u8::MAX,
    };
    assert_eq!(pace.ok_interval_ms(UsageAgent::Agy), 300_000);
    assert_eq!(pace.ok_interval_ms(UsageAgent::Claude), 60_000);
}

#[test]
fn account_usage_older_latest_keeps_the_claude_wait() {
    let dir = temp_usage_dir("upgrade");
    std::fs::create_dir_all(&dir).unwrap();
    let now = now_ms();
    // latest.json as the previous build wrote it: no `claude_net`.
    std::fs::write(
        dir.join(history::LATEST_FILE),
        format!(
            r#"{{"v":1,"sources":[{{"a":"claude","status":"rate_limited","checked_ms":{},"next_ms":{},"failures":1,"windows":[]}}]}}"#,
            now - MINUTE_MS,
            now + HOUR_MS
        ),
    )
    .unwrap();
    let mut worker = Worker::new(
        settings(&[UsageAgent::Claude]),
        dir.clone(),
        Box::new(FakeSources::default()),
    );
    worker.load_latest(now, true);
    assert!(!worker
        .claude_net
        .allows(now + 2 * MINUTE_MS, 900_000, true, 60_000));
    assert_eq!(
        worker.claude_net.waiting_status(now),
        Some(UsageStatus::RateLimited)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn account_usage_only_agents_with_a_pane_are_checked() {
    let dir = temp_usage_dir("active");
    let fake = FakeSources::default();
    fake.set(UsageAgent::Claude, claude_reading(10.0));
    let worker = AccountUsageWorker::start(
        UsageSettings {
            active_agents_only: true,
            ..settings(&[UsageAgent::Claude])
        },
        dir.clone(),
        Box::new(fake.clone()),
        Box::new(|| true),
    )
    .unwrap();
    // No pane reported yet: nothing is checked and Claude is marked so.
    wait_for(&worker, "inactive", |d| {
        d.sources.first().is_some_and(|s| s.inactive)
    });
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(fake.polls(UsageAgent::Claude), 0);
    worker.set_active(true, false, false);
    wait_for(&worker, "checked", |d| {
        used(d, UsageSourceAgent::Claude) == Some(10.0) && !d.sources[0].inactive
    });
    // The pane closes: the reading stays, marked not checked.
    worker.set_active(false, false, false);
    wait_for(&worker, "inactive again", |d| {
        d.sources[0].inactive && used(d, UsageSourceAgent::Claude) == Some(10.0)
    });
    drop(worker);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn account_usage_readding_an_agent_brings_back_its_reading() {
    let dir = temp_usage_dir("readd");
    std::fs::create_dir_all(&dir).unwrap();
    let mut worker = Worker::new(
        settings(&[UsageAgent::Claude, UsageAgent::Codex]),
        dir.clone(),
        Box::new(FakeSources::default()),
    );
    let now = now_ms();
    // The figures are the signed-in account's.
    worker.verify_claude_owner(now, false);
    worker.states[0].apply(claude_reading(30.0), now, 1.0);
    worker.apply_settings(settings(&[UsageAgent::Codex]));
    worker.apply_settings(settings(&[UsageAgent::Claude, UsageAgent::Codex]));
    let claude = worker
        .states
        .iter()
        .find(|s| s.agent == UsageAgent::Claude)
        .unwrap();
    assert_eq!(claude.status, UsageStatus::Ok);
    assert!(claude.shown_ms().is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn account_usage_restored_claude_figures_are_shown_only_for_their_account() {
    let dir = temp_usage_dir("owner");
    let resets = now_ms() + 2 * HOUR_MS;
    let reading = |used: f64| {
        let mut r = claude_reading(used);
        r.windows[0].reading.resets_at_ms = resets;
        r
    };
    let start = |account: &str, used: Option<f64>| {
        let fake = FakeSources::default();
        if let Some(used) = used {
            fake.set(UsageAgent::Claude, reading(used));
        }
        *lock(&fake.account) = Some(account.to_string());
        AccountUsageWorker::start(
            // The endpoint is due at once in this test.
            UsageSettings {
                poll_interval_ms: 0,
                ..settings(&[UsageAgent::Claude])
            },
            dir.clone(),
            Box::new(fake),
            Box::new(|| true),
        )
        .unwrap()
    };
    let worker = start("aaaaaaaaaaaaaaaa", Some(80.0));
    wait_for(&worker, "A at 80", |d| {
        used(d, UsageSourceAgent::Claude) == Some(80.0)
    });
    drop(worker);
    // B signed in while Kelpie was stopped: A's 80 % is not shown, and B's
    // far lower answer for the same window is not held as a dip.
    let worker = start("bbbbbbbbbbbbbbbb", Some(10.0));
    worker.request_refresh();
    wait_for(&worker, "B at 10", |d| {
        used(d, UsageSourceAgent::Claude) == Some(10.0)
    });
    drop(worker);
    // B again, no new reading: B's own figures are restored.
    let worker = start("bbbbbbbbbbbbbbbb", None);
    wait_for(&worker, "B restored", |d| {
        used(d, UsageSourceAgent::Claude) == Some(10.0)
    });
    drop(worker);
    // A again: B's figures are not shown.
    let worker = start("aaaaaaaaaaaaaaaa", None);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(used(&worker.document(), UsageSourceAgent::Claude), None);
    drop(worker);
    let _ = std::fs::remove_dir_all(&dir);
}
