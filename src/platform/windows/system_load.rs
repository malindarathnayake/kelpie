//! Fork: Windows CPU and memory counters for the system meter (spec 0.3.5 §2).

use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::{
    GetActiveProcessorCount, GetActiveProcessorGroupCount, GetSystemTimes, ALL_PROCESSOR_GROUPS,
};

use crate::platform::system_load::{CpuCounters, MemoryLoad};

fn ticks(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

/// `GetSystemTimes` in 100 ns units. Kernel time includes idle time, so
/// busy = kernel + user − idle.
///
/// With more than one processor group (over 64 logical CPUs) the call is not
/// documented to cover every group, so the host CPU figure is left out rather
/// than shown for part of the machine.
pub(crate) fn cpu_counters() -> Option<CpuCounters> {
    // SAFETY: no arguments.
    if unsafe { GetActiveProcessorGroupCount() } != 1 {
        return None;
    }
    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: the three out-pointers are live locals.
    let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
    if ok == 0 {
        return None;
    }
    let total = ticks(kernel).checked_add(ticks(user))?;
    // SAFETY: no memory arguments. Zero means the call failed.
    let cpus = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) };
    (cpus > 0).then_some(CpuCounters {
        busy: total.checked_sub(ticks(idle))?,
        idle: ticks(idle),
        iowait: 0,
        cpus,
    })
}

/// `GlobalMemoryStatusEx`: total minus available physical memory.
pub(crate) fn memory_load() -> Option<MemoryLoad> {
    let mut status = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `status` is a correctly sized MEMORYSTATUSEX with dwLength set.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    if ok == 0 {
        return None;
    }
    MemoryLoad::from_available(status.ullTotalPhys, status.ullAvailPhys)
}
