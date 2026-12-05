//! Fork: macOS per-process figures for the system meter's pane rows.
//! Compiled on macOS only.

use std::sync::OnceLock;

use crate::platform::process_load::{LoadError, ProcessEntry, ProcessLoad};

/// Mach absolute-time units to nanoseconds (1/1 on Intel, 125/3 on Apple
/// silicon); `pti_total_user`/`pti_total_system` are in those units.
/// libc marks the mach bindings deprecated in favour of the `mach2` crate;
/// this one call does not warrant the dependency.
#[allow(deprecated)]
fn timebase() -> Option<(u64, u64)> {
    static VALUE: OnceLock<Option<(u64, u64)>> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let mut info = libc::mach_timebase_info { numer: 0, denom: 0 };
        // SAFETY: `info` is a live mach_timebase_info.
        let status = unsafe { libc::mach_timebase_info(&mut info) };
        (status == 0 && info.numer > 0 && info.denom > 0)
            .then_some((u64::from(info.numer), u64::from(info.denom)))
    })
}

fn task_all_info(pid: u32) -> Result<libc::proc_taskallinfo, LoadError> {
    // SAFETY: an all-zero proc_taskallinfo is a valid plain C struct.
    let mut info: libc::proc_taskallinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_taskallinfo>() as libc::c_int;
    // SAFETY: `info` is live and `size` is its size in bytes.
    let read = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTASKALLINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    if read == size {
        return Ok(info);
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::EPERM) | Some(libc::EACCES) => Err(LoadError::Denied),
        _ => Err(LoadError::Gone),
    }
}

/// The parent from the short BSD info, which the kernel gives out for
/// processes of other users too (the full info it does not).
fn parent_pid(pid: u32) -> Option<u32> {
    // SAFETY: an all-zero proc_bsdshortinfo is a valid plain C struct.
    let mut info: libc::proc_bsdshortinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdshortinfo>() as libc::c_int;
    // SAFETY: `info` is live and `size` is its size in bytes.
    let read = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDT_SHORTBSDINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    (read == size).then_some(info.pbsi_ppid)
}

/// Every pid with its parent.
pub(crate) fn process_list() -> Option<Vec<ProcessEntry>> {
    let pids = super::all_pids();
    if pids.is_empty() {
        return None;
    }
    Some(
        pids.into_iter()
            .filter_map(|pid| {
                parent_pid(pid).map(|parent_pid| ProcessEntry {
                    pid,
                    parent_pid,
                    load: None,
                })
            })
            .collect(),
    )
}

pub(crate) fn process_load(pid: u32) -> Result<ProcessLoad, LoadError> {
    let info = task_all_info(pid)?;
    if info.pbsd.pbi_status == libc::SZOMB {
        return Err(LoadError::Gone);
    }
    let (numer, denom) = timebase().ok_or(LoadError::Denied)?;
    let ticks = info
        .ptinfo
        .pti_total_user
        .saturating_add(info.ptinfo.pti_total_system);
    let cpu_ns = u64::try_from(u128::from(ticks) * u128::from(numer) / u128::from(denom))
        .unwrap_or(u64::MAX);
    Ok(ProcessLoad {
        start: info
            .pbsd
            .pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(info.pbsd.pbi_start_tvusec),
        parent_pid: Some(info.pbsd.pbi_ppid),
        cpu_ns,
        rss_bytes: Some(info.ptinfo.pti_resident_size),
    })
}

pub(crate) fn logical_cpus() -> Option<u32> {
    super::system_load::cpu_counters().map(|counters| counters.cpus)
}
