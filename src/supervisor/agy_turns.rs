//! Antigravity CLI turn records: the `PreInvocation` hook runs on every model call, so the
//! prompt hook keeps the pane's last reported turn (`<conversationId>\n<hash>`) in a small
//! file and reports only the first model call of each turn.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// A turn record untouched this long belongs to a turn that ended without a
/// `Stop` (interrupted): the same prompt again is a new turn. Each model call
/// of a running turn rewrites the record, so a long turn stays current.
pub const AGY_TURN_IDLE: Duration = Duration::from_secs(10 * 60);
/// Records older than this are swept on server start and when a new turn is recorded.
pub const AGY_TURN_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// At most this many records are kept (newest first).
pub const AGY_TURN_MAX_FILES: usize = 256;

/// The directory of turn records under Kelpie's state directory.
pub fn agy_turn_dir() -> PathBuf {
    crate::config::state_dir().join("agy-prompt-turns")
}

/// The pane's turn record: one file per server socket and pane, named by a 16-hex key.
/// It holds only the conversation id and the prompt hash.
pub fn agy_turn_path(pane_id: &str) -> PathBuf {
    let socket = crate::session::active_api_socket_path();
    let key =
        crate::supervisor::submit::text_sha256_16(&format!("{}\u{0}{pane_id}", socket.display()));
    agy_turn_dir().join(key)
}

/// Records `record` as the pane's current agy turn. False when it already was, so the
/// model call is a repeat within a reported turn. A record that cannot be read counts as
/// new, so a broken state directory degrades to reporting every model call.
pub fn record_agy_turn(path: &Path, record: &str) -> bool {
    let recent = std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < AGY_TURN_IDLE);
    let repeat = recent && std::fs::read_to_string(path).is_ok_and(|previous| previous == record);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
        if !repeat {
            sweep_agy_turns(dir, Some(path));
        }
    }
    // Rewritten on every model call so a running turn stays recent.
    let _ = std::fs::write(path, record);
    !repeat
}

/// Ends the pane's turn (`Stop`): removes the record so an identical next prompt is
/// reported again. A `Stop` naming another conversation leaves the record, so a late
/// `Stop` of an earlier conversation cannot re-open the current one's turn.
pub fn end_agy_turn(path: &Path, conversation: Option<&str>) {
    if let Some(conversation) = conversation.filter(|c| !c.is_empty()) {
        let Ok(record) = std::fs::read_to_string(path) else {
            return;
        };
        if record.split_once('\n').map(|(id, _)| id) != Some(conversation) {
            return;
        }
    }
    let _ = std::fs::remove_file(path);
}

/// Forgets the record so the next model call reports the prompt again (the report was
/// not confirmed by the server).
pub fn forget_agy_turn(path: &Path, record: &str) {
    if std::fs::read_to_string(path).is_ok_and(|current| current == record) {
        let _ = std::fs::remove_file(path);
    }
}

/// Whether `name` has the shape of a record file name (`[0-9a-f]{16}`).
fn is_record_name(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(crate::supervisor::submit::valid_prompt_sha256_16)
}

/// Removes turn records of panes long gone and bounds the directory. Only regular files
/// named like a record are touched; a directory that is a link is left alone.
pub fn sweep_agy_turns(dir: &Path, keep: Option<&Path>) {
    if !std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut records: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter(|entry| keep != Some(entry.path().as_path()))
        .filter(|entry| is_record_name(&entry.file_name()))
        .filter_map(|entry| {
            // DirEntry::metadata does not follow links: a link is never a regular file here.
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            Some((meta.modified().ok()?, entry.path()))
        })
        .collect();
    records.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    for (index, (modified, path)) in records.iter().enumerate() {
        let old = modified.elapsed().is_ok_and(|age| age > AGY_TURN_MAX_AGE);
        if old || index + 1 >= AGY_TURN_MAX_FILES {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn age(path: &Path, by: Duration) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - by - Duration::from_secs(1))
            .unwrap();
    }

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        std::env::temp_dir().join(format!(
            "kelpie-agy-turn-{name}-{}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn agy_turn_record_reports_each_turn_once() {
        let dir = temp_dir("record");
        let path = dir.join("nested").join("0123456789abcdef");
        assert!(record_agy_turn(&path, "conv\naaaa"), "first call of a turn");
        assert!(!record_agy_turn(&path, "conv\naaaa"), "repeat model call");
        assert!(record_agy_turn(&path, "conv\nbbbb"), "a new prompt");
        assert!(record_agy_turn(&path, "other\nbbbb"), "a new conversation");
        // A late Stop of another conversation keeps the current turn.
        end_agy_turn(&path, Some("conv"));
        assert!(!record_agy_turn(&path, "other\nbbbb"), "turn kept");
        // Stop of this conversation (or one without an id) ends the turn.
        end_agy_turn(&path, Some("other"));
        assert!(record_agy_turn(&path, "other\nbbbb"));
        end_agy_turn(&path, None);
        assert!(record_agy_turn(&path, "other\nbbbb"));
        // An unconfirmed report is forgotten, so the next model call reports again.
        forget_agy_turn(&path, "other\nbbbb");
        assert!(record_agy_turn(&path, "other\nbbbb"), "retry after failure");
        // A record left by an interrupted turn goes stale: the same prompt is new.
        age(&path, AGY_TURN_IDLE);
        assert!(record_agy_turn(&path, "other\nbbbb"), "stale record");
        let _ = std::fs::remove_dir_all(&dir);
        assert_ne!(agy_turn_path("w1:p1"), agy_turn_path("w1:p2"));
    }

    #[test]
    fn sweep_removes_only_old_record_files() {
        let dir = temp_dir("sweep");
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("00000000000000aa");
        let fresh = dir.join("00000000000000bb");
        let foreign = dir.join("notes.bak");
        for path in [&old, &fresh, &foreign] {
            std::fs::write(path, "x").unwrap();
        }
        age(&old, AGY_TURN_MAX_AGE);
        age(&foreign, AGY_TURN_MAX_AGE);
        sweep_agy_turns(&dir, None);
        assert!(!old.exists(), "old record swept");
        assert!(fresh.exists(), "fresh record kept");
        assert!(foreign.exists(), "a file Kelpie did not name is kept");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
