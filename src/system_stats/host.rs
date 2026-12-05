//! Whole-machine CPU and RAM readings from raw platform counters
//! (spec 0.3.5 §2), and the readers the server samples with.
//!
//! CPU is a delta between two readings, so the first reading after a start or
//! a reset has no CPU figure. The baseline resets when any counter goes
//! backwards (wrap or regression), when the gap since the last reading is more
//! than three intervals (suspend, or sampling paused while nobody looked), and
//! when the logical CPU count changes.

use std::time::{Duration, Instant, SystemTime};

use crate::platform::system_load::{self, CpuCounters, MemoryLoad};

use super::gpu::{GpuPoll, GpuProvider, NvidiaSmi};
use super::panes::{PaneMeter, PlatformProcesses};
use super::public_ip::{CurlTrace, IpPoll, IpProvider};
use super::worker::{HostReading, PaneReading, PaneRoot, Readers};

/// Where raw counters come from; the platform in production, fakes in tests.
pub(crate) trait HostSource: Send {
    fn cpu(&mut self) -> Option<CpuCounters>;
    fn memory(&mut self) -> Option<MemoryLoad>;
}

/// The running machine's counters.
pub(crate) struct PlatformHost;

impl HostSource for PlatformHost {
    fn cpu(&mut self) -> Option<CpuCounters> {
        system_load::cpu_counters()
    }

    fn memory(&mut self) -> Option<MemoryLoad> {
        system_load::memory_load()
    }
}

/// When a reading was taken. The monotonic clock stops during suspend on
/// Linux and macOS, so the wall clock is kept too: a gap on either one breaks
/// the baseline.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Stamp {
    pub(crate) monotonic: Instant,
    pub(crate) wall: SystemTime,
}

impl Stamp {
    pub(crate) fn now() -> Self {
        Self {
            monotonic: Instant::now(),
            wall: SystemTime::now(),
        }
    }

    /// The longer of the two clocks' gaps since `earlier`. A wall clock set
    /// back counts as no gap on that clock.
    pub(crate) fn since(&self, earlier: &Stamp) -> Duration {
        let monotonic = self.monotonic.saturating_duration_since(earlier.monotonic);
        let wall = self.wall.duration_since(earlier.wall).unwrap_or_default();
        monotonic.max(wall)
    }
}

#[derive(Debug, Clone, Copy)]
struct Baseline {
    counters: CpuCounters,
    taken: Stamp,
    /// The sampling interval in effect when it was taken.
    interval: Duration,
}

/// Turns successive CPU counters into a busy percentage.
#[derive(Debug, Default)]
pub(crate) struct CpuMeter {
    baseline: Option<Baseline>,
}

impl CpuMeter {
    /// Records `counters` taken at `now` and returns the busy share since the
    /// previous reading, 0–100, or `None` when there is no usable baseline.
    pub(crate) fn observe(
        &mut self,
        now: Stamp,
        counters: Option<CpuCounters>,
        interval: Duration,
    ) -> Option<f32> {
        let Some(counters) = counters.filter(|counters| counters.cpus > 0) else {
            self.baseline = None;
            return None;
        };
        let next = Baseline {
            counters,
            taken: now,
            interval,
        };
        let Some(previous) = self.baseline else {
            self.baseline = Some(next);
            return None;
        };
        // An interval changed on reload judges the gap by the shorter one, so
        // a reading older than the old schedule allowed never survives.
        let limit = previous.interval.min(interval).saturating_mul(3);
        let old = previous.counters;
        if now.since(&previous.taken) > limit
            || counters.cpus != old.cpus
            || counters.busy < old.busy
            || counters.idle < old.idle
            || counters.iowait < old.iowait
        {
            self.baseline = Some(next);
            return None;
        }
        let busy = counters.busy - old.busy;
        let total = (counters.idle - old.idle)
            .checked_add(counters.iowait - old.iowait)
            .and_then(|idle| idle.checked_add(busy));
        let Some(total) = total.filter(|total| *total > 0) else {
            // No time on the counters (or an absurd jump): keep the older
            // baseline and try again next time.
            return None;
        };
        self.baseline = Some(next);
        Some((busy as f64 / total as f64 * 100.0) as f32)
    }
}

/// CPU and RAM readings from one [`HostSource`].
pub(crate) struct HostReader<S> {
    source: S,
    cpu: CpuMeter,
}

impl<S: HostSource> HostReader<S> {
    pub(crate) fn new(source: S) -> Self {
        Self {
            source,
            cpu: CpuMeter::default(),
        }
    }

    pub(crate) fn read(&mut self, now: Stamp, interval: Duration) -> HostReading {
        let cpu_percent = self.cpu.observe(now, self.source.cpu(), interval);
        let memory = self.source.memory();
        HostReading {
            cpu_percent,
            ram_used_bytes: memory.map(|memory| memory.used_bytes),
            ram_total_bytes: memory.map(|memory| memory.total_bytes),
        }
    }
}

/// The readers a server samples with.
pub(crate) struct PlatformReaders {
    host: HostReader<PlatformHost>,
    gpus: GpuProvider<NvidiaSmi>,
    panes: PaneMeter<PlatformProcesses>,
    ip: IpProvider<CurlTrace>,
}

impl PlatformReaders {
    pub(crate) fn new() -> Self {
        Self {
            host: HostReader::new(PlatformHost),
            gpus: GpuProvider::new(NvidiaSmi::default()),
            panes: PaneMeter::new(PlatformProcesses),
            ip: IpProvider::new(CurlTrace::default()),
        }
    }
}

impl Readers for PlatformReaders {
    fn host(&mut self, interval: Duration) -> HostReading {
        self.host.read(Stamp::now(), interval)
    }

    fn gpus(&mut self, interval: Duration) -> GpuPoll {
        self.gpus.poll(Instant::now(), interval)
    }

    fn panes(&mut self, roots: &[PaneRoot], interval: Duration) -> PaneReading {
        self.panes.read(Stamp::now, interval, roots)
    }

    fn public_ip(&mut self, now: Instant, interval: Duration) -> IpPoll {
        self.ip.poll(now, interval)
    }

    fn forget_public_ip(&mut self) {
        self.ip.forget();
    }

    fn share_ip_gate(&mut self, gate: super::public_ip::IpGate) {
        self.ip.set_gate(gate);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL: Duration = Duration::from_secs(3);

    fn counters(busy: u64, idle: u64, cpus: u32) -> Option<CpuCounters> {
        Some(CpuCounters {
            busy,
            idle,
            iowait: 0,
            cpus,
        })
    }

    /// Both clocks advanced by `offset` from a fixed origin.
    struct Clock {
        monotonic: Instant,
        wall: SystemTime,
    }

    impl Clock {
        fn new() -> Self {
            Self {
                monotonic: Instant::now(),
                wall: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000),
            }
        }

        fn at(&self, offset: Duration) -> Stamp {
            Stamp {
                monotonic: self.monotonic + offset,
                wall: self.wall + offset,
            }
        }
    }

    /// A meter with a baseline of (busy 1000, idle 7000, 8 CPUs) at offset 0.
    fn primed(clock: &Clock) -> CpuMeter {
        let mut meter = CpuMeter::default();
        assert_eq!(
            meter.observe(clock.at(Duration::ZERO), counters(1000, 7000, 8), INTERVAL),
            None
        );
        meter
    }

    #[test]
    fn first_reading_has_no_cpu_figure() {
        let mut meter = CpuMeter::default();
        assert_eq!(
            meter.observe(Stamp::now(), counters(5, 10, 4), INTERVAL),
            None
        );
    }

    #[test]
    fn one_busy_core_of_eight_reads_twelve_and_a_half() {
        let clock = Clock::new();
        let mut meter = primed(&clock);
        // 8 CPUs over 3 s: 24 units of time, one core busy = 3 units.
        let cpu = meter.observe(clock.at(INTERVAL), counters(1003, 7021, 8), INTERVAL);
        assert_eq!(cpu, Some(12.5));
        let cpu = meter.observe(clock.at(INTERVAL * 2), counters(1027, 7021, 8), INTERVAL);
        assert_eq!(
            cpu,
            Some(100.0),
            "the next delta starts from the last reading"
        );
    }

    #[test]
    fn iowait_counts_as_idle() {
        let clock = Clock::new();
        let mut meter = CpuMeter::default();
        let with_iowait = |busy, idle, iowait| {
            Some(CpuCounters {
                busy,
                idle,
                iowait,
                cpus: 2,
            })
        };
        meter.observe(clock.at(Duration::ZERO), with_iowait(0, 0, 0), INTERVAL);
        assert_eq!(
            meter.observe(clock.at(INTERVAL), with_iowait(10, 20, 10), INTERVAL),
            Some(25.0)
        );
    }

    #[test]
    fn any_counter_going_backwards_resets_the_baseline() {
        let clock = Clock::new();
        let mut meter = primed(&clock);
        assert_eq!(
            meter.observe(clock.at(INTERVAL), counters(10, 9000, 8), INTERVAL),
            None,
            "busy went backwards"
        );
        assert_eq!(
            meter.observe(clock.at(INTERVAL * 2), counters(20, 9000, 8), INTERVAL),
            Some(100.0),
            "the reset reading is the new baseline"
        );
        assert_eq!(
            meter.observe(clock.at(INTERVAL * 3), counters(30, 10, 8), INTERVAL),
            None,
            "idle went backwards (wrap)"
        );
        // Linux iowait may decrease. busy +20, idle +20, iowait −10 would read
        // 20 / 30 = 66.7 % if only the sums were checked.
        let mut meter = CpuMeter::default();
        let reading = |busy, idle, iowait| {
            Some(CpuCounters {
                busy,
                idle,
                iowait,
                cpus: 2,
            })
        };
        meter.observe(clock.at(Duration::ZERO), reading(100, 100, 50), INTERVAL);
        assert_eq!(
            meter.observe(clock.at(INTERVAL), reading(120, 120, 40), INTERVAL),
            None,
            "iowait went backwards"
        );
    }

    #[test]
    fn a_long_gap_resets_the_baseline() {
        let clock = Clock::new();
        let mut meter = primed(&clock);
        let late = INTERVAL * 3 + Duration::from_millis(1);
        assert_eq!(
            meter.observe(clock.at(late), counters(2000, 8000, 8), INTERVAL),
            None
        );
        assert_eq!(
            meter.observe(clock.at(late + INTERVAL), counters(2005, 8005, 8), INTERVAL),
            Some(50.0)
        );
        // Exactly three intervals is not yet a gap.
        let mut meter = primed(&clock);
        assert!(meter
            .observe(clock.at(INTERVAL * 3), counters(1001, 7009, 8), INTERVAL)
            .is_some());
    }

    #[test]
    fn a_suspend_seen_only_by_the_wall_clock_resets_the_baseline() {
        let clock = Clock::new();
        let mut meter = primed(&clock);
        // The monotonic clock stood still for an hour of sleep.
        let woke = Stamp {
            monotonic: clock.monotonic + INTERVAL,
            wall: clock.wall + Duration::from_secs(3600),
        };
        assert_eq!(meter.observe(woke, counters(1010, 7010, 8), INTERVAL), None);
        // A wall clock set back is no gap: the monotonic one still counts.
        let mut meter = primed(&clock);
        let set_back = Stamp {
            monotonic: clock.monotonic + INTERVAL,
            wall: clock.wall - Duration::from_secs(3600),
        };
        assert_eq!(
            meter.observe(set_back, counters(1010, 7010, 8), INTERVAL),
            Some(50.0)
        );
    }

    #[test]
    fn a_shorter_interval_on_reload_never_revives_an_old_baseline() {
        let clock = Clock::new();
        let short = Duration::from_secs(1);
        let mut meter = CpuMeter::default();
        meter.observe(clock.at(Duration::ZERO), counters(0, 0, 8), short);
        // Ten seconds later the interval became 60 s: the 1 s schedule allowed
        // at most 3 s, so the old reading is stale.
        let long = Duration::from_secs(60);
        assert_eq!(
            meter.observe(clock.at(Duration::from_secs(10)), counters(5, 5, 8), long),
            None
        );
        assert_eq!(
            meter.observe(clock.at(Duration::from_secs(70)), counters(10, 20, 8), long),
            Some(25.0)
        );
    }

    #[test]
    fn a_cpu_count_change_resets_the_baseline() {
        let clock = Clock::new();
        let mut meter = primed(&clock);
        assert_eq!(
            meter.observe(clock.at(INTERVAL), counters(1010, 7010, 6), INTERVAL),
            None
        );
        assert_eq!(
            meter.observe(clock.at(INTERVAL * 2), counters(1015, 7015, 6), INTERVAL),
            Some(50.0)
        );
    }

    #[test]
    fn zero_cpus_is_a_failed_read() {
        let clock = Clock::new();
        let mut meter = CpuMeter::default();
        assert_eq!(
            meter.observe(clock.at(Duration::ZERO), counters(0, 0, 0), INTERVAL),
            None
        );
        assert_eq!(
            meter.observe(clock.at(INTERVAL), counters(10, 10, 0), INTERVAL),
            None,
            "no baseline was seeded"
        );
    }

    #[test]
    fn unchanged_counters_keep_the_older_baseline() {
        let clock = Clock::new();
        let mut meter = primed(&clock);
        // Unchanged counters just under three intervals after the baseline.
        let early = INTERVAL * 3 - Duration::from_millis(500);
        assert_eq!(
            meter.observe(clock.at(early), counters(1000, 7000, 8), INTERVAL),
            None,
            "no time on the counters"
        );
        // More than three intervals after the original baseline: had the
        // unchanged reading replaced it, this would still be a figure.
        let late = INTERVAL * 3 + Duration::from_millis(500);
        assert_eq!(
            meter.observe(clock.at(late), counters(1004, 7004, 8), INTERVAL),
            None,
            "the older baseline was kept and is now stale"
        );
    }

    #[test]
    fn a_failed_read_drops_the_baseline() {
        let clock = Clock::new();
        let mut meter = primed(&clock);
        assert_eq!(meter.observe(clock.at(INTERVAL), None, INTERVAL), None);
        assert_eq!(
            meter.observe(clock.at(INTERVAL * 2), counters(1100, 7100, 8), INTERVAL),
            None
        );
    }

    struct FakeHost {
        cpu: Vec<Option<CpuCounters>>,
        memory: Option<MemoryLoad>,
    }

    impl HostSource for FakeHost {
        fn cpu(&mut self) -> Option<CpuCounters> {
            if self.cpu.is_empty() {
                None
            } else {
                self.cpu.remove(0)
            }
        }

        fn memory(&mut self) -> Option<MemoryLoad> {
            self.memory
        }
    }

    #[test]
    fn host_reader_reports_ram_at_once_and_cpu_from_the_second_reading() {
        let clock = Clock::new();
        let mut reader = HostReader::new(FakeHost {
            cpu: vec![counters(0, 100, 2), counters(25, 175, 2)],
            memory: Some(MemoryLoad {
                used_bytes: 3 << 30,
                total_bytes: 8 << 30,
            }),
        });
        let first = reader.read(clock.at(Duration::ZERO), INTERVAL);
        assert_eq!(first.cpu_percent, None);
        assert_eq!(first.ram_used_bytes, Some(3 << 30));
        assert_eq!(first.ram_total_bytes, Some(8 << 30));
        let second = reader.read(clock.at(INTERVAL), INTERVAL);
        assert_eq!(second.cpu_percent, Some(25.0));
    }

    #[test]
    fn host_reader_without_memory_reports_no_ram() {
        let mut reader = HostReader::new(FakeHost {
            cpu: Vec::new(),
            memory: None,
        });
        assert_eq!(reader.read(Stamp::now(), INTERVAL), HostReading::default());
    }

    /// Where the platform has readers, the live path must produce figures:
    /// RAM at once, CPU once the counters move (bounded wait).
    #[test]
    fn platform_readers_give_live_figures() {
        let mut readers = PlatformReaders::new();
        let first = readers.host(INTERVAL);
        assert_eq!(first.cpu_percent, None, "no baseline yet");
        if let Some(memory) = system_load::memory_load() {
            assert!(memory.total_bytes > 0);
            assert!(first.ram_total_bytes.is_some_and(|total| total > 0));
        }
        if system_load::cpu_counters().is_none() {
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            // Burn a little CPU so the counters move, then read again.
            let until = Instant::now() + Duration::from_millis(50);
            while Instant::now() < until {
                std::hint::spin_loop();
            }
            if let Some(cpu) = readers.host(INTERVAL).cpu_percent {
                assert!((0.0..=100.0).contains(&cpu), "cpu {cpu}");
                return;
            }
            assert!(Instant::now() < deadline, "no CPU figure within 2 s");
        }
    }
}
