//! System meter sampling worker (spec 0.3.5 §4).
//!
//! One thread per server, started only while `[system] enabled = true`. It
//! samples only while someone is interested: a subscribed shell client, or an
//! API call in the last [`API_INTEREST`]. Pane rows are read only while a
//! client has the panel open or an API caller asked for detail. The newest
//! report replaces the old one and the server is told only when a rounded
//! figure changed, so an idle meter costs one wake per interval and no repaint.
//!
//! The readers are a seam: production uses `super::host::PlatformReaders`;
//! tests drive the worker with fakes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::gpu::GpuPoll;
use super::model::{HostStats, HostStatsReport, PaneStats, ServerStats};

/// How long one `host.stats` call keeps the meter sampling.
pub const API_INTEREST: Duration = Duration::from_secs(30);
/// Seconds between GPU probes (spec §4).
pub const GPU_INTERVAL: Duration = Duration::from_secs(15);
/// How soon to look again while a GPU probe is still running.
const GPU_PENDING_POLL: Duration = Duration::from_millis(200);

/// The `[system]` settings the worker runs with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemSettings {
    pub interval: Duration,
    pub gpu_interval: Duration,
}

impl SystemSettings {
    /// `None` while the meter is off: no worker runs.
    pub fn from_config(config: &crate::config::SystemConfig) -> Option<Self> {
        config.enabled.then(|| Self {
            interval: Duration::from_secs(config.effective_interval_secs()),
            gpu_interval: GPU_INTERVAL,
        })
    }
}

/// One whole-machine CPU and RAM reading.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostReading {
    /// Absent until the reader has two observations.
    pub cpu_percent: Option<f32>,
    pub ram_used_bytes: Option<u64>,
    pub ram_total_bytes: Option<u64>,
}

/// A pane whose processes are summed: its public id and root process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneRoot {
    pub pane_id: String,
    pub pid: Option<u32>,
}

/// One pane scan: a row per pane and the Kelpie server's own row.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PaneReading {
    pub panes: Vec<PaneStats>,
    pub server: Option<ServerStats>,
}

/// Where the figures come from. Every call runs on the worker thread.
pub trait Readers: Send {
    /// `interval` is the sampling interval in effect: a reader treats a gap
    /// of more than three intervals as a break in its CPU baseline.
    fn host(&mut self, interval: Duration) -> HostReading;
    /// Never blocks on the probe: [`GpuPoll::Pending`] while it runs.
    /// `interval` is the GPU interval, the base of the failure backoff.
    fn gpus(&mut self, interval: Duration) -> GpuPoll;
    /// `interval` as for [`Readers::host`], for the per-process CPU baseline.
    fn panes(&mut self, roots: &[PaneRoot], interval: Duration) -> PaneReading;
}

/// Tells the server a new report is ready; false when the event could not be
/// queued (the worker tries again on its next wake).
pub type Notify = Box<dyn Fn() -> bool + Send>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct Control {
    stop: bool,
    settings: Option<SystemSettings>,
    /// Shell connections with summary or detail interest.
    subscribers: usize,
    /// Shell connections with the panel open.
    detail_subscribers: usize,
    api_summary_until: Option<Instant>,
    api_detail_until: Option<Instant>,
    panes: Arc<Vec<PaneRoot>>,
    /// The pane list changed since the worker last looked: scan it at once,
    /// so a first detail request never waits a whole interval on stale roots.
    panes_changed: bool,
    /// Set by every poke so a change between sampling and waiting is not lost.
    dirty: bool,
}

impl Control {
    fn wants(&self, now: Instant) -> (bool, bool) {
        let live = |until: Option<Instant>| until.is_some_and(|until| until > now);
        let detail = self.detail_subscribers > 0 || live(self.api_detail_until);
        let summary = detail || self.subscribers > 0 || live(self.api_summary_until);
        (summary, detail)
    }

    /// Earliest API interest expiry still ahead, so the worker wakes to stop.
    fn next_expiry(&self, now: Instant) -> Option<Instant> {
        [self.api_summary_until, self.api_detail_until]
            .into_iter()
            .flatten()
            .filter(|until| *until > now)
            .min()
    }
}

pub(super) struct Shared {
    report: Mutex<Arc<HostStatsReport>>,
    control: Mutex<Control>,
    wake: Condvar,
    /// Pane rows are wanted; the server keeps the pane roots current only
    /// while this is set.
    detail_wanted: AtomicBool,
}

impl Shared {
    fn poke(&self, change: impl FnOnce(&mut Control)) {
        let mut control = lock(&self.control);
        change(&mut control);
        control.dirty = true;
        drop(control);
        self.wake.notify_all();
    }

    pub(super) fn report(&self) -> Arc<HostStatsReport> {
        lock(&self.report).clone()
    }

    /// An API call: keeps sampling for [`API_INTEREST`], with pane rows when
    /// `detail` is set.
    pub(super) fn note_api_call(&self, detail: bool, now: Instant) {
        let until = now + API_INTEREST;
        // Concurrent callers: the latest deadline wins whatever the order.
        let later = |current: Option<Instant>| Some(current.map_or(until, |c| c.max(until)));
        self.poke(|control| {
            control.api_summary_until = later(control.api_summary_until);
            if detail {
                control.api_detail_until = later(control.api_detail_until);
            }
        });
    }
}

/// Handle to the worker thread; dropping it stops the worker.
pub struct SystemStatsWorker {
    shared: Arc<Shared>,
    settings: SystemSettings,
    /// When the server last walked its panes for this worker.
    roots_walked_at: Mutex<Option<Instant>>,
}

impl std::fmt::Debug for SystemStatsWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemStatsWorker")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

impl SystemStatsWorker {
    pub fn start(
        settings: SystemSettings,
        readers: Box<dyn Readers>,
        notify: Notify,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            report: Mutex::new(Arc::new(HostStatsReport {
                enabled: true,
                ..HostStatsReport::disabled()
            })),
            control: Mutex::new(Control::default()),
            wake: Condvar::new(),
            detail_wanted: AtomicBool::new(false),
        });
        let thread_shared = shared.clone();
        let mut worker = Worker::new(settings.clone(), readers);
        std::thread::Builder::new()
            .name("kelpie-system-stats".into())
            .spawn(move || worker.run(&thread_shared, &notify))?;
        Ok(Self {
            shared,
            settings,
            roots_walked_at: Mutex::new(None),
        })
    }

    pub(super) fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    pub fn report(&self) -> Arc<HostStatsReport> {
        self.shared.report()
    }

    /// Shell connections with summary interest, and how many of them also
    /// want pane rows.
    pub fn set_subscribers(&self, subscribers: usize, detail: usize) {
        let control = lock(&self.shared.control);
        let unchanged = control.subscribers == subscribers && control.detail_subscribers == detail;
        drop(control);
        if !unchanged {
            self.shared.poke(|control| {
                control.subscribers = subscribers;
                control.detail_subscribers = detail;
            });
            // Lowered at once so the server stops walking panes; raising is
            // the worker's job, which also tells the server.
            if !lock(&self.shared.control).wants(Instant::now()).1 {
                self.shared.detail_wanted.store(false, Ordering::Release);
            }
        }
    }

    /// Identifies the worker behind this handle.
    #[cfg(test)]
    pub(crate) fn identity(&self) -> *const () {
        Arc::as_ptr(&self.shared).cast()
    }

    #[cfg(test)]
    pub(crate) fn subscriber_counts(&self) -> (usize, usize) {
        let control = lock(&self.shared.control);
        (control.subscribers, control.detail_subscribers)
    }

    /// Pane rows are wanted, by a panel or a recent API detail call.
    pub fn detail_wanted(&self) -> bool {
        self.shared.detail_wanted.load(Ordering::Acquire)
    }

    /// Whether the server should walk its panes now: always when `force`d,
    /// else at most once per `gap`. Records the walk when it says yes.
    pub fn roots_walk_due(&self, now: Instant, gap: Duration, force: bool) -> bool {
        let mut walked_at = lock(&self.roots_walked_at);
        if !force && walked_at.is_some_and(|at| now.saturating_duration_since(at) < gap) {
            return false;
        }
        *walked_at = Some(now);
        true
    }

    /// The panes to scan. Wakes the worker only on a change.
    pub fn set_panes(&self, panes: Vec<PaneRoot>) {
        if *lock(&self.shared.control).panes == panes {
            return;
        }
        let panes = Arc::new(panes);
        self.shared.poke(|control| {
            control.panes = panes;
            control.panes_changed = true;
        });
    }

    /// A config reload with the meter still on.
    pub fn reload(&mut self, settings: SystemSettings) {
        if self.settings == settings {
            return;
        }
        self.settings = settings.clone();
        self.shared
            .poke(|control| control.settings = Some(settings));
    }
}

impl Drop for SystemStatsWorker {
    /// Stops the worker without waiting; a reading in flight is discarded.
    fn drop(&mut self) {
        super::unregister(&self.shared);
        self.shared.poke(|control| control.stop = true);
    }
}

/// The figures that decide whether a report is news: rounded as the meter
/// and panel show them, so jitter below display precision wakes nobody.
/// GPU index, busy %, memory used and total in MiB.
type VisibleGpu = (u32, Option<i32>, Option<u64>, Option<u64>);
/// Pane id, CPU in tenths of a percent, RSS in MiB, processes, partial.
type VisiblePane = (String, Option<i32>, Option<u64>, u32, bool);

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Visible {
    /// A first sample is news even when every figure in it is unknown.
    sampled: bool,
    cpu: Option<i32>,
    ram_used_mib: Option<u64>,
    ram_total_mib: Option<u64>,
    /// The tab bar shows a rounded percentage, which can tip over while the
    /// MiB figure stays put.
    ram_percent: Option<u64>,
    interval_ms: u64,
    gpus: Vec<VisibleGpu>,
    server: Option<(Option<i32>, Option<u64>)>,
    panes: Vec<VisiblePane>,
}

fn whole(percent: Option<f32>) -> Option<i32> {
    percent.map(|value| value.round() as i32)
}

/// Pane and server CPU share, in tenths: one busy core of 32 is about 3%.
fn tenths(percent: Option<f32>) -> Option<i32> {
    percent.map(|value| (value * 10.0).round() as i32)
}

fn mib(bytes: Option<u64>) -> Option<u64> {
    bytes.map(|bytes| (bytes + (1 << 19)) >> 20)
}

impl Visible {
    fn of(report: &HostStatsReport) -> Self {
        let host = report.host.as_ref();
        Self {
            sampled: host.is_some(),
            cpu: host.and_then(|host| whole(host.cpu_percent)),
            ram_used_mib: host.and_then(|host| mib(host.ram_used_bytes)),
            ram_total_mib: host.and_then(|host| mib(host.ram_total_bytes)),
            ram_percent: host.and_then(|host| {
                let (used, total) = (host.ram_used_bytes?, host.ram_total_bytes?);
                (total > 0).then(|| {
                    ((u128::from(used) * 100 + u128::from(total) / 2) / u128::from(total)) as u64
                })
            }),
            interval_ms: host.map_or(0, |host| host.interval_ms),
            gpus: host
                .map(|host| {
                    host.gpus
                        .iter()
                        .map(|gpu| {
                            (
                                gpu.index,
                                whole(gpu.utilization_percent),
                                mib(gpu.memory_used_bytes),
                                mib(gpu.memory_total_bytes),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default(),
            server: report
                .server
                .as_ref()
                .map(|server| (tenths(server.cpu_percent), mib(server.rss_bytes))),
            panes: report
                .panes
                .iter()
                .map(|pane| {
                    (
                        pane.pane_id.clone(),
                        tenths(pane.cpu_percent),
                        mib(pane.rss_bytes),
                        pane.processes,
                        pane.partial,
                    )
                })
                .collect(),
        }
    }
}

fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

struct Worker {
    settings: SystemSettings,
    readers: Box<dyn Readers>,
    report: HostStatsReport,
    next_host: Option<Instant>,
    next_gpu: Option<Instant>,
    next_panes: Option<Instant>,
    published: Visible,
    notify_pending: bool,
}

impl Worker {
    fn new(settings: SystemSettings, readers: Box<dyn Readers>) -> Self {
        Self {
            settings,
            readers,
            report: HostStatsReport {
                enabled: true,
                ..HostStatsReport::disabled()
            },
            next_host: None,
            next_gpu: None,
            next_panes: None,
            published: Visible::default(),
            notify_pending: false,
        }
    }

    fn run(&mut self, shared: &Shared, notify: &Notify) {
        loop {
            let now = Instant::now();
            let (summary, detail, panes, expiry) = {
                let mut control = lock(&shared.control);
                if control.stop {
                    return;
                }
                control.dirty = false;
                if let Some(settings) = control.settings.take() {
                    self.settings = settings;
                    // The new interval applies from the next sample on.
                    self.next_host = None;
                    self.next_panes = None;
                }
                if std::mem::take(&mut control.panes_changed) {
                    self.next_panes = None;
                }
                let (summary, detail) = control.wants(now);
                (
                    summary,
                    detail,
                    control.panes.clone(),
                    control.next_expiry(now),
                )
            };
            if shared.detail_wanted.swap(detail, Ordering::AcqRel) != detail && detail {
                // The server keeps pane roots current only while detail is
                // wanted; an API detail call has to tell it.
                self.notify_pending = true;
            }
            let Some(touched) = self.sample(shared, now, summary, detail, &panes) else {
                return;
            };
            if !self.publish(shared, notify, touched) {
                return;
            }

            let control = lock(&shared.control);
            if control.stop || control.dirty {
                continue;
            }
            let due = [
                summary.then_some(self.next_host).flatten(),
                summary.then_some(self.next_gpu).flatten(),
                detail.then_some(self.next_panes).flatten(),
                expiry,
            ]
            .into_iter()
            .flatten()
            .min();
            let notify_retry = self.notify_pending.then(|| Duration::from_millis(250));
            let wait = match (due, notify_retry) {
                (Some(due), retry) => {
                    let until = due.saturating_duration_since(Instant::now());
                    retry.map_or(until, |retry| until.min(retry))
                }
                (None, Some(retry)) => retry,
                // Nothing wanted: sleep until a subscriber or call pokes.
                (None, None) => {
                    let _guard = shared
                        .wake
                        .wait_while(control, |control| !control.stop && !control.dirty)
                        .unwrap_or_else(PoisonError::into_inner);
                    continue;
                }
            };
            let _ = shared
                .wake
                .wait_timeout(control, wait.max(Duration::from_millis(1)))
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Takes the readings that are due. `None` when the worker was stopped
    /// while a reader ran: that reading is dropped unseen. Otherwise whether
    /// the report changed at all. Demand is checked again before each reader,
    /// so a panel closed during a slow reading starts no pane scan.
    fn sample(
        &mut self,
        shared: &Shared,
        now: Instant,
        summary: bool,
        detail: bool,
        panes: &[PaneRoot],
    ) -> Option<bool> {
        // (summary, detail) wanted right now; `None` once stopped.
        let current = || {
            let control = lock(&shared.control);
            (!control.stop).then(|| control.wants(Instant::now()))
        };
        let mut touched = false;
        if !summary {
            // Nobody looks: the next interest samples at once. GPU rows are
            // dropped so a later host sample never restamps them; the GPU
            // provider keeps its own probe schedule meanwhile.
            self.next_host = None;
            self.next_gpu = None;
            if let Some(host) = self.report.host.as_mut() {
                host.gpus.clear();
            }
        }
        if !detail {
            self.next_panes = None;
            if !self.report.panes.is_empty() || self.report.server.is_some() {
                touched = true;
            }
            self.report.panes.clear();
            self.report.server = None;
            self.report.panes_sampled_at_ms = None;
        }
        if summary && self.next_host.is_none_or(|due| due <= now) {
            let reading = self.readers.host(self.settings.interval);
            current()?;
            let gpus = self
                .report
                .host
                .as_ref()
                .map(|host| host.gpus.clone())
                .unwrap_or_default();
            self.report.host = Some(HostStats {
                cpu_percent: reading.cpu_percent,
                ram_used_bytes: reading.ram_used_bytes,
                ram_total_bytes: reading.ram_total_bytes,
                gpus,
                sampled_at_ms: epoch_ms(),
                interval_ms: u64::try_from(self.settings.interval.as_millis()).unwrap_or(u64::MAX),
            });
            self.next_host = Some(now + self.settings.interval);
            touched = true;
        }
        if summary && self.next_gpu.is_none_or(|due| due <= now) && current()?.0 {
            match self.readers.gpus(self.settings.gpu_interval) {
                // The probe runs on its own thread; CPU and RAM go on.
                GpuPoll::Pending => self.next_gpu = Some(now + GPU_PENDING_POLL),
                GpuPoll::Done(gpus) => {
                    current()?;
                    if let Some(host) = self.report.host.as_mut() {
                        host.gpus = gpus.unwrap_or_default();
                    }
                    self.next_gpu = Some(now + self.settings.gpu_interval);
                    touched = true;
                }
            }
        }
        if detail && self.next_panes.is_none_or(|due| due <= now) && current()?.1 {
            let reading = self.readers.panes(panes, self.settings.interval);
            current()?;
            self.report.panes = reading.panes;
            self.report.server = reading.server;
            self.report.panes_sampled_at_ms = Some(epoch_ms());
            self.next_panes = Some(now + self.settings.interval);
            touched = true;
        }
        Some(touched)
    }

    /// Replaces the cached report when a reading `touched` it, and tells the
    /// server about a visible change. Runs under the control lock, so once a
    /// stop is recorded (the handle was dropped) nothing more is published.
    /// False when stopped.
    fn publish(&mut self, shared: &Shared, notify: &Notify, touched: bool) -> bool {
        let control = lock(&shared.control);
        if control.stop {
            return false;
        }
        if touched {
            let mut report = self.report.clone();
            report.normalize();
            let visible = Visible::of(&report);
            // The cached report always carries the newest timestamps; only a
            // visible change is news for subscribers.
            *lock(&shared.report) = Arc::new(report);
            if visible != self.published {
                self.published = visible;
                self.notify_pending = true;
            }
        }
        if self.notify_pending {
            // try_send: never blocks while holding the lock.
            self.notify_pending = !notify();
        }
        drop(control);
        true
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::model::GpuStat;
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    /// Readers that count calls and return what the test set.
    #[derive(Clone, Default)]
    pub(crate) struct FakeReaders {
        pub host_calls: Arc<AtomicUsize>,
        pub gpu_calls: Arc<AtomicUsize>,
        pub pane_calls: Arc<AtomicUsize>,
        pub host: Arc<Mutex<HostReading>>,
        pub gpus: Arc<Mutex<Option<Vec<GpuStat>>>>,
        /// While set, `gpus()` answers that the probe is still running.
        pub gpu_pending: Arc<AtomicBool>,
        pub roots_seen: Arc<Mutex<Vec<Vec<PaneRoot>>>>,
        /// When set, `host()` blocks until the test sends on it.
        pub host_gate: Arc<Mutex<Option<mpsc::Receiver<()>>>>,
        /// Signals that `host()` was entered.
        pub host_entered: Arc<Mutex<Option<mpsc::Sender<()>>>>,
    }

    impl FakeReaders {
        pub(crate) fn counts(&self) -> (usize, usize, usize) {
            (
                self.host_calls.load(Ordering::SeqCst),
                self.gpu_calls.load(Ordering::SeqCst),
                self.pane_calls.load(Ordering::SeqCst),
            )
        }

        pub(crate) fn set_cpu(&self, cpu: f32) {
            lock(&self.host).cpu_percent = Some(cpu);
        }
    }

    impl Readers for FakeReaders {
        fn host(&mut self, _interval: Duration) -> HostReading {
            self.host_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(entered) = lock(&self.host_entered).as_ref() {
                let _ = entered.send(());
            }
            let gate = lock(&self.host_gate).take();
            if let Some(gate) = gate {
                let _ = gate.recv();
            }
            lock(&self.host).clone()
        }

        fn gpus(&mut self, _interval: Duration) -> GpuPoll {
            self.gpu_calls.fetch_add(1, Ordering::SeqCst);
            if self.gpu_pending.load(Ordering::SeqCst) {
                return GpuPoll::Pending;
            }
            GpuPoll::Done(lock(&self.gpus).clone())
        }

        fn panes(&mut self, roots: &[PaneRoot], _interval: Duration) -> PaneReading {
            self.pane_calls.fetch_add(1, Ordering::SeqCst);
            lock(&self.roots_seen).push(roots.to_vec());
            PaneReading {
                panes: roots
                    .iter()
                    .map(|root| PaneStats {
                        pane_id: root.pane_id.clone(),
                        cpu_percent: Some(1.0),
                        rss_bytes: Some(1 << 20),
                        processes: 1,
                        partial: false,
                    })
                    .collect(),
                server: Some(ServerStats {
                    cpu_percent: Some(0.5),
                    rss_bytes: Some(8 << 20),
                }),
            }
        }
    }

    pub(crate) fn fast_settings() -> SystemSettings {
        SystemSettings {
            interval: Duration::from_millis(40),
            gpu_interval: Duration::from_millis(200),
        }
    }

    /// A notify that counts calls.
    pub(crate) fn counting_notify() -> (Notify, Arc<AtomicUsize>) {
        let count = Arc::new(AtomicUsize::new(0));
        let inner = count.clone();
        (
            Box::new(move || {
                inner.fetch_add(1, Ordering::SeqCst);
                true
            }),
            count,
        )
    }

    pub(crate) fn wait_until(what: &str, mut check: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if check() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for {what}");
    }

    fn start(fake: &FakeReaders) -> (SystemStatsWorker, Arc<AtomicUsize>) {
        let (notify, count) = counting_notify();
        let worker =
            SystemStatsWorker::start(fast_settings(), Box::new(fake.clone()), notify).unwrap();
        (worker, count)
    }

    fn roots(ids: &[&str]) -> Vec<PaneRoot> {
        ids.iter()
            .enumerate()
            .map(|(index, id)| PaneRoot {
                pane_id: (*id).into(),
                pid: Some(100 + index as u32),
            })
            .collect()
    }

    #[test]
    fn settings_follow_the_config() {
        let mut config = crate::config::SystemConfig::default();
        assert_eq!(SystemSettings::from_config(&config), None);
        config.enabled = true;
        config.interval_secs = 90;
        let settings = SystemSettings::from_config(&config).unwrap();
        assert_eq!(settings.interval, Duration::from_secs(60));
        assert_eq!(settings.gpu_interval, GPU_INTERVAL);
    }

    #[test]
    fn no_interest_means_no_reading() {
        let fake = FakeReaders::default();
        let (worker, notified) = start(&fake);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(fake.counts(), (0, 0, 0));
        assert_eq!(notified.load(Ordering::SeqCst), 0);
        let report = worker.report();
        assert!(report.enabled);
        assert!(report.host.is_none());
    }

    #[test]
    fn a_subscriber_starts_summary_sampling_and_its_exit_stops_it() {
        let fake = FakeReaders::default();
        fake.set_cpu(12.0);
        let (worker, notified) = start(&fake);
        worker.set_subscribers(1, 0);
        wait_until("first reading", || {
            worker
                .report()
                .host
                .as_ref()
                .is_some_and(|host| host.cpu_percent == Some(12.0))
        });
        wait_until("repeat readings", || fake.counts().0 >= 3);
        assert!(fake.counts().1 >= 1, "gpu probed with the summary");
        assert_eq!(fake.counts().2, 0, "no pane scan without detail");
        assert_eq!(
            notified.load(Ordering::SeqCst),
            1,
            "unchanged figures are not news"
        );

        worker.set_subscribers(0, 0);
        std::thread::sleep(Duration::from_millis(60));
        let stopped = fake.counts();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(fake.counts(), stopped, "no reading after the last close");
    }

    #[test]
    fn a_running_gpu_probe_does_not_hold_cpu_and_ram() {
        let fake = FakeReaders::default();
        fake.set_cpu(7.0);
        fake.gpu_pending.store(true, Ordering::SeqCst);
        *lock(&fake.gpus) = Some(vec![GpuStat {
            index: 0,
            utilization_percent: Some(42.0),
            ..GpuStat::default()
        }]);
        // A GPU interval far above the pending re-poll, so collecting a
        // finished probe cannot be waiting on the interval.
        let mut settings = fast_settings();
        settings.gpu_interval = Duration::from_secs(60);
        let (notify, _notified) = counting_notify();
        let worker = SystemStatsWorker::start(settings, Box::new(fake.clone()), notify).unwrap();
        worker.set_subscribers(1, 0);
        wait_until("host readings while the probe runs", || {
            fake.counts().0 >= 4 && fake.counts().1 >= 2
        });
        let report = worker.report();
        assert!(report.host.as_ref().unwrap().gpus.is_empty());
        assert!(
            fake.counts().1 <= fake.counts().0 * 2,
            "pending polls are spaced, not a busy loop"
        );

        fake.gpu_pending.store(false, Ordering::SeqCst);
        wait_until("gpu rows once the probe ends", || {
            worker
                .report()
                .host
                .as_ref()
                .is_some_and(|host| host.gpus.len() == 1)
        });
    }

    #[test]
    fn only_rounded_changes_notify() {
        let fake = FakeReaders::default();
        fake.set_cpu(10.0);
        let (worker, notified) = start(&fake);
        worker.set_subscribers(1, 0);
        wait_until("first notify", || notified.load(Ordering::SeqCst) == 1);
        fake.set_cpu(10.3);
        let calls = fake.counts().0;
        wait_until("more readings", || fake.counts().0 >= calls + 3);
        assert_eq!(notified.load(Ordering::SeqCst), 1);
        fake.set_cpu(11.0);
        wait_until("second notify", || notified.load(Ordering::SeqCst) == 2);
    }

    #[test]
    fn detail_scans_the_given_panes_and_drops_rows_when_closed() {
        let fake = FakeReaders::default();
        let (worker, _notified) = start(&fake);
        worker.set_panes(roots(&["w1-1", "w1-2"]));
        worker.set_subscribers(1, 1);
        wait_until("pane rows", || worker.report().panes.len() == 2);
        assert!(worker.detail_wanted());
        assert!(worker.report().server.is_some());
        assert_eq!(lock(&fake.roots_seen)[0], roots(&["w1-1", "w1-2"]));

        worker.set_subscribers(1, 0);
        wait_until("rows dropped", || worker.report().panes.is_empty());
        assert!(!worker.detail_wanted());
        assert!(worker.report().server.is_none());
        std::thread::sleep(Duration::from_millis(60));
        let scans = fake.counts().2;
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            fake.counts().2,
            scans,
            "no pane scan after the panel closed"
        );
        assert!(fake.counts().0 > 0, "the summary keeps going");
    }

    #[test]
    fn an_unchanged_pane_list_is_kept() {
        let fake = FakeReaders::default();
        let (worker, _notified) = start(&fake);
        worker.set_panes(roots(&["a"]));
        let first = lock(&worker.shared.control).panes.clone();
        worker.set_panes(roots(&["a"]));
        assert!(Arc::ptr_eq(&first, &lock(&worker.shared.control).panes));
        worker.set_panes(roots(&["a", "b"]));
        assert_eq!(lock(&worker.shared.control).panes.len(), 2);
    }

    #[test]
    fn an_api_call_samples_for_a_while_then_stops() {
        let fake = FakeReaders::default();
        let (worker, notified) = start(&fake);
        let shared = worker.shared().clone();
        // Expires shortly after the call: some readings, then nothing.
        let past = Instant::now() - API_INTEREST + Duration::from_millis(300);
        shared.note_api_call(true, past);
        wait_until("api reading", || {
            fake.counts().0 >= 1 && fake.counts().2 >= 1
        });
        assert!(
            notified.load(Ordering::SeqCst) >= 1,
            "detail wanted tells the server"
        );
        wait_until("interest expired", || !worker.detail_wanted());
        std::thread::sleep(Duration::from_millis(60));
        let settled = fake.counts();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(fake.counts(), settled, "interest expired");
        assert!(!worker.detail_wanted());
    }

    #[test]
    fn a_reading_in_flight_at_stop_is_dropped() {
        let fake = FakeReaders::default();
        fake.set_cpu(55.0);
        let (gate_tx, gate_rx) = mpsc::channel();
        let (entered_tx, entered_rx) = mpsc::channel();
        *lock(&fake.host_gate) = Some(gate_rx);
        *lock(&fake.host_entered) = Some(entered_tx);
        let (worker, notified) = start(&fake);
        let shared = worker.shared().clone();
        worker.set_subscribers(1, 0);
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reader entered");
        drop(worker);
        gate_tx.send(()).unwrap();
        // The thread's own handle goes when it exits.
        wait_until("worker exit", || Arc::strong_count(&shared) == 1);
        assert_eq!(notified.load(Ordering::SeqCst), 0);
        assert!(shared.report().host.is_none());
        assert_eq!(fake.counts().0, 1);
    }

    #[test]
    fn a_first_detail_call_scans_the_roots_that_arrive_after_it() {
        // Production order: the API asks for detail before the server has
        // sent any roots; the roots must not wait for the next interval.
        let fake = FakeReaders::default();
        let (notify, notified) = counting_notify();
        let mut slow = fast_settings();
        slow.interval = Duration::from_secs(60);
        let worker = SystemStatsWorker::start(slow, Box::new(fake.clone()), notify).unwrap();
        worker.shared().note_api_call(true, Instant::now());
        wait_until("empty first scan", || fake.counts().2 == 1);
        wait_until("server told", || notified.load(Ordering::SeqCst) >= 1);
        assert!(lock(&fake.roots_seen)[0].is_empty());
        worker.set_panes(roots(&["w1-1"]));
        wait_until("roots scanned", || worker.report().panes.len() == 1);
        assert_eq!(fake.counts().2, 2);
    }

    #[test]
    fn closing_the_panel_during_a_slow_reading_starts_no_pane_scan() {
        let fake = FakeReaders::default();
        let (gate_tx, gate_rx) = mpsc::channel();
        let (entered_tx, entered_rx) = mpsc::channel();
        *lock(&fake.host_gate) = Some(gate_rx);
        *lock(&fake.host_entered) = Some(entered_tx);
        let (worker, _notified) = start(&fake);
        worker.set_subscribers(1, 1);
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reader entered");
        worker.set_subscribers(1, 0);
        assert!(!worker.detail_wanted(), "lowered at once for the server");
        gate_tx.send(()).unwrap();
        wait_until("next readings", || fake.counts().0 >= 3);
        assert_eq!(fake.counts().2, 0);
    }

    #[test]
    fn interval_and_ram_percent_changes_are_news() {
        let fake = FakeReaders::default();
        {
            let mut host = lock(&fake.host);
            host.ram_total_bytes = Some(8 << 30);
            // 4055.0 MiB of 8 GiB: 49.5%, rounds to 50 only past it.
            host.ram_used_bytes = Some(4055 << 20);
        }
        let (mut worker, notified) = start(&fake);
        worker.set_subscribers(1, 0);
        wait_until("first notify", || notified.load(Ordering::SeqCst) == 1);
        lock(&fake.host).ram_used_bytes = Some((4055 << 20) + (1 << 17));
        wait_until("percent tipped", || notified.load(Ordering::SeqCst) == 2);
        let mut slower = fast_settings();
        slower.interval = Duration::from_millis(80);
        worker.reload(slower);
        wait_until("interval change", || notified.load(Ordering::SeqCst) == 3);
    }

    #[test]
    fn reload_applies_the_new_interval() {
        let fake = FakeReaders::default();
        let (mut worker, _notified) = start(&fake);
        let mut slow = fast_settings();
        slow.interval = Duration::from_secs(60);
        slow.gpu_interval = Duration::from_secs(60);
        worker.reload(slow);
        worker.set_subscribers(1, 0);
        wait_until("first reading", || fake.counts().0 == 1);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(fake.counts().0, 1);
        assert_eq!(worker.report().host.as_ref().unwrap().interval_ms, 60_000);
        worker.reload(fast_settings());
        wait_until("faster readings", || fake.counts().0 >= 3);
    }

    #[test]
    fn a_failed_notify_is_retried() {
        let fake = FakeReaders::default();
        let attempts = Arc::new(AtomicUsize::new(0));
        let inner = attempts.clone();
        let notify: Notify = Box::new(move || inner.fetch_add(1, Ordering::SeqCst) >= 1);
        let mut slow = fast_settings();
        slow.interval = Duration::from_secs(60);
        slow.gpu_interval = Duration::from_secs(60);
        let worker = SystemStatsWorker::start(slow, Box::new(fake.clone()), notify).unwrap();
        worker.set_subscribers(1, 0);
        wait_until("retried notify", || attempts.load(Ordering::SeqCst) == 2);
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(fake.counts().0, 1);
    }

    #[test]
    fn visible_rounding() {
        assert_eq!(whole(Some(10.49)), Some(10));
        assert_eq!(tenths(Some(0.04)), Some(0));
        assert_eq!(mib(Some((1 << 20) - 1)), Some(1));
        assert_eq!(mib(Some(1 << 19)), Some(1));
        assert_eq!(mib(Some((1 << 19) - 1)), Some(0));
    }
}
