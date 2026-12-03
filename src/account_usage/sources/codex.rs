//! Codex usage from its rollout logs (spec 0.3.1 §5.2, §15.1).
//!
//! Codex writes a `token_count` event with the account's `rate_limits` after
//! each turn. This reader tails the newest rollout files and keeps only the
//! numbers: percent used, window length and reset time. Credits, plan names
//! and every other field are never kept past the JSON parse.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::Value;

use super::{parse_reset_ms, parse_rfc3339_ms, percent, SourceReading, WindowReading};
use crate::account_usage::forecast::{LocalZone, Reading, DAY_MS, MINUTE_MS};
use crate::protocol::account_usage::{sanitize_text, UsageStatus, UsageWindowKind};

/// A new or shrunk file is read from this far before its end.
const INITIAL_TAIL_BYTES: u64 = 512 * 1024;
/// Longer lines are skipped; an unfinished line is kept up to this size.
const MAX_LINE_BYTES: usize = 1024 * 1024;
/// At most this much of one file is read per poll; the rest waits ([CWE-400]).
const READ_BUDGET_BYTES: u64 = 4 * 1024 * 1024;
const READ_CHUNK_BYTES: usize = 64 * 1024;
const NEWEST_FILES: usize = 3;
/// Cursors kept for files that dropped out of the newest three.
const MAX_CURSORS: usize = 32;
/// The file head compared between polls to notice a replaced file.
const HEAD_BYTES: u64 = 64;
/// A `token_count` event this close to its neighbour in the same file is a
/// copy of parent history written by a sub-agent (§15.1).
const COPY_WINDOW_MS: i64 = 50;
const MAX_REMEMBERED_PAYLOADS: usize = 4096;
/// `codex:` + model + `:` + window name (≤ 7) stays within the 40-char id.
const MODEL_ID_MAX_CHARS: usize = 26;
const LABEL_MAX_CHARS: usize = 16;

#[derive(Debug, Default)]
struct Cursor {
    offset: u64,
    partial: Vec<u8>,
    /// Skipping the rest of a line that was too long or cut by the tail start.
    skipping: bool,
    last_event_ms: Option<i64>,
    head_len: u64,
    head_hash: u64,
    last_seen_poll: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Limit {
    used: f64,
    minutes: u64,
    resets_at_ms: i64,
}

/// One `token_count` event; `limits` is `None` when it carried no usable
/// rate limits (it still counts as a neighbour for the copy rule).
#[derive(Clone, Debug, PartialEq)]
struct Event {
    t_ms: Option<i64>,
    limits: Option<Limits>,
}

#[derive(Clone, Debug, PartialEq)]
struct Limits {
    payload_key: u64,
    limit_id: Option<String>,
    limit_name: Option<String>,
    reached: Option<String>,
    primary: Option<Limit>,
    secondary: Option<Limit>,
}

impl Limits {
    fn is_model_specific(&self) -> bool {
        self.limit_name
            .as_deref()
            .is_some_and(|name| !name.is_empty())
            || self.limit_id.as_deref().is_some_and(|id| id != "codex")
    }
}

/// Tails `codex_dir()/sessions/YYYY/MM/DD/rollout-*.jsonl`.
#[derive(Debug)]
pub struct CodexReader {
    root: PathBuf,
    cursors: HashMap<PathBuf, Cursor>,
    /// Payload → (earliest timestamp, file) for the replay rule.
    payloads: HashMap<u64, (i64, PathBuf)>,
    payload_order: VecDeque<u64>,
    seen_rate_limits: bool,
    polls: u64,
}

impl CodexReader {
    pub fn new(codex_dir: &Path) -> Self {
        Self {
            root: codex_dir.join("sessions"),
            cursors: HashMap::new(),
            payloads: HashMap::new(),
            payload_order: VecDeque::new(),
            seen_rate_limits: false,
            polls: 0,
        }
    }

    /// Reads what the newest rollout files gained since the last poll.
    pub fn poll(&mut self, now_ms: i64, zone: &dyn LocalZone) -> SourceReading {
        if !self.root.is_dir() {
            self.cursors.clear();
            self.seen_rate_limits = false;
            return SourceReading::status(UsageStatus::NoSessions);
        }
        self.polls += 1;
        let poll = self.polls;
        let mut events: Vec<(i64, PathBuf, Limits)> = Vec::new();
        for path in self.discover(now_ms, zone) {
            let cursor = self.cursors.entry(path.clone()).or_insert_with(|| Cursor {
                offset: u64::MAX,
                ..Cursor::default()
            });
            cursor.last_seen_poll = poll;
            for (t_ms, limits) in read_new_events(&path, cursor) {
                events.push((t_ms, path.clone(), limits));
            }
        }
        self.trim_cursors();
        events.sort_by_key(|(t_ms, _, _)| *t_ms);

        let mut windows = Vec::new();
        for (t_ms, path, limits) in events {
            if !self.first_seen_here(limits.payload_key, t_ms, &path) {
                continue;
            }
            self.seen_rate_limits = true;
            windows.extend(event_windows(&limits, t_ms));
        }
        if self.seen_rate_limits {
            SourceReading::ok(windows)
        } else {
            SourceReading::status(UsageStatus::Checking)
        }
    }

    fn trim_cursors(&mut self) {
        while self.cursors.len() > MAX_CURSORS {
            let Some(oldest) = self
                .cursors
                .iter()
                .min_by_key(|(_, cursor)| cursor.last_seen_poll)
                .map(|(path, _)| path.clone())
            else {
                break;
            };
            self.cursors.remove(&oldest);
        }
    }

    /// Replay rule: an identical payload counts only in the file where it
    /// appeared first.
    fn first_seen_here(&mut self, key: u64, t_ms: i64, path: &Path) -> bool {
        match self.payloads.get_mut(&key) {
            Some((first_ms, first_path)) if first_path.as_path() != path => {
                if *first_ms <= t_ms {
                    return false;
                }
                *first_ms = t_ms;
                *first_path = path.to_path_buf();
                true
            }
            Some((first_ms, _)) => {
                *first_ms = (*first_ms).min(t_ms);
                true
            }
            None => {
                while self.payload_order.len() >= MAX_REMEMBERED_PAYLOADS {
                    if let Some(old) = self.payload_order.pop_front() {
                        self.payloads.remove(&old);
                    }
                }
                self.payloads.insert(key, (t_ms, path.to_path_buf()));
                self.payload_order.push_back(key);
                true
            }
        }
    }

    /// The newest rollout files in today's and yesterday's folders, by local
    /// and UTC date (which one Codex uses is not pinned down).
    fn discover(&self, now_ms: i64, zone: &dyn LocalZone) -> Vec<PathBuf> {
        let mut folders: Vec<PathBuf> = Vec::new();
        for offset in [zone.offset_ms_at(now_ms), 0] {
            for days_back in 0..2 {
                if let Some(folder) = date_folder(&self.root, now_ms + offset - days_back * DAY_MS)
                {
                    if !folders.contains(&folder) {
                        folders.push(folder);
                    }
                }
            }
        }
        // Keep only the best three while listing, newest first.
        let mut best: Vec<(SystemTime, PathBuf)> = Vec::with_capacity(NEWEST_FILES + 1);
        for folder in folders {
            let Ok(entries) = std::fs::read_dir(&folder) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if !name.starts_with("rollout-") || !name.ends_with(".jsonl") {
                    continue;
                }
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                if !metadata.is_file() {
                    continue;
                }
                let candidate = (
                    metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                    entry.path(),
                );
                let at = best
                    .iter()
                    .position(|item| (&candidate.0, &candidate.1) > (&item.0, &item.1))
                    .unwrap_or(best.len());
                if at < NEWEST_FILES {
                    best.insert(at, candidate);
                    best.truncate(NEWEST_FILES);
                }
            }
        }
        best.into_iter().map(|(_, path)| path).collect()
    }
}

fn system_time_ms(time: SystemTime) -> i64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn date_folder(root: &Path, local_ms: i64) -> Option<PathBuf> {
    let date = time::OffsetDateTime::from_unix_timestamp(local_ms.div_euclid(1000))
        .ok()?
        .date();
    Some(
        root.join(format!("{:04}", date.year()))
            .join(format!("{:02}", u8::from(date.month())))
            .join(format!("{:02}", date.day())),
    )
}

fn hash_head(file: &mut File, len: u64) -> Option<u64> {
    let mut head = vec![0u8; len.min(HEAD_BYTES) as usize];
    file.seek(SeekFrom::Start(0)).ok()?;
    file.read_exact(&mut head).ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    head.hash(&mut hasher);
    Some(hasher.finish())
}

/// Reads from the cursor towards the end of the file, at most
/// [`READ_BUDGET_BYTES`] per poll, and returns the readings of the complete
/// lines, minus sub-agent copies. Timestamp-less events take the file mtime.
fn read_new_events(path: &Path, cursor: &mut Cursor) -> Vec<(i64, Limits)> {
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let Ok(metadata) = file.metadata() else {
        return Vec::new();
    };
    let len = metadata.len();
    let mtime_ms = system_time_ms(metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH));
    let head_matches = cursor.head_len == 0
        || (len >= cursor.head_len
            && hash_head(&mut file, cursor.head_len) == Some(cursor.head_hash));
    if cursor.offset == u64::MAX || len < cursor.offset || !head_matches {
        // New, shrunk or replaced: start near the end, at a line start.
        cursor.offset = len.saturating_sub(INITIAL_TAIL_BYTES);
        cursor.partial.clear();
        cursor.last_event_ms = None;
        cursor.skipping = cursor.offset > 0 && !preceded_by_newline(&mut file, cursor.offset);
        cursor.head_len = 0;
    }
    if cursor.head_len < HEAD_BYTES.min(len) {
        cursor.head_len = HEAD_BYTES.min(len);
        cursor.head_hash = hash_head(&mut file, cursor.head_len).unwrap_or(0);
    }
    let end = len.min(cursor.offset.saturating_add(READ_BUDGET_BYTES));
    if end <= cursor.offset || file.seek(SeekFrom::Start(cursor.offset)).is_err() {
        return Vec::new();
    }
    let mut events: Vec<Event> = Vec::new();
    let mut buffer = vec![0u8; READ_CHUNK_BYTES];
    let mut reader = (&mut file).take(end - cursor.offset);
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        cursor.offset += read as u64;
        for piece in buffer[..read].split_inclusive(|byte| *byte == b'\n') {
            let complete = piece.last() == Some(&b'\n');
            let body = if complete {
                &piece[..piece.len() - 1]
            } else {
                piece
            };
            if cursor.skipping {
                if complete {
                    cursor.skipping = false;
                }
                continue;
            }
            if cursor.partial.len() + body.len() > MAX_LINE_BYTES {
                cursor.partial.clear();
                cursor.skipping = !complete;
                continue;
            }
            cursor.partial.extend_from_slice(body);
            if complete {
                if let Some(event) = parse_line(&cursor.partial) {
                    events.push(event);
                }
                cursor.partial.clear();
            }
        }
    }
    drop_copies(events, &mut cursor.last_event_ms)
        .into_iter()
        .filter_map(|event| Some((event.t_ms.unwrap_or(mtime_ms), event.limits?)))
        .collect()
}

fn preceded_by_newline(file: &mut File, offset: u64) -> bool {
    let mut byte = [0u8; 1];
    file.seek(SeekFrom::Start(offset - 1)).is_ok()
        && file.read_exact(&mut byte).is_ok()
        && byte[0] == b'\n'
}

/// Drops events within [`COPY_WINDOW_MS`] of the previous or next
/// `token_count` event of the same file (§15.1).
fn drop_copies(events: Vec<Event>, last_event_ms: &mut Option<i64>) -> Vec<Event> {
    let stamps: Vec<Option<i64>> = events.iter().map(|e| e.t_ms).collect();
    let near = |a: Option<i64>, b: Option<i64>| match (a, b) {
        (Some(a), Some(b)) => (a - b).abs() <= COPY_WINDOW_MS,
        _ => false,
    };
    let mut kept = Vec::with_capacity(events.len());
    let mut previous = *last_event_ms;
    for (index, event) in events.into_iter().enumerate() {
        let next = stamps.get(index + 1).copied().flatten();
        let copy = near(event.t_ms, previous) || near(event.t_ms, next);
        if event.t_ms.is_some() {
            previous = event.t_ms;
        }
        if !copy {
            kept.push(event);
        }
    }
    *last_event_ms = previous;
    kept
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn parse_line(line: &[u8]) -> Option<Event> {
    if !contains(line, b"token_count") {
        return None;
    }
    let value: Value = serde_json::from_slice(line).ok()?;
    if value.get("type")?.as_str()? != "event_msg" {
        return None;
    }
    let payload = value.get("payload")?;
    if payload.get("type")?.as_str()? != "token_count" {
        return None;
    }
    let t_ms = value
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_ms);
    Some(Event {
        t_ms,
        limits: payload.get("rate_limits").and_then(parse_limits),
    })
}

fn parse_limits(value: &Value) -> Option<Limits> {
    let object = value.as_object()?;
    let text = |key: &str| object.get(key).and_then(Value::as_str).map(str::to_string);
    let reached = match object.get("rate_limit_reached_type") {
        None | Some(Value::Null) => None,
        Some(Value::String(kind)) => Some(kind.clone()),
        Some(_) => Some(String::new()),
    };
    // The whole object, so payloads that differ anywhere are distinct.
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.to_string().hash(&mut hasher);
    let limits = Limits {
        payload_key: hasher.finish(),
        limit_id: text("limit_id"),
        limit_name: text("limit_name"),
        reached,
        primary: object.get("primary").and_then(parse_limit),
        secondary: object.get("secondary").and_then(parse_limit),
    };
    (limits.primary.is_some() || limits.secondary.is_some()).then_some(limits)
}

fn parse_limit(value: &Value) -> Option<Limit> {
    let used = percent(value.get("used_percent"))?;
    let minutes = value
        .get("window_minutes")?
        .as_u64()
        .filter(|m| *m > 0 && *m <= 60 * 24 * 366)?;
    let resets_at_ms = parse_reset_ms(value.get("resets_at")?)?;
    Some(Limit {
        used,
        minutes,
        resets_at_ms,
    })
}

/// `5h` and `wk` for the usual lengths, else `{d}d`, `{h}h` or `{m}m` from
/// the exact length, so two lengths never share an id. Up to 12 h is the
/// session class.
fn window_name(minutes: u64) -> (String, UsageWindowKind) {
    let kind = if minutes <= 720 {
        UsageWindowKind::Session
    } else {
        UsageWindowKind::Weekly
    };
    let name = match minutes {
        300 => "5h".to_string(),
        10080 => "wk".to_string(),
        m if m > 720 && m % 1440 == 0 => format!("{}d", m / 1440),
        m if m % 60 == 0 => format!("{}h", m / 60),
        m => format!("{m}m"),
    };
    (name, kind)
}

/// `[a-z0-9_-]`, at most 26 chars; a longer source keeps a short hash so
/// two models never merge.
fn model_id(limits: &Limits) -> String {
    let source = limits
        .limit_id
        .as_deref()
        .filter(|id| *id != "codex")
        .or(limits.limit_name.as_deref())
        .unwrap_or("");
    let cleaned: String = source
        .chars()
        .map(|c| c.to_ascii_lowercase())
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-'))
        .collect();
    if cleaned.is_empty() {
        return "model".to_string();
    }
    if cleaned.len() <= MODEL_ID_MAX_CHARS {
        return cleaned;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    cleaned.hash(&mut hasher);
    let tag = format!("{:04x}", hasher.finish() & 0xffff);
    format!("{}-{tag}", &cleaned[..MODEL_ID_MAX_CHARS - 5])
}

fn event_windows(limits: &Limits, t_ms: i64) -> Vec<WindowReading> {
    let model = limits.is_model_specific().then(|| model_id(limits));
    // Match the reached type to a window that is present, else mark all.
    let reached_slot = limits.reached.as_deref().map(|kind| {
        if kind.starts_with("primary") && limits.primary.is_some() {
            Some("primary")
        } else if kind.starts_with("secondary") && limits.secondary.is_some() {
            Some("secondary")
        } else {
            None
        }
    });
    let mut out: Vec<WindowReading> = Vec::new();
    for (slot, limit) in [("primary", limits.primary), ("secondary", limits.secondary)] {
        let Some(limit) = limit else {
            continue;
        };
        let (name, kind) = window_name(limit.minutes);
        let (id, label) = match &model {
            None => (name.clone(), name.clone()),
            Some(model) => {
                let label = limits
                    .limit_name
                    .as_deref()
                    .and_then(|name| sanitize_text(name, LABEL_MAX_CHARS))
                    .unwrap_or_else(|| model.chars().take(LABEL_MAX_CHARS).collect());
                (format!("codex:{model}:{name}"), label)
            }
        };
        if out.iter().any(|w| w.id == id) {
            continue;
        }
        let reached = match reached_slot {
            None => false,
            Some(None) => true,
            Some(Some(matched)) => matched == slot,
        };
        out.push(WindowReading {
            id,
            label,
            kind,
            window_ms: limit.minutes as i64 * MINUTE_MS,
            reading: Reading {
                t_ms,
                used: limit.used,
                resets_at_ms: limit.resets_at_ms,
            },
            reached,
            panel_only: model.is_some(),
            scope: None,
        });
    }
    out
}

#[cfg(test)]
mod tests;
