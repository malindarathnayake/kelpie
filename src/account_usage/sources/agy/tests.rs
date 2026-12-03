use std::sync::{Arc, Mutex};

use super::*;

/// 2026-12-01T23:05:38Z
const NOW_MS: i64 = 1_796_166_338_000;

/// The shape of a real `agy -p /usage --output-format json` capture.
const CAPTURE: &str = r#"{"conversation_id":"","status":"SUCCESS","response":"Gemini Models\tWeekly Limit Remaining\t73%","duration_seconds":0,"num_turns":0,
"usage":{"input_tokens":0,"output_tokens":0,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":0},
"command":{"name":"usage","data":{"description":"Within each group, models share a weekly limit and a 5-hour limit.","groups":[
{"name":"Gemini Models","description":"Models within this group: Gemini 4 Neon","buckets":[
{"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.7341660261154175,"reset_time":"2026-12-08T16:58:38Z"},
{"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.19224132597446442,"reset_time":"2026-12-02T02:58:38Z"}]},
{"name":"Claude and GPT models","buckets":[
{"id":"3p-weekly","window":"weekly","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"},
{"id":"3p-5h","window":"5h","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"}]}]}}}"#;

/// The real capture where a mangled `/usage` became a paid turn.
const SPENT: &str = r#"{"conversation_id":"x","status":"SUCCESS","response":"It looks like you tried to run /usage","duration_seconds":74.4,"num_turns":1,"usage":{"input_tokens":23979,"output_tokens":1278,"total_tokens":25257}}"#;

#[derive(Clone, Default)]
struct FakeRun {
    calls: Arc<Mutex<usize>>,
    outcome: Arc<Mutex<RunOutcome>>,
}

impl Run for FakeRun {
    fn run(&mut self, _executable: &Path) -> RunOutcome {
        *self.calls.lock().unwrap() += 1;
        self.outcome.lock().unwrap().clone()
    }
}

fn ok(stdout: &str) -> RunOutcome {
    RunOutcome {
        exit_code: Some(0),
        stdout: stdout.as_bytes().to_vec(),
        elapsed_ms: 1500,
        ..RunOutcome::default()
    }
}

#[test]
fn usage_agy_parses_the_capture_and_marks_the_unused_group() {
    let reading = parse_output(CAPTURE.as_bytes(), NOW_MS);
    assert_eq!(reading.status, UsageStatus::Ok);
    let got: Vec<(&str, &str, UsageWindowKind)> = reading
        .windows
        .iter()
        .map(|w| (w.id.as_str(), w.label.as_str(), w.kind))
        .collect();
    assert_eq!(
        got,
        vec![
            (
                "agy:gemini-weekly",
                "Gemini Model wk",
                UsageWindowKind::Weekly
            ),
            ("agy:gemini-5h", "Gemini Model 5h", UsageWindowKind::Session),
        ]
    );
    let five = &reading.windows[1].reading;
    assert!((five.used - 80.775_867).abs() < 0.001);
    assert_eq!(
        five.resets_at_ms,
        parse_rfc3339_ms("2026-12-02T02:58:38Z").unwrap()
    );
    assert_eq!(
        reading.unused_groups,
        vec!["Claude and GPT models".to_string()]
    );
}

#[test]
fn usage_agy_spend_guard_latches_until_cleared() {
    let fake = FakeRun::default();
    *fake.outcome.lock().unwrap() = ok(SPENT);
    let mut agy = AgyReader::new(Some(PathBuf::from("/x/agy")), Box::new(fake.clone()));
    assert_eq!(agy.poll(NOW_MS).status, UsageStatus::SpentTokens);
    assert_eq!(agy.poll(NOW_MS).status, UsageStatus::SpentTokens);
    assert_eq!(*fake.calls.lock().unwrap(), 1);
    agy.clear_spent();
    *fake.outcome.lock().unwrap() = ok(CAPTURE);
    let reading = agy.poll(NOW_MS);
    assert_eq!(reading.status, UsageStatus::Ok);
    // Observation time is when the run ended.
    assert_eq!(reading.windows[0].reading.t_ms, NOW_MS + 1500);
}

#[test]
fn usage_agy_other_failures() {
    let fake = FakeRun::default();
    let mut agy = AgyReader::new(None, Box::new(fake.clone()));
    assert_eq!(agy.poll(NOW_MS).status, UsageStatus::NotInstalled);
    agy.set_executable(Some(PathBuf::from("/x/agy")));
    let cases = [
        (
            RunOutcome {
                timed_out: true,
                ..RunOutcome::default()
            },
            UsageStatus::Error,
            Some("timeout"),
        ),
        (
            RunOutcome {
                exit_code: Some(2),
                stdout: CAPTURE.as_bytes().to_vec(),
                ..RunOutcome::default()
            },
            UsageStatus::Error,
            Some("exit 2"),
        ),
        (
            ok("not json"),
            UsageStatus::Error,
            Some("unreadable output"),
        ),
        (
            ok(&CAPTURE.replace("\"SUCCESS\"", "\"ERROR\"")),
            UsageStatus::Error,
            Some("not a usage report"),
        ),
        (
            ok(&CAPTURE.replace("\"name\":\"usage\"", "\"name\":\"help\"")),
            UsageStatus::Error,
            Some("not a usage report"),
        ),
        (
            ok(&CAPTURE.replace("\"num_turns\":0,", "")),
            UsageStatus::Error,
            Some("not a usage report"),
        ),
        (
            ok(&CAPTURE
                .replace("\"window\":\"weekly\"", "\"window\":\"daily\"")
                .replace("\"window\":\"5h\"", "\"window\":\"hourly\"")),
            UsageStatus::FormatChanged,
            None,
        ),
        (
            RunOutcome {
                spawn_failed: true,
                ..RunOutcome::default()
            },
            UsageStatus::NotInstalled,
            None,
        ),
    ];
    for (outcome, status, detail) in cases {
        *fake.outcome.lock().unwrap() = outcome;
        let reading = agy.poll(NOW_MS);
        assert_eq!(
            (reading.status, reading.detail.as_deref()),
            (status, detail)
        );
    }
    assert!(!agy.is_spent());
}

#[test]
fn usage_agy_command_is_fixed_and_drops_kelpie_env() {
    let cwd = std::env::temp_dir();
    let names = ["KELPIE_PANE_ID", "Kelpie_Tab_Id", "PATH", "KELPIEX"].map(OsString::from);
    let command = agy_command_with_env(Path::new("/opt/agy/bin/agy"), &cwd, names.into_iter());
    assert_eq!(
        command.get_program(),
        std::ffi::OsStr::new("/opt/agy/bin/agy")
    );
    let args: Vec<String> = command
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(args, vec!["-p", "/usage", "--output-format", "json"]);
    assert_eq!(command.get_current_dir(), Some(cwd.as_path()));
    let mut removed: Vec<String> = command
        .get_envs()
        .filter(|(_, v)| v.is_none())
        .map(|(k, _)| k.to_string_lossy().to_ascii_uppercase())
        .collect();
    removed.sort();
    assert_eq!(removed, vec!["KELPIE_PANE_ID", "KELPIE_TAB_ID"]);
}

#[test]
fn usage_agy_resolves_only_the_executable_from_absolute_dirs() {
    let base = std::env::temp_dir().join(format!(
        "kelpie-usage-agy-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let scripts = base.join("scripts");
    let bin = base.join("bin");
    std::fs::create_dir_all(&scripts).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(scripts.join("agy.cmd"), b"@echo off").unwrap();
    std::fs::write(scripts.join("agy.bat"), b"@echo off").unwrap();
    #[cfg(windows)]
    {
        let path = std::env::join_paths([scripts.clone()]).unwrap();
        assert_eq!(resolve_executable(Some(path)), None);
        // An `agy.exe` that is not an executable image is skipped too.
        std::fs::write(scripts.join(EXECUTABLE), b"text").unwrap();
        let path = std::env::join_paths([scripts.clone()]).unwrap();
        assert_eq!(resolve_executable(Some(path)), None);
    }
    std::fs::write(bin.join(EXECUTABLE), b"MZ binary").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(bin.join(EXECUTABLE), std::fs::Permissions::from_mode(0o755))
            .unwrap();
    }
    let path = std::env::join_paths([scripts.clone(), bin.clone()]).unwrap();
    assert_eq!(resolve_executable(Some(path)), Some(bin.join(EXECUTABLE)));
    // A relative directory is never searched, even when it holds agy.
    let relative_dir =
        PathBuf::from("target").join(format!("kelpie-agy-rel-{}", std::process::id()));
    std::fs::create_dir_all(&relative_dir).unwrap();
    std::fs::copy(bin.join(EXECUTABLE), relative_dir.join(EXECUTABLE)).unwrap();
    assert!(crate::platform::is_runnable_file(
        &relative_dir.join(EXECUTABLE)
    ));
    let relative = std::env::join_paths([relative_dir.clone()]).unwrap();
    assert_eq!(resolve_executable(Some(relative)), None);
    let _ = std::fs::remove_dir_all(&relative_dir);
    assert_eq!(resolve_executable(None), None);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn usage_agy_review_spend_guard_edge_cases() {
    let spent = |text: &str| parse_output(text.as_bytes(), NOW_MS).status;
    assert_eq!(
        spent(&CAPTURE.replace("\"num_turns\":0", "\"num_turns\":1.0")),
        UsageStatus::SpentTokens
    );
    assert_eq!(
        spent(&CAPTURE.replace("\"num_turns\":0", "\"num_turns\":0.0")),
        UsageStatus::Ok
    );
    assert_eq!(
        spent(&CAPTURE.replace("\"output_tokens\":0", "\"output_tokens\":7")),
        UsageStatus::SpentTokens
    );
    // A timed-out or overlong run that reported spend still latches.
    let fake = FakeRun::default();
    let mut agy = AgyReader::new(Some(PathBuf::from("/x/agy")), Box::new(fake.clone()));
    *fake.outcome.lock().unwrap() = RunOutcome {
        timed_out: true,
        stdout: SPENT.as_bytes().to_vec(),
        ..RunOutcome::default()
    };
    assert_eq!(agy.poll(NOW_MS).status, UsageStatus::SpentTokens);
    assert!(agy.is_spent());
    agy.clear_spent();
    // Truncated before the usage block: the turn count alone latches.
    let mut long = SPENT.as_bytes().to_vec();
    long.truncate(SPENT.find("\"usage\"").unwrap());
    *fake.outcome.lock().unwrap() = RunOutcome {
        overflow: true,
        exit_code: Some(0),
        stdout: long,
        ..RunOutcome::default()
    };
    assert_eq!(agy.poll(NOW_MS).status, UsageStatus::SpentTokens);
    agy.clear_spent();
    *fake.outcome.lock().unwrap() = RunOutcome {
        overflow: true,
        exit_code: Some(0),
        stdout: CAPTURE.as_bytes().to_vec(),
        ..RunOutcome::default()
    };
    let reading = agy.poll(NOW_MS);
    assert_eq!(
        (reading.status, reading.detail.as_deref()),
        (UsageStatus::Error, Some("output too large"))
    );
    *fake.outcome.lock().unwrap() = RunOutcome {
        start_error: Some("could not start"),
        ..RunOutcome::default()
    };
    assert_eq!(agy.poll(NOW_MS).status, UsageStatus::Error);
}

#[test]
fn usage_agy_review_ids_and_unused_groups() {
    // An id outside [a-z0-9-]{1,32} is skipped, never rewritten.
    let odd = CAPTURE.replace("\"gemini-5h\"", "\"gemini:5h\"");
    let reading = parse_output(odd.as_bytes(), NOW_MS);
    assert_eq!(
        reading
            .windows
            .iter()
            .map(|w| w.id.as_str())
            .collect::<Vec<_>>(),
        vec!["agy:gemini-weekly"]
    );
    assert_eq!(reading.windows[0].scope.as_deref(), Some("Gemini Models"));
    // The epoch reset alone marks the group unused.
    let only_unused = r#"{"status":"SUCCESS","num_turns":0,"usage":{"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Other","buckets":[{"id":"x","window":"weekly","reset_time":"1970-01-01T00:00:00Z"}]}]}}}"#;
    let reading = parse_output(only_unused.as_bytes(), NOW_MS);
    assert_eq!(reading.status, UsageStatus::Ok);
    assert_eq!(reading.unused_groups, vec!["Other".to_string()]);
}
