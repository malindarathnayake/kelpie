//! Fork: whole-machine CPU and memory counters for the system meter
//! (spec 0.3.5 §2). Each call is one cheap read: Windows asks the kernel,
//! Linux reads `/proc/stat` and `/proc/meminfo`, macOS asks the Mach host.
//! The native reads live in the matching platform module; this file holds the
//! shared types and the `/proc` parsers, which are tested on every platform.
//! The delta math lives in `crate::system_stats::host`.

/// Cumulative CPU time across all logical CPUs, in the platform's own unit.
/// Only differences between two readings mean anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CpuCounters {
    /// Time spent executing.
    pub(crate) busy: u64,
    /// Idle time.
    pub(crate) idle: u64,
    /// Idle time waiting on I/O (Linux only; zero elsewhere). Kept apart
    /// because the kernel may move it backwards.
    pub(crate) iowait: u64,
    /// Logical CPUs the counters cover, at least one; a change resets the
    /// baseline.
    pub(crate) cpus: u32,
}

/// Physical memory in use (total minus available) and installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MemoryLoad {
    pub(crate) used_bytes: u64,
    pub(crate) total_bytes: u64,
}

impl MemoryLoad {
    /// `None` unless `available` fits inside a non-zero `total`.
    pub(crate) fn from_available(total_bytes: u64, available_bytes: u64) -> Option<Self> {
        (total_bytes > 0 && available_bytes <= total_bytes).then(|| Self {
            used_bytes: total_bytes - available_bytes,
            total_bytes,
        })
    }
}

#[cfg(windows)]
pub(crate) use super::windows::system_load::{cpu_counters, memory_load};

#[cfg(target_os = "linux")]
pub(crate) use super::linux::system_load::{cpu_counters, memory_load};

#[cfg(target_os = "macos")]
pub(crate) use super::macos::system_load::{cpu_counters, memory_load};

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub(crate) fn cpu_counters() -> Option<CpuCounters> {
    None
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub(crate) fn memory_load() -> Option<MemoryLoad> {
    None
}

/// The leading `cpu` lines of `/proc/stat`: the aggregate line, then one per
/// online CPU. Reading stops at the first other line, so the long `intr` row
/// is never copied. busy = user + nice + system + irq + softirq + steal;
/// idle = idle; iowait apart. guest and guest_nice are already inside user and
/// nice, so they are not added again.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_proc_stat(stat: impl std::io::BufRead) -> Option<CpuCounters> {
    let mut lines = stat.lines();
    let aggregate = lines.next()?.ok()?;
    let fields = aggregate
        .strip_prefix("cpu ")?
        .split_whitespace()
        .map(|field| field.parse::<u64>().ok())
        .collect::<Option<Vec<u64>>>()?;
    // user nice system idle are always there; later kernels add the rest.
    if fields.len() < 4 {
        return None;
    }
    let field = |index: usize| fields.get(index).copied().unwrap_or(0);
    let busy = [0, 1, 2, 5, 6, 7]
        .into_iter()
        .try_fold(0u64, |sum, index| sum.checked_add(field(index)))?;
    let mut cpus = 0u32;
    for line in lines {
        let Ok(line) = line else { break };
        let is_cpu_row = line
            .strip_prefix("cpu")
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
        if !is_cpu_row {
            break;
        }
        cpus = cpus.checked_add(1)?;
    }
    (cpus > 0).then_some(CpuCounters {
        busy,
        idle: field(3),
        iowait: field(4),
        cpus,
    })
}

/// MemTotal − MemAvailable from `/proc/meminfo` (values in KiB).
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_meminfo(meminfo: &str) -> Option<MemoryLoad> {
    let kib = |key: &str| -> Option<u64> {
        let line = meminfo
            .lines()
            .find(|line| line.split(':').next() == Some(key))?;
        line.split_whitespace().nth(1)?.parse::<u64>().ok()
    };
    let total = kib("MemTotal")?.checked_mul(1024)?;
    let available = kib("MemAvailable")?.checked_mul(1024)?;
    MemoryLoad::from_available(total, available)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAT: &str = "cpu  100 20 30 400 50 6 7 8 9 10\n\
cpu0 50 10 15 200 25 3 3 4 4 5\n\
cpu1 50 10 15 200 25 3 4 4 5 5\n\
intr 12345\n\
cpu9 this row is past intr and ignored\n";

    fn stat(text: &str) -> Option<CpuCounters> {
        parse_proc_stat(text.as_bytes())
    }

    #[test]
    fn proc_stat_sums_busy_and_keeps_iowait_apart() {
        let counters = stat(STAT).unwrap();
        // user nice system irq softirq steal; guest (9, 10) not added.
        assert_eq!(counters.busy, 100 + 20 + 30 + 6 + 7 + 8);
        assert_eq!(counters.idle, 400);
        assert_eq!(counters.iowait, 50);
        assert_eq!(counters.cpus, 2, "rows after the cpu block are not read");
    }

    #[test]
    fn proc_stat_accepts_old_kernels_and_rejects_garbage() {
        let old = stat("cpu  1 2 3 4\ncpu0 1 2 3 4\n").unwrap();
        assert_eq!((old.busy, old.idle, old.iowait, old.cpus), (6, 4, 0, 1));
        assert_eq!(stat("cpu  1 2 3\ncpu0 1 2 3\n"), None, "too few fields");
        assert_eq!(stat("cpu  1 x 3 4\ncpu0 1 2 3 4\n"), None, "not a number");
        assert_eq!(stat("cpu  1 2 3 4\nintr 1\n"), None, "no cpu rows");
        assert_eq!(stat("intr 1\ncpu  1 2 3 4\n"), None, "aggregate not first");
        assert_eq!(stat(""), None);
    }

    #[test]
    fn meminfo_uses_mem_available() {
        let load = parse_meminfo(
            "MemTotal:       16000000 kB\nMemFree:         1000000 kB\nMemAvailable:    6000000 kB\n",
        )
        .unwrap();
        assert_eq!(load.total_bytes, 16_000_000 * 1024);
        assert_eq!(load.used_bytes, 10_000_000 * 1024);
        assert_eq!(parse_meminfo("MemTotal: 1 kB\n"), None, "no MemAvailable");
    }

    #[test]
    fn inconsistent_memory_is_rejected() {
        assert_eq!(
            parse_meminfo("MemTotal: 100 kB\nMemAvailable: 120 kB\n"),
            None
        );
        assert_eq!(parse_meminfo("MemTotal: 0 kB\nMemAvailable: 0 kB\n"), None);
        assert_eq!(MemoryLoad::from_available(0, 0), None);
        assert_eq!(
            MemoryLoad::from_available(10, 10),
            Some(MemoryLoad {
                used_bytes: 0,
                total_bytes: 10
            })
        );
    }

    #[test]
    fn live_counters_are_sane() {
        // Platforms without a reader answer None; the rest must be coherent.
        if let Some(cpu) = cpu_counters() {
            assert!(cpu.cpus >= 1);
        }
        if let Some(memory) = memory_load() {
            assert!(memory.total_bytes > 0);
            assert!(memory.used_bytes <= memory.total_bytes);
        }
        #[cfg(any(windows, target_os = "linux"))]
        assert!(memory_load().is_some());
    }
}
