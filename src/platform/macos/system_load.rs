//! Fork: macOS CPU and memory counters for the system meter (spec 0.3.5 §2).
//! Compiled on macOS only; not yet run on a Mac.

use crate::platform::system_load::{CpuCounters, MemoryLoad};

/// The Mach host port, looked up once: every `mach_host_self` call adds a
/// port reference.
fn mach_host() -> libc::mach_port_t {
    static HOST: std::sync::OnceLock<libc::mach_port_t> = std::sync::OnceLock::new();
    // SAFETY: no arguments; returns the host name port for this task.
    #[allow(deprecated)]
    *HOST.get_or_init(|| unsafe { libc::mach_host_self() })
}

/// `HOST_CPU_LOAD_INFO` tick counters (32-bit, they wrap; a wrap reads as a
/// regression and resets the baseline).
pub(crate) fn cpu_counters() -> Option<CpuCounters> {
    let mut info = libc::host_cpu_load_info {
        cpu_ticks: [0; libc::CPU_STATE_MAX as usize],
    };
    let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
    // SAFETY: `info` is a live host_cpu_load_info and `count` holds its size
    // in natural_t units, as HOST_CPU_LOAD_INFO expects.
    let status = unsafe {
        libc::host_statistics(
            mach_host(),
            libc::HOST_CPU_LOAD_INFO,
            (&raw mut info).cast(),
            &mut count,
        )
    };
    if status != libc::KERN_SUCCESS {
        return None;
    }
    let tick = |state: libc::c_int| u64::from(info.cpu_ticks[state as usize]);
    // SAFETY: sysconf has no memory-safety preconditions.
    let cpus = u32::try_from(unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }).ok()?;
    (cpus > 0).then(|| CpuCounters {
        busy: tick(libc::CPU_STATE_USER)
            + tick(libc::CPU_STATE_SYSTEM)
            + tick(libc::CPU_STATE_NICE),
        idle: tick(libc::CPU_STATE_IDLE),
        iowait: 0,
        cpus,
    })
}

/// total − (free + inactive) pages; total from `hw.memsize`.
pub(crate) fn memory_load() -> Option<MemoryLoad> {
    let mut total: u64 = 0;
    let mut size = std::mem::size_of::<u64>();
    // SAFETY: the name is NUL-terminated and `total`/`size` describe a live
    // u64 buffer; no new value is written.
    let status = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&raw mut total).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 || size != std::mem::size_of::<u64>() {
        return None;
    }
    // SAFETY: zeroed is a valid vm_statistics64 (plain integers).
    let mut stats: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: `stats` is a live vm_statistics64 and `count` holds its size in
    // integer_t units, as HOST_VM_INFO64 expects.
    let status = unsafe {
        libc::host_statistics64(
            mach_host(),
            libc::HOST_VM_INFO64,
            (&raw mut stats).cast(),
            &mut count,
        )
    };
    if status != libc::KERN_SUCCESS {
        return None;
    }
    // SAFETY: vm_page_size is set by the runtime before main.
    let page = u64::try_from(unsafe { libc::vm_page_size }).ok()?;
    let pages = u64::from(stats.free_count) + u64::from(stats.inactive_count);
    MemoryLoad::from_available(total, pages.checked_mul(page)?)
}
