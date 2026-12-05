//! Whole-machine NVIDIA GPU load from `nvidia-smi` (spec 0.3.5 §2, §4).
//!
//! The probe runs on its own short-lived thread, one at a time, so a slow or
//! hung `nvidia-smi` never delays the CPU and RAM readings: the worker polls
//! and gets [`GpuPoll::Pending`] until the probe ends. The runner is the
//! host-facts one (absolute path from PATH, fixed arguments, capped stdout,
//! timeout with kill and reap). A failed probe backs off, doubling from the
//! GPU interval up to [`MAX_BACKOFF`]; a machine without `nvidia-smi` waits
//! the full backoff between PATH searches.
//!
//! Rows carry the `nvidia-smi` index only; no hardware id is read. MIG
//! partitions are not handled (owner decision): a MIG GPU shows as its
//! parent row.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::host_facts::{path_dirs, run_bounded, NVIDIA_SMI_TIMEOUT};

use super::model::{GpuStat, MAX_GPUS};

/// Longest wait between probes after failures, and after `nvidia-smi` was
/// not found.
pub(crate) const MAX_BACKOFF: Duration = Duration::from_secs(300);

/// Fixed `nvidia-smi` arguments: one CSV row per GPU, memory in MiB.
const QUERY: &[&str] = &[
    "--query-gpu=index,utilization.gpu,memory.used,memory.total",
    "--format=csv,noheader,nounits",
];

const MIB: u64 = 1024 * 1024;

/// How one probe ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProbeOutcome {
    /// No `nvidia-smi` on PATH.
    Missing,
    /// It ran but failed, timed out or could not start.
    Failed,
    /// Stdout of a successful run.
    Output(String),
}

/// Runs one probe. Called on the probe thread, never on the worker thread.
pub(crate) trait GpuSource: Send + Sync + 'static {
    fn probe(&self) -> ProbeOutcome;
    /// The provider is gone: a probe not yet started should not start.
    fn cancel(&self) {}
}

/// Held while an `nvidia-smi` probe runs, by every meter worker in the
/// process: a worker restarted while an old probe still runs waits for it
/// rather than starting a second process.
static NVIDIA_SMI_RUNNING: Mutex<()> = Mutex::new(());

/// The real `nvidia-smi`, found on the server's PATH at each probe.
#[derive(Default)]
pub(crate) struct NvidiaSmi {
    cancelled: AtomicBool,
}

impl GpuSource for NvidiaSmi {
    fn probe(&self) -> ProbeOutcome {
        let _running = NVIDIA_SMI_RUNNING
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.cancelled.load(Ordering::Acquire) {
            return ProbeOutcome::Failed;
        }
        let Some(program) = find_nvidia_smi() else {
            return ProbeOutcome::Missing;
        };
        if self.cancelled.load(Ordering::Acquire) {
            return ProbeOutcome::Failed;
        }
        match run_bounded(&program, QUERY, NVIDIA_SMI_TIMEOUT, |_| {}).success_stdout() {
            Some(stdout) => ProbeOutcome::Output(stdout.to_owned()),
            None => ProbeOutcome::Failed,
        }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

/// The first `nvidia-smi` on the server's PATH (absolute entries only). On
/// Windows only `nvidia-smi.exe` counts: a `.cmd` or `.bat` wrapper would run
/// under cmd.exe, and killing that on timeout can leave the real tool
/// running. The search stops at the first hit.
fn find_nvidia_smi() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let name = if cfg!(windows) {
        "nvidia-smi.exe"
    } else {
        "nvidia-smi"
    };
    path_dirs(&path, cfg!(windows))
        .into_iter()
        .map(|dir| dir.join(name))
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

/// What a poll found.
#[derive(Debug, Clone, PartialEq)]
pub enum GpuPoll {
    /// A probe is still running: ask again shortly.
    Pending,
    /// The newest figures; `None` when there is no NVIDIA GPU, the probe
    /// failed, or the provider is backing off after a failure. Asked again
    /// within an interval of the last probe, the rows of that probe.
    Done(Option<Vec<GpuStat>>),
}

struct InFlight {
    result: mpsc::Receiver<ProbeOutcome>,
    /// When the worker last polled this probe.
    polled: Instant,
}

/// Starts probes off the worker thread and keeps the schedule: at most one
/// probe per interval and the failure backoff, both kept across idle spells
/// so subscribers coming and going cannot probe faster.
pub(crate) struct GpuProvider<S: GpuSource> {
    source: Arc<S>,
    in_flight: Option<InFlight>,
    failures: u32,
    retry_at: Option<Instant>,
    /// When the last probe started, and the rows it gave.
    last_start: Option<Instant>,
    rows: Option<Vec<GpuStat>>,
}

impl<S: GpuSource> Drop for GpuProvider<S> {
    fn drop(&mut self) {
        self.source.cancel();
    }
}

impl<S: GpuSource> GpuProvider<S> {
    pub(crate) fn new(source: S) -> Self {
        Self {
            source: Arc::new(source),
            in_flight: None,
            failures: 0,
            retry_at: None,
            last_start: None,
            rows: None,
        }
    }

    /// Collects a finished probe or starts one when one is due. `interval` is
    /// the GPU interval: the least time between probe starts, the backoff
    /// base, and the longest gap between polls after which a finished result
    /// may have waited unread (sampling paused meanwhile); such rows are
    /// dropped for a new probe, but a failure still starts its backoff.
    pub(crate) fn poll(&mut self, now: Instant, interval: Duration) -> GpuPoll {
        if let Some(in_flight) = &mut self.in_flight {
            let gap = now.saturating_duration_since(in_flight.polled);
            in_flight.polled = now;
            match in_flight.result.try_recv() {
                Err(TryRecvError::Empty) => return GpuPoll::Pending,
                Err(TryRecvError::Disconnected) => {
                    // The probe thread died without an answer.
                    self.in_flight = None;
                    return GpuPoll::Done(self.failed(now, interval, false));
                }
                Ok(outcome) => {
                    self.in_flight = None;
                    let stale = gap > interval && matches!(outcome, ProbeOutcome::Output(_));
                    if !stale {
                        return GpuPoll::Done(self.finish(outcome, now, interval));
                    }
                    // Rows too old to show; probe afresh below.
                    self.rows = None;
                    self.last_start = None;
                }
            }
        }
        if self.retry_at.is_some_and(|retry| retry > now) {
            return GpuPoll::Done(None);
        }
        if self
            .last_start
            .is_some_and(|start| now.saturating_duration_since(start) < interval)
        {
            return GpuPoll::Done(self.rows.clone());
        }
        self.start(now, interval)
    }

    fn start(&mut self, now: Instant, interval: Duration) -> GpuPoll {
        let (sender, result) = mpsc::channel();
        let source = Arc::clone(&self.source);
        let spawned = crate::thread_spawn::spawn_named("kelpie-gpu-probe", move || {
            let outcome = source.probe();
            // The worker may have stopped; nobody to tell then.
            let _ = sender.send(outcome);
        });
        if spawned.is_err() {
            return GpuPoll::Done(self.failed(now, interval, false));
        }
        self.in_flight = Some(InFlight {
            result,
            polled: now,
        });
        self.last_start = Some(now);
        GpuPoll::Pending
    }

    fn finish(
        &mut self,
        outcome: ProbeOutcome,
        now: Instant,
        interval: Duration,
    ) -> Option<Vec<GpuStat>> {
        match outcome {
            ProbeOutcome::Missing => self.failed(now, interval, true),
            ProbeOutcome::Failed => self.failed(now, interval, false),
            ProbeOutcome::Output(stdout) => {
                let gpus = parse_gpus(&stdout);
                if gpus.is_empty() {
                    // Ran but listed nothing usable: no driver, or output
                    // this parser does not know.
                    return self.failed(now, interval, false);
                }
                self.failures = 0;
                self.retry_at = None;
                self.rows = Some(gpus.clone());
                Some(gpus)
            }
        }
    }

    /// Records a failure and when to try again; the metric is absent until
    /// then.
    fn failed(&mut self, now: Instant, interval: Duration, missing: bool) -> Option<Vec<GpuStat>> {
        self.failures = self.failures.saturating_add(1);
        let delay = if missing {
            MAX_BACKOFF
        } else {
            backoff(interval, self.failures)
        };
        self.retry_at = Some(now + delay);
        self.rows = None;
        None
    }
}

/// The wait after `failures` failures in a row: twice the interval, then
/// doubling, at most [`MAX_BACKOFF`].
fn backoff(interval: Duration, failures: u32) -> Duration {
    let factor = 1u32 << failures.min(16);
    interval.saturating_mul(factor).min(MAX_BACKOFF)
}

/// One GPU per CSV row of `index, utilization %, memory used MiB, memory
/// total MiB`. Rows that are malformed, have an empty field or repeat an
/// index are skipped. A field `nvidia-smi` cannot report (`[N/A]`,
/// `[Not Supported]`) is absent. At most [`MAX_GPUS`] rows.
pub(crate) fn parse_gpus(stdout: &str) -> Vec<GpuStat> {
    let mut gpus: Vec<GpuStat> = Vec::new();
    for line in stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        let fields: Vec<&str> = line.split(',').map(str::trim).collect();
        let [index, utilization, used, total] = fields[..] else {
            continue;
        };
        if fields.iter().any(|field| field.is_empty()) {
            continue;
        }
        let Ok(index) = index.parse::<u32>() else {
            continue;
        };
        if gpus.iter().any(|gpu| gpu.index == index) {
            continue;
        }
        gpus.push(GpuStat {
            index,
            utilization_percent: utilization
                .parse::<f32>()
                .ok()
                .filter(|percent| percent.is_finite() && (0.0..=100.0).contains(percent)),
            memory_used_bytes: mebibytes(used),
            memory_total_bytes: mebibytes(total),
        });
        if gpus.len() == MAX_GPUS {
            break;
        }
    }
    gpus.sort_by_key(|gpu| gpu.index);
    gpus
}

fn mebibytes(field: &str) -> Option<u64> {
    field.parse::<u64>().ok()?.checked_mul(MIB)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;

    const INTERVAL: Duration = Duration::from_secs(15);

    /// Answers from a script; with a gate, each probe waits for a send.
    #[derive(Default)]
    struct FakeSource {
        outcomes: Mutex<VecDeque<ProbeOutcome>>,
        gate: Mutex<Option<mpsc::Receiver<()>>>,
        calls: AtomicUsize,
        cancelled: AtomicBool,
    }

    impl GpuSource for Arc<FakeSource> {
        fn probe(&self) -> ProbeOutcome {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let gate = self.gate.lock().unwrap().take();
            if let Some(gate) = gate {
                let _ = gate.recv();
            }
            self.outcomes
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(ProbeOutcome::Failed)
        }

        fn cancel(&self) {
            self.cancelled.store(true, Ordering::SeqCst);
        }
    }

    /// Waits until the probe thread has sent its outcome and exited (it
    /// drops its handle on the source last).
    fn wait_for_thread(provider: &GpuProvider<Arc<FakeSource>>) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&provider.source) > 1 {
            assert!(Instant::now() < deadline, "probe thread never ended");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn provider(outcomes: Vec<ProbeOutcome>) -> (GpuProvider<Arc<FakeSource>>, Arc<FakeSource>) {
        let source = Arc::new(FakeSource {
            outcomes: Mutex::new(outcomes.into()),
            ..FakeSource::default()
        });
        (GpuProvider::new(Arc::clone(&source)), source)
    }

    /// Polls at `now` until the probe thread has answered.
    fn settle(provider: &mut GpuProvider<Arc<FakeSource>>, now: Instant) -> Option<Vec<GpuStat>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match provider.poll(now, INTERVAL) {
                GpuPoll::Done(gpus) => return gpus,
                GpuPoll::Pending if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                GpuPoll::Pending => panic!("probe never finished"),
            }
        }
    }

    const TWO_GPUS: &str = "0, 37, 2048, 24576\n1, 5, 512, 8192\n";

    #[test]
    fn parses_several_gpus() {
        let gpus = parse_gpus(TWO_GPUS);
        assert_eq!(
            gpus,
            vec![
                GpuStat {
                    index: 0,
                    utilization_percent: Some(37.0),
                    memory_used_bytes: Some(2048 * MIB),
                    memory_total_bytes: Some(24576 * MIB),
                },
                GpuStat {
                    index: 1,
                    utilization_percent: Some(5.0),
                    memory_used_bytes: Some(512 * MIB),
                    memory_total_bytes: Some(8192 * MIB),
                },
            ]
        );
    }

    #[test]
    fn fields_nvidia_smi_cannot_report_are_absent() {
        let gpus = parse_gpus(
            "2, 140, 17592186044416, -1\n1, [Not Supported], 10, [N/A]\n0, [N/A], [N/A], 40960\n",
        );
        assert_eq!(gpus.len(), 3);
        assert_eq!(gpus[0].utilization_percent, None);
        assert_eq!(gpus[0].memory_used_bytes, None);
        assert_eq!(gpus[0].memory_total_bytes, Some(40960 * MIB));
        assert_eq!(gpus[1].utilization_percent, None);
        assert_eq!(gpus[1].memory_used_bytes, Some(10 * MIB));
        assert_eq!(gpus[1].memory_total_bytes, None);
        assert_eq!(gpus[2].utilization_percent, None, "over 100 is not a share");
        assert_eq!(
            gpus[2].memory_used_bytes, None,
            "MiB to bytes overflow is absent"
        );
        assert_eq!(gpus[2].memory_total_bytes, None);
    }

    #[test]
    fn a_repeated_index_is_not_counted_twice() {
        let gpus = parse_gpus("0, [N/A], 100, 81920\n0, 50, 10, 20\n1, 9, 1, 2\n");
        assert_eq!(gpus.len(), 2);
        assert_eq!(gpus[0].index, 0);
        assert_eq!(gpus[0].memory_used_bytes, Some(100 * MIB));
    }

    #[test]
    fn malformed_rows_are_skipped_and_rows_are_bounded() {
        assert!(parse_gpus("").is_empty());
        assert!(parse_gpus("No devices were found\n").is_empty());
        assert!(parse_gpus("x, 1, 1, 1\n0, 1, 1\n0, 1, 1, 1, 1\n").is_empty());
        let gpus = parse_gpus("0,,,\n0, 5, 1, 2\n");
        assert_eq!(gpus.len(), 1);
        assert_eq!(
            gpus[0].utilization_percent,
            Some(5.0),
            "an empty row does not take the index"
        );
        let many: String = (0..40).map(|index| format!("{index}, 1, 1, 1\n")).collect();
        let gpus = parse_gpus(&many);
        assert_eq!(gpus.len(), MAX_GPUS);
        assert_eq!(gpus.last().unwrap().index, MAX_GPUS as u32 - 1);
    }

    #[test]
    fn the_query_reads_no_hardware_id() {
        assert!(!QUERY[0].contains("uuid") && !QUERY[0].contains("serial"));
    }

    #[test]
    fn a_successful_probe_reports_rows() {
        let (mut provider, source) = provider(vec![ProbeOutcome::Output(TWO_GPUS.into())]);
        let now = Instant::now();
        assert_eq!(provider.poll(now, INTERVAL), GpuPoll::Pending);
        assert_eq!(settle(&mut provider, now).unwrap().len(), 2);
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn missing_nvidia_smi_waits_the_full_backoff() {
        let (mut provider, source) = provider(vec![
            ProbeOutcome::Missing,
            ProbeOutcome::Output(TWO_GPUS.into()),
        ]);
        let now = Instant::now();
        assert_eq!(settle(&mut provider, now), None);
        let early = now + MAX_BACKOFF - Duration::from_secs(1);
        assert_eq!(provider.poll(early, INTERVAL), GpuPoll::Done(None));
        assert_eq!(
            source.calls.load(Ordering::SeqCst),
            1,
            "no probe while backing off"
        );
        let later = now + MAX_BACKOFF;
        assert!(settle(&mut provider, later).is_some());
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn failures_back_off_doubling_to_the_cap_and_success_resets() {
        let mut outcomes = vec![ProbeOutcome::Failed; 6];
        outcomes.push(ProbeOutcome::Output("No devices were found".into()));
        outcomes.push(ProbeOutcome::Output(TWO_GPUS.into()));
        outcomes.push(ProbeOutcome::Failed);
        let (mut provider, source) = provider(outcomes);
        let mut now = Instant::now();
        let expected = [30, 60, 120, 240, 300, 300, 300];
        for (attempt, seconds) in expected.iter().enumerate() {
            assert_eq!(settle(&mut provider, now), None, "attempt {attempt}");
            let wait = Duration::from_secs(*seconds);
            assert_eq!(
                provider.poll(now + wait - Duration::from_millis(1), INTERVAL),
                GpuPoll::Done(None)
            );
            assert_eq!(source.calls.load(Ordering::SeqCst), attempt + 1);
            now += wait;
        }
        assert!(settle(&mut provider, now).is_some());
        now += INTERVAL;
        assert_eq!(settle(&mut provider, now), None);
        assert_eq!(
            provider.poll(now + Duration::from_secs(29), INTERVAL),
            GpuPoll::Done(None)
        );
        assert_eq!(
            provider.poll(now + Duration::from_secs(30), INTERVAL),
            GpuPoll::Pending,
            "the backoff started over after the success"
        );
    }

    #[test]
    fn a_hung_probe_stays_pending_and_never_starts_a_second() {
        let (mut provider, source) = provider(vec![ProbeOutcome::Output(TWO_GPUS.into())]);
        let (release, gate) = mpsc::channel();
        *source.gate.lock().unwrap() = Some(gate);
        let now = Instant::now();
        assert_eq!(provider.poll(now, INTERVAL), GpuPoll::Pending);
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(2));
            assert_eq!(provider.poll(now, INTERVAL), GpuPoll::Pending);
        }
        assert_eq!(
            source.calls.load(Ordering::SeqCst),
            1,
            "one probe in flight"
        );
        release.send(()).unwrap();
        assert_eq!(settle(&mut provider, now).unwrap().len(), 2);
    }

    #[test]
    fn a_result_left_unread_too_long_is_replaced() {
        let (mut provider, source) = provider(vec![
            ProbeOutcome::Output("0, 99, 1, 1\n".into()),
            ProbeOutcome::Output("0, 3, 1, 1\n".into()),
        ]);
        let now = Instant::now();
        assert_eq!(provider.poll(now, INTERVAL), GpuPoll::Pending);
        wait_for_thread(&provider);
        // Sampling paused for longer than an interval before the next poll.
        let later = now + INTERVAL + Duration::from_secs(1);
        assert_eq!(provider.poll(later, INTERVAL), GpuPoll::Pending);
        let gpus = settle(&mut provider, later).unwrap();
        assert_eq!(gpus[0].utilization_percent, Some(3.0));
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_failure_left_unread_still_backs_off() {
        let (mut provider, source) = provider(vec![ProbeOutcome::Missing]);
        let now = Instant::now();
        assert_eq!(provider.poll(now, INTERVAL), GpuPoll::Pending);
        wait_for_thread(&provider);
        let later = now + INTERVAL * 2;
        assert_eq!(provider.poll(later, INTERVAL), GpuPoll::Done(None));
        assert_eq!(
            provider.poll(later + MAX_BACKOFF - Duration::from_secs(1), INTERVAL),
            GpuPoll::Done(None)
        );
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn polls_within_an_interval_reuse_the_last_rows() {
        let (mut provider, source) = provider(vec![
            ProbeOutcome::Output(TWO_GPUS.into()),
            ProbeOutcome::Output("0, 9, 1, 1\n".into()),
        ]);
        let now = Instant::now();
        assert_eq!(settle(&mut provider, now).unwrap().len(), 2);
        // A subscriber leaving and coming back soon after.
        let soon = now + INTERVAL - Duration::from_secs(1);
        assert_eq!(
            provider.poll(soon, INTERVAL),
            GpuPoll::Done(Some(parse_gpus(TWO_GPUS)))
        );
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);
        let gpus = settle(&mut provider, now + INTERVAL).unwrap();
        assert_eq!(gpus[0].utilization_percent, Some(9.0));
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn dropping_the_provider_cancels_its_source() {
        let (provider, source) = provider(vec![]);
        drop(provider);
        assert!(source.cancelled.load(Ordering::SeqCst));
    }

    /// Runs the real `nvidia-smi`; only meaningful on a machine with one.
    #[test]
    #[ignore = "needs an NVIDIA GPU"]
    fn live_nvidia_smi_reports_rows() {
        let mut provider = GpuProvider::new(NvidiaSmi::default());
        let now = Instant::now();
        let deadline = now + Duration::from_secs(10);
        let gpus = loop {
            match provider.poll(now, INTERVAL) {
                GpuPoll::Done(gpus) => break gpus,
                GpuPoll::Pending => {
                    assert!(Instant::now() < deadline, "probe never finished");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        };
        let gpus = gpus.expect("nvidia-smi rows");
        assert!(!gpus.is_empty());
        assert!(gpus[0].memory_total_bytes.is_some());
        eprintln!("{gpus:?}");
    }

    #[test]
    fn a_failed_thread_spawn_counts_as_a_failure() {
        let (mut provider, source) = provider(vec![]);
        crate::thread_spawn::test_hook::fail_next_spawns(1);
        let now = Instant::now();
        assert_eq!(provider.poll(now, INTERVAL), GpuPoll::Done(None));
        assert_eq!(source.calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            provider.poll(now + Duration::from_secs(29), INTERVAL),
            GpuPoll::Done(None)
        );
    }
}
