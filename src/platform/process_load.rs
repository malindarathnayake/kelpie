//! Fork: per-process CPU time and resident memory for the system meter's pane
//! rows (spec 0.3.5 §2, unit S4). One call lists every process with its
//! parent; a second call reads one process's figures. Windows uses a Toolhelp
//! snapshot and `GetProcessTimes`/`K32GetProcessMemoryInfo`, Linux reads
//! `/proc/<pid>/stat`, macOS asks `proc_pidinfo(PROC_PIDTASKALLINFO)`.
//! The attribution to panes lives in `crate::system_stats::panes`.

/// One process and its parent, from a single enumeration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProcessEntry {
    pub(crate) pid: u32,
    pub(crate) parent_pid: u32,
    /// The figures, when the enumeration read them anyway (Linux reads each
    /// `/proc/<pid>/stat` to learn the parent). Saves a second read and keeps
    /// parent and identity from one observation.
    pub(crate) load: Option<ProcessLoad>,
}

/// One process's figures. `start` with `pid` names the process: a reused pid
/// has a different start. Starts compare only within one platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProcessLoad {
    pub(crate) start: u64,
    /// The parent as this same read saw it, where the platform gives it. A
    /// pid listed under one parent but read under another was reused between
    /// the enumeration and the read.
    pub(crate) parent_pid: Option<u32>,
    /// User plus kernel time since the process started, in nanoseconds.
    pub(crate) cpu_ns: u64,
    /// Resident set (working set on Windows); `None` when it could not be read.
    pub(crate) rss_bytes: Option<u64>,
}

/// Why a process could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoadError {
    /// It exited (or is a zombie) since the enumeration.
    Gone,
    /// It is alive but its figures are not readable by this user.
    Denied,
}

#[cfg(windows)]
pub(crate) use super::windows::process_load::{logical_cpus, process_list, process_load};

#[cfg(target_os = "linux")]
pub(crate) use super::linux::process_load::{logical_cpus, process_list, process_load};

#[cfg(target_os = "macos")]
pub(crate) use super::macos::process_load::{logical_cpus, process_list, process_load};

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub(crate) fn process_list() -> Option<Vec<ProcessEntry>> {
    None
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub(crate) fn process_load(_pid: u32) -> Result<ProcessLoad, LoadError> {
    Err(LoadError::Gone)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub(crate) fn logical_cpus() -> Option<u32> {
    None
}

/// The fields of `/proc/<pid>/stat` the meter uses, in raw kernel units.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PidStat {
    pub(crate) state: char,
    pub(crate) parent_pid: u32,
    /// utime + stime, in clock ticks.
    pub(crate) cpu_ticks: u64,
    /// Clock ticks after boot.
    pub(crate) start_ticks: u64,
    /// Resident pages.
    pub(crate) rss_pages: u64,
}

/// Parses `/proc/<pid>/stat`. The command name may hold spaces and
/// parentheses, so fields are counted from the last `)`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_pid_stat(stat: &[u8]) -> Option<PidStat> {
    // The name may be any bytes; everything after it is ASCII.
    let rest = &stat[stat.iter().rposition(|byte| *byte == b')')? + 1..];
    let rest = std::str::from_utf8(rest).ok()?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // After the name: state(0) ppid(1) ... utime(11) stime(12) ...
    // starttime(19) vsize(20) rss(21).
    let number = |index: usize| fields.get(index)?.parse::<u64>().ok();
    let mut state = fields.first()?.chars();
    let state_char = state.next()?;
    if state.next().is_some() {
        return None;
    }
    Some(PidStat {
        state: state_char,
        parent_pid: u32::try_from(number(1)?).ok()?,
        cpu_ticks: number(11)?.checked_add(number(12)?)?,
        start_ticks: number(19)?,
        // rss is signed in the kernel; a negative value does not parse and
        // reads as unknown.
        rss_pages: fields.get(21)?.parse::<u64>().ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pid_stat_counts_fields_after_the_last_parenthesis() {
        let stat = "4242 (my (odd) name) S 17 4242 4242 34816 4242 4194304 100 0 0 0 \
                    250 50 0 0 20 0 1 0 987654 12345678 300 18446744073709551615";
        let parsed = parse_pid_stat(stat.as_bytes()).unwrap();
        assert_eq!(
            parsed,
            PidStat {
                state: 'S',
                parent_pid: 17,
                cpu_ticks: 300,
                start_ticks: 987654,
                rss_pages: 300,
            }
        );
    }

    #[test]
    fn pid_stat_rejects_short_or_garbled_lines() {
        let parse = |text: &str| parse_pid_stat(text.as_bytes());
        assert_eq!(parse(""), None);
        assert_eq!(parse("1 (init) S 0 1"), None, "too few fields");
        assert_eq!(
            parse("1 (x) S x 1 1 0 0 0 0 0 0 0 1 1 0 0 20 0 1 0 5 6 7"),
            None,
            "ppid not a number"
        );
        assert_eq!(
            parse("1 (x) S 0 1 1 0 0 0 0 0 0 0 1 1 0 0 20 0 1 0 5 6 -1"),
            None,
            "negative rss"
        );
        assert!(parse("1 (x) S 0 1 1 0 0 0 0 0 0 0 1 1 0 0 20 0 1 0 5 6 7").is_some());
    }

    #[test]
    fn pid_stat_accepts_a_name_that_is_not_utf8() {
        let stat = [
            b"7 (bad".as_slice(),
            &[0xff, 0xfe],
            b") R 3 7 7 0 0 0 0 0 0 0 4 5 0 0 20 0 1 0 9 6 2",
        ]
        .concat();
        let parsed = parse_pid_stat(&stat).unwrap();
        assert_eq!(
            (parsed.parent_pid, parsed.cpu_ticks, parsed.rss_pages),
            (3, 9, 2)
        );
    }

    #[test]
    fn live_process_list_holds_this_process() {
        let Some(list) = process_list() else {
            return;
        };
        let me = std::process::id();
        assert!(list.iter().any(|entry| entry.pid == me));
        let load = process_load(me).expect("own process is readable");
        assert!(load.cpu_ns > 0 || load.rss_bytes.is_some());
        #[cfg(any(windows, target_os = "linux"))]
        assert!(load.rss_bytes.is_some_and(|rss| rss > 0));
        assert!(logical_cpus().is_some_and(|cpus| cpus > 0));
        assert_eq!(process_load(me).unwrap().start, load.start, "stable start");
        let listed = list.iter().find(|entry| entry.pid == me).unwrap();
        assert_eq!(load.parent_pid, Some(listed.parent_pid));
    }
}
