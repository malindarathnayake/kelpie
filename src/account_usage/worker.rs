//! The usage worker thread (spec 0.3.1 §3, §5.4, §8, §15.7).
//!
//! One worker runs per server while `[usage] enabled = true`. The worker that
//! wins `poll.lock` reads the sources and writes `latest.json` and the history;
//! every other worker follows `latest.json`. Each builds its own document and
//! hands it to the server, which sends it only to subscribed shell clients.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::forecast::{
    apply_cap, ForecastClock, LocalZone, Observed, Reading, SparkCarry, WindowForecast,
    WindowTracker, DAY_MS, HOUR_MS, MINUTE_MS,
};
use super::history::{self, History, HistoryLine};
use super::lease;
use super::sources::{SourceReading, WindowReading};
use crate::config::{UsageAgent, UsageConfig};
use crate::protocol::account_usage::{
    is_valid_window_id, sanitize_text, UsageDocument, UsageForecast, UsageSource, UsageSourceAgent,
    UsageState, UsageStatus, UsageVia, UsageWindow, UsageWindowKind, DOCUMENT_MAX_BYTES,
};

const CODEX_INTERVAL_MS: i64 = MINUTE_MS;
const DETACHED_INTERVAL_MS: i64 = 30 * MINUTE_MS;
/// §15.7: Claude and agy while an agent of that kind is working.
const WORKING_INTERVAL_MS: i64 = 3 * MINUTE_MS;
const MANUAL_REFRESH_MIN_MS: i64 = MINUTE_MS;
const FOLLOWER_INTERVAL_MS: i64 = lease::FOLLOWER_INTERVAL.as_millis() as i64;
/// Upper bound on one wait, so time-driven forecast changes are published.
const MAX_WAIT_MS: i64 = MINUTE_MS;
const NOTIFY_RETRY_MS: i64 = 1_000;
const MAX_WINDOWS_PER_SOURCE: usize = 16;
/// A window whose reset passed this long ago is forgotten.
const FORGET_AFTER_RESET_MS: i64 = DAY_MS;
const LATEST_VERSION: u8 = 1;
/// Room left under the wire limit for the send-time clock stamp.
const DOCUMENT_MARGIN_BYTES: usize = 256;
const NEVER_MS: i64 = i64::MAX / 4;

static NEXT_REVISION: AtomicU64 = AtomicU64::new(1);

fn next_revision() -> u64 {
    NEXT_REVISION.fetch_add(1, Ordering::Relaxed)
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// The document a subscriber gets while usage is off.
pub fn off_document() -> UsageDocument {
    UsageDocument {
        revision: next_revision(),
        server_now_ms: now_ms().max(0) as u64,
        state: UsageState::Off,
        sources: Vec::new(),
    }
}

/// What the worker needs from `[usage]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsageSettings {
    pub agents: Vec<UsageAgent>,
    pub poll_interval_ms: i64,
    pub statusline_cache: bool,
}

impl UsageSettings {
    /// `None` when usage is off.
    pub fn from_config(config: &UsageConfig) -> Option<Self> {
        config.enabled.then(|| Self {
            agents: config.effective_agents(),
            poll_interval_ms: i64::try_from(config.effective_poll_interval_secs())
                .unwrap_or(i64::MAX / 1000)
                * 1000,
            statusline_cache: config.claude_statusline_cache,
        })
    }
}

/// The readers, behind a trait so tests inject fakes.
pub trait Sources: Send {
    fn poll(&mut self, agent: UsageAgent, now_ms: i64, zone: &dyn LocalZone) -> SourceReading;
    /// Applies reloaded settings; a reload also lifts the agy spend latch.
    fn configure(&mut self, settings: &UsageSettings);
}

/// The real readers.
pub struct SystemSources {
    claude: Option<super::sources::claude::ClaudeReader>,
    codex: Option<super::sources::codex::CodexReader>,
    agy: super::sources::agy::AgyReader,
    agy_resolved_ms: Option<i64>,
}

const AGY_RESOLVE_EVERY_MS: i64 = 30 * MINUTE_MS;

impl SystemSources {
    pub fn new(usage_dir: &Path, settings: &UsageSettings) -> Self {
        use super::sources::{agy, claude, codex};
        Self {
            claude: crate::integration::claude_dir()
                .ok()
                .map(|dir| claude::ClaudeReader::new(&dir, settings.statusline_cache)),
            codex: crate::integration::codex_dir()
                .ok()
                .map(|dir| codex::CodexReader::new(&dir)),
            agy: agy::AgyReader::new(None, Box::new(agy::ProcessRun::new(usage_dir))),
            agy_resolved_ms: None,
        }
    }
}

impl Sources for SystemSources {
    fn poll(&mut self, agent: UsageAgent, now_ms: i64, zone: &dyn LocalZone) -> SourceReading {
        match agent {
            UsageAgent::Claude => match &mut self.claude {
                Some(reader) => reader.poll(now_ms),
                None => SourceReading::status(UsageStatus::NotSignedIn),
            },
            UsageAgent::Codex => match &mut self.codex {
                Some(reader) => reader.poll(now_ms, zone),
                None => SourceReading::status(UsageStatus::NoSessions),
            },
            UsageAgent::Agy => {
                let due = self
                    .agy_resolved_ms
                    .is_none_or(|at| now_ms - at >= AGY_RESOLVE_EVERY_MS || now_ms < at);
                if due {
                    let found = super::sources::agy::resolve_executable(std::env::var_os("PATH"));
                    tracing::debug!(found = found.is_some(), "account_usage.agy.resolved");
                    self.agy.set_executable(found);
                    self.agy_resolved_ms = Some(now_ms);
                }
                self.agy.poll(now_ms)
            }
        }
    }

    fn configure(&mut self, settings: &UsageSettings) {
        if let Some(claude) = &mut self.claude {
            claude.set_statusline_cache(settings.statusline_cache);
        }
        self.agy.clear_spent();
    }
}

/// The server's zone from the system rules, cached per quarter hour (zone
/// transitions fall on quarter hours in UTC).
#[derive(Default)]
pub struct SystemZone {
    cache: RefCell<HashMap<i64, i64>>,
}

impl LocalZone for SystemZone {
    fn offset_ms_at(&self, utc_ms: i64) -> i64 {
        let quarter = utc_ms.div_euclid(15 * MINUTE_MS);
        if let Some(offset) = self.cache.borrow().get(&quarter) {
            return *offset;
        }
        let offset = crate::platform::local_offset_secs_at(utc_ms.div_euclid(1000))
            .map_or(0, |secs| secs.saturating_mul(1000));
        let mut cache = self.cache.borrow_mut();
        if cache.len() >= 8192 {
            cache.clear();
        }
        cache.insert(quarter, offset);
        offset
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct Control {
    stop: bool,
    refresh: bool,
    settings: Option<UsageSettings>,
    /// Set by every poke so a change between sampling and waiting is not lost.
    dirty: bool,
}

struct Shared {
    document: Mutex<Arc<UsageDocument>>,
    control: Mutex<Control>,
    wake: Condvar,
    subscribers: AtomicUsize,
    claude_working: AtomicBool,
    agy_working: AtomicBool,
}

impl Shared {
    fn poke(&self, change: impl FnOnce(&mut Control)) {
        let mut control = lock(&self.control);
        change(&mut control);
        control.dirty = true;
        drop(control);
        self.wake.notify_all();
    }
}

/// Tells the server a new document is ready; false when the message could
/// not be queued (the worker retries).
pub type Notify = Box<dyn Fn() -> bool + Send>;

/// Handle to the worker thread; dropping it stops the worker.
pub struct AccountUsageWorker {
    shared: Arc<Shared>,
    settings: UsageSettings,
}

impl std::fmt::Debug for AccountUsageWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountUsageWorker")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

impl AccountUsageWorker {
    /// Starts the real worker on `state_dir()/usage`; `None` when the
    /// directory or the thread cannot be set up.
    pub fn start_system(settings: UsageSettings, notify: Notify) -> Option<Self> {
        let dir = history::usage_dir();
        let sources = Box::new(SystemSources::new(&dir, &settings));
        match Self::start(settings, dir, sources, notify) {
            Ok(worker) => Some(worker),
            Err(error) => {
                tracing::warn!(err = %error, "failed to start account usage worker");
                None
            }
        }
    }

    pub fn start(
        settings: UsageSettings,
        dir: PathBuf,
        sources: Box<dyn Sources>,
        notify: Notify,
    ) -> std::io::Result<Self> {
        history::prepare_dir(&dir)?;
        let initial = UsageDocument {
            revision: next_revision(),
            server_now_ms: now_ms().max(0) as u64,
            state: UsageState::On,
            sources: settings
                .agents
                .iter()
                .map(|agent| empty_source(*agent, UsageStatus::Checking))
                .collect(),
        };
        let shared = Arc::new(Shared {
            document: Mutex::new(Arc::new(initial)),
            control: Mutex::new(Control::default()),
            wake: Condvar::new(),
            subscribers: AtomicUsize::new(0),
            claude_working: AtomicBool::new(false),
            agy_working: AtomicBool::new(false),
        });
        let thread_shared = shared.clone();
        let thread_settings = settings.clone();
        std::thread::Builder::new()
            .name("kelpie-account-usage".into())
            .spawn(move || {
                let mut worker = Worker::new(thread_settings, dir, sources);
                worker.run(&thread_shared, &notify);
            })?;
        Ok(Self { shared, settings })
    }

    pub fn document(&self) -> Arc<UsageDocument> {
        lock(&self.shared.document).clone()
    }

    /// A subscriber asked for an out-of-cycle check (rate-limited, §8).
    pub fn request_refresh(&self) {
        self.shared.poke(|control| control.refresh = true);
    }

    pub fn set_subscribers(&self, count: usize) {
        if self.shared.subscribers.swap(count, Ordering::Relaxed) != count {
            self.shared.poke(|_| {});
        }
    }

    /// §15.7: whether a Claude or agy agent is working on this server.
    pub fn set_working(&self, claude: bool, agy: bool) {
        let claude_changed = self.shared.claude_working.swap(claude, Ordering::Relaxed) != claude;
        let agy_changed = self.shared.agy_working.swap(agy, Ordering::Relaxed) != agy;
        if claude_changed || agy_changed {
            self.shared.poke(|_| {});
        }
    }

    /// A config reload with usage still on; also lifts the agy spend latch.
    pub fn reload(&mut self, settings: UsageSettings) {
        self.settings = settings.clone();
        self.shared
            .poke(|control| control.settings = Some(settings));
    }
}

impl Drop for AccountUsageWorker {
    /// Stops the worker without waiting: a source check in flight can take
    /// up to 20 seconds, and the OS releases the lease when the thread ends.
    fn drop(&mut self) {
        self.shared.poke(|control| control.stop = true);
    }
}

fn source_agent(agent: UsageAgent) -> UsageSourceAgent {
    match agent {
        UsageAgent::Claude => UsageSourceAgent::Claude,
        UsageAgent::Codex => UsageSourceAgent::Codex,
        UsageAgent::Agy => UsageSourceAgent::Agy,
    }
}

fn empty_source(agent: UsageAgent, status: UsageStatus) -> UsageSource {
    UsageSource {
        agent: source_agent(agent),
        status,
        detail: None,
        scope: None,
        via: None,
        observed_at_ms: None,
        checked_at_ms: None,
        next_check_at_ms: None,
        stale_after_ms: None,
        windows: Vec::new(),
    }
}

fn wire(ms: i64) -> u64 {
    ms.max(0) as u64
}

struct WindowState {
    meta: WindowReading,
    tracker: WindowTracker,
}

struct SourceState {
    agent: UsageAgent,
    status: UsageStatus,
    detail: Option<String>,
    via: Option<UsageVia>,
    unused_groups: Vec<String>,
    checked_at_ms: Option<i64>,
    observed_at_ms: Option<i64>,
    /// Fixed next check for statuses that back off; `None` uses the normal
    /// interval from `checked_at_ms`.
    fixed_due_ms: Option<i64>,
    /// Forced check (start, manual refresh, reload).
    forced: bool,
    /// Consecutive failures per backoff family (§8), reset by a success.
    failures: [u32; 2],
    jitter: f64,
    windows: Vec<WindowState>,
}

impl SourceState {
    fn new(agent: UsageAgent) -> Self {
        Self {
            agent,
            status: UsageStatus::Checking,
            detail: None,
            via: None,
            unused_groups: Vec::new(),
            checked_at_ms: None,
            observed_at_ms: None,
            fixed_due_ms: None,
            forced: true,
            failures: [0; 2],
            jitter: 1.0,
            windows: Vec::new(),
        }
    }

    /// The failure count of the current status's family.
    fn failure_count(&self) -> u32 {
        failure_family(self.status).map_or(0, |family| self.failures[family])
    }

    fn polled(&self) -> bool {
        self.agent != UsageAgent::Codex
    }

    fn due_ms(&self, pace: &Pace) -> i64 {
        if self.forced {
            return i64::MIN;
        }
        if let Some(due) = self.fixed_due_ms {
            return due;
        }
        let base = pace.ok_interval_ms(self.agent);
        // The working interval is a floor (§15.7): jitter only lengthens it.
        let jitter = if base == WORKING_INTERVAL_MS {
            self.jitter.max(1.0)
        } else {
            self.jitter
        };
        let interval = base as f64 * jitter;
        self.checked_at_ms.unwrap_or(i64::MIN / 2) + interval as i64
    }

    fn window_index(&mut self, meta: &WindowReading) -> usize {
        match self.windows.iter().position(|w| w.meta.id == meta.id) {
            Some(index) if self.windows[index].meta.window_ms == meta.window_ms => index,
            Some(index) => {
                self.windows[index] = WindowState {
                    meta: meta.clone(),
                    tracker: WindowTracker::new(meta.window_ms),
                };
                index
            }
            None => {
                if self.windows.len() >= MAX_WINDOWS_PER_SOURCE {
                    // Forget a model-specific row before a main one, then the
                    // window seen least recently.
                    if let Some(oldest) = self
                        .windows
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, w)| {
                            (
                                !w.meta.panel_only,
                                w.tracker.latest().map_or(i64::MIN, |r| r.t_ms),
                            )
                        })
                        .map(|(index, _)| index)
                    {
                        self.windows.remove(oldest);
                    }
                }
                self.windows.push(WindowState {
                    meta: meta.clone(),
                    tracker: WindowTracker::new(meta.window_ms),
                });
                self.windows.len() - 1
            }
        }
    }

    /// Feeds one window reading; returns the history lines when accepted.
    /// Display metadata changes only with an accepted reading.
    fn observe(&mut self, meta: &WindowReading, now_ms: i64) -> Vec<HistoryLine> {
        let agent = self.agent;
        let index = self.window_index(meta);
        let window = &mut self.windows[index];
        let held = window.tracker.held();
        match window.tracker.observe(meta.reading, now_ms) {
            Observed::Accepted { new_segment } => {
                window.meta = meta.clone();
                let mut lines = Vec::new();
                // A confirmed reset starts at the held reading: history needs
                // it so a replay confirms the same segment.
                if let Some(held) = held.filter(|h| {
                    new_segment
                        && window.tracker.segment_start() == Some(*h)
                        && h.t_ms < meta.reading.t_ms
                }) {
                    lines.push(HistoryLine::new(agent, &meta.id, &held));
                }
                lines.push(HistoryLine::new(agent, &meta.id, &meta.reading));
                self.observed_at_ms = Some(
                    self.observed_at_ms
                        .map_or(meta.reading.t_ms, |t| t.max(meta.reading.t_ms)),
                );
                lines
            }
            Observed::Held | Observed::Ignored => Vec::new(),
        }
    }

    /// A reading a holder already accepted and published (`latest.json`):
    /// applied without the drop and blip confirmation (§15.2).
    fn observe_published(&mut self, meta: &WindowReading) {
        let index = self.window_index(meta);
        let window = &mut self.windows[index];
        if window.tracker.accept_published(meta.reading) {
            window.meta = meta.clone();
            self.observed_at_ms = Some(
                self.observed_at_ms
                    .map_or(meta.reading.t_ms, |t| t.max(meta.reading.t_ms)),
            );
        }
    }

    fn forget_old_windows(&mut self, now_ms: i64) {
        self.windows.retain(|w| {
            w.tracker
                .latest()
                .is_some_and(|r| now_ms - r.resets_at_ms < FORGET_AFTER_RESET_MS)
        });
    }
}

/// What sets the normal interval.
struct Pace {
    poll_interval_ms: i64,
    watching: bool,
    claude_working: bool,
    agy_working: bool,
}

impl Pace {
    fn ok_interval_ms(&self, agent: UsageAgent) -> i64 {
        let working = match agent {
            UsageAgent::Codex => return CODEX_INTERVAL_MS,
            UsageAgent::Claude => self.claude_working,
            UsageAgent::Agy => self.agy_working,
        };
        if !self.watching {
            DETACHED_INTERVAL_MS
        } else if working {
            WORKING_INTERVAL_MS.min(self.poll_interval_ms)
        } else {
            self.poll_interval_ms
        }
    }
}

/// Delay after a check that did not succeed (§8); `None` for success.
fn backoff_ms(status: UsageStatus, failures: u32, retry_after_secs: Option<u64>) -> Option<i64> {
    let step = |steps: &[i64]| steps[(failures.max(1) as usize - 1).min(steps.len() - 1)] * 1000;
    Some(match status {
        UsageStatus::Ok => return None,
        UsageStatus::Checking | UsageStatus::NoSessions => CODEX_INTERVAL_MS,
        UsageStatus::NotSignedIn | UsageStatus::LoginExpired | UsageStatus::AuthRejected => {
            MINUTE_MS
        }
        UsageStatus::KeychainDenied | UsageStatus::NotInstalled => 30 * MINUTE_MS,
        UsageStatus::FormatChanged => HOUR_MS,
        UsageStatus::RateLimited => match retry_after_secs {
            Some(secs) => i64::try_from(secs.clamp(300, 3600)).unwrap_or(3600) * 1000,
            None => step(&[600, 1200, 2400, 3600]),
        },
        UsageStatus::Unavailable | UsageStatus::Offline | UsageStatus::Error => {
            step(&[300, 600, 1200, 1800])
        }
        UsageStatus::SpentTokens => NEVER_MS,
        UsageStatus::Unknown => 5 * MINUTE_MS,
    })
}

/// Failures that step through a backoff sequence; one sequence per family
/// (§8: 429 apart from 5xx, offline and errors).
fn failure_family(status: UsageStatus) -> Option<usize> {
    match status {
        UsageStatus::RateLimited => Some(0),
        UsageStatus::Unavailable | UsageStatus::Offline | UsageStatus::Error => Some(1),
        _ => None,
    }
}

/// Small deterministic jitter source (±10 %, §8).
struct Jitter(u64);

impl Jitter {
    fn new() -> Self {
        let seed = now_ms() as u64 ^ (u64::from(std::process::id()) << 32);
        Self(seed | 1)
    }

    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        0.9 + (self.0 % 2001) as f64 / 10_000.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Holder,
    Follower,
}

struct Worker {
    settings: UsageSettings,
    dir: PathBuf,
    sources: Box<dyn Sources>,
    states: Vec<SourceState>,
    history: History,
    zone: SystemZone,
    jitter: Jitter,
    lease: Option<lease::Lease>,
    /// When these settings took effect; an opt-out written later by another
    /// server sharing the usage folder wins over them.
    settings_at_ms: i64,
    next_follow_ms: i64,
    latest_modified: Option<SystemTime>,
    next_compact_ms: i64,
    published: Option<Vec<UsageSource>>,
    notify_pending: bool,
}

impl Worker {
    fn new(settings: UsageSettings, dir: PathBuf, sources: Box<dyn Sources>) -> Self {
        let states = settings
            .agents
            .iter()
            .map(|a| SourceState::new(*a))
            .collect();
        Self {
            history: History::new(&dir),
            settings,
            dir,
            sources,
            states,
            zone: SystemZone::default(),
            jitter: Jitter::new(),
            lease: None,
            settings_at_ms: now_ms(),
            next_follow_ms: 0,
            latest_modified: None,
            next_compact_ms: 0,
            published: None,
            notify_pending: false,
        }
    }

    fn role(&self) -> Role {
        if self.lease.is_some() {
            Role::Holder
        } else {
            Role::Follower
        }
    }

    fn run(&mut self, shared: &Shared, notify: &Notify) {
        self.restore(now_ms());
        self.try_lease(now_ms());
        loop {
            let (refresh, settings) = {
                let mut control = lock(&shared.control);
                if control.stop {
                    return;
                }
                control.dirty = false;
                (
                    std::mem::take(&mut control.refresh),
                    control.settings.take(),
                )
            };
            let now = now_ms();
            if let Some(settings) = settings {
                self.apply_settings(settings);
                self.settings_at_ms = now;
            }
            self.clamp_future_checks(now);
            if self.opted_out() && self.lease.take().is_some() {
                tracing::debug!("account_usage.lease.released_opt_out");
            }
            if refresh {
                match self.role() {
                    Role::Holder => self.force_refresh(now),
                    Role::Follower => self.next_follow_ms = now,
                }
            }
            let pace = self.pace(shared);
            match self.role() {
                Role::Holder => self.poll_due(shared, &pace),
                Role::Follower => self.follow(now, shared),
            }
            if lock(&shared.control).stop {
                return;
            }
            let now = now_ms();
            self.publish(shared, notify, &pace, now);
            let wait_ms = self.next_wake_ms(&pace, now).saturating_sub(now);
            let control = lock(&shared.control);
            if control.stop || control.dirty {
                continue;
            }
            let wait = Duration::from_millis(wait_ms.clamp(10, MAX_WAIT_MS) as u64);
            let _ = shared
                .wake
                .wait_timeout(control, wait)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn pace(&self, shared: &Shared) -> Pace {
        let subscribers = shared.subscribers.load(Ordering::Relaxed);
        let demand =
            self.role() == Role::Holder && lease::demand_is_fresh(&self.dir, SystemTime::now());
        Pace {
            poll_interval_ms: self.settings.poll_interval_ms,
            watching: lease::someone_watching(subscribers, demand),
            // A follower does not poll: its staleness follows the holder's
            // normal cadence, which its working agents do not speed up.
            claude_working: self.role() == Role::Holder
                && shared.claude_working.load(Ordering::Relaxed),
            agy_working: self.role() == Role::Holder && shared.agy_working.load(Ordering::Relaxed),
        }
    }

    fn next_wake_ms(&self, pace: &Pace, now: i64) -> i64 {
        let mut wake = now + MAX_WAIT_MS;
        if self.notify_pending {
            wake = wake.min(now + NOTIFY_RETRY_MS);
        }
        match self.role() {
            Role::Holder => {
                for state in &self.states {
                    wake = wake.min(state.due_ms(pace));
                }
            }
            Role::Follower => wake = wake.min(self.next_follow_ms),
        }
        wake
    }

    fn apply_settings(&mut self, settings: UsageSettings) {
        self.sources.configure(&settings);
        let mut states = Vec::new();
        for agent in &settings.agents {
            let state = match self.states.iter().position(|s| s.agent == *agent) {
                Some(index) => self.states.remove(index),
                None => SourceState::new(*agent),
            };
            states.push(state);
        }
        for state in &mut states {
            if state.status == UsageStatus::SpentTokens {
                state.forced = true;
            }
        }
        self.states = states;
        self.settings = settings;
    }

    /// §8: honoured when the last check is a minute old and the source is
    /// not inside a rate-limit wait.
    fn force_refresh(&mut self, now: i64) {
        for state in &mut self.states {
            let recent = state
                .checked_at_ms
                .is_some_and(|at| now - at < MANUAL_REFRESH_MIN_MS && at <= now);
            let waiting = state.status == UsageStatus::RateLimited
                && state.fixed_due_ms.is_some_and(|due| now < due);
            if !recent && !waiting && state.status != UsageStatus::SpentTokens {
                state.forced = true;
            }
        }
    }

    /// Another server sharing this usage folder turned usage off after these
    /// settings took effect: stop reading until this server's config reloads.
    fn opted_out(&self) -> bool {
        history::opt_out_ms(&self.dir).is_some_and(|at| at > self.settings_at_ms)
    }

    /// A clock moved backwards must not hold a source's next check far in
    /// the future.
    fn clamp_future_checks(&mut self, now: i64) {
        for state in &mut self.states {
            if state.checked_at_ms.is_some_and(|at| at > now + MINUTE_MS) {
                state.checked_at_ms = Some(now);
            }
        }
    }

    fn try_lease(&mut self, now: i64) {
        if self.lease.is_some() {
            return;
        }
        if self.opted_out() {
            self.next_follow_ms = now + FOLLOWER_INTERVAL_MS;
            return;
        }
        match lease::try_acquire(&self.dir) {
            Ok(Some(held)) => {
                tracing::debug!("account_usage.lease.acquired");
                self.lease = Some(held);
                history::remove_stale_temp_files(&self.dir);
                // A follower takes over the holder's waits, failure counts and
                // spend latch before it polls anything (H1).
                self.latest_modified = None;
                self.load_latest(now, true);
                self.compact(now);
            }
            Ok(None) => {}
            Err(error) => tracing::debug!(err = %error, "account_usage.lease.failed"),
        }
        self.next_follow_ms = now + FOLLOWER_INTERVAL_MS;
    }

    fn compact(&mut self, now: i64) {
        match self.history.compact(now) {
            Ok(dropped_lines) => {
                tracing::debug!(dropped_lines, "account_usage.history.compact");
            }
            Err(error) => tracing::debug!(err = %error, "account_usage.history.compact_failed"),
        }
        self.next_compact_ms = now + history::COMPACT_INTERVAL_MS;
    }

    fn poll_due(&mut self, shared: &Shared, pace: &Pace) {
        let mut lines = Vec::new();
        let mut polled = false;
        for index in 0..self.states.len() {
            {
                let control = lock(&shared.control);
                if control.stop || control.settings.is_some() {
                    break;
                }
            }
            let now = now_ms();
            if self.states[index].due_ms(pace) > now {
                continue;
            }
            let agent = self.states[index].agent;
            let reading = self.sources.poll(agent, now_ms(), &self.zone);
            let jitter = self.jitter.next();
            let now = now_ms();
            lines.extend(self.states[index].apply(reading, now, jitter));
            polled = true;
        }
        let now = now_ms();
        if !lines.is_empty() {
            if let Err(error) = self.history.record(&lines, now) {
                tracing::debug!(err = %error, "account_usage.history.append_failed");
            }
        }
        if now >= self.next_compact_ms {
            self.compact(now);
        }
        if polled {
            self.write_latest(pace);
        }
    }

    fn follow(&mut self, now: i64, shared: &Shared) {
        if now < self.next_follow_ms {
            return;
        }
        if shared.subscribers.load(Ordering::Relaxed) > 0 {
            if let Err(error) = lease::touch_demand(&self.dir) {
                tracing::debug!(err = %error, "account_usage.demand.failed");
            }
        }
        self.load_latest(now, false);
        self.try_lease(now);
    }

    /// Start: the last state from `latest.json`, then the history for the
    /// windows it names.
    fn restore(&mut self, now: i64) {
        self.load_latest(now, true);
        // Replay from the start: history first, the stored latest reading last.
        for state in &mut self.states {
            for window in &mut state.windows {
                window.tracker = WindowTracker::new(window.meta.window_ms);
            }
        }
        let lines = match self.history.load() {
            Ok(lines) => lines,
            Err(error) => {
                tracing::debug!(err = %error, "account_usage.history.load_failed");
                Vec::new()
            }
        };
        for line in lines {
            let Some(agent) = line.agent() else { continue };
            let Some(state) = self.states.iter_mut().find(|s| s.agent == agent) else {
                continue;
            };
            let Some(window) = state.windows.iter_mut().find(|w| w.meta.id == line.w) else {
                continue;
            };
            // The stored latest replays below at full precision.
            if line.t == window.meta.reading.t_ms.div_euclid(1000) {
                continue;
            }
            window.tracker.observe(line.reading(), line.reading().t_ms);
        }
        // The latest reading last, at the precision the reader produced.
        for state in &mut self.states {
            for window in &mut state.windows {
                window.tracker.observe(window.meta.reading, now);
            }
            state.forget_old_windows(now);
        }
    }

    fn write_latest(&self, pace: &Pace) {
        let file = LatestFile {
            v: LATEST_VERSION,
            sources: self
                .states
                .iter()
                .map(|state| LatestSource::from_state(state, pace))
                .collect(),
        };
        let Ok(mut bytes) = serde_json::to_vec(&file) else {
            return;
        };
        if bytes.len() as u64 > history::LATEST_MAX_BYTES {
            let mut slim = file;
            for source in &mut slim.sources {
                source.windows.truncate(4);
            }
            let Ok(slim_bytes) = serde_json::to_vec(&slim) else {
                return;
            };
            bytes = slim_bytes;
        }
        if let Err(error) = history::write_latest(&self.dir, &bytes) {
            tracing::debug!(err = %error, "account_usage.latest.write_failed");
        }
    }

    /// Reads `latest.json` when it changed. At start the backoff state is
    /// taken too; a follower takes statuses and readings only.
    fn load_latest(&mut self, now: i64, at_start: bool) {
        if history::check_dir(&self.dir).is_err() {
            return;
        }
        let path = self.dir.join(history::LATEST_FILE);
        let modified = std::fs::symlink_metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok());
        if modified.is_none() || modified == self.latest_modified {
            return;
        }
        let Ok(Some(bytes)) = history::read_small(&path, history::LATEST_MAX_BYTES) else {
            return;
        };
        let Ok(file) = serde_json::from_slice::<LatestFile>(&bytes) else {
            return;
        };
        if file.v != LATEST_VERSION {
            return;
        }
        self.latest_modified = modified;
        for source in file.sources {
            let Some(agent) = UsageAgent::parse(&source.a) else {
                continue;
            };
            let Some(state) = self.states.iter_mut().find(|s| s.agent == agent) else {
                continue;
            };
            source.apply_to(state, now, at_start);
        }
    }

    fn publish(&mut self, shared: &Shared, notify: &Notify, pace: &Pace, now: i64) {
        let sources = self.build_sources(pace, now);
        if self.published.as_ref() != Some(&sources) {
            let document = UsageDocument {
                revision: next_revision(),
                server_now_ms: wire(now),
                state: UsageState::On,
                sources: sources.clone(),
            };
            *lock(&shared.document) = Arc::new(document);
            self.published = Some(sources);
            self.notify_pending = true;
        }
        if self.notify_pending {
            self.notify_pending = !notify();
        }
    }

    fn build_sources(&mut self, pace: &Pace, now: i64) -> Vec<UsageSource> {
        let zone = &self.zone;
        let mut out = Vec::new();
        for state in &mut self.states {
            state.forget_old_windows(now);
            out.extend(source_documents(state, pace, now, zone));
        }
        trim_to_limit(&mut out);
        out
    }
}

impl SourceState {
    /// Applies one check; returns history lines for accepted readings.
    fn apply(&mut self, reading: SourceReading, now: i64, jitter: f64) -> Vec<HistoryLine> {
        if reading.status != self.status {
            tracing::info!(
                agent = self.agent.as_str(),
                status = status_name(reading.status),
                "account_usage.status"
            );
        }
        if self.agent == UsageAgent::Claude {
            tracing::debug!(
                status = status_name(reading.status),
                source = match reading.via {
                    Some(UsageVia::Statusline) => "statusline",
                    _ => "network",
                },
                "account_usage.claude.read"
            );
        }
        self.status = reading.status;
        self.detail = reading.detail;
        self.via = reading.via;
        self.checked_at_ms = Some(now);
        self.forced = false;
        self.jitter = jitter;
        match failure_family(reading.status) {
            Some(family) => self.failures[family] = self.failures[family].saturating_add(1),
            None if reading.status == UsageStatus::Ok => self.failures = [0; 2],
            None => {}
        }
        self.fixed_due_ms = if (self.status == UsageStatus::Ok && self.polled())
            || self.agent == UsageAgent::Codex
        {
            None
        } else {
            // A provider wait or a fixed recheck is a floor: jitter only adds.
            let floor = reading.retry_after_secs.is_some()
                || matches!(
                    self.status,
                    UsageStatus::NotInstalled | UsageStatus::KeychainDenied
                );
            let jitter = if floor { jitter.max(1.0) } else { jitter };
            backoff_ms(self.status, self.failure_count(), reading.retry_after_secs)
                .map(|delay| now.saturating_add((delay as f64 * jitter) as i64))
        };
        let all_unused: Vec<String> = reading
            .unused_groups
            .iter()
            .filter_map(|group| sanitize_text(group, 40))
            .collect();
        if self.status == UsageStatus::Ok {
            self.unused_groups = all_unused
                .iter()
                .filter_map(|group| disk_safe_text(group, 40))
                .take(MAX_WINDOWS_PER_SOURCE)
                .collect();
        }
        let mut lines = Vec::new();
        for window in &reading.windows {
            lines.extend(self.observe(window, now));
        }
        // A full network answer lists every active Claude window: one it
        // leaves out (Fable marked inactive) is gone.
        if self.status == UsageStatus::Ok
            && self.agent == UsageAgent::Claude
            && self.via != Some(UsageVia::Statusline)
        {
            self.windows
                .retain(|w| reading.windows.iter().any(|r| r.id == w.meta.id));
        }
        if self.status == UsageStatus::Ok && self.agent == UsageAgent::Agy {
            // A group reported unused leaves the meter and sidebar (§5.3).
            let unused = &all_unused;
            self.windows.retain(|w| {
                w.meta
                    .scope
                    .as_ref()
                    .is_none_or(|scope| !unused.contains(scope))
            });
        }
        lines
    }
}

fn status_name(status: UsageStatus) -> &'static str {
    match status {
        UsageStatus::Ok => "ok",
        UsageStatus::Checking => "checking",
        UsageStatus::NotSignedIn => "not_signed_in",
        UsageStatus::LoginExpired => "login_expired",
        UsageStatus::AuthRejected => "auth_rejected",
        UsageStatus::KeychainDenied => "keychain_denied",
        UsageStatus::RateLimited => "rate_limited",
        UsageStatus::Unavailable => "unavailable",
        UsageStatus::Offline => "offline",
        UsageStatus::FormatChanged => "format_changed",
        UsageStatus::NoSessions => "no_sessions",
        UsageStatus::NotInstalled => "not_installed",
        UsageStatus::SpentTokens => "spent_tokens",
        UsageStatus::Error => "error",
        UsageStatus::Unknown => "unknown",
    }
}

/// One wire source per agy group; one source otherwise.
fn source_documents(
    state: &mut SourceState,
    pace: &Pace,
    now: i64,
    zone: &dyn LocalZone,
) -> Vec<UsageSource> {
    let polled = state.polled();
    let stale_after_ms = polled.then(|| 2 * pace.ok_interval_ms(state.agent) + MINUTE_MS);
    // A failed check makes every reading stale at once (D7).
    let healthy = matches!(state.status, UsageStatus::Ok)
        || (!polled && state.status == UsageStatus::Checking);
    let clock = ForecastClock {
        now_ms: now,
        stale_after_ms: if healthy { stale_after_ms } else { Some(0) },
        zone,
    };
    let carry = if polled {
        SparkCarry::OneBucket
    } else {
        SparkCarry::Unlimited
    };
    let mut built: Vec<(Option<String>, UsageWindow, WindowForecast)> = Vec::new();
    for window in &mut state.windows {
        let Some(latest) = window.tracker.latest() else {
            continue;
        };
        let mut forecast = window.tracker.forecast(&clock, !polled);
        if window.meta.reached && now < latest.resets_at_ms {
            forecast.forecast = UsageForecast::Reached;
            forecast.hit_at_ms = None;
        }
        let bucket_ms = window.tracker.class().bucket_ms();
        built.push((
            window.meta.scope.clone(),
            UsageWindow {
                id: window.meta.id.clone(),
                label: window.meta.label.clone(),
                kind: window.meta.kind,
                window_secs: wire(window.meta.window_ms / 1000),
                used_percent: latest.used,
                resets_at_ms: wire(latest.resets_at_ms),
                observed_at_ms: wire(latest.t_ms),
                forecast: forecast.forecast,
                capped_by: None,
                own_percent_at_reset: None,
                bucket_secs: wire(bucket_ms / 1000),
                spark: window.tracker.sparkline(now, carry),
                surge: forecast.surge,
                budget_per_day: forecast.budget_per_day,
                first_day: forecast.first_day,
                even_diff: forecast.even_diff,
                panel_only: window.meta.panel_only,
            },
            forecast,
        ));
    }
    // Fable runs out no later than the all-models week (D10).
    if state.agent == UsageAgent::Claude {
        let weekly = built
            .iter()
            .find(|(_, w, _)| w.id == "wk")
            .map(|(_, _, f)| *f);
        if let (Some(weekly), Some((_, fable, own))) =
            (weekly, built.iter_mut().find(|(_, w, _)| w.id == "fable"))
        {
            let own_on_pace = match own.forecast {
                UsageForecast::OnPace { percent_at_reset } => Some(percent_at_reset),
                _ => None,
            };
            if apply_cap(own, fable.resets_at_ms as i64, &weekly, zone) {
                fable.forecast = own.forecast;
                fable.capped_by = Some("wk".to_string());
                fable.own_percent_at_reset = own_on_pace;
            }
        }
    }
    let base = UsageSource {
        detail: state.detail.clone(),
        via: state.via,
        observed_at_ms: state.observed_at_ms.map(wire),
        checked_at_ms: state.checked_at_ms.map(wire),
        next_check_at_ms: Some(wire(state.due_ms(pace).clamp(now, now + 30 * DAY_MS)))
            .filter(|_| state.status != UsageStatus::SpentTokens),
        stale_after_ms: stale_after_ms.map(wire),
        ..empty_source(state.agent, state.status)
    };
    if state.agent != UsageAgent::Agy {
        return vec![UsageSource {
            windows: built.into_iter().map(|(_, w, _)| w).collect(),
            ..base
        }];
    }
    let mut out: Vec<UsageSource> = Vec::new();
    for (scope, window, _) in built {
        match out.iter_mut().find(|s| s.scope == scope) {
            Some(source) => source.windows.push(window),
            None => out.push(UsageSource {
                scope,
                windows: vec![window],
                ..base.clone()
            }),
        }
    }
    for group in &state.unused_groups {
        if !out
            .iter()
            .any(|s| s.scope.as_deref() == Some(group.as_str()))
        {
            out.push(UsageSource {
                scope: Some(group.clone()),
                ..base.clone()
            });
        }
    }
    if out.is_empty() {
        out.push(base);
    }
    out
}

/// Keeps the document under the wire limit: sparklines go first, then
/// windows from the end (§4.1).
fn trim_to_limit(sources: &mut [UsageSource]) {
    let size = |sources: &[UsageSource]| {
        serde_json::to_string(&UsageDocument {
            revision: u64::MAX,
            server_now_ms: u64::MAX,
            state: UsageState::On,
            sources: sources.to_vec(),
        })
        .map_or(usize::MAX, |s| s.len())
    };
    let limit = DOCUMENT_MAX_BYTES - DOCUMENT_MARGIN_BYTES;
    if size(sources) <= limit {
        return;
    }
    for source in sources.iter_mut() {
        for window in &mut source.windows {
            window.spark.clear();
        }
    }
    while size(sources) > limit {
        match sources.iter_mut().rev().find(|s| !s.windows.is_empty()) {
            Some(source) => {
                source.windows.pop();
            }
            None => break,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct LatestFile {
    v: u8,
    #[serde(default)]
    sources: Vec<LatestSource>,
}

#[derive(Debug, Serialize, Deserialize)]
struct LatestSource {
    a: String,
    status: UsageStatus,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    via: Option<UsageVia>,
    #[serde(default)]
    unused: Vec<String>,
    #[serde(default)]
    checked_ms: Option<i64>,
    #[serde(default)]
    observed_ms: Option<i64>,
    #[serde(default)]
    next_ms: Option<i64>,
    #[serde(default)]
    failures: u32,
    #[serde(default)]
    windows: Vec<LatestWindow>,
}

#[derive(Debug, Serialize, Deserialize)]
struct LatestWindow {
    id: String,
    label: String,
    kind: UsageWindowKind,
    window_ms: i64,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    reached: bool,
    #[serde(default)]
    panel_only: bool,
    u: f64,
    t_ms: i64,
    r_ms: i64,
}

impl LatestSource {
    fn from_state(state: &SourceState, pace: &Pace) -> Self {
        Self {
            a: state.agent.as_str().to_string(),
            status: state.status,
            detail: state.detail.clone(),
            via: state.via,
            unused: state.unused_groups.clone(),
            checked_ms: state.checked_at_ms,
            observed_ms: state.observed_at_ms,
            next_ms: Some(state.due_ms(pace)).filter(|due| *due > i64::MIN / 2),
            failures: state.failure_count(),
            windows: state
                .windows
                .iter()
                .filter_map(|w| {
                    let latest = w.tracker.latest()?;
                    Some(LatestWindow {
                        id: w.meta.id.clone(),
                        // Disk policy applies on write too (§4.4).
                        label: disk_safe_text(&w.meta.label, 16)
                            .unwrap_or_else(|| w.meta.id.clone()),
                        kind: w.meta.kind,
                        window_ms: w.meta.window_ms,
                        scope: w.meta.scope.as_deref().and_then(|s| disk_safe_text(s, 40)),
                        reached: w.meta.reached,
                        panel_only: w.meta.panel_only,
                        u: latest.used,
                        t_ms: latest.t_ms,
                        r_ms: latest.resets_at_ms,
                    })
                })
                .collect(),
        }
    }

    /// Validates and applies a stored source; anything malformed is skipped.
    fn apply_to(self, state: &mut SourceState, now: i64, at_start: bool) {
        state.status = self.status;
        state.detail = self.detail.and_then(|d| sanitize_text(&d, 80));
        state.via = self.via;
        state.unused_groups = self
            .unused
            .iter()
            .take(MAX_WINDOWS_PER_SOURCE)
            .filter_map(|g| disk_safe_text(g, 40))
            .collect();
        state.checked_at_ms = self.checked_ms.filter(|t| *t <= now + MINUTE_MS);
        state.observed_at_ms = self.observed_ms.filter(|t| *t <= now + MINUTE_MS);
        if !at_start {
            // A follower advertises the holder's next check (and never polls).
            state.forced = false;
            state.fixed_due_ms = if self.status == UsageStatus::SpentTokens {
                Some(NEVER_MS)
            } else {
                self.next_ms
            };
        }
        if at_start {
            state.failures = [0; 2];
            if let Some(family) = failure_family(self.status) {
                state.failures[family] = self.failures.min(16);
            }
            state.fixed_due_ms = None;
            if self.status == UsageStatus::SpentTokens {
                // Only a config reload lifts the latch (§8).
                state.forced = false;
                state.fixed_due_ms = Some(NEVER_MS);
            }
            // Keep a stored wait so a restart does not poll at once, but
            // never longer than the longest backoff.
            match self.next_ms {
                _ if self.status == UsageStatus::SpentTokens => {}
                Some(next) if next > now => {
                    state.forced = false;
                    if self.status != UsageStatus::Ok || state.agent == UsageAgent::Codex {
                        state.fixed_due_ms = Some(next.min(now + HOUR_MS));
                    }
                }
                _ => state.forced = true,
            }
        }
        let stored: Vec<String> = self.windows.iter().map(|w| w.id.clone()).collect();
        state.windows.retain(|w| stored.contains(&w.meta.id));
        for window in self.windows.into_iter().take(MAX_WINDOWS_PER_SOURCE) {
            if !is_valid_window_id(&window.id)
                || !window.u.is_finite()
                || window.window_ms <= 0
                || window.t_ms > now + MINUTE_MS
            {
                continue;
            }
            let meta = WindowReading {
                label: disk_safe_text(&window.label, 16).unwrap_or_else(|| window.id.clone()),
                id: window.id,
                kind: window.kind,
                window_ms: window.window_ms,
                reading: Reading {
                    t_ms: window.t_ms,
                    used: window.u.clamp(0.0, 100.0),
                    resets_at_ms: window.r_ms,
                },
                reached: window.reached,
                panel_only: window.panel_only,
                scope: window.scope.and_then(|s| disk_safe_text(&s, 40)),
            };
            state.observe_published(&meta);
        }
    }
}

/// Display text that may reach `latest.json`: sanitized, and never anything
/// shaped like an email address or a path (§4.4).
fn disk_safe_text(text: &str, max_chars: usize) -> Option<String> {
    sanitize_text(text, max_chars)
        .filter(|t| !t.contains(['@', '/', '\\']) && !looks_like_identifier(t))
}

/// An account or key id: a run of 8+ hex characters that has a digit (a
/// UUID part), or 6+ digits.
fn looks_like_identifier(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_hexdigit())
        .any(|run| run.len() >= 8 && run.chars().any(|c| c.is_ascii_digit()))
        || text
            .split(|c: char| !c.is_ascii_digit())
            .any(|run| run.len() >= 6)
}

#[cfg(test)]
pub(crate) mod tests;
