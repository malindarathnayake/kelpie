//! System meter sampling worker (spec 0.3.5 §4).
//!
//! One thread per server, started only while `[system] enabled = true`. It
//! samples only while someone is interested: a subscribed shell client, or an
//! API call in the last [`API_INTEREST`]. Pane rows are read only while a
//! client has the panel open or an API caller asked for detail. The newest
//! report replaces the old one and the server is told only when a rounded
//! figure changed, so an idle meter costs one wake per interval and no repaint.
//!
//! The owner-private public IP rides the same thread but never the report:
//! it is looked up only while `[system] public_ip` is on and a shell
//! subscribed to it, kept in its own slot, and announced through its own
//! notify (spec 0.3.5 §3).
//!
//! The readers are a seam: production uses `super::host::PlatformReaders`;
//! tests drive the worker with fakes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::gpu::GpuPoll;
use super::model::{HostStats, HostStatsReport, PaneStats, ServerStats};
use super::public_ip::{IpPoll, IpReading, IP_INTERVAL, PENDING_POLL as IP_PENDING_POLL};
use crate::protocol::system_stats::SystemIpDocument;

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
    /// `[system] public_ip` with the meter on.
    pub public_ip: bool,
    /// How long a public IP lookup is kept.
    pub ip_interval: Duration,
}

impl SystemSettings {
    /// `None` while the meter is off: no worker runs.
    pub fn from_config(config: &crate::config::SystemConfig) -> Option<Self> {
        config.enabled.then(|| Self {
            interval: Duration::from_secs(config.effective_interval_secs()),
            gpu_interval: GPU_INTERVAL,
            public_ip: config.public_ip_active(),
            ip_interval: IP_INTERVAL,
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
    /// Never blocks on the lookup: [`IpPoll::Pending`] while it runs.
    /// `interval` is how long a success is kept.
    fn public_ip(&mut self, now: Instant, interval: Duration) -> IpPoll;
    /// The owner turned the address off: drop it and any lookup in flight.
    fn forget_public_ip(&mut self);
    /// The gate an opt-out closes before the worker hears of it.
    fn share_ip_gate(&mut self, _gate: super::public_ip::IpGate) {}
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
    /// Shell connections subscribed to the public IP.
    ip_subscribers: usize,
    /// `[system] public_ip` as last set from the server thread. The IP slot
    /// accepts a reading only while this is set, so an opt-out is final even
    /// against a lookup that finishes after it.
    public_ip: bool,
    /// Bumped by every opt-out, so the worker forgets the lookup even when
    /// the owner opts back in before it looks.
    ip_epoch: u64,
}

impl Control {
    fn wants_ip(&self) -> bool {
        self.public_ip && self.ip_subscribers > 0
    }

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

/// The public IP slot: kept apart from the report, which the JSON API serves.
#[derive(Debug, Default)]
struct IpSlot {
    reading: Option<IpReading>,
    /// [`super::public_ip::next_generation`] at the last change.
    generation: u64,
}

pub(super) struct Shared {
    report: Mutex<Arc<HostStatsReport>>,
    ip: Mutex<IpSlot>,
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

    /// Replaces the IP slot when the reading differs. Callers hold the
    /// control lock. True on a change.
    fn set_ip(&self, reading: Option<IpReading>) -> bool {
        let mut slot = lock(&self.ip);
        if slot.reading == reading {
            return false;
        }
        slot.reading = reading;
        slot.generation = super::public_ip::next_generation();
        true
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
    ip_gate: super::public_ip::IpGate,
}

impl std::fmt::Debug for SystemStatsWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemStatsWorker")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

impl SystemStatsWorker {
    /// A worker whose public IP changes tell nobody (tests of the figures).
    #[cfg(test)]
    pub fn start(
        settings: SystemSettings,
        readers: Box<dyn Readers>,
        notify: Notify,
    ) -> std::io::Result<Self> {
        Self::start_with_ip(settings, readers, notify, Box::new(|| true))
    }

    /// `notify` announces a report, `ip_notify` a public IP change.
    pub fn start_with_ip(
        settings: SystemSettings,
        mut readers: Box<dyn Readers>,
        notify: Notify,
        ip_notify: Notify,
    ) -> std::io::Result<Self> {
        let ip_gate = super::public_ip::new_ip_gate(settings.public_ip);
        readers.share_ip_gate(Arc::clone(&ip_gate));
        let shared = Arc::new(Shared {
            report: Mutex::new(Arc::new(HostStatsReport {
                enabled: true,
                ..HostStatsReport::disabled()
            })),
            // A fresh generation: a client holding an older worker's
            // address accepts this one's first (empty) document.
            ip: Mutex::new(IpSlot {
                reading: None,
                generation: super::public_ip::next_generation(),
            }),
            control: Mutex::new(Control {
                public_ip: settings.public_ip,
                ..Control::default()
            }),
            wake: Condvar::new(),
            detail_wanted: AtomicBool::new(false),
        });
        let thread_shared = shared.clone();
        let mut worker = Worker::new(settings.clone(), readers);
        std::thread::Builder::new()
            .name("kelpie-system-stats".into())
            .spawn(move || worker.run(&thread_shared, &Notifiers { notify, ip_notify }))?;
        Ok(Self {
            shared,
            settings,
            roots_walked_at: Mutex::new(None),
            ip_gate,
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

    /// Shell connections subscribed to the public IP.
    pub fn set_ip_subscribers(&self, subscribers: usize) {
        if lock(&self.shared.control).ip_subscribers != subscribers {
            self.shared
                .poke(|control| control.ip_subscribers = subscribers);
        }
    }

    /// The public IP document for subscribed shells: no address while the
    /// setting is off or no lookup succeeded.
    pub fn ip_document(&self) -> SystemIpDocument {
        let slot = lock(&self.shared.ip);
        SystemIpDocument {
            generation: slot.generation,
            ip: slot.reading.map(|reading| reading.ip),
            checked_at_ms: slot.reading.map(|reading| reading.checked_at_ms),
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

    /// A config reload with the meter still on. Turning the public IP off
    /// clears it here, before the worker sees the change, so the server can
    /// tell subscribers at once. True when the public IP was turned off: the
    /// server then sends the cleared document.
    pub fn reload(&mut self, settings: SystemSettings) -> bool {
        if self.settings == settings {
            return false;
        }
        let opted_out = self.settings.public_ip && !settings.public_ip;
        // Before the worker sees the change: no lookup starts after this.
        super::public_ip::set_ip_gate(&self.ip_gate, settings.public_ip);
        self.settings = settings.clone();
        let public_ip = settings.public_ip;
        self.shared.poke(|control| {
            control.settings = Some(settings);
            control.public_ip = public_ip;
            if opted_out {
                control.ip_epoch += 1;
                self.shared.set_ip(None);
            }
        });
        opted_out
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

/// The worker's two ways to tell the server something.
struct Notifiers {
    notify: Notify,
    ip_notify: Notify,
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
    /// Sample time of the last report subscribers were told about.
    published_sample_ms: u64,
    notify_pending: bool,
    next_ip: Option<Instant>,
    /// The lookup state was forgotten since the setting went off.
    ip_forgotten: bool,
    /// The opt-out epoch the lookup state belongs to.
    ip_epoch: u64,
    ip_notify_pending: bool,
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
            published_sample_ms: 0,
            notify_pending: false,
            next_ip: None,
            ip_forgotten: true,
            ip_epoch: 0,
            ip_notify_pending: false,
        }
    }

    fn run(&mut self, shared: &Shared, notifiers: &Notifiers) {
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
            if !self.publish(shared, notifiers, touched) {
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
                control.wants_ip().then_some(self.next_ip).flatten(),
                expiry,
            ]
            .into_iter()
            .flatten()
            .min();
            let notify_retry =
                (self.notify_pending || self.ip_notify_pending).then(|| Duration::from_millis(250));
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

    /// Polls the public IP lookup when one is wanted and due, from the
    /// demand in `control` (held by the caller, so an opt-out or the last
    /// subscriber leaving is seen before any lookup starts). `Some` with the
    /// address as known now when the poll answered; `None` when there was
    /// nothing to poll. With the setting off, or after an opt-out the worker
    /// has not seen yet, the lookup state is forgotten and the slot cleared.
    fn look_up_ip(&mut self, control: &Control) -> Option<Option<IpReading>> {
        let now = Instant::now();
        if control.ip_epoch != self.ip_epoch {
            self.ip_epoch = control.ip_epoch;
            self.ip_forgotten = false;
            if control.public_ip {
                self.readers.forget_public_ip();
                self.ip_forgotten = true;
                self.next_ip = None;
            }
        }
        if !control.public_ip {
            self.next_ip = None;
            if !std::mem::replace(&mut self.ip_forgotten, true) {
                self.readers.forget_public_ip();
            }
            return Some(None);
        }
        self.ip_forgotten = false;
        if !control.wants_ip() {
            // Nobody subscribed: the next subscriber polls at once; the
            // provider keeps its own schedule meanwhile.
            self.next_ip = None;
            return None;
        }
        if self.next_ip.is_some_and(|due| due > now) {
            return None;
        }
        match self.readers.public_ip(now, self.settings.ip_interval) {
            IpPoll::Pending => {
                self.next_ip = Some(now + IP_PENDING_POLL);
                None
            }
            IpPoll::Done { reading, next } => {
                self.next_ip = Some(next.max(now + IP_PENDING_POLL));
                Some(reading)
            }
        }
    }

    /// Replaces the cached report when a reading `touched` it, and tells the
    /// server about a visible change; polls the public IP and tells the
    /// server when the address changed. Runs under the control lock, so once
    /// a stop is recorded (the handle was dropped) nothing more is published,
    /// and no lookup starts or lands after an opt-out. False when stopped.
    fn publish(&mut self, shared: &Shared, notifiers: &Notifiers, touched: bool) -> bool {
        let control = lock(&shared.control);
        if control.stop {
            return false;
        }
        if let Some(reading) = self.look_up_ip(&control) {
            let reading = reading.filter(|_| control.public_ip);
            if shared.set_ip(reading) {
                self.ip_notify_pending = true;
            }
        }
        if self.ip_notify_pending {
            self.ip_notify_pending = !(notifiers.ip_notify)();
        }
        if touched {
            let mut report = self.report.clone();
            report.normalize();
            let visible = Visible::of(&report);
            // The cached report always carries the newest timestamps; a
            // visible change is news for subscribers, and so is a steady
            // host every two intervals, so a client never dims live figures
            // as stale (it dims after three).
            let sample = report
                .host
                .as_ref()
                .map(|host| (host.sampled_at_ms, host.interval_ms));
            *lock(&shared.report) = Arc::new(report);
            let refresh = sample.is_some_and(|(at, interval)| {
                interval > 0
                    && at.saturating_sub(self.published_sample_ms) >= interval.saturating_mul(2)
            });
            if visible != self.published || refresh {
                self.published = visible;
                if let Some((at, _)) = sample {
                    self.published_sample_ms = at;
                }
                self.notify_pending = true;
            }
        }
        if self.notify_pending {
            // try_send: never blocks while holding the lock.
            self.notify_pending = !(notifiers.notify)();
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
        pub ip_calls: Arc<AtomicUsize>,
        pub ip_forgets: Arc<AtomicUsize>,
        /// What `public_ip()` answers; `None` answers that it is pending.
        pub ip: Arc<Mutex<Option<IpPoll>>>,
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

        /// `public_ip()` answers `ip` from now on, due again in a minute.
        pub(crate) fn set_ip(&self, ip: Option<&str>) {
            *lock(&self.ip) = Some(IpPoll::Done {
                reading: ip.map(|ip| IpReading {
                    ip: ip.parse().unwrap(),
                    checked_at_ms: 1,
                }),
                next: Instant::now() + Duration::from_secs(60),
            });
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

        fn public_ip(&mut self, _now: Instant, _interval: Duration) -> IpPoll {
            self.ip_calls.fetch_add(1, Ordering::SeqCst);
            lock(&self.ip).clone().unwrap_or(IpPoll::Pending)
        }

        fn forget_public_ip(&mut self) {
            self.ip_forgets.fetch_add(1, Ordering::SeqCst);
        }
    }

    pub(crate) fn fast_settings() -> SystemSettings {
        SystemSettings {
            interval: Duration::from_millis(40),
            gpu_interval: Duration::from_millis(200),
            public_ip: false,
            ip_interval: Duration::from_secs(60),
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
        assert!(!settings.public_ip);
        config.public_ip = true;
        assert!(SystemSettings::from_config(&config).unwrap().public_ip);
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
        // Unchanged figures are news only as the two-interval refresh.
        let readings = fake.counts().0;
        let notices = notified.load(Ordering::SeqCst);
        assert!(notices * 2 <= readings + 2, "{notices} for {readings}");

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
        // Same rounded figures: only the refresh every two intervals.
        fake.set_cpu(10.3);
        let calls = fake.counts().0;
        wait_until("more readings", || fake.counts().0 >= calls + 8);
        let readings = fake.counts().0 - calls;
        let refreshes = notified.load(Ordering::SeqCst) - 1;
        assert!(refreshes >= 1, "a steady host is refreshed");
        assert!(refreshes * 2 <= readings + 1, "{refreshes} for {readings}");
        let before = notified.load(Ordering::SeqCst);
        fake.set_cpu(11.0);
        wait_until("change notify", || notified.load(Ordering::SeqCst) > before);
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

    fn start_ip(fake: &FakeReaders, public_ip: bool) -> (SystemStatsWorker, Arc<AtomicUsize>) {
        let (ip_notify, ip_notified) = counting_notify();
        let settings = SystemSettings {
            public_ip,
            ..fast_settings()
        };
        let worker = SystemStatsWorker::start_with_ip(
            settings,
            Box::new(fake.clone()),
            Box::new(|| true),
            ip_notify,
        )
        .unwrap();
        (worker, ip_notified)
    }

    fn ip_calls(fake: &FakeReaders) -> usize {
        fake.ip_calls.load(Ordering::SeqCst)
    }

    #[test]
    fn the_public_ip_is_looked_up_only_while_on_and_subscribed() {
        let fake = FakeReaders::default();
        fake.set_ip(Some("203.0.113.7"));
        let (mut worker, ip_notified) = start_ip(&fake, false);
        worker.set_ip_subscribers(1);
        worker.set_subscribers(1, 0);
        wait_until("summary readings", || fake.counts().0 >= 3);
        assert_eq!(ip_calls(&fake), 0, "setting off: no lookup");
        assert_eq!(worker.ip_document().ip, None);

        let on = SystemSettings {
            public_ip: true,
            ..fast_settings()
        };
        assert!(!worker.reload(on.clone()), "nothing to clear");
        wait_until("ip known", || worker.ip_document().ip.is_some());
        assert_eq!(ip_notified.load(Ordering::SeqCst), 1);
        let document = worker.ip_document();
        assert_eq!(document.checked_at_ms, Some(1));
        assert!(document.generation > 0);
        assert!(
            worker.report().host.is_some(),
            "the figures go on beside the ip"
        );
        let report = serde_json::to_string(&*worker.report()).unwrap();
        assert!(
            !report.contains("203.0.113.7"),
            "never in the shared report"
        );

        // The provider said "due in a minute": no busy polling meanwhile.
        let calls = ip_calls(&fake);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(ip_calls(&fake), calls);

        worker.set_ip_subscribers(0);
        worker.set_subscribers(0, 0);
        std::thread::sleep(Duration::from_millis(60));
        let idle = ip_calls(&fake);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(ip_calls(&fake), idle, "no subscriber: no lookup");
    }

    #[test]
    fn an_ip_subscriber_alone_samples_no_figures() {
        let fake = FakeReaders::default();
        fake.set_ip(Some("203.0.113.7"));
        let (worker, _ip_notified) = start_ip(&fake, true);
        worker.set_ip_subscribers(1);
        wait_until("ip known", || worker.ip_document().ip.is_some());
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(fake.counts(), (0, 0, 0));
    }

    #[test]
    fn opting_out_clears_the_ip_at_once_and_a_late_answer_is_dropped() {
        let fake = FakeReaders::default();
        fake.set_ip(Some("203.0.113.7"));
        let (mut worker, ip_notified) = start_ip(&fake, true);
        worker.set_ip_subscribers(1);
        wait_until("ip known", || worker.ip_document().ip.is_some());
        let before = worker.ip_document().generation;

        assert!(worker.reload(fast_settings()), "the document changed");
        let cleared = worker.ip_document();
        assert_eq!(cleared.ip, None);
        assert_eq!(cleared.checked_at_ms, None);
        assert!(cleared.generation > before);
        wait_until("lookup forgotten", || {
            fake.ip_forgets.load(Ordering::SeqCst) == 1
        });
        // The fake still answers an address; nothing asks for it any more.
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(worker.ip_document().ip, None);
        assert_eq!(
            ip_notified.load(Ordering::SeqCst),
            1,
            "the server cleared it"
        );
        assert_eq!(fake.ip_forgets.load(Ordering::SeqCst), 1, "forgotten once");
    }

    #[test]
    fn a_quick_off_and_on_still_forgets_the_lookup() {
        let fake = FakeReaders::default();
        fake.set_ip(Some("203.0.113.7"));
        let (mut worker, _ip_notified) = start_ip(&fake, true);
        worker.set_ip_subscribers(1);
        wait_until("ip known", || worker.ip_document().ip.is_some());
        let on = SystemSettings {
            public_ip: true,
            ..fast_settings()
        };
        // Whether or not the worker sees the "off" in between, the lookup
        // is forgotten exactly once.
        assert!(worker.reload(fast_settings()));
        assert!(!worker.reload(on));
        wait_until("lookup forgotten", || {
            fake.ip_forgets.load(Ordering::SeqCst) == 1
        });
        wait_until("looked up again", || worker.ip_document().ip.is_some());
    }

    #[test]
    fn a_new_worker_starts_at_a_newer_generation() {
        let fake = FakeReaders::default();
        let (first, _) = start_ip(&fake, false);
        let older = first.ip_document().generation;
        drop(first);
        let (second, _) = start_ip(&fake, false);
        assert!(second.ip_document().generation > older);
    }

    #[test]
    fn a_failed_lookup_clears_the_address() {
        let fake = FakeReaders::default();
        // Due again at once: the worker re-polls after its pending gap.
        *lock(&fake.ip) = Some(IpPoll::Done {
            reading: Some(IpReading {
                ip: "203.0.113.7".parse().unwrap(),
                checked_at_ms: 1,
            }),
            next: Instant::now(),
        });
        let (worker, ip_notified) = start_ip(&fake, true);
        worker.set_ip_subscribers(1);
        wait_until("ip known", || worker.ip_document().ip.is_some());
        *lock(&fake.ip) = Some(IpPoll::Done {
            reading: None,
            next: Instant::now(),
        });
        wait_until("ip cleared", || worker.ip_document().ip.is_none());
        wait_until("cleared is news", || {
            ip_notified.load(Ordering::SeqCst) == 2
        });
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
