//! Fork: `kelpie statusline`, a Claude Code `statusLine` command.
//!
//! Claude Code gives a statusLine command the account's 5-hour and weekly
//! usage (`rate_limits`) from its own model calls, so reading it costs no
//! request. This writes those numbers to `statusline/.usage-cache.json` in
//! the Claude folder, which the usage worker reads before it would call the
//! usage endpoint. After `--`, the same input is passed to another statusLine
//! command and its output is shown; without one nothing is printed.

use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{json, Map, Value};

/// Input passed on to a chained command whole, up to this.
const MAX_INPUT_BYTES: u64 = 16 * 1024 * 1024;
/// Only input this small is parsed for usage.
const MAX_PARSE_BYTES: usize = 1024 * 1024;
const CACHE_FILE: &str = ".usage-cache.json";

use crate::account_usage::history::is_fingerprint;

pub fn run(args: &[String]) -> io::Result<()> {
    let input = read_input(io::BufReader::new(io::stdin()).take(MAX_INPUT_BYTES))?;
    if input.strip_suffix(b"\n").unwrap_or(&input).len() <= MAX_PARSE_BYTES {
        if let Ok(dir) = crate::integration::claude_dir() {
            // A failed write must not break the status line.
            let usage_dir = crate::account_usage::history::usage_dir();
            let _ = update_cache_as(&dir.join("statusline"), &input, || {
                crate::account_usage::sources::claude::signed_in_fingerprint(&dir, &usage_dir)
            });
        }
    }
    let chained = args
        .iter()
        .position(|arg| arg == "--")
        .map(|at| &args[at + 1..])
        .filter(|command| !command.is_empty());
    if let Some(command) = chained {
        let mut child = Command::new(&command[0])
            .args(&command[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&input);
        }
        let status = child.wait()?;
        if !status.success() {
            std::process::exit(status.code().unwrap_or(1));
        }
    }
    Ok(())
}

/// One JSON value, without waiting for the end of the input: Claude Code
/// may keep its end of the pipe open. Input that is not JSON is read to the
/// end, so a chained command still gets all of it.
fn read_input(reader: impl Read) -> io::Result<Vec<u8>> {
    struct Record<R> {
        inner: R,
        seen: Vec<u8>,
    }
    impl<R: Read> Read for Record<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let read = self.inner.read(buf)?;
            self.seen.extend_from_slice(&buf[..read]);
            Ok(read)
        }
    }
    let mut record = Record {
        inner: reader,
        seen: Vec::new(),
    };
    // serde_json reads its source a byte at a time, so it stops at the
    // value's last byte.
    let parsed = serde_json::Deserializer::from_reader(&mut record)
        .into_iter::<serde::de::IgnoredAny>()
        .next();
    if !matches!(parsed, Some(Ok(_))) {
        record.inner.read_to_end(&mut record.seen)?;
    } else if !record.seen.ends_with(b"\n") && (record.seen.len() as u64) < MAX_INPUT_BYTES {
        // The line end after the value is not waited for; a line-reading
        // chained command still gets a whole line.
        record.seen.push(b'\n');
    }
    Ok(record.seen)
}

/// The cache body for `input`, or `None` when it carries no usage: the
/// reader's keys (`fiveHour`, `fiveHourResets`, `sevenDay`,
/// `sevenDayResets`), resets in milliseconds.
pub(crate) fn cache_body(input: &[u8]) -> Option<Vec<u8>> {
    let value: Value = serde_json::from_slice(input).ok()?;
    let limits = value.get("rate_limits")?;
    let mut out = Map::new();
    for (key, used_key, reset_key) in [
        ("five_hour", "fiveHour", "fiveHourResets"),
        ("seven_day", "sevenDay", "sevenDayResets"),
    ] {
        let Some(window) = limits.get(key) else {
            continue;
        };
        let used = window
            .get("used_percentage")
            .and_then(Value::as_f64)
            .filter(|used| used.is_finite() && (0.0..=1000.0).contains(used));
        let resets = window
            .get("resets_at")
            .and_then(Value::as_f64)
            .filter(|secs| secs.is_finite() && *secs > 0.0 && *secs < 1e11)
            .map(|secs| (secs * 1000.0) as i64);
        if let (Some(used), Some(resets)) = (used, resets) {
            out.insert(used_key.into(), json!(used));
            out.insert(reset_key.into(), json!(resets));
        }
    }
    (!out.is_empty()).then(|| serde_json::to_vec(&Value::Object(out)).unwrap_or_default())
}

/// Writes the cache only when the numbers change, so a redraw with the
/// same figures does not make an old reading look new (the file's time is
/// the reading's time). Usage only grows until a window resets: figures
/// below the cached ones for the same reset come from an older session and
/// are not written.
#[cfg(test)]
fn update_cache(dir: &Path, input: &[u8]) -> io::Result<()> {
    update_cache_as(dir, input, || None)
}

/// The fields the cache keeps; anything else found in it is dropped.
const CACHE_KEYS: [&str; 7] = [
    "fiveHour",
    "fiveHourResets",
    "fiveHourAt",
    "sevenDay",
    "sevenDayResets",
    "sevenDayAt",
    "account",
];

/// Merges this input's windows into the cache, stamped with the signed-in
/// account (`account` is asked only when something is to be written).
fn update_cache_as(
    dir: &Path,
    input: &[u8],
    account: impl FnOnce() -> Option<String>,
) -> io::Result<()> {
    let Some(body) = cache_body(input) else {
        return Ok(());
    };
    let target = dir.join(CACHE_FILE);
    let current: Option<Value> = std::fs::read(&target)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let new: Value = serde_json::from_slice(&body).map_err(io::Error::other)?;
    // The account first: another account's windows are not compared with,
    // nor kept beside, this one's.
    let account = account().filter(|a| is_fingerprint(a));
    let stamped = current
        .as_ref()
        .and_then(|c| c.get("account"))
        .is_some_and(Value::is_string);
    if account.is_none() && stamped {
        // The owner could not be read now (mid-rewrite, no salt): the
        // stamped figures are kept rather than replaced by unowned ones.
        return Ok(());
    }
    let kept: serde_json::Map<String, Value> = current
        .as_ref()
        .and_then(Value::as_object)
        .filter(|object| object.get("account").and_then(Value::as_str) == account.as_deref())
        .map(|object| {
            object
                .iter()
                // Known fields of the right type only.
                .filter(|(key, value)| match key.as_str() {
                    "account" => value.as_str().is_some_and(is_fingerprint),
                    key if key.ends_with("At") => value.as_i64().is_some_and(|at| at > 0),
                    key => CACHE_KEYS.contains(&key) && value.is_number(),
                })
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        })
        .unwrap_or_default();
    let mut merged = merge_windows(kept, &new);
    match account {
        Some(account) => merged.insert("account".into(), json!(account)),
        None => merged.remove("account"),
    };
    let merged = Value::Object(merged);
    if current.as_ref() == Some(&merged) {
        return Ok(());
    }
    write_cache(dir, &serde_json::to_vec(&merged).map_err(io::Error::other)?)
}

/// Window by window: one this input leaves out keeps its cached figures, so
/// sessions that report different windows do not take turns.
fn merge_windows(
    mut merged: serde_json::Map<String, Value>,
    new: &Value,
) -> serde_json::Map<String, Value> {
    // A window an older writer left without its time is dropped: its
    // figures may be another account's, and nothing says how old they are.
    for (used, reset, at) in [
        ("fiveHour", "fiveHourResets", "fiveHourAt"),
        ("sevenDay", "sevenDayResets", "sevenDayAt"),
    ] {
        if !merged.contains_key(at) {
            merged.remove(used);
            merged.remove(reset);
        }
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    for (used, reset, at) in [
        ("fiveHour", "fiveHourResets", "fiveHourAt"),
        ("sevenDay", "sevenDayResets", "sevenDayAt"),
    ] {
        let (Some(new_used), Some(new_reset)) = (new.get(used), new.get(reset)) else {
            continue;
        };
        let same = merged.get(reset) == Some(new_reset);
        let lower = same && new_used.as_f64() < merged.get(used).and_then(Value::as_f64);
        // Unchanged figures keep the time they were first seen (none, from
        // an older writer: the file's time stands).
        let unchanged = same && merged.get(used) == Some(new_used);
        if !lower && !unchanged {
            merged.insert(used.into(), new_used.clone());
            merged.insert(reset.into(), new_reset.clone());
            merged.insert(at.into(), json!(now));
        }
    }
    merged
}

/// Writes through a temporary file and a rename, so a reader or another
/// session never sees half a file; the temporary file never stays behind.
fn write_cache(dir: &Path, body: &[u8]) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let target = dir.join(CACHE_FILE);
    let temp = dir.join(format!("{CACHE_FILE}.{}.tmp", std::process::id()));
    std::fs::write(&temp, body)
        .and_then(|()| std::fs::rename(&temp, &target))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&temp);
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statusline_input_becomes_the_cache_body() {
        let input = br#"{"model":{"id":"x"},"rate_limits":{
            "five_hour":{"used_percentage":42.5,"resets_at":1796360973},
            "seven_day":{"used_percentage":9,"resets_at":1796900429}}}"#;
        let body: Value = serde_json::from_slice(&cache_body(input).unwrap()).unwrap();
        assert_eq!(
            body,
            json!({"fiveHour": 42.5, "fiveHourResets": 1796360973000_i64,
                   "sevenDay": 9.0, "sevenDayResets": 1796900429000_i64})
        );
        // A window Claude Code left out is left out; no rate_limits, no file.
        let one = br#"{"rate_limits":{"seven_day":{"used_percentage":9,"resets_at":1796900429}}}"#;
        let body: Value = serde_json::from_slice(&cache_body(one).unwrap()).unwrap();
        assert!(body.get("fiveHour").is_none());
        assert!(cache_body(br#"{"model":{}}"#).is_none());
        assert!(cache_body(b"not json").is_none());
    }

    #[test]
    fn statusline_input_stops_after_one_value() {
        // A reader that would block after the value: a read past it panics.
        struct OneShot(Vec<u8>, usize);
        impl Read for OneShot {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                assert!(self.1 < self.0.len(), "read past the value");
                let n = buf.len().min(self.0.len() - self.1);
                buf[..n].copy_from_slice(&self.0[self.1..self.1 + n]);
                self.1 += n;
                Ok(n)
            }
        }
        let value = br#"{"rate_limits":{"five_hour":{"used_percentage":1}}}"#;
        let mut line = value.to_vec();
        line.push(b'\n');
        assert_eq!(read_input(OneShot(value.to_vec(), 0)).unwrap(), line);
        // Not JSON: everything to the end.
        assert_eq!(read_input(&b"plain text"[..]).unwrap(), b"plain text");
    }

    #[test]
    fn statusline_cache_keeps_one_account_and_known_fields() {
        let dir =
            std::env::temp_dir().join(format!("kelpie-statusline-acct-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cache = dir.join(CACHE_FILE);
        std::fs::write(
            &cache,
            br#"{"fiveHour":80,"fiveHourResets":9000000000000,"fiveHourAt":1,"sevenDay":50,"sevenDayResets":9000000000,"sevenDayAt":1,"account":"aaaaaaaaaaaaaaaa","token":"x"}"#,
        )
        .unwrap();
        // B reports a lower five-hour figure for the same reset: kept, and
        // A's weekly figure and the stray field are gone.
        let input =
            br#"{"rate_limits":{"five_hour":{"used_percentage":10,"resets_at":9000000000}}}"#;
        update_cache_as(&dir, input, || Some("bbbbbbbbbbbbbbbb".into())).unwrap();
        let body: Value = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
        assert_eq!(body["fiveHour"], json!(10.0));
        assert_eq!(body["account"], json!("bbbbbbbbbbbbbbbb"));
        assert!(body.get("sevenDay").is_none());
        assert!(body.get("token").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn statusline_cache_is_written_only_for_new_figures() {
        let dir =
            std::env::temp_dir().join(format!("kelpie-statusline-new-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join(CACHE_FILE);
        let input = |used: f64| {
            format!(
                r#"{{"rate_limits":{{"five_hour":{{"used_percentage":{used},"resets_at":1796360973}}}}}}"#
            )
        };
        update_cache(&dir, input(40.0).as_bytes()).unwrap();
        let first = std::fs::metadata(&file).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        // The same figures: the file and its time stay.
        update_cache(&dir, input(40.0).as_bytes()).unwrap();
        assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), first);
        // An older session's lower figure for the same reset is not written.
        update_cache(&dir, input(35.0).as_bytes()).unwrap();
        let body: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(body["fiveHour"], json!(40.0));
        update_cache(&dir, input(45.0).as_bytes()).unwrap();
        let body: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(body["fiveHour"], json!(45.0));
        // A session that reports only the weekly window keeps the 5-hour one.
        let weekly =
            br#"{"rate_limits":{"seven_day":{"used_percentage":9,"resets_at":1796900429}}}"#;
        update_cache(&dir, weekly).unwrap();
        let body: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(body["fiveHour"], json!(45.0));
        assert_eq!(body["sevenDay"], json!(9.0));
        let before = std::fs::metadata(&file).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        update_cache(&dir, input(45.0).as_bytes()).unwrap();
        assert_eq!(
            std::fs::metadata(&file).unwrap().modified().unwrap(),
            before
        );
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            1,
            "no temp file left"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn statusline_cache_is_read_back_by_the_claude_reader() {
        let dir = std::env::temp_dir().join(format!("kelpie-statusline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let input =
            br#"{"rate_limits":{"five_hour":{"used_percentage":42,"resets_at":1796360973}}}"#;
        write_cache(&dir.join("statusline"), &cache_body(input).unwrap()).unwrap();
        let bytes = std::fs::read(dir.join("statusline").join(CACHE_FILE)).unwrap();
        let windows =
            crate::account_usage::sources::claude::parse_statusline_cache_for_test(&bytes);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].id, "5h");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
