//! Per-pane CPU and memory (spec 0.3.5 §2, unit S4): the live descendants of
//! each pane's root process, summed per pane, plus the Kelpie server's own row.
//!
//! A sample, not an accounting. One process enumeration per scan; each
//! process in a pane tree (and the server) is then read once. CPU is the
//! growth of a process's CPU time since the previous scan, so a process seen
//! for the first time adds nothing until the next scan, and work that starts
//! and ends between two scans is missed. Shared pages count in every process
//! that maps them.
//!
//! Identity is (pid, start). A pane root is pinned to the start seen on its
//! first scan: the same pid with another start later means the pid was reused
//! and the row stays empty. A child whose start is earlier than its parent's
//! is not that parent's child (Windows keeps a dead parent's pid, which can be
//! reused) and is skipped. A process under two roots belongs to the nearer
//! one, so nested panes never double count.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use crate::platform::process_load::{self, LoadError, ProcessEntry, ProcessLoad};

use super::host::Stamp;
use super::model::{PaneStats, ServerStats};
use super::worker::{PaneReading, PaneRoot};

/// Processes read in one scan, across all panes. Past this the remaining
/// processes are skipped and their panes marked partial.
pub(crate) const MAX_PROCESSES: usize = 4096;

/// Where process figures come from; the platform in production, fakes in tests.
pub(crate) trait ProcessSource: Send {
    /// One enumeration of every process; `None` when it failed.
    fn list(&mut self) -> Option<Vec<ProcessEntry>>;
    fn load(&mut self, pid: u32) -> Result<ProcessLoad, LoadError>;
    fn logical_cpus(&mut self) -> Option<u32>;
    /// The Kelpie server's own pid.
    fn own_pid(&self) -> u32;
}

/// The running machine's processes.
pub(crate) struct PlatformProcesses;

impl ProcessSource for PlatformProcesses {
    fn list(&mut self) -> Option<Vec<ProcessEntry>> {
        process_load::process_list()
    }

    fn load(&mut self, pid: u32) -> Result<ProcessLoad, LoadError> {
        process_load::process_load(pid)
    }

    fn logical_cpus(&mut self) -> Option<u32> {
        process_load::logical_cpus()
    }

    fn own_pid(&self) -> u32 {
        std::process::id()
    }
}

#[derive(Debug, Clone, Copy)]
struct Window {
    taken: Stamp,
    interval: Duration,
    cpus: u32,
}

/// CPU time summed over the processes that had a baseline.
#[derive(Debug, Default)]
struct Tally {
    cpu_ns: u64,
    /// At least one process had a usable baseline.
    timed: bool,
    rss_bytes: u64,
    /// At least one process had a resident size.
    sized: bool,
    processes: u32,
    partial: bool,
}

/// Turns successive process scans into pane rows.
pub(crate) struct PaneMeter<S> {
    source: S,
    /// CPU time per (pid, start) at the previous scan.
    baselines: HashMap<(u32, u64), u64>,
    previous: Option<Window>,
    /// Pane id → the (pid, start) its root was first seen with.
    roots: HashMap<String, (u32, u64)>,
}

/// One scan's view: who is whose child, and each process read at most once.
struct Scan<'a, S> {
    source: &'a mut S,
    children: HashMap<u32, Vec<u32>>,
    loads: HashMap<u32, Result<ProcessLoad, LoadError>>,
    reads: usize,
}

impl<S: ProcessSource> Scan<'_, S> {
    /// `None` once the per-scan budget is spent.
    fn load(&mut self, pid: u32) -> Option<Result<ProcessLoad, LoadError>> {
        if let Some(load) = self.loads.get(&pid) {
            return Some(*load);
        }
        if self.reads >= MAX_PROCESSES {
            return None;
        }
        self.reads += 1;
        let load = self.source.load(pid);
        self.loads.insert(pid, load);
        Some(load)
    }
}

impl<S: ProcessSource> PaneMeter<S> {
    pub(crate) fn new(source: S) -> Self {
        Self {
            source,
            baselines: HashMap::new(),
            previous: None,
            roots: HashMap::new(),
        }
    }

    /// One scan of `roots`, sampled every `interval`. `now` is read once the
    /// enumeration is done, just before the per-process reads, so the time a
    /// slow enumeration takes does not skew the CPU window.
    pub(crate) fn read(
        &mut self,
        now: impl FnOnce() -> Stamp,
        interval: Duration,
        roots: &[PaneRoot],
    ) -> PaneReading {
        let Some(list) = self.source.list() else {
            // No enumeration: nothing is known, and the next good scan starts
            // a fresh baseline.
            self.baselines.clear();
            self.previous = None;
            return PaneReading {
                panes: roots
                    .iter()
                    .map(|root| PaneStats {
                        pane_id: root.pane_id.clone(),
                        partial: true,
                        ..PaneStats::default()
                    })
                    .collect(),
                server: None,
            };
        };
        let now = now();
        let cpus = self.source.logical_cpus().filter(|cpus| *cpus > 0);
        // Elapsed time on the monotonic clock: the denominator. A gap on
        // either clock (suspend) or a CPU count change breaks the window.
        let elapsed = self.previous.and_then(|previous| {
            let limit = previous.interval.min(interval).saturating_mul(3);
            (Some(previous.cpus) == cpus && now.since(&previous.taken) <= limit)
                .then(|| {
                    now.monotonic
                        .saturating_duration_since(previous.taken.monotonic)
                })
                .filter(|elapsed| !elapsed.is_zero())
        });
        let capacity_ns = elapsed
            .zip(cpus)
            .map(|(elapsed, cpus)| elapsed.as_nanos() as f64 * f64::from(cpus));

        let own_pid = self.source.own_pid();
        let mut children = HashMap::<u32, Vec<u32>>::new();
        let mut loads = HashMap::new();
        let listed: HashSet<u32> = list.iter().map(|entry| entry.pid).collect();
        for entry in &list {
            if entry.pid != entry.parent_pid {
                children
                    .entry(entry.parent_pid)
                    .or_default()
                    .push(entry.pid);
            }
            if let Some(load) = entry.load {
                loads.insert(entry.pid, Ok(load));
            }
        }
        let mut scan = Scan {
            source: &mut self.source,
            children,
            loads,
            reads: 0,
        };
        let mut next_baselines = HashMap::new();
        // The server row first, so the process budget never crowds it out.
        let server = match scan.load(own_pid) {
            Some(Ok(load)) => {
                let mut tally = Tally::default();
                add(
                    &mut tally,
                    own_pid,
                    &load,
                    &self.baselines,
                    &mut next_baselines,
                );
                Some(ServerStats {
                    cpu_percent: percent(&tally, capacity_ns),
                    rss_bytes: tally.sized.then_some(tally.rss_bytes),
                })
            }
            _ => None,
        };

        // Every root is checked before any tree is walked: a stale root
        // reserves no subtree, and each pane gets its root's figures before
        // the budget goes to large trees.
        let mut resolved = Vec::with_capacity(roots.len());
        let mut root_pids = HashSet::new();
        let mut live_ids = HashSet::new();
        for root in roots {
            live_ids.insert(root.pane_id.as_str());
            let resolution = match root.pid {
                Some(pid)
                    if listed.contains(&pid) && pid != own_pid && !root_pids.contains(&pid) =>
                {
                    resolve_root(&mut scan, &mut self.roots, &root.pane_id, pid)
                }
                _ => RootState::Empty,
            };
            if let RootState::Live(pid, _) = resolution {
                root_pids.insert(pid);
            }
            resolved.push(resolution);
        }
        self.roots
            .retain(|pane_id, _| live_ids.contains(pane_id.as_str()));

        let mut panes = Vec::with_capacity(roots.len());
        for (root, resolution) in roots.iter().zip(resolved) {
            let tally = match resolution {
                RootState::Live(pid, load) => {
                    let mut tally = Tally::default();
                    add(&mut tally, pid, &load, &self.baselines, &mut next_baselines);
                    walk_tree(
                        &mut scan,
                        &mut tally,
                        (pid, load.start),
                        &root_pids,
                        own_pid,
                        &self.baselines,
                        &mut next_baselines,
                    );
                    tally
                }
                RootState::Empty => Tally::default(),
                RootState::Unreadable => Tally {
                    partial: true,
                    ..Tally::default()
                },
            };
            panes.push(row(&root.pane_id, &tally, capacity_ns));
        }

        self.baselines = next_baselines;
        self.previous = cpus.map(|cpus| Window {
            taken: now,
            interval,
            cpus,
        });
        PaneReading { panes, server }
    }
}

/// A pane root after its identity check.
enum RootState {
    Live(u32, ProcessLoad),
    /// No root, a root that exited, or a pid reused by another process.
    Empty,
    /// The root could not be read (or the budget ran out).
    Unreadable,
}

/// Reads a pane root and checks it is still the process first seen under
/// that pane id.
fn resolve_root<S: ProcessSource>(
    scan: &mut Scan<'_, S>,
    pinned: &mut HashMap<String, (u32, u64)>,
    pane_id: &str,
    root_pid: u32,
) -> RootState {
    let root = match scan.load(root_pid) {
        Some(Ok(load)) => load,
        Some(Err(LoadError::Gone)) => return RootState::Empty,
        Some(Err(LoadError::Denied)) | None => return RootState::Unreadable,
    };
    match pinned.get(pane_id) {
        // The pane's root exited and its pid was reused.
        Some(&(pid, start)) if pid == root_pid && start != root.start => RootState::Empty,
        Some(&(pid, _)) if pid == root_pid => RootState::Live(root_pid, root),
        _ => {
            pinned.insert(pane_id.to_string(), (root_pid, root.start));
            RootState::Live(root_pid, root)
        }
    }
}

/// Adds every live descendant of `root` to `tally`.
fn walk_tree<S: ProcessSource>(
    scan: &mut Scan<'_, S>,
    tally: &mut Tally,
    root: (u32, u64),
    root_pids: &HashSet<u32>,
    own_pid: u32,
    baselines: &HashMap<(u32, u64), u64>,
    next_baselines: &mut HashMap<(u32, u64), u64>,
) {
    let mut visited = HashSet::from([root.0]);
    let mut queue = VecDeque::from([root]);
    while let Some((parent, parent_start)) = queue.pop_front() {
        let Some(kids) = scan.children.get(&parent).cloned() else {
            continue;
        };
        for pid in kids {
            // Another pane's root and its tree belong to that pane. The
            // server is its own row; its helpers are server work, not the
            // pane's.
            if pid == own_pid || root_pids.contains(&pid) || !visited.insert(pid) {
                continue;
            }
            match scan.load(pid) {
                // Read under another parent: the pid was reused after the
                // enumeration.
                Some(Ok(load)) if load.parent_pid.is_some_and(|read| read != parent) => {}
                Some(Ok(load)) if load.start >= parent_start => {
                    add(tally, pid, &load, baselines, next_baselines);
                    queue.push_back((pid, load.start));
                }
                // Older than its parent: the listed parent pid was reused.
                Some(Ok(_)) => {}
                Some(Err(LoadError::Gone)) => {}
                // Unreadable: its children cannot be checked against its
                // start, so they are left out too.
                Some(Err(LoadError::Denied)) | None => tally.partial = true,
            }
        }
    }
}

fn add(
    tally: &mut Tally,
    pid: u32,
    load: &ProcessLoad,
    baselines: &HashMap<(u32, u64), u64>,
    next_baselines: &mut HashMap<(u32, u64), u64>,
) {
    let key = (pid, load.start);
    tally.processes = tally.processes.saturating_add(1);
    match load.rss_bytes {
        Some(rss) => {
            tally.rss_bytes = tally.rss_bytes.saturating_add(rss);
            tally.sized = true;
        }
        // The memory total is missing a part.
        None => tally.partial = true,
    }
    if let Some(&before) = baselines.get(&key) {
        // CPU time never runs backwards for one process; if it did, the
        // reading is discarded and the new value is the baseline.
        if let Some(delta) = load.cpu_ns.checked_sub(before) {
            tally.cpu_ns = tally.cpu_ns.saturating_add(delta);
            tally.timed = true;
        }
    }
    next_baselines.insert(key, load.cpu_ns);
}

fn percent(tally: &Tally, capacity_ns: Option<f64>) -> Option<f32> {
    let capacity = capacity_ns.filter(|capacity| *capacity > 0.0)?;
    // Each process's time is read a moment apart from the clock, so a busy
    // pane can overshoot slightly.
    tally
        .timed
        .then(|| (tally.cpu_ns as f64 / capacity * 100.0).clamp(0.0, 100.0) as f32)
}

fn row(pane_id: &str, tally: &Tally, capacity_ns: Option<f64>) -> PaneStats {
    PaneStats {
        pane_id: pane_id.to_string(),
        cpu_percent: percent(tally, capacity_ns),
        rss_bytes: tally.sized.then_some(tally.rss_bytes),
        processes: tally.processes,
        partial: tally.partial,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Instant, SystemTime};

    const INTERVAL: Duration = Duration::from_secs(1);
    const SERVER: u32 = 100;
    const SECOND: u64 = 1_000_000_000;

    #[derive(Debug, Clone)]
    struct Proc {
        pid: u32,
        parent: u32,
        start: u64,
        cpu_ns: u64,
        rss: Option<u64>,
        /// What `load` answers instead of the figures.
        fails: Option<LoadError>,
        /// Listed, but gone by the time it is read.
        exits_after_list: bool,
        /// The parent a read reports, when it differs from the listed one.
        read_parent: Option<u32>,
    }

    fn proc(pid: u32, parent: u32, start: u64) -> Proc {
        Proc {
            pid,
            parent,
            start,
            cpu_ns: 0,
            rss: Some(1000),
            fails: None,
            exits_after_list: false,
            read_parent: None,
        }
    }

    #[derive(Default)]
    struct FakeProcesses {
        procs: Vec<Proc>,
        cpus: u32,
        lists: Arc<AtomicUsize>,
        loads: usize,
        list_fails: bool,
        /// Hand the figures out with the enumeration, as Linux does.
        preload: bool,
    }

    impl Proc {
        fn load(&self) -> ProcessLoad {
            ProcessLoad {
                start: self.start,
                parent_pid: Some(self.read_parent.unwrap_or(self.parent)),
                cpu_ns: self.cpu_ns,
                rss_bytes: self.rss,
            }
        }
    }

    impl FakeProcesses {
        fn set(&mut self, pid: u32, edit: impl FnOnce(&mut Proc)) {
            edit(self.procs.iter_mut().find(|p| p.pid == pid).unwrap());
        }
    }

    impl ProcessSource for FakeProcesses {
        fn list(&mut self) -> Option<Vec<ProcessEntry>> {
            self.lists.fetch_add(1, Ordering::SeqCst);
            (!self.list_fails).then(|| {
                self.procs
                    .iter()
                    .map(|p| ProcessEntry {
                        pid: p.pid,
                        parent_pid: p.parent,
                        load: self.preload.then(|| p.load()),
                    })
                    .collect()
            })
        }

        fn load(&mut self, pid: u32) -> Result<ProcessLoad, LoadError> {
            self.loads += 1;
            let p = self
                .procs
                .iter()
                .find(|p| p.pid == pid)
                .ok_or(LoadError::Gone)?;
            if p.exits_after_list {
                return Err(LoadError::Gone);
            }
            if let Some(error) = p.fails {
                return Err(error);
            }
            Ok(p.load())
        }

        fn logical_cpus(&mut self) -> Option<u32> {
            Some(self.cpus)
        }

        fn own_pid(&self) -> u32 {
            SERVER
        }
    }

    struct Clock(Instant, SystemTime);

    impl Clock {
        fn new() -> Self {
            Self(
                Instant::now(),
                SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000),
            )
        }

        fn at(&self, seconds: u64) -> Stamp {
            let offset = Duration::from_secs(seconds);
            Stamp {
                monotonic: self.0 + offset,
                wall: self.1 + offset,
            }
        }
    }

    fn roots(list: &[(&str, Option<u32>)]) -> Vec<PaneRoot> {
        list.iter()
            .map(|(id, pid)| PaneRoot {
                pane_id: (*id).into(),
                pid: *pid,
            })
            .collect()
    }

    /// A server (pid 100) with one pane: shell 200 → child 201 → grandchild 202.
    fn one_pane() -> PaneMeter<FakeProcesses> {
        PaneMeter::new(FakeProcesses {
            procs: vec![
                proc(SERVER, 1, 10),
                proc(200, SERVER, 20),
                proc(201, 200, 21),
                proc(202, 201, 22),
                proc(999, 1, 5),
            ],
            cpus: 4,
            ..FakeProcesses::default()
        })
    }

    fn pane<'a>(reading: &'a PaneReading, id: &str) -> &'a PaneStats {
        reading.panes.iter().find(|p| p.pane_id == id).unwrap()
    }

    #[test]
    fn first_scan_has_memory_and_counts_but_no_cpu() {
        let clock = Clock::new();
        let mut meter = one_pane();
        let reading = meter.read(|| clock.at(0), INTERVAL, &roots(&[("w1-1", Some(200))]));
        let row = pane(&reading, "w1-1");
        assert_eq!(
            row.processes, 3,
            "root, child, grandchild; not the stranger"
        );
        assert_eq!(row.rss_bytes, Some(3000));
        assert_eq!(row.cpu_percent, None);
        assert!(!row.partial);
        let server = reading.server.unwrap();
        assert_eq!((server.cpu_percent, server.rss_bytes), (None, Some(1000)));
    }

    #[test]
    fn one_busy_core_of_four_reads_twenty_five_percent() {
        let clock = Clock::new();
        let mut meter = one_pane();
        let panes = roots(&[("w1-1", Some(200))]);
        meter.read(|| clock.at(0), INTERVAL, &panes);
        // Over one second the grandchild ran one full core; the server half one.
        meter.source.set(202, |p| p.cpu_ns = SECOND);
        meter.source.set(SERVER, |p| p.cpu_ns = SECOND / 2);
        let reading = meter.read(|| clock.at(1), INTERVAL, &panes);
        assert_eq!(pane(&reading, "w1-1").cpu_percent, Some(25.0));
        assert_eq!(reading.server.unwrap().cpu_percent, Some(12.5));
    }

    #[test]
    fn fifteen_panes_take_one_enumeration_per_scan() {
        let clock = Clock::new();
        let mut procs = vec![proc(SERVER, 1, 10)];
        let mut panes = Vec::new();
        for index in 0..15u32 {
            let shell = 1000 + index * 10;
            procs.push(proc(shell, SERVER, 20));
            procs.push(proc(shell + 1, shell, 21));
            panes.push(PaneRoot {
                pane_id: format!("w1-{index}"),
                pid: Some(shell),
            });
        }
        let mut meter = PaneMeter::new(FakeProcesses {
            procs,
            cpus: 8,
            ..FakeProcesses::default()
        });
        let reading = meter.read(|| clock.at(0), INTERVAL, &panes);
        assert_eq!(meter.source.lists.load(Ordering::SeqCst), 1);
        assert_eq!(meter.source.loads, 31, "each process once, plus the server");
        assert!(reading.panes.iter().all(|row| row.processes == 2));
        meter.read(|| clock.at(1), INTERVAL, &panes);
        assert_eq!(meter.source.lists.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_reused_root_pid_empties_the_row() {
        let clock = Clock::new();
        let mut meter = one_pane();
        let panes = roots(&[("w1-1", Some(200))]);
        meter.read(|| clock.at(0), INTERVAL, &panes);
        // The shell exited and an unrelated process got pid 200.
        meter.source.set(200, |p| {
            p.start = 50;
            p.parent = 1;
        });
        let reading = meter.read(|| clock.at(1), INTERVAL, &panes);
        let row = pane(&reading, "w1-1");
        assert_eq!(
            (row.processes, row.rss_bytes, row.cpu_percent),
            (0, None, None)
        );
        // A new root pid for the pane (respawn) is pinned afresh.
        meter.source.procs.push(proc(300, SERVER, 60));
        let reading = meter.read(|| clock.at(2), INTERVAL, &roots(&[("w1-1", Some(300))]));
        assert_eq!(pane(&reading, "w1-1").processes, 1);
    }

    #[test]
    fn a_child_older_than_its_parent_is_not_its_child() {
        let clock = Clock::new();
        let mut meter = one_pane();
        // 203 lists 201 as parent, but started before 201: its real parent
        // died and 201 reused that pid (Windows).
        meter.source.procs.push(proc(203, 201, 15));
        let reading = meter.read(|| clock.at(0), INTERVAL, &roots(&[("w1-1", Some(200))]));
        assert_eq!(pane(&reading, "w1-1").processes, 3);
    }

    #[test]
    fn a_reused_child_pid_never_carries_the_old_baseline() {
        let clock = Clock::new();
        let mut meter = one_pane();
        let panes = roots(&[("w1-1", Some(200))]);
        meter.source.set(202, |p| p.cpu_ns = 50 * SECOND);
        meter.read(|| clock.at(0), INTERVAL, &panes);
        // 202 exited; a new 202 (later start) has more CPU time than the old
        // one had, so only the identity keeps it from reading as a delta.
        meter.source.set(202, |p| {
            p.start = 30;
            p.cpu_ns = 60 * SECOND;
        });
        let reading = meter.read(|| clock.at(1), INTERVAL, &panes);
        assert_eq!(
            pane(&reading, "w1-1").cpu_percent,
            Some(0.0),
            "root and child timed at zero; the new 202 has no baseline"
        );
    }

    #[test]
    fn churn_between_list_and_read_is_not_partial() {
        let clock = Clock::new();
        let mut meter = one_pane();
        meter.source.set(201, |p| p.exits_after_list = true);
        let reading = meter.read(|| clock.at(0), INTERVAL, &roots(&[("w1-1", Some(200))]));
        let row = pane(&reading, "w1-1");
        assert_eq!(row.processes, 1, "201 gone; 202 is unreachable through it");
        assert!(!row.partial);
        // A process that starts between scans appears, untimed at first.
        let mut meter = one_pane();
        let panes = roots(&[("w1-1", Some(200))]);
        meter.read(|| clock.at(0), INTERVAL, &panes);
        meter.source.procs.push(Proc {
            cpu_ns: 5 * SECOND,
            ..proc(204, 200, 40)
        });
        let reading = meter.read(|| clock.at(1), INTERVAL, &panes);
        let row = pane(&reading, "w1-1");
        assert_eq!(row.processes, 4);
        assert_eq!(
            row.cpu_percent,
            Some(0.0),
            "its first reading is a baseline"
        );
    }

    #[test]
    fn nested_roots_count_each_process_once() {
        let clock = Clock::new();
        let mut meter = one_pane();
        // Pane B's root (201) sits inside pane A's tree.
        let panes = roots(&[("a", Some(200)), ("b", Some(201))]);
        meter.read(|| clock.at(0), INTERVAL, &panes);
        meter.source.set(202, |p| p.cpu_ns = SECOND);
        let reading = meter.read(|| clock.at(1), INTERVAL, &panes);
        assert_eq!(pane(&reading, "a").processes, 1);
        assert_eq!(pane(&reading, "b").processes, 2);
        assert_eq!(pane(&reading, "a").cpu_percent, Some(0.0));
        assert_eq!(pane(&reading, "b").cpu_percent, Some(25.0));
        // Two panes naming the same root: the first one owns it.
        let reading = meter.read(
            || clock.at(2),
            INTERVAL,
            &roots(&[("a", Some(200)), ("c", Some(200))]),
        );
        assert_eq!(pane(&reading, "a").processes, 3);
        assert_eq!(pane(&reading, "c").processes, 0);
    }

    #[test]
    fn a_denied_process_marks_the_row_partial() {
        let clock = Clock::new();
        let mut meter = one_pane();
        meter.source.set(201, |p| p.fails = Some(LoadError::Denied));
        let reading = meter.read(|| clock.at(0), INTERVAL, &roots(&[("w1-1", Some(200))]));
        let row = pane(&reading, "w1-1");
        assert!(row.partial);
        assert_eq!(row.processes, 1, "202 sits under the unreadable 201");
        // A denied root: nothing known, partial.
        let mut meter = one_pane();
        meter.source.set(200, |p| p.fails = Some(LoadError::Denied));
        let reading = meter.read(|| clock.at(0), INTERVAL, &roots(&[("w1-1", Some(200))]));
        let row = pane(&reading, "w1-1");
        assert!(row.partial && row.processes == 0 && row.rss_bytes.is_none());
    }

    #[test]
    fn a_root_handed_off_from_another_server_is_still_counted() {
        // After a server handoff the pane shells are no children of this
        // server (reparented to init, or a dead parent pid on Windows).
        let clock = Clock::new();
        let mut meter = one_pane();
        meter.source.set(200, |p| p.parent = 1);
        let panes = roots(&[("w1-1", Some(200))]);
        meter.read(|| clock.at(0), INTERVAL, &panes);
        meter.source.set(201, |p| p.cpu_ns = SECOND * 2);
        let reading = meter.read(|| clock.at(1), INTERVAL, &panes);
        let row = pane(&reading, "w1-1");
        assert_eq!(row.processes, 3);
        assert_eq!(row.cpu_percent, Some(50.0));
        // The same process under a new pane id keeps its baseline.
        meter.source.set(201, |p| p.cpu_ns = SECOND * 3);
        let reading = meter.read(|| clock.at(2), INTERVAL, &roots(&[("w2-1", Some(200))]));
        assert_eq!(pane(&reading, "w2-1").cpu_percent, Some(25.0));
    }

    #[test]
    fn gaps_and_cpu_count_changes_reset_cpu() {
        let clock = Clock::new();
        let mut meter = one_pane();
        let panes = roots(&[("w1-1", Some(200))]);
        meter.read(|| clock.at(0), INTERVAL, &panes);
        meter.source.set(202, |p| p.cpu_ns = SECOND);
        let reading = meter.read(|| clock.at(4), INTERVAL, &panes);
        assert_eq!(
            pane(&reading, "w1-1").cpu_percent,
            None,
            "4 s > 3 intervals"
        );
        meter.source.set(202, |p| p.cpu_ns = 2 * SECOND);
        let reading = meter.read(|| clock.at(5), INTERVAL, &panes);
        assert_eq!(pane(&reading, "w1-1").cpu_percent, Some(25.0));
        meter.source.cpus = 8;
        let reading = meter.read(|| clock.at(6), INTERVAL, &panes);
        assert_eq!(
            pane(&reading, "w1-1").cpu_percent,
            None,
            "CPU count changed"
        );
    }

    #[test]
    fn cpu_is_clamped_and_regressions_are_dropped() {
        let clock = Clock::new();
        let mut meter = one_pane();
        let panes = roots(&[("w1-1", Some(200))]);
        meter.source.set(201, |p| p.cpu_ns = 10 * SECOND);
        meter.read(|| clock.at(0), INTERVAL, &panes);
        meter.source.set(202, |p| p.cpu_ns = 9 * SECOND);
        meter.source.set(201, |p| p.cpu_ns = SECOND);
        let reading = meter.read(|| clock.at(1), INTERVAL, &panes);
        assert_eq!(pane(&reading, "w1-1").cpu_percent, Some(100.0));
        meter.source.set(202, |p| p.cpu_ns = 9 * SECOND);
        meter.source.set(201, |p| p.cpu_ns = 2 * SECOND);
        let reading = meter.read(|| clock.at(2), INTERVAL, &panes);
        assert_eq!(
            pane(&reading, "w1-1").cpu_percent,
            Some(25.0),
            "201's regressed reading became its new baseline"
        );
    }

    #[test]
    fn missing_roots_and_failed_enumerations() {
        let clock = Clock::new();
        let mut meter = one_pane();
        let reading = meter.read(
            || clock.at(0),
            INTERVAL,
            &roots(&[
                ("none", None),
                ("gone", Some(4242)),
                ("server", Some(SERVER)),
            ]),
        );
        for row in &reading.panes {
            assert_eq!((row.processes, row.partial), (0, false), "{}", row.pane_id);
        }
        let panes = roots(&[("w1-1", Some(200))]);
        meter.read(|| clock.at(1), INTERVAL, &panes);
        let timed = meter.read(|| clock.at(2), INTERVAL, &panes);
        assert_eq!(
            pane(&timed, "w1-1").cpu_percent,
            Some(0.0),
            "timed before the failure"
        );
        meter.source.list_fails = true;
        let reading = meter.read(|| clock.at(3), INTERVAL, &panes);
        assert!(pane(&reading, "w1-1").partial);
        assert!(reading.server.is_none());
        meter.source.list_fails = false;
        let reading = meter.read(|| clock.at(4), INTERVAL, &panes);
        assert_eq!(pane(&reading, "w1-1").cpu_percent, None, "fresh baseline");
    }

    #[test]
    fn a_child_read_under_another_parent_is_left_out() {
        // 201 was listed under 200, exited, and its pid went to a process
        // under 999 before the read.
        let clock = Clock::new();
        let mut meter = one_pane();
        meter.source.set(201, |p| {
            p.read_parent = Some(999);
            p.start = 40;
        });
        let reading = meter.read(|| clock.at(0), INTERVAL, &roots(&[("w1-1", Some(200))]));
        let row = pane(&reading, "w1-1");
        assert_eq!(row.processes, 1, "neither 201 nor anything listed under it");
        assert!(!row.partial);
    }

    #[test]
    fn a_stale_nested_root_reserves_no_subtree() {
        let clock = Clock::new();
        let mut meter = one_pane();
        let panes = roots(&[("a", Some(200)), ("b", Some(201))]);
        meter.read(|| clock.at(0), INTERVAL, &panes);
        // Pane b's root exited; a new child of 200 got pid 201.
        meter.source.set(201, |p| p.start = 30);
        meter.source.set(202, |p| p.start = 31);
        let reading = meter.read(|| clock.at(1), INTERVAL, &panes);
        assert_eq!(pane(&reading, "b").processes, 0);
        assert_eq!(
            pane(&reading, "a").processes,
            3,
            "a keeps the new 201 and its child"
        );
    }

    #[test]
    fn unknown_memory_marks_the_row_partial() {
        let clock = Clock::new();
        let mut meter = one_pane();
        meter.source.set(202, |p| p.rss = None);
        let reading = meter.read(|| clock.at(0), INTERVAL, &roots(&[("w1-1", Some(200))]));
        let row = pane(&reading, "w1-1");
        assert_eq!(
            (row.processes, row.rss_bytes, row.partial),
            (3, Some(2000), true)
        );
    }

    #[test]
    fn figures_from_the_enumeration_are_not_read_again() {
        let clock = Clock::new();
        let mut meter = one_pane();
        meter.source.preload = true;
        let reading = meter.read(|| clock.at(0), INTERVAL, &roots(&[("w1-1", Some(200))]));
        assert_eq!(pane(&reading, "w1-1").processes, 3);
        assert!(reading.server.is_some());
        assert_eq!(meter.source.loads, 0);
    }

    #[test]
    fn the_clock_is_read_after_the_enumeration() {
        let clock = Clock::new();
        let mut meter = one_pane();
        let lists = meter.source.lists.clone();
        meter.read(
            || {
                assert_eq!(lists.load(Ordering::SeqCst), 1, "enumerated first");
                clock.at(0)
            },
            INTERVAL,
            &roots(&[("w1-1", Some(200))]),
        );
    }

    #[test]
    fn every_root_is_read_before_the_budget_goes_to_trees() {
        let clock = Clock::new();
        let mut procs = vec![
            proc(SERVER, 1, 10),
            proc(200, SERVER, 20),
            proc(300, SERVER, 20),
        ];
        for pid in 0..MAX_PROCESSES as u32 {
            procs.push(proc(10_000 + pid, 200, 30));
        }
        let mut meter = PaneMeter::new(FakeProcesses {
            procs,
            cpus: 4,
            ..FakeProcesses::default()
        });
        let reading = meter.read(
            || clock.at(0),
            INTERVAL,
            &roots(&[("big", Some(200)), ("small", Some(300))]),
        );
        assert!(pane(&reading, "big").partial);
        let small = pane(&reading, "small");
        assert_eq!((small.processes, small.partial), (1, false));
    }

    #[test]
    fn the_process_budget_marks_the_rest_partial() {
        let clock = Clock::new();
        let mut procs = vec![proc(SERVER, 1, 10), proc(200, SERVER, 20)];
        for pid in 0..MAX_PROCESSES as u32 {
            procs.push(proc(10_000 + pid, 200, 30));
        }
        let mut meter = PaneMeter::new(FakeProcesses {
            procs,
            cpus: 4,
            ..FakeProcesses::default()
        });
        let reading = meter.read(|| clock.at(0), INTERVAL, &roots(&[("w1-1", Some(200))]));
        let row = pane(&reading, "w1-1");
        assert!(row.partial);
        assert_eq!(
            row.processes as usize,
            MAX_PROCESSES - 1,
            "the server took one read"
        );
        assert_eq!(meter.source.loads, MAX_PROCESSES);
        assert!(reading.server.is_some(), "the server row is read first");
    }

    #[test]
    fn closed_panes_drop_their_pins_and_baselines() {
        let clock = Clock::new();
        let mut meter = one_pane();
        meter.read(|| clock.at(0), INTERVAL, &roots(&[("w1-1", Some(200))]));
        assert_eq!(meter.roots.len(), 1);
        meter.read(|| clock.at(1), INTERVAL, &[]);
        assert!(meter.roots.is_empty());
        assert_eq!(meter.baselines.len(), 1, "only the server row");
    }

    /// The live path: this test process stands in for a pane root.
    #[test]
    fn platform_processes_read_this_process() {
        if process_load::process_list().is_none() {
            return;
        }
        let mut meter = PaneMeter::new(PlatformProcesses);
        let me = std::process::id();
        // Our own pid is also the "server" pid; use the parent as the root so
        // the test process is inside the tree.
        let parent = process_load::process_list()
            .unwrap()
            .into_iter()
            .find(|entry| entry.pid == me)
            .map(|entry| entry.parent_pid)
            .unwrap();
        let reading = meter.read(Stamp::now, INTERVAL, &roots(&[("p", Some(parent))]));
        let row = pane(&reading, "p");
        assert!(row.processes >= 1, "the parent itself");
        let server = reading.server.expect("own row");
        assert!(server.rss_bytes.is_some_and(|rss| rss > 0));
    }
}
