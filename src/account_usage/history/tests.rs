use super::*;

const NOW_MS: i64 = 1_796_164_700_000;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "kelpie-usage-history-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    prepare_dir(&dir).unwrap();
    dir
}

fn line(t_ms: i64, used: f64) -> HistoryLine {
    HistoryLine::new(
        UsageAgent::Claude,
        "5h",
        &Reading {
            t_ms,
            used,
            resets_at_ms: NOW_MS + 3_600_000,
        },
    )
}

#[test]
fn usage_history_appends_only_on_change_reset_or_quarter_hour() {
    let dir = temp_dir("append");
    let mut history = History::new(&dir);
    assert_eq!(history.record(&[line(NOW_MS, 40.0)], NOW_MS).unwrap(), 1);
    // 0.4 points, 5 minutes later: skipped.
    assert_eq!(
        history
            .record(&[line(NOW_MS + 300_000, 40.4)], NOW_MS)
            .unwrap(),
        0
    );
    // 0.5 points: appended.
    assert_eq!(
        history
            .record(&[line(NOW_MS + 360_000, 40.5)], NOW_MS)
            .unwrap(),
        1
    );
    // Unchanged for 15 minutes: appended.
    assert_eq!(
        history
            .record(&[line(NOW_MS + 1_260_000, 40.5)], NOW_MS)
            .unwrap(),
        1
    );
    // A different reset time: appended.
    let mut moved = line(NOW_MS + 1_300_000, 40.5);
    moved.r += 600;
    assert_eq!(history.record(&[moved], NOW_MS).unwrap(), 1);

    let mut reloaded = History::new(&dir);
    let lines = reloaded.load().unwrap();
    assert_eq!(lines.len(), 4);
    let mut again = line(NOW_MS + 1_360_000, 40.5);
    again.r += 600;
    assert!(!reloaded.should_append(&again));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage_history_skips_corrupt_oversize_and_foreign_lines() {
    let dir = temp_dir("corrupt");
    let path = dir.join(HISTORY_FILE);
    let good = serde_json::to_string(&line(NOW_MS, 12.0)).unwrap();
    let long = format!(
        "{{\"v\":1,\"t\":1796164700,\"a\":\"claude\",\"w\":\"5h\",\"u\":1,\"r\":1796168300,\"x\":\"{}\"}}",
        "y".repeat(600)
    );
    let content = [
        good.as_str(),
        "not json",
        r#"{"v":2,"t":1796164700,"a":"claude","w":"5h","u":1,"r":1796168300}"#,
        r#"{"v":1,"t":1796164700,"a":"gemini","w":"5h","u":1,"r":1796168300}"#,
        r#"{"v":1,"t":1796164700,"a":"claude","w":"5H","u":1,"r":1796168300}"#,
        r#"{"v":1,"t":1796164700,"a":"claude","w":"5h","u":-1,"r":1796168300}"#,
        long.as_str(),
        r#"{"v":1,"t":1796164800,"a":"codex","w":"wk","u":3.5,"r":1796168300,"extra":true}"#,
        r#"{"v":1,"t":17961"#,
    ]
    .join("\n");
    std::fs::write(&path, content).unwrap();
    let lines = History::new(&dir).load().unwrap();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[1].a, "codex");

    // The partial last line is not glued to the next append.
    let mut history = History::new(&dir);
    history.load().unwrap();
    history
        .record(&[line(NOW_MS + 60_000, 50.0)], NOW_MS)
        .unwrap();
    assert_eq!(History::new(&dir).load().unwrap().len(), 3);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage_history_compaction_drops_old_and_thins_yesterday() {
    let day = 24 * 3_600_000;
    let mut lines = vec![line(NOW_MS - 15 * day, 1.0)];
    // Two days ago: 4 samples in one 15-minute bucket, 1 in the next.
    let bucket_start = (NOW_MS - 2 * day).div_euclid(900_000) * 900_000;
    for minute in 0..4 {
        lines.push(line(bucket_start + minute * 60_000, 10.0 + minute as f64));
    }
    lines.push(line(bucket_start + 900_000, 20.0));
    // Within 24 hours: all kept.
    lines.push(line(NOW_MS - 60_000, 30.0));
    lines.push(line(NOW_MS - 30_000, 30.0));
    let content = compact_lines(lines, NOW_MS);
    let kept: Vec<HistoryLine> = content
        .split(|b| *b == b'\n')
        .filter_map(HistoryLine::parse)
        .collect();
    let used: Vec<f64> = kept.iter().map(|l| l.u).collect();
    assert_eq!(used, vec![13.0, 20.0, 30.0, 30.0]);
}

#[test]
fn usage_history_compaction_caps_the_size() {
    let lines: Vec<HistoryLine> = (0..40_000)
        .map(|i| line(NOW_MS - 3_600_000 + i * 50, (i % 100) as f64))
        .collect();
    let content = compact_lines(lines.clone(), NOW_MS);
    let total: usize = lines
        .iter()
        .map(|l| serde_json::to_vec(l).unwrap().len() + 1)
        .sum();
    assert!(total as u64 > MAX_HISTORY_BYTES);
    assert!(content.len() <= COMPACT_TARGET_BYTES);
    assert!(content.len() > COMPACT_TARGET_BYTES - 1024);
    // The newest line survives.
    let last = content
        .split(|b| *b == b'\n')
        .filter_map(HistoryLine::parse)
        .next_back()
        .unwrap();
    assert_eq!(last.t, lines.last().unwrap().t);
}

#[test]
fn usage_history_record_compacts_past_two_mib() {
    let dir = temp_dir("grow");
    let path = dir.join(HISTORY_FILE);
    let filler: Vec<u8> = (0..40_000)
        .flat_map(|i| {
            let mut bytes = serde_json::to_vec(&line(NOW_MS - 3_600_000 + i * 50, 1.0)).unwrap();
            bytes.push(b'\n');
            bytes
        })
        .collect();
    std::fs::write(&path, &filler).unwrap();
    assert!(filler.len() as u64 > MAX_HISTORY_BYTES);
    let mut history = History::new(&dir);
    history.record(&[line(NOW_MS, 99.0)], NOW_MS).unwrap();
    let length = std::fs::metadata(&path).unwrap().len();
    assert!(length <= COMPACT_TARGET_BYTES as u64, "{length}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage_history_state_files_round_trip_and_refuse_oversize() {
    let dir = temp_dir("latest");
    let path = dir.join(LATEST_FILE);
    assert_eq!(read_small(&path, LATEST_MAX_BYTES).unwrap(), None);
    write_atomic(&path, b"{\"v\":1}").unwrap();
    write_atomic(&path, b"{\"v\":1,\"x\":2}").unwrap();
    assert_eq!(
        read_small(&path, LATEST_MAX_BYTES).unwrap().as_deref(),
        Some(&b"{\"v\":1,\"x\":2}"[..])
    );
    std::fs::write(&path, vec![b' '; LATEST_MAX_BYTES as usize + 1]).unwrap();
    assert!(read_small(&path, LATEST_MAX_BYTES).is_err());
    // A directory where a file belongs is refused.
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(read_small(&path, LATEST_MAX_BYTES).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage_history_refuses_a_file_where_the_directory_belongs() {
    let dir = temp_dir("notdir");
    let target = dir.join("usage");
    std::fs::write(&target, b"x").unwrap();
    assert!(prepare_dir(&target).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn usage_history_unix_modes_and_symlink_refusal() {
    use std::os::unix::fs::PermissionsExt as _;
    let parent = temp_dir("modes");
    let dir = parent.join("usage");
    prepare_dir(&dir).unwrap();
    assert_eq!(
        std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let mut history = History::new(&dir);
    history.record(&[line(NOW_MS, 1.0)], NOW_MS).unwrap();
    let mode = std::fs::metadata(dir.join(HISTORY_FILE))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    history.compact(NOW_MS).unwrap();
    let mode = std::fs::metadata(dir.join(HISTORY_FILE))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);

    let linked = parent.join("linked");
    std::os::unix::fs::symlink(&dir, &linked).unwrap();
    assert!(prepare_dir(&linked).is_err());
    std::fs::remove_file(dir.join(HISTORY_FILE)).unwrap();
    std::os::unix::fs::symlink(parent.join("elsewhere"), dir.join(HISTORY_FILE)).unwrap();
    assert!(History::new(&dir)
        .record(&[line(NOW_MS, 2.0)], NOW_MS)
        .is_err());
    assert!(History::new(&dir).load().is_err());
    let _ = std::fs::remove_dir_all(&parent);
}

#[test]
fn usage_history_review_append_rule_schema_and_limits() {
    let dir = temp_dir("review");
    let mut history = History::new(&dir);
    // 0.2 → 0.7 is a half-point move despite float subtraction.
    assert_eq!(history.record(&[line(NOW_MS, 0.2)], NOW_MS).unwrap(), 1);
    assert_eq!(
        history
            .record(&[line(NOW_MS + 60_000, 0.7)], NOW_MS)
            .unwrap(),
        1
    );
    // Non-canonical agent names and out-of-range values are refused.
    let mut spaced = line(NOW_MS + 120_000, 50.0);
    spaced.a = " claude ".to_string();
    let mut huge = line(NOW_MS + 120_000, 50.0);
    huge.u = 750.0;
    assert_eq!(history.record(&[spaced, huge], NOW_MS).unwrap(), 0);
    // A reload forgets samples that are gone from disk.
    std::fs::write(dir.join(HISTORY_FILE), b"").unwrap();
    history.load().unwrap();
    assert_eq!(
        history
            .record(&[line(NOW_MS + 180_000, 0.7)], NOW_MS)
            .unwrap(),
        1
    );
    // latest.json over 16 KiB is never written.
    assert!(write_latest(&dir, &vec![b' '; LATEST_MAX_BYTES as usize + 1]).is_err());
    write_latest(&dir, b"{}").unwrap();
    // Crash leftovers are removed.
    std::fs::write(dir.join(".usage-1-2.tmp"), b"x").unwrap();
    remove_stale_temp_files(&dir);
    assert!(!dir.join(".usage-1-2.tmp").exists());
    assert!(dir.join(LATEST_FILE).exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage_history_review_compact_counts_dropped_lines() {
    let dir = temp_dir("count");
    let good = serde_json::to_string(&line(NOW_MS, 12.0)).unwrap();
    let old = serde_json::to_string(&line(NOW_MS - 15 * 24 * 3_600_000, 1.0)).unwrap();
    std::fs::write(dir.join(HISTORY_FILE), format!("{good}\nnot json\n{old}\n")).unwrap();
    assert_eq!(History::new(&dir).compact(NOW_MS).unwrap(), 2);
    assert_eq!(History::new(&dir).load().unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage_history_review_crossing_two_mib_keeps_the_new_sample() {
    let dir = temp_dir("cross");
    let path = dir.join(HISTORY_FILE);
    let mut filler = Vec::new();
    let mut i = 0;
    while filler.len() as u64 <= MAX_HISTORY_BYTES - 200 {
        let mut bytes =
            serde_json::to_vec(&line(NOW_MS - 40_000_000 + i * 1000, (i % 50) as f64)).unwrap();
        bytes.push(b'\n');
        filler.extend_from_slice(&bytes);
        i += 1;
    }
    std::fs::write(&path, &filler).unwrap();
    let mut history = History::new(&dir);
    history.load().unwrap();
    let mut newest = line(NOW_MS, 99.0);
    newest.w = "wk".to_string();
    let mut second = line(NOW_MS + 1000, 98.0);
    second.w = "fable".to_string();
    let mut third = line(NOW_MS + 2000, 97.0);
    third.w = "agy:gemini-5h".to_string();
    history.record(&[newest, second, third], NOW_MS).unwrap();
    let length = std::fs::metadata(&path).unwrap().len();
    assert!(length <= COMPACT_TARGET_BYTES as u64, "{length}");
    let kept = History::new(&dir).load().unwrap();
    assert_eq!(kept.last().unwrap().w, "agy:gemini-5h");
    assert!(kept.iter().any(|l| l.w == "wk" && l.u == 99.0));
    let _ = std::fs::remove_dir_all(&dir);
}
