//! Fork: Linux per-process figures for the system meter's pane rows.

use std::sync::OnceLock;

use crate::platform::process_load::{
    parse_pid_stat, LoadError, PidStat, ProcessEntry, ProcessLoad,
};

fn sysconf(name: libc::c_int) -> Option<u64> {
    // SAFETY: sysconf takes a plain integer name and touches no memory.
    let value = unsafe { libc::sysconf(name) };
    u64::try_from(value).ok().filter(|value| *value > 0)
}

/// Clock ticks per second (USER_HZ), looked up once.
fn ticks_per_second() -> Option<u64> {
    static VALUE: OnceLock<Option<u64>> = OnceLock::new();
    *VALUE.get_or_init(|| sysconf(libc::_SC_CLK_TCK))
}

fn page_size() -> Option<u64> {
    static VALUE: OnceLock<Option<u64>> = OnceLock::new();
    *VALUE.get_or_init(|| sysconf(libc::_SC_PAGESIZE))
}

fn read_stat(pid: u32) -> Result<PidStat, LoadError> {
    match std::fs::read(format!("/proc/{pid}/stat")) {
        Ok(bytes) => parse_pid_stat(&bytes).ok_or(LoadError::Denied),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            Err(LoadError::Denied)
        }
        Err(_) => Err(LoadError::Gone),
    }
}

fn load_from(stat: &PidStat) -> Result<ProcessLoad, LoadError> {
    if matches!(stat.state, 'Z' | 'X' | 'x') {
        return Err(LoadError::Gone);
    }
    let hz = ticks_per_second().ok_or(LoadError::Denied)?;
    let cpu_ns = u128::from(stat.cpu_ticks) * 1_000_000_000 / u128::from(hz);
    Ok(ProcessLoad {
        start: stat.start_ticks,
        parent_pid: Some(stat.parent_pid),
        cpu_ns: u64::try_from(cpu_ns).unwrap_or(u64::MAX),
        rss_bytes: page_size().and_then(|page| stat.rss_pages.checked_mul(page)),
    })
}

/// Every numeric `/proc` entry with its parent and figures, from one walk:
/// the parent is only in `stat`, which also holds the figures. A process
/// whose `stat` cannot be read (gone, or hidden by `hidepid`) is not listed.
pub(crate) fn process_list() -> Option<Vec<ProcessEntry>> {
    let mut list = Vec::new();
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = read_stat(pid) else {
            continue;
        };
        list.push(ProcessEntry {
            pid,
            parent_pid: stat.parent_pid,
            load: load_from(&stat).ok(),
        });
    }
    (!list.is_empty()).then_some(list)
}

pub(crate) fn process_load(pid: u32) -> Result<ProcessLoad, LoadError> {
    load_from(&read_stat(pid)?)
}

/// Online logical CPUs, as the host CPU figure counts them.
pub(crate) fn logical_cpus() -> Option<u32> {
    super::system_load::cpu_counters().map(|counters| counters.cpus)
}
