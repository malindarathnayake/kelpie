use std::io::Write as _;

use super::*;
use crate::account_usage::forecast::FixedZone;

const UTC: FixedZone = FixedZone(0);
/// 2026-12-03T17:44:18.492Z
const NOW_MS: i64 = 1_796_319_858_492;

fn temp_codex_home(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "kelpie-usage-codex-{label}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn day_folder(home: &Path) -> PathBuf {
    let folder = home.join("sessions").join("2026").join("12").join("03");
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

/// A line in the shape Codex writes (credits and plan included, never read).
fn token_count(timestamp: &str, used: f64, extra: &str) -> String {
    format!(
        r#"{{"timestamp":"{timestamp}","type":"event_msg","payload":{{"type":"token_count","info":{{"total_tokens":1}},"rate_limits":{{"limit_id":"codex","limit_name":null,"primary":{{"used_percent":{used},"window_minutes":10080,"resets_at":1796900429}},"secondary":null,"credits":{{"balance":"12.5"}},"plan_type":"pro","rate_limit_reached_type":null{extra}}}}}}}"#
    )
}

fn append(path: &Path, text: &str) {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

fn used(reading: &SourceReading) -> Vec<(String, f64)> {
    reading
        .windows
        .iter()
        .map(|w| (w.id.clone(), w.reading.used))
        .collect()
}

#[test]
fn usage_codex_reads_the_weekly_window_from_a_token_count_line() {
    let home = temp_codex_home("basic");
    let file = day_folder(&home).join("rollout-a.jsonl");
    append(
        &file,
        &format!(
            "{}\n{{\"type\":\"other\"}}\n",
            token_count("2026-12-03T17:44:18.492Z", 6.0, "")
        ),
    );
    let mut reader = CodexReader::new(&home);
    let reading = reader.poll(NOW_MS, &UTC);
    assert_eq!(reading.status, UsageStatus::Ok);
    assert_eq!(reading.windows.len(), 1);
    let window = &reading.windows[0];
    assert_eq!(window.id, "wk");
    assert_eq!(window.kind, UsageWindowKind::Weekly);
    assert_eq!(window.window_ms, 7 * DAY_MS);
    assert_eq!(window.reading.used, 6.0);
    assert_eq!(window.reading.resets_at_ms, 1_796_900_429_000);
    assert_eq!(window.reading.t_ms, NOW_MS);
    assert!(!window.panel_only && !window.reached);
    // Nothing new: no windows, still ok.
    let again = reader.poll(NOW_MS, &UTC);
    assert!(again.windows.is_empty());
    assert_eq!(again.status, UsageStatus::Ok);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn usage_codex_status_without_sessions_or_rate_limits() {
    let home = temp_codex_home("status");
    let mut reader = CodexReader::new(&home);
    assert_eq!(reader.poll(NOW_MS, &UTC).status, UsageStatus::NoSessions);
    append(
        &day_folder(&home).join("rollout-a.jsonl"),
        "{\"type\":\"session_meta\"}\n",
    );
    assert_eq!(reader.poll(NOW_MS, &UTC).status, UsageStatus::Checking);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn usage_codex_keeps_a_partial_final_line_until_it_is_finished() {
    let home = temp_codex_home("partial");
    let file = day_folder(&home).join("rollout-a.jsonl");
    let line = token_count("2026-12-03T17:44:18.492Z", 7.0, "");
    let (head, tail) = line.split_at(100);
    append(&file, head);
    let mut reader = CodexReader::new(&home);
    assert!(reader.poll(NOW_MS, &UTC).windows.is_empty());
    append(&file, &format!("{tail}\n"));
    assert_eq!(
        used(&reader.poll(NOW_MS, &UTC)),
        vec![("wk".to_string(), 7.0)]
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn usage_codex_skips_an_oversize_line_and_resyncs() {
    let home = temp_codex_home("oversize");
    let file = day_folder(&home).join("rollout-a.jsonl");
    let mut reader = CodexReader::new(&home);
    append(&file, "{\"type\":\"session_meta\"}\n");
    reader.poll(NOW_MS, &UTC);
    let huge = token_count(
        "2026-12-03T17:44:00.000Z",
        50.0,
        &format!(",\"pad\":\"{}\"", "x".repeat(MAX_LINE_BYTES)),
    );
    append(&file, &format!("{huge}\n"));
    append(
        &file,
        &format!("{}\n", token_count("2026-12-03T17:44:18.492Z", 8.0, "")),
    );
    assert_eq!(
        used(&reader.poll(NOW_MS, &UTC)),
        vec![("wk".to_string(), 8.0)]
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn usage_codex_merges_files_by_event_time() {
    let home = temp_codex_home("merge");
    let folder = day_folder(&home);
    append(
        &folder.join("rollout-a.jsonl"),
        &format!(
            "{}\n{}\n",
            token_count("2026-12-03T17:00:00.000Z", 10.0, ""),
            token_count("2026-12-03T17:20:00.000Z", 12.0, "")
        ),
    );
    append(
        &folder.join("rollout-b.jsonl"),
        &format!(
            "{}\n{}\n",
            token_count("2026-12-03T17:10:00.000Z", 11.0, ""),
            token_count("2026-12-03T17:30:00.000Z", 13.0, "")
        ),
    );
    let reading = CodexReader::new(&home).poll(NOW_MS, &UTC);
    let values: Vec<f64> = reading.windows.iter().map(|w| w.reading.used).collect();
    assert_eq!(values, vec![10.0, 11.0, 12.0, 13.0]);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn usage_codex_skips_sub_agent_copies_and_replays() {
    let home = temp_codex_home("copies");
    let folder = day_folder(&home);
    // Three events 20 ms apart are a copied burst; the lone one counts.
    append(
        &folder.join("rollout-a.jsonl"),
        &format!(
            "{}\n{}\n{}\n{}\n",
            token_count("2026-12-03T16:00:00.000Z", 1.0, ""),
            token_count("2026-12-03T16:00:00.020Z", 2.0, ""),
            token_count("2026-12-03T16:00:00.040Z", 3.0, ""),
            token_count("2026-12-03T17:00:00.000Z", 4.0, ""),
        ),
    );
    // The same payload later in another file is a replay and is skipped.
    append(
        &folder.join("rollout-b.jsonl"),
        &format!("{}\n", token_count("2026-12-03T17:30:00.000Z", 4.0, "")),
    );
    let reading = CodexReader::new(&home).poll(NOW_MS, &UTC);
    let times: Vec<(f64, i64)> = reading
        .windows
        .iter()
        .map(|w| (w.reading.used, w.reading.t_ms))
        .collect();
    assert_eq!(
        times,
        vec![(4.0, parse_rfc3339_ms("2026-12-03T17:00:00Z").unwrap())]
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn usage_codex_keeps_model_specific_limits_separate_and_panel_only() {
    let home = temp_codex_home("model");
    let line = r#"{"timestamp":"2026-12-03T17:00:00.000Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_id":"GPT-5.3 Spark!","limit_name":"Spark\u001b[31m","primary":{"used_percent":40,"window_minutes":300,"resets_at":"2026-12-03T20:00:00Z"},"secondary":{"used_percent":140,"window_minutes":10080,"resets_at":1796900429123}}}}"#;
    append(
        &day_folder(&home).join("rollout-a.jsonl"),
        &format!("{line}\n"),
    );
    let reading = CodexReader::new(&home).poll(NOW_MS, &UTC);
    let ids: Vec<(&str, &str, bool, f64)> = reading
        .windows
        .iter()
        .map(|w| {
            (
                w.id.as_str(),
                w.label.as_str(),
                w.panel_only,
                w.reading.used,
            )
        })
        .collect();
    assert_eq!(
        ids,
        vec![
            ("codex:gpt-53spark:5h", "Spark[31m", true, 40.0),
            ("codex:gpt-53spark:wk", "Spark[31m", true, 100.0),
        ]
    );
    assert_eq!(reading.windows[1].reading.resets_at_ms, 1_796_900_429_123);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn usage_codex_rate_limit_reached_marks_the_matching_window() {
    let home = temp_codex_home("reached");
    let line = |kind: &str| {
        format!(
            r#"{{"timestamp":"2026-12-03T17:{kind_min}:00.000Z","type":"event_msg","payload":{{"type":"token_count","rate_limits":{{"primary":{{"used_percent":99,"window_minutes":300,"resets_at":1796330000}},"secondary":{{"used_percent":50,"window_minutes":10080,"resets_at":1796900429}},"rate_limit_reached_type":{kind}}}}}}}"#,
            kind_min = if kind.contains("secondary") {
                "10"
            } else {
                "20"
            }
        )
    };
    append(
        &day_folder(&home).join("rollout-a.jsonl"),
        &format!("{}\n{}\n", line("\"secondary_window\""), line("\"other\"")),
    );
    let reading = CodexReader::new(&home).poll(NOW_MS, &UTC);
    let flags: Vec<(&str, bool)> = reading
        .windows
        .iter()
        .map(|w| (w.id.as_str(), w.reached))
        .collect();
    assert_eq!(
        flags,
        vec![("5h", false), ("wk", true), ("5h", true), ("wk", true)]
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn usage_codex_starts_a_big_new_file_near_its_end() {
    let home = temp_codex_home("tail");
    let file = day_folder(&home).join("rollout-a.jsonl");
    let old = token_count("2026-12-03T10:00:00.000Z", 1.0, "");
    // An isolated reading before the tail boundary is never read.
    let mut content = format!(
        "{}
",
        token_count("2026-12-03T09:00:00.000Z", 55.0, "")
    );
    while content.len() < 2 * INITIAL_TAIL_BYTES as usize {
        content.push_str(&old);
        content.push('\n');
    }
    content.push_str(&token_count("2026-12-03T17:00:00.000Z", 9.0, ""));
    content.push('\n');
    append(&file, &content);
    let reading = CodexReader::new(&home).poll(NOW_MS, &UTC);
    // The old events share one timestamp, so they read as copies and drop.
    assert_eq!(used(&reading), vec![("wk".to_string(), 9.0)]);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn usage_codex_reads_only_the_newest_three_files() {
    let home = temp_codex_home("newest");
    let folder = day_folder(&home);
    for (index, name) in ["d", "c", "b", "a"].iter().enumerate() {
        append(
            &folder.join(format!("rollout-{name}.jsonl")),
            &format!(
                "{}\n",
                token_count(&format!("2026-12-03T1{index}:00:00.000Z"), index as f64, "")
            ),
        );
        let file = File::options()
            .write(true)
            .open(folder.join(format!("rollout-{name}.jsonl")))
            .unwrap();
        file.set_modified(
            SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000 + index as u64),
        )
        .unwrap();
    }
    let reading = CodexReader::new(&home).poll(NOW_MS, &UTC);
    let values: Vec<f64> = reading.windows.iter().map(|w| w.reading.used).collect();
    assert_eq!(values, vec![1.0, 2.0, 3.0]);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn usage_codex_window_names() {
    assert_eq!(
        window_name(300),
        ("5h".to_string(), UsageWindowKind::Session)
    );
    assert_eq!(
        window_name(10080),
        ("wk".to_string(), UsageWindowKind::Weekly)
    );
    assert_eq!(
        window_name(480),
        ("8h".to_string(), UsageWindowKind::Session)
    );
    assert_eq!(
        window_name(90),
        ("90m".to_string(), UsageWindowKind::Session)
    );
    assert_eq!(
        window_name(2880),
        ("2d".to_string(), UsageWindowKind::Weekly)
    );
    assert_eq!(
        window_name(1500),
        ("25h".to_string(), UsageWindowKind::Weekly)
    );
    assert_eq!(
        window_name(721),
        ("721m".to_string(), UsageWindowKind::Weekly)
    );
    assert_eq!(
        window_name(780),
        ("13h".to_string(), UsageWindowKind::Weekly)
    );
}

#[test]
fn usage_codex_review_replaced_empty_and_neighbour_cases() {
    let home = temp_codex_home("review");
    let folder = day_folder(&home);
    let file = folder.join("rollout-a.jsonl");
    // An empty file seen once, then appended: read from byte zero.
    append(&file, "");
    let mut reader = CodexReader::new(&home);
    assert!(reader.poll(NOW_MS, &UTC).windows.is_empty());
    let mut big = format!("{}\n", token_count("2026-12-03T17:00:00.000Z", 6.0, ""));
    while big.len() < 600 * 1024 {
        big.push_str("{\"type\":\"response_item\"}\n");
    }
    append(&file, &big);
    assert_eq!(
        used(&reader.poll(NOW_MS, &UTC)),
        vec![("wk".to_string(), 6.0)]
    );

    // Replaced by a file of the same length: the new content is read.
    let other = folder.join("rollout-b.jsonl");
    let first = format!("{}\n", token_count("2026-12-03T17:10:00.000Z", 7.0, ""));
    append(&other, &first);
    assert_eq!(used(&reader.poll(NOW_MS, &UTC)).len(), 1);
    let second = format!("{}\n", token_count("2026-12-03T17:20:00.000Z", 9.0, ""));
    assert_eq!(first.len(), second.len());
    std::fs::write(&other, &second).unwrap();
    assert_eq!(
        used(&reader.poll(NOW_MS, &UTC)),
        vec![("wk".to_string(), 9.0)]
    );

    // A token_count without limits still marks its neighbour as a copy.
    let third = folder.join("rollout-c.jsonl");
    append(
        &third,
        &format!(
            "{}\n{}\n",
            token_count("2026-12-03T17:40:00.000Z", 11.0, ""),
            r#"{"timestamp":"2026-12-03T17:40:00.020Z","type":"event_msg","payload":{"type":"token_count","rate_limits":null}}"#
        ),
    );
    assert!(reader.poll(NOW_MS, &UTC).windows.is_empty());
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn usage_codex_review_reached_type_matches_present_windows_and_ids_fit() {
    let home = temp_codex_home("reached2");
    let line = r#"{"timestamp":"2026-12-03T17:00:00.000Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":40,"window_minutes":300,"resets_at":1796330000},"secondary":null,"rate_limit_reached_type":"secondary_window"}}}"#;
    let long = r#"{"timestamp":"2026-12-03T17:30:00.000Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_id":"abcdefghijklmnopqrstuvwxyz0123456789","primary":{"used_percent":40,"window_minutes":527040,"resets_at":1796330000}}}}"#;
    append(
        &day_folder(&home).join("rollout-a.jsonl"),
        &format!("{line}\n{long}\n"),
    );
    let reading = CodexReader::new(&home).poll(NOW_MS, &UTC);
    assert_eq!(reading.windows.len(), 2);
    assert!(reading.windows[0].reached);
    let id = &reading.windows[1].id;
    assert!(id.len() <= 40, "{id}");
    assert!(
        crate::protocol::account_usage::is_valid_window_id(id),
        "{id}"
    );
    assert!(id.starts_with("codex:abcdefghijklmnopqrstu-"), "{id}");
    let _ = std::fs::remove_dir_all(&home);
}
