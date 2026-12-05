//! Fork: Windows per-process figures for the system meter's pane rows.

use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_NO_MORE_FILES, FILETIME, HANDLE,
    INVALID_HANDLE_VALUE, STILL_ACTIVE,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Threading::{
    GetActiveProcessorCount, GetExitCodeProcess, GetProcessTimes, OpenProcess,
    ALL_PROCESSOR_GROUPS, PROCESS_BASIC_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
};

use crate::platform::process_load::{LoadError, ProcessEntry, ProcessLoad};

/// Closes the handle when dropped.
struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle came from a successful open and is closed once.
        unsafe { CloseHandle(self.0) };
    }
}

fn ticks(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

/// One Toolhelp process snapshot: pid and parent pid of every process. The
/// parent pid is recorded at creation and is never updated, so it may name a
/// process that has exited and whose pid was reused; the caller checks starts.
pub(crate) fn process_list() -> Option<Vec<ProcessEntry>> {
    // SAFETY: plain flags; the result is checked before use.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return None;
    }
    let _snapshot = Owned(snapshot);
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut list = Vec::new();
    // SAFETY: `entry` is a live PROCESSENTRY32W with dwSize set.
    let mut ok = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    while ok {
        list.push(ProcessEntry {
            pid: entry.th32ProcessID,
            parent_pid: entry.th32ParentProcessID,
            load: None,
        });
        // SAFETY: as above.
        ok = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }
    // Only the end of the list is a complete walk; any other stop is a failed
    // enumeration, which resets the CPU window rather than hiding panes.
    // SAFETY: no arguments; reads this thread's last error.
    let complete = unsafe { GetLastError() } == ERROR_NO_MORE_FILES;
    (complete && !list.is_empty()).then_some(list)
}

pub(crate) fn process_load(pid: u32) -> Result<ProcessLoad, LoadError> {
    // SAFETY: plain arguments; the handle is checked and owned below.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        // SAFETY: no arguments; reads this thread's last error.
        return Err(match unsafe { GetLastError() } {
            ERROR_ACCESS_DENIED => LoadError::Denied,
            _ => LoadError::Gone,
        });
    }
    let handle = Owned(handle);
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: the handle is open with query rights; the four out-pointers are
    // live locals.
    let ok = unsafe { GetProcessTimes(handle.0, &mut creation, &mut exit, &mut kernel, &mut user) };
    if ok == 0 {
        return Err(LoadError::Denied);
    }
    let mut code = 0u32;
    // SAFETY: the handle is open with query rights; `code` is a live local.
    // A process that exited with code 259 reads as running, which only keeps
    // a finished process in one more scan.
    if unsafe { GetExitCodeProcess(handle.0, &mut code) } == 0 || code != STILL_ACTIVE as u32 {
        // Exited; the handle keeps the object alive but it is no longer live.
        return Err(LoadError::Gone);
    }
    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: `counters` is a live PROCESS_MEMORY_COUNTERS and `cb` its size.
    let memory = unsafe { K32GetProcessMemoryInfo(handle.0, &mut counters, counters.cb) };
    Ok(ProcessLoad {
        start: ticks(creation),
        parent_pid: parent_pid(handle.0),
        // 100 ns units.
        cpu_ns: ticks(kernel)
            .saturating_add(ticks(user))
            .saturating_mul(100),
        rss_bytes: (memory != 0).then_some(counters.WorkingSetSize as u64),
    })
}

/// The parent pid recorded at creation, read from the open handle.
fn parent_pid(process: HANDLE) -> Option<u32> {
    let mut info = PROCESS_BASIC_INFORMATION::default();
    // SAFETY: `info` is a live PROCESS_BASIC_INFORMATION and the length is
    // its size; the return length pointer may be null.
    let status = unsafe {
        NtQueryInformationProcess(
            process,
            ProcessBasicInformation,
            (&raw mut info).cast(),
            std::mem::size_of::<PROCESS_BASIC_INFORMATION>() as u32,
            std::ptr::null_mut(),
        )
    };
    if status < 0 {
        return None;
    }
    u32::try_from(info.InheritedFromUniqueProcessId).ok()
}

/// Logical CPUs across every processor group: process times cover all groups.
pub(crate) fn logical_cpus() -> Option<u32> {
    // SAFETY: no memory arguments. Zero means the call failed.
    let cpus = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) };
    (cpus > 0).then_some(cpus)
}
