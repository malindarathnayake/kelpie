//! agy (Antigravity) plan usage from `agy -p /usage` (spec 0.3.1 §5.3, §9 S8,
//! S13).
//!
//! `/usage` is a local command that starts no model turn. Kelpie still checks
//! the run's own report and stops asking for the rest of the server's life if
//! a run ever spent a turn or tokens.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{parse_rfc3339_ms, SourceReading, WindowReading};
use crate::account_usage::forecast::{Reading, DAY_MS, HOUR_MS};
use crate::protocol::account_usage::{sanitize_text, UsageStatus, UsageWindowKind};

const ARGS: [&str; 4] = ["-p", "/usage", "--output-format", "json"];
const RUN_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_STDOUT_BYTES: u64 = 64 * 1024;
/// Resets before 2000-01-01 mark a group that was never used.
const UNUSED_RESET_BEFORE_MS: i64 = 946_684_800_000;
const BUCKET_ID_MAX_CHARS: usize = 32;
const GROUP_LABEL_MAX_CHARS: usize = 12;
const SCOPE_MAX_CHARS: usize = 40;

#[cfg(windows)]
const EXECUTABLE: &str = "agy.exe";
#[cfg(not(windows))]
const EXECUTABLE: &str = "agy";

/// Finds agy on `PATH` in Kelpie's own code: absolute directories only, and
/// on Windows only `agy.exe`, never a `.cmd` or `.bat` that a shell would
/// interpret ([CWE-78]).
pub fn resolve_executable(path_var: Option<OsString>) -> Option<PathBuf> {
    let path_var = path_var?;
    std::env::split_paths(&path_var)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(EXECUTABLE))
        .find(|candidate| crate::platform::is_runnable_file(candidate))
}

/// A `KELPIE_*` name in any letter case (Windows names are case-insensitive).
fn is_kelpie_var(name: &std::ffi::OsStr) -> bool {
    name.to_string_lossy()
        .get(..7)
        .is_some_and(|head| head.eq_ignore_ascii_case("KELPIE_"))
}

/// The fixed command: no shell, fixed argv, private cwd, and no `KELPIE_*`
/// variable, so Kelpie's own agy hooks cannot report a phantom session.
pub fn agy_command(executable: &Path, cwd: &Path) -> Command {
    agy_command_with_env(executable, cwd, std::env::vars_os().map(|(key, _)| key))
}

fn agy_command_with_env(
    executable: &Path,
    cwd: &Path,
    names: impl Iterator<Item = OsString>,
) -> Command {
    let mut command = crate::noninteractive_process::command(executable);
    command.args(ARGS).current_dir(cwd);
    for name in names.filter(|name| is_kelpie_var(name)) {
        command.env_remove(name);
    }
    command
}

/// What one run returned.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunOutcome {
    /// The executable is gone.
    pub spawn_failed: bool,
    /// Fixed text when the run could not start for another reason.
    pub start_error: Option<&'static str>,
    pub timed_out: bool,
    /// stdout went past the cap; only a prefix was kept.
    pub overflow: bool,
    pub exit_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub elapsed_ms: i64,
}

/// Runs agy; tests substitute a fake.
pub trait Run: Send {
    fn run(&mut self, executable: &Path) -> RunOutcome;
}

/// The real run, with a timeout and bounded output.
#[derive(Debug)]
pub struct ProcessRun {
    cwd: PathBuf,
    /// A stdout reader still waiting for EOF: a helper agy started holds the
    /// pipe. No new run starts until it ends, so threads cannot pile up.
    open_reader: Option<JoinHandle<()>>,
}

impl ProcessRun {
    pub fn new(cwd: &Path) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
            open_reader: None,
        }
    }
}

fn start_error(text: &'static str) -> RunOutcome {
    RunOutcome {
        start_error: Some(text),
        ..RunOutcome::default()
    }
}

impl Run for ProcessRun {
    fn run(&mut self, executable: &Path) -> RunOutcome {
        let started = Instant::now();
        if self
            .open_reader
            .as_ref()
            .is_some_and(|reader| !reader.is_finished())
        {
            return start_error("previous run still open");
        }
        self.open_reader = None;
        // S8 at launch too: only a runnable `.exe` on Windows, and only a
        // private, unlinked working directory ([CWE-78], [CWE-59]).
        if !crate::platform::is_runnable_file(executable) {
            return RunOutcome {
                spawn_failed: true,
                ..RunOutcome::default()
            };
        }
        if crate::account_usage::history::check_dir(&self.cwd).is_err() {
            return start_error("usage folder unusable");
        }
        let spawned = agy_command(executable, &self.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return RunOutcome {
                    spawn_failed: true,
                    ..RunOutcome::default()
                };
            }
            Err(_) => return start_error("could not start"),
        };
        let (sender, receiver) = mpsc::channel();
        // Bytes land here as they are read, so a run whose pipe stays open
        // (a helper that inherited stdout) still shows what it printed to the
        // spend guard.
        let buffer = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&buffer);
        let reader = child.stdout.take().map(|stdout| {
            std::thread::Builder::new()
                .name("kelpie-usage-agy".into())
                .spawn(move || {
                    let mut stdout = stdout.take(MAX_STDOUT_BYTES + 1);
                    let mut chunk = [0u8; 8192];
                    loop {
                        match stdout.read(&mut chunk) {
                            Ok(0) => break,
                            Ok(read) => sink
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .extend_from_slice(&chunk[..read]),
                            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                            Err(_) => break,
                        }
                    }
                    let _ = sender.send(());
                })
        });
        let reader = match reader {
            Some(Ok(handle)) => Some(handle),
            Some(Err(_)) => {
                let _ = child.kill();
                let _ = child.wait();
                return start_error("could not start");
            }
            None => None,
        };
        let deadline = started + RUN_TIMEOUT;
        let (exit_code, timed_out) = loop {
            match child.try_wait() {
                Ok(Some(status)) => break (status.code(), false),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break (None, true);
                }
            }
        };
        let elapsed_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
        // The same deadline covers collecting stdout: a helper that keeps the
        // pipe open must not stall the worker.
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(500));
        let collected = receiver.recv_timeout(wait).is_ok();
        let mut stdout = std::mem::take(
            &mut *buffer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        match reader {
            Some(handle) if collected => {
                let _ = handle.join();
            }
            Some(handle) => self.open_reader = Some(handle),
            None => {}
        }
        let overflow = stdout.len() as u64 > MAX_STDOUT_BYTES;
        stdout.truncate(MAX_STDOUT_BYTES as usize);
        RunOutcome {
            timed_out: timed_out || !collected,
            overflow,
            exit_code,
            stdout,
            elapsed_ms,
            ..RunOutcome::default()
        }
    }
}

/// Reads agy usage; one per worker.
pub struct AgyReader {
    executable: Option<PathBuf>,
    runner: Box<dyn Run>,
    /// A run spent a turn or tokens: no more runs until reload (§5.3).
    spent: bool,
}

impl std::fmt::Debug for AgyReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgyReader")
            .field("found", &self.executable.is_some())
            .field("spent", &self.spent)
            .finish_non_exhaustive()
    }
}

impl AgyReader {
    pub fn new(executable: Option<PathBuf>, runner: Box<dyn Run>) -> Self {
        Self {
            executable,
            runner,
            spent: false,
        }
    }

    /// The worker re-resolves the executable every 30 minutes.
    pub fn set_executable(&mut self, executable: Option<PathBuf>) {
        self.executable = executable;
    }

    /// A config reload lifts the spend latch.
    pub fn clear_spent(&mut self) {
        self.spent = false;
    }

    #[cfg(test)]
    pub fn is_spent(&self) -> bool {
        self.spent
    }

    pub fn poll(&mut self, now_ms: i64) -> SourceReading {
        if self.spent {
            return SourceReading::status(UsageStatus::SpentTokens);
        }
        let Some(executable) = self.executable.clone() else {
            return SourceReading::status(UsageStatus::NotInstalled);
        };
        let outcome = self.runner.run(&executable);
        if outcome.spawn_failed {
            return SourceReading::status(UsageStatus::NotInstalled);
        }
        if let Some(text) = outcome.start_error {
            return error(text);
        }
        // The spend guard reads whatever the run printed, even after a
        // timeout, a non-zero exit or an overlong output (S13).
        let reading = if outcome.overflow {
            if prefix_reports_spend(&outcome.stdout) {
                SourceReading::status(UsageStatus::SpentTokens)
            } else {
                error("output too large")
            }
        } else {
            parse_output(&outcome.stdout, now_ms + outcome.elapsed_ms.max(0))
        };
        if reading.status == UsageStatus::SpentTokens {
            self.spent = true;
            return reading;
        }
        if outcome.timed_out {
            return error("timeout");
        }
        if outcome.overflow {
            return reading;
        }
        match outcome.exit_code {
            Some(0) => reading,
            Some(code) => error(&format!("exit {code}")),
            None => error("ended early"),
        }
    }
}

fn error(detail: &str) -> SourceReading {
    SourceReading {
        detail: Some(detail.to_string()),
        ..SourceReading::status(UsageStatus::Error)
    }
}

/// Applies the spend guard, then parses `command.data.groups[].buckets[]`.
pub fn parse_output(stdout: &[u8], observed_ms: i64) -> SourceReading {
    let Ok(value) = serde_json::from_slice::<Value>(stdout) else {
        return error("unreadable output");
    };
    // Counts compare as numbers however they are written (`1`, `1.0`);
    // any positive token count of any kind is spend.
    let count = |pointer: &str| value.pointer(pointer).and_then(Value::as_f64);
    let turns = count("/num_turns");
    let spent_tokens = value
        .get("usage")
        .and_then(Value::as_object)
        .is_some_and(|usage| {
            usage
                .values()
                .filter_map(Value::as_f64)
                .any(|n| n > 0.0 || n.is_nan())
        });
    if turns.is_some_and(|n| n > 0.0 || n.is_nan()) || spent_tokens {
        return SourceReading::status(UsageStatus::SpentTokens);
    }
    let accepted = value.get("status").and_then(Value::as_str) == Some("SUCCESS")
        && turns == Some(0.0)
        && count("/usage/total_tokens") == Some(0.0)
        && value.pointer("/command/name").and_then(Value::as_str) == Some("usage");
    if !accepted {
        return error("not a usage report");
    }
    let mut windows = Vec::new();
    let mut unused = Vec::new();
    let mut active_buckets = 0usize;
    let groups = value
        .pointer("/command/data/groups")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for group in groups {
        let name = group
            .get("name")
            .and_then(Value::as_str)
            .and_then(|name| sanitize_text(name, SCOPE_MAX_CHARS))
            .unwrap_or_else(|| "agy".to_string());
        let buckets = group
            .get("buckets")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        // The epoch reset marks an unused group whatever else the bucket
        // holds (§5.3).
        let unused_group = buckets.iter().any(|bucket| {
            bucket
                .get("reset_time")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339_ms)
                .is_some_and(|at| at < UNUSED_RESET_BEFORE_MS)
        });
        if unused_group {
            unused.push(name);
            continue;
        }
        active_buckets += buckets.len();
        windows.extend(
            buckets
                .iter()
                .filter_map(|bucket| parse_bucket(bucket, &name, observed_ms)),
        );
    }
    // Nothing readable where usage should be: the format changed.
    if windows.is_empty() && (unused.is_empty() || active_buckets > 0) {
        return SourceReading::status(UsageStatus::FormatChanged);
    }
    SourceReading {
        unused_groups: unused,
        ..SourceReading::ok(windows)
    }
}

fn parse_bucket(bucket: &Value, group: &str, observed_ms: i64) -> Option<WindowReading> {
    let (kind, window_ms, suffix) = match bucket.get("window")?.as_str()? {
        "5h" => (UsageWindowKind::Session, 5 * HOUR_MS, "5h"),
        "weekly" => (UsageWindowKind::Weekly, 7 * DAY_MS, "wk"),
        _ => return None,
    };
    let remaining = bucket
        .get("remaining_fraction")?
        .as_f64()
        .filter(|v| v.is_finite())?;
    let resets_at_ms = parse_rfc3339_ms(bucket.get("reset_time")?.as_str()?)?;
    // `[a-z0-9-]{1,32}` after lowercasing (§4.1); anything else is skipped,
    // never rewritten, so two buckets cannot share one id.
    let id = bucket.get("id")?.as_str()?.to_ascii_lowercase();
    let valid = (1..=BUCKET_ID_MAX_CHARS).contains(&id.len())
        && id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-');
    if !valid {
        return None;
    }
    let short: String = group.chars().take(GROUP_LABEL_MAX_CHARS).collect();
    Some(WindowReading {
        id: format!("agy:{id}"),
        label: format!("{} {suffix}", short.trim_end()),
        kind,
        window_ms,
        reading: Reading {
            t_ms: observed_ms,
            used: (100.0 * (1.0 - remaining)).clamp(0.0, 100.0),
            resets_at_ms,
        },
        reached: false,
        panel_only: false,
        scope: Some(group.to_string()),
    })
}

/// For a truncated report: a positive `num_turns` or `*_tokens` count in
/// the kept prefix.
fn prefix_reports_spend(prefix: &[u8]) -> bool {
    let text = String::from_utf8_lossy(prefix);
    let mut rest = text.as_ref();
    while let Some(index) = rest.find('"') {
        rest = &rest[index + 1..];
        let Some(end) = rest.find('"') else { break };
        let key = &rest[..end];
        rest = &rest[end + 1..];
        if key != "num_turns" && !key.ends_with("_tokens") {
            continue;
        }
        let value = rest.trim_start().strip_prefix(':').map(str::trim_start);
        if let Some(value) = value {
            let number: String = value
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            if number.parse::<f64>().is_ok_and(|n| n > 0.0) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests;
