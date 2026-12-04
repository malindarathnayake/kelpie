//! Usage state directory and history file (spec 0.3.1 §4.4, §5.4).
//!
//! `state_dir()/usage/` is shared by every session of one install. Only the
//! lease holder writes; every file holds closed-set agent and window ids,
//! numbers and Unix seconds, never a token, account id, email, plan or path.
//! The directory and every file are refused when they are a symlink or
//! reparse point ([CWE-59]).

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use super::forecast::{Reading, MINUTE_MS};
use crate::config::UsageAgent;
use crate::protocol::account_usage::is_valid_window_id;

pub const HISTORY_FILE: &str = "history.jsonl";
pub const LATEST_FILE: &str = "latest.json";

const HISTORY_VERSION: u8 = 1;
/// Compact after an append leaves the file larger than this.
const MAX_HISTORY_BYTES: u64 = 2 * 1024 * 1024;
/// A compaction that is still over the limit drops the oldest lines to this.
const COMPACT_TARGET_BYTES: usize = 1536 * 1024;
/// Startup and compaction read at most this much from the end of the file.
const READ_LIMIT_BYTES: u64 = MAX_HISTORY_BYTES + 64 * 1024;
const MAX_LINE_BYTES: usize = 512;
const KEEP_MS: i64 = 14 * 24 * 60 * MINUTE_MS;
const THIN_AFTER_MS: i64 = 24 * 60 * MINUTE_MS;
const THIN_BUCKET_MS: i64 = 15 * MINUTE_MS;
const APPEND_MIN_DELTA: f64 = 0.5;
const APPEND_MAX_GAP_MS: i64 = 15 * MINUTE_MS;
/// Lines written between size checks.
const RECORD_CHUNK_LINES: usize = 512;
/// The worker compacts at start and then at this interval.
pub const COMPACT_INTERVAL_MS: i64 = 6 * 60 * MINUTE_MS;
/// Largest `latest.json` the worker writes or reads.
pub const LATEST_MAX_BYTES: u64 = 16 * 1024;

static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(0);

/// `state_dir()/usage/`.
const OPT_OUT_FILE: &str = "opted-out";

/// Records that a server turned usage off, for other servers sharing the folder.
pub fn write_opt_out(dir: &Path, now_ms: i64) -> std::io::Result<()> {
    prepare_dir(dir)?;
    write_atomic(&dir.join(OPT_OUT_FILE), now_ms.to_string().as_bytes())
}

/// When usage was last turned off in this folder.
pub fn opt_out_ms(dir: &Path) -> Option<i64> {
    let path = dir.join(OPT_OUT_FILE);
    if !matches!(check_regular_file(&path), Ok(true)) {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    text.trim().parse().ok()
}

pub fn usage_dir() -> PathBuf {
    crate::config::state_dir().join("usage")
}

fn is_link(metadata: &std::fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

fn refused(what: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("refusing a usage {what} that is a link or not the expected kind"),
    )
}

/// Creates the private usage directory, or checks the one that exists.
pub fn prepare_dir(dir: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(metadata) if is_link(&metadata) || !metadata.is_dir() => Err(refused("directory")),
        Ok(metadata) => keep_private(dir, &metadata, 0o700),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = dir.parent() {
                std::fs::create_dir_all(parent)?;
            }
            match crate::platform::create_remote_private_dir(dir) {
                Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => Err(error),
                _ => match std::fs::symlink_metadata(dir) {
                    Ok(metadata) if !is_link(&metadata) && metadata.is_dir() => Ok(()),
                    Ok(_) => Err(refused("directory")),
                    Err(error) => Err(error),
                },
            }
        }
        Err(error) => Err(error),
    }
}

/// Unix: tightens a restored directory or file that others could read
/// ([CWE-732]). Windows: a directory Kelpie did not create keeps its DACL
/// (UNVERIFIED residual, spec S11).
#[allow(unused_variables)]
fn keep_private(path: &Path, metadata: &std::fs::Metadata, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if metadata.permissions().mode() & 0o077 != 0 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
        }
    }
    Ok(())
}

/// Checks that `dir` is still a real directory before it is written to.
pub(crate) fn check_dir(dir: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(metadata) if !is_link(&metadata) && metadata.is_dir() => Ok(()),
        Ok(_) => Err(refused("directory")),
        Err(error) => Err(error),
    }
}

/// Removes temp files a crash left behind; call while holding the lease.
pub fn remove_stale_temp_files(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(".usage-") && name.ends_with(".tmp") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Ok(true) when `path` is a regular file, Ok(false) when it is missing, and
/// an error for a link or anything else.
pub(super) fn check_regular_file(path: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if is_link(&metadata) || !metadata.is_file() => Err(refused("file")),
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Opens or creates a private file for read and write without truncating it.
pub(super) fn open_private(path: &Path) -> std::io::Result<File> {
    open_private_with(path, false)
}

/// Opens or creates a private file inside a checked directory; `append`
/// opens it for appending only.
fn open_private_with(path: &Path, append: bool) -> std::io::Result<File> {
    if let Some(parent) = path.parent() {
        check_dir(parent)?;
    }
    check_regular_file(path)?;
    let mut options = OpenOptions::new();
    if append {
        options.append(true).create(true);
    } else {
        options.read(true).write(true).create(true).truncate(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    check_regular_file(path)?;
    keep_private(path, &file.metadata()?, 0o600)?;
    Ok(file)
}

/// Reads a whole regular file of at most `max_bytes`; `None` when missing.
pub fn read_small(path: &Path, max_bytes: u64) -> std::io::Result<Option<Vec<u8>>> {
    if !check_regular_file(path)? {
        return Ok(None);
    }
    let file = File::open(path)?;
    if file.metadata()?.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "usage state file is over its size limit",
        ));
    }
    let mut bytes = Vec::new();
    file.take(max_bytes).read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

/// Replaces `path` with `content` through a private temp file.
pub fn write_atomic(path: &Path, content: &[u8]) -> std::io::Result<()> {
    check_regular_file(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "no parent"))?;
    check_dir(parent)?;
    let sequence = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
    let temp_path = parent.join(format!(".usage-{}-{sequence}.tmp", std::process::id()));
    let mut temp = crate::platform::create_private_state_file(&temp_path)?;
    if let Err(error) = temp.write_all(content).and_then(|()| temp.sync_all()) {
        drop(temp);
        let _ = std::fs::remove_file(&temp_path);
        return Err(error);
    }
    drop(temp);
    if let Err(error) = crate::platform::replace_file(&temp_path, path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(error);
    }
    crate::platform::sync_parent_directory(parent)
}

/// Writes `latest.json`, refusing a document its readers would reject.
pub fn write_latest(dir: &Path, content: &[u8]) -> std::io::Result<()> {
    if content.len() as u64 > LATEST_MAX_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "usage state document is over its size limit",
        ));
    }
    write_atomic(&dir.join(LATEST_FILE), content)
}

/// A saved account fingerprint: 16 lowercase hex digits, nothing else.
pub fn is_fingerprint(value: &str) -> bool {
    value.len() == 16
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// One history sample: `{"v":1,"t":…,"a":"claude","w":"5h","u":62.4,"r":…}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryLine {
    pub v: u8,
    /// Observation time, Unix seconds.
    pub t: i64,
    pub a: String,
    pub w: String,
    pub u: f64,
    /// Reset time, Unix seconds.
    pub r: i64,
    /// Claude: the account's fingerprint, so a restart replays only the
    /// signed-in account's samples. Never the account id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub k: Option<String>,
}

impl HistoryLine {
    pub fn new(agent: UsageAgent, window: &str, reading: &Reading) -> Self {
        Self {
            v: HISTORY_VERSION,
            t: reading.t_ms.div_euclid(1000),
            a: agent.as_str().to_string(),
            w: window.to_string(),
            // Rounded down: a replayed sample never reads higher than it was.
            u: (reading.used * 10.0).floor() / 10.0,
            r: reading.resets_at_ms.div_euclid(1000),
            k: None,
        }
    }

    pub fn reading(&self) -> Reading {
        Reading {
            t_ms: self.t.saturating_mul(1000),
            used: self.u,
            resets_at_ms: self.r.saturating_mul(1000),
        }
    }

    pub fn agent(&self) -> Option<UsageAgent> {
        UsageAgent::parse(&self.a)
    }

    fn is_valid(&self) -> bool {
        self.v == HISTORY_VERSION
            && self.t > 0
            && self.r > 0
            && self.u.is_finite()
            && (0.0..=100.0).contains(&self.u)
            && self.agent().is_some_and(|agent| agent.as_str() == self.a)
            && is_valid_window_id(&self.w)
            && self.k.as_deref().is_none_or(is_fingerprint)
    }

    fn parse(line: &[u8]) -> Option<Self> {
        if line.len() > MAX_LINE_BYTES {
            return None;
        }
        serde_json::from_slice::<Self>(line)
            .ok()
            .filter(Self::is_valid)
    }
}

#[derive(Clone, Copy, Debug)]
struct LastAppend {
    t_ms: i64,
    used: f64,
    resets_at_ms: i64,
}

/// The history file and the last appended sample per (agent, window).
#[derive(Debug)]
pub struct History {
    path: PathBuf,
    /// Keyed by agent, window and Claude account fingerprint.
    last: HashMap<(String, String, Option<String>), LastAppend>,
}

impl History {
    pub fn new(dir: &Path) -> Self {
        Self {
            path: dir.join(HISTORY_FILE),
            last: HashMap::new(),
        }
    }

    /// Reads the valid lines of the last [`READ_LIMIT_BYTES`] of the file,
    /// oldest first, and remembers the newest per window for the append rule.
    pub fn load(&mut self) -> std::io::Result<Vec<HistoryLine>> {
        let lines = read_lines(&self.path)?;
        self.last.clear();
        for line in &lines {
            self.remember(line);
        }
        Ok(lines)
    }

    fn remember(&mut self, line: &HistoryLine) {
        let reading = line.reading();
        self.last.insert(
            (line.a.clone(), line.w.clone(), line.k.clone()),
            LastAppend {
                t_ms: reading.t_ms,
                used: reading.used,
                resets_at_ms: reading.resets_at_ms,
            },
        );
    }

    /// Appends when usage moved by 0.5 points, the reset changed, or 15
    /// minutes passed since the last sample of that window (§5.4).
    pub fn should_append(&self, line: &HistoryLine) -> bool {
        let reading = line.reading();
        match self
            .last
            .get(&(line.a.clone(), line.w.clone(), line.k.clone()))
        {
            None => true,
            Some(last) => {
                (reading.used - last.used).abs() >= APPEND_MIN_DELTA - 1e-9
                    || reading.resets_at_ms != last.resets_at_ms
                    || reading.t_ms - last.t_ms >= APPEND_MAX_GAP_MS
            }
        }
    }

    /// Appends the lines that pass [`History::should_append`]; compacts when
    /// the file grows past 2 MiB. Returns how many lines were written.
    pub fn record(&mut self, lines: &[HistoryLine], now_ms: i64) -> std::io::Result<usize> {
        let mut written = 0;
        let mut pending: Vec<&HistoryLine> = Vec::new();
        for line in lines.iter().filter(|line| line.is_valid()) {
            // Decide against what is already pending, so one batch follows
            // the same rule as separate polls.
            if !self.should_append(line) {
                continue;
            }
            self.remember(line);
            pending.push(line);
        }
        // Write in bounded chunks and compact between them, so one large batch
        // never grows the file far past its limit ([CWE-400]).
        for chunk in pending.chunks(RECORD_CHUNK_LINES) {
            if let Err(error) = self.append(chunk, now_ms) {
                // Forget what was not written, so a retry is not suppressed.
                let _ = self.load();
                return Err(error);
            }
            written += chunk.len();
        }
        Ok(written)
    }

    fn append(&mut self, lines: &[&HistoryLine], now_ms: i64) -> std::io::Result<()> {
        let mut out = Vec::new();
        for line in lines {
            serde_json::to_writer(&mut out, line).map_err(std::io::Error::other)?;
            out.push(b'\n');
        }
        if self.ends_without_newline()? {
            // A crash can leave a partial last line; never glue a new line to it.
            out.insert(0, b'\n');
        }
        let mut file = open_private_with(&self.path, true)?;
        file.write_all(&out)?;
        file.flush()?;
        if file.metadata()?.len() > MAX_HISTORY_BYTES {
            drop(file);
            self.compact(now_ms)?;
        }
        Ok(())
    }

    fn ends_without_newline(&self) -> std::io::Result<bool> {
        if !check_regular_file(&self.path)? {
            return Ok(false);
        }
        let mut file = File::open(&self.path)?;
        let length = file.metadata()?.len();
        if length == 0 {
            return Ok(false);
        }
        let mut last = [0u8; 1];
        file.seek(SeekFrom::Start(length - 1))?;
        file.read_exact(&mut last)?;
        Ok(last[0] != b'\n')
    }

    /// Drops lines older than 14 days or unreadable, thins lines older than
    /// 24 hours to the last per window and 15-minute bucket, and drops the
    /// oldest lines when the result is still over 2 MiB.
    /// Returns how many lines were dropped, for the compaction event.
    pub fn compact(&mut self, now_ms: i64) -> std::io::Result<usize> {
        let (lines, unreadable) = read_lines_counted(&self.path)?;
        let before = lines.len();
        let content = compact_lines(lines, now_ms);
        let kept = content.iter().filter(|byte| **byte == b'\n').count();
        write_atomic(&self.path, &content)?;
        // Forget windows the compaction dropped.
        self.load()?;
        Ok(unreadable + before.saturating_sub(kept))
    }
}

fn read_lines(path: &Path) -> std::io::Result<Vec<HistoryLine>> {
    read_lines_counted(path).map(|(lines, _)| lines)
}

/// The valid lines of the file's last [`READ_LIMIT_BYTES`], oldest first, and
/// how many non-empty lines were unreadable.
fn read_lines_counted(path: &Path) -> std::io::Result<(Vec<HistoryLine>, usize)> {
    if !check_regular_file(path)? {
        return Ok((Vec::new(), 0));
    }
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    // Start one byte early so a line that begins exactly at the limit is kept.
    let start = length.saturating_sub(READ_LIMIT_BYTES + 1);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(READ_LIMIT_BYTES + 1).read_to_end(&mut bytes)?;
    let mut chunks = bytes.split(|byte| *byte == b'\n');
    if start > 0 {
        chunks.next();
    }
    let mut lines = Vec::new();
    let mut unreadable = 0;
    for chunk in chunks.filter(|chunk| !chunk.is_empty()) {
        match HistoryLine::parse(chunk) {
            Some(line) => lines.push(line),
            None => unreadable += 1,
        }
    }
    lines.sort_by_key(|line| line.t);
    Ok((lines, unreadable))
}

fn compact_lines(lines: Vec<HistoryLine>, now_ms: i64) -> Vec<u8> {
    let keep_after = (now_ms - KEEP_MS).div_euclid(1000);
    let thin_before = (now_ms - THIN_AFTER_MS).div_euclid(1000);
    let bucket_secs = THIN_BUCKET_MS / 1000;
    let lines: Vec<HistoryLine> = lines.into_iter().filter(|l| l.t >= keep_after).collect();
    let mut last_in_bucket: HashMap<(&str, &str, Option<&str>, i64), usize> = HashMap::new();
    for (index, line) in lines.iter().enumerate() {
        if line.t < thin_before {
            last_in_bucket.insert(
                (
                    &line.a,
                    &line.w,
                    line.k.as_deref(),
                    line.t.div_euclid(bucket_secs),
                ),
                index,
            );
        }
    }
    let kept: Vec<Vec<u8>> = lines
        .iter()
        .enumerate()
        .filter(|(index, line)| {
            line.t >= thin_before
                || last_in_bucket.get(&(
                    line.a.as_str(),
                    line.w.as_str(),
                    line.k.as_deref(),
                    line.t.div_euclid(bucket_secs),
                )) == Some(index)
        })
        .filter_map(|(_, line)| {
            let mut bytes = serde_json::to_vec(line).ok()?;
            bytes.push(b'\n');
            Some(bytes)
        })
        .collect();
    let mut total: usize = kept.iter().map(Vec::len).sum();
    let mut start = 0;
    if total as u64 > MAX_HISTORY_BYTES {
        while start < kept.len() && total > COMPACT_TARGET_BYTES {
            total -= kept[start].len();
            start += 1;
        }
    }
    kept[start..].concat()
}

#[cfg(test)]
mod tests;
