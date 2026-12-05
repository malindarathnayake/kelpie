//! Fork: Linux CPU and memory counters for the system meter (spec 0.3.5 §2).

use crate::platform::system_load::{parse_meminfo, parse_proc_stat, CpuCounters, MemoryLoad};

pub(crate) fn cpu_counters() -> Option<CpuCounters> {
    let file = std::fs::File::open("/proc/stat").ok()?;
    parse_proc_stat(std::io::BufReader::new(file))
}

pub(crate) fn memory_load() -> Option<MemoryLoad> {
    parse_meminfo(&std::fs::read_to_string("/proc/meminfo").ok()?)
}
