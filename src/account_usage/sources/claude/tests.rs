use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use super::*;

/// 2026-12-03T12:00:00Z
const NOW_MS: i64 = 1_796_299_200_000;
const TOKEN: &str = "sk-ant-oat01-ABCDEFGHIJKLMNOPQRSTUVWXYZ_abc-123";

fn temp_claude_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "kelpie-usage-claude-{label}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Gives the reader a salt and stamps the statusline cache with the
/// signed-in account (writing one when the test has none), as the writer
/// and the worker do.
fn own_statusline(reader: &mut ClaudeReader, dir: &Path) {
    let state = dir.parent().unwrap().join(".claude.json");
    if !state.exists() {
        std::fs::write(&state, r#"{"oauthAccount":{"accountUuid":"t"}}"#).unwrap();
    }
    let body: Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
    let id = body["oauthAccount"]["accountUuid"]
        .as_str()
        .unwrap()
        .to_string();
    let salt = vec![3u8; SALT_BYTES];
    reader.set_account_salt(Some(salt.clone()));
    let cache = dir.join(STATUSLINE_CACHE);
    let mut value: Value = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
    value["account"] = Value::String(salted_fingerprint(&salt, &id));
    std::fs::write(&cache, serde_json::to_vec(&value).unwrap()).unwrap();
}

fn write_login(dir: &Path, token: &str, expires_at: &str) {
    std::fs::write(
        dir.join(CREDENTIALS_FILE),
        format!(
            r#"{{"claudeAiOauth":{{"accessToken":"{token}","refreshToken":"never-read","expiresAt":{expires_at},"scopes":["user:inference"],"subscriptionType":"max"}}}}"#
        ),
    )
    .unwrap();
}

/// Synthetic body: no real values.
const BODY: &str = r#"{
  "five_hour": {"utilization": 62.4, "resets_at": "2026-12-03T15:00:00+00:00"},
  "seven_day": {"utilization": 130, "resets_at": "2026-12-07T00:00:00Z"},
  "seven_day_opus": {"utilization": null, "resets_at": null},
  "extra_usage": {"is_enabled": false},
  "limits": [
    {"kind": "weekly_scoped", "is_active": false, "percent": 99, "resets_at": "2026-12-08T00:00:00Z", "scope": {"model": {"display_name": "Fable 5"}}},
    {"kind": "weekly_scoped", "percent": 12.5, "resets_at": "2026-12-08T00:00:00Z", "scope": {"model": {"display_name": "Fabled thing"}}},
    {"kind": "weekly_scoped", "percent": 41, "resets_at": "2026-12-08T00:00:00Z", "scope": {"model": {"display_name": "FABLE 5.2"}}}
  ]
}"#;

#[derive(Clone, Default)]
struct FakeFetch {
    calls: Arc<Mutex<usize>>,
    outcome: Arc<Mutex<FetchOutcome>>,
    expected: Arc<Mutex<Vec<u8>>>,
}

impl FakeFetch {
    fn new() -> Self {
        let fake = Self::default();
        *fake.expected.lock().unwrap() = TOKEN.as_bytes().to_vec();
        fake
    }
}

impl Fetch for FakeFetch {
    fn fetch(&mut self, token: &SecretString) -> FetchOutcome {
        // Never print either side: a real login must not reach test output.
        assert!(
            *self.expected.lock().unwrap() == token.expose(),
            "unexpected token"
        );
        *self.calls.lock().unwrap() += 1;
        self.outcome.lock().unwrap().clone()
    }
}

fn http(code: u16, body: &str) -> FetchOutcome {
    FetchOutcome {
        curl_exit: Some(0),
        http_status: Some(code),
        body: body.as_bytes().to_vec(),
        ..FetchOutcome::default()
    }
}

fn reader(dir: &Path, fake: &FakeFetch, cache: bool) -> ClaudeReader {
    ClaudeReader::with_fetcher(dir, cache, Box::new(fake.clone()))
}

#[test]
fn usage_claude_parses_five_hour_weekly_and_fable() {
    let windows = parse_usage_body(BODY.as_bytes(), NOW_MS);
    let got: Vec<(&str, UsageWindowKind, f64, i64)> = windows
        .iter()
        .map(|w| (w.id.as_str(), w.kind, w.reading.used, w.window_ms))
        .collect();
    assert_eq!(
        got,
        vec![
            ("5h", UsageWindowKind::Session, 62.4, SESSION_MS),
            ("wk", UsageWindowKind::Weekly, 100.0, WEEK_MS),
            ("fable", UsageWindowKind::ScopedWeekly, 41.0, WEEK_MS),
        ]
    );
    assert_eq!(
        windows[0].reading.resets_at_ms,
        super::super::parse_rfc3339_ms("2026-12-03T15:00:00Z").unwrap()
    );
    assert!(parse_usage_body(
        br#"{"five_hour":{"utilization":5,"resets_at":"soon"}}"#,
        NOW_MS
    )
    .is_empty());
    assert!(parse_usage_body(b"not json", NOW_MS).is_empty());
}

#[test]
fn usage_claude_maps_every_status() {
    let dir = temp_claude_dir("status");
    write_login(&dir, TOKEN, "4102444800000");
    let fake = FakeFetch::new();
    let mut claude = reader(&dir, &fake, false);
    let cases = [
        (http(200, BODY), UsageStatus::Ok, None),
        (http(200, "{}"), UsageStatus::FormatChanged, None),
        (http(429, ""), UsageStatus::RateLimited, None),
        (http(500, ""), UsageStatus::Unavailable, Some("HTTP 500")),
        (http(503, ""), UsageStatus::Unavailable, Some("HTTP 503")),
        (http(418, ""), UsageStatus::Error, Some("HTTP 418")),
        (
            FetchOutcome {
                curl_exit: Some(28),
                ..FetchOutcome::default()
            },
            UsageStatus::Offline,
            None,
        ),
        (
            FetchOutcome {
                curl_exit: None,
                http_status: Some(200),
                body: BODY.as_bytes().to_vec(),
                ..FetchOutcome::default()
            },
            UsageStatus::Error,
            Some("curl ended early"),
        ),
        (
            FetchOutcome {
                curl_exit: Some(60),
                ..FetchOutcome::default()
            },
            UsageStatus::Error,
            Some("curl 60"),
        ),
        (
            FetchOutcome {
                spawn_failed: true,
                ..FetchOutcome::default()
            },
            UsageStatus::Error,
            Some("curl unavailable"),
        ),
    ];
    for (outcome, status, detail) in cases {
        *fake.outcome.lock().unwrap() = outcome;
        let reading = claude.poll(NOW_MS);
        assert_eq!(reading.status, status);
        assert_eq!(reading.detail.as_deref(), detail);
        assert_eq!(reading.via, Some(UsageVia::Network));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage_claude_reads_retry_after_from_the_trailer() {
    let parsed = parse_curl_output(b"{\"error\":1}\n429 120", NOW_MS);
    assert_eq!(parsed.http_status, Some(429));
    assert_eq!(parsed.retry_after_secs, Some(120));
    assert_eq!(parsed.body, b"{\"error\":1}");
    // curl without %header support leaves the field empty or literal.
    let parsed = parse_curl_output(b"{}\n429 %header{retry-after}", NOW_MS);
    assert_eq!(parsed.http_status, Some(429));
    assert_eq!(parsed.retry_after_secs, None);
    let parsed = parse_curl_output(b"{}\n200 ", NOW_MS);
    assert_eq!(parsed.http_status, Some(200));
    assert_eq!(parse_curl_output(b"", NOW_MS).http_status, None);
    // An HTTP date 30 minutes after now (2026-12-03T12:00:00Z).
    let parsed = parse_curl_output(b"{}\n429 Thu, 03 Dec 2026 12:30:00 GMT", NOW_MS);
    assert_eq!(parsed.retry_after_secs, Some(1800));
}

#[test]
fn usage_claude_login_problems_make_no_call() {
    let dir = temp_claude_dir("login");
    let fake = FakeFetch::new();
    let mut claude = reader(&dir, &fake, false);
    assert_eq!(claude.poll(NOW_MS).status, UsageStatus::NotSignedIn);

    // A newline in the token could add a header line.
    write_login(&dir, "sk-ant-oat01-ABCDEFGHIJ\\nX-Evil: 1", "4102444800000");
    assert_eq!(claude.poll(NOW_MS).status, UsageStatus::FormatChanged);
    write_login(&dir, "short", "4102444800000");
    assert_eq!(claude.poll(NOW_MS).status, UsageStatus::FormatChanged);

    // Expired in 60 s (ms), and in seconds.
    write_login(&dir, TOKEN, &(NOW_MS + 60_000).to_string());
    assert_eq!(claude.poll(NOW_MS).status, UsageStatus::LoginExpired);
    write_login(&dir, TOKEN, &((NOW_MS - 1000) / 1000).to_string());
    assert_eq!(claude.poll(NOW_MS).status, UsageStatus::LoginExpired);
    std::fs::write(dir.join(CREDENTIALS_FILE), "{\"other\":1}").unwrap();
    assert_eq!(claude.poll(NOW_MS).status, UsageStatus::FormatChanged);
    assert_eq!(*fake.calls.lock().unwrap(), 0);

    // Valid for 61 s more: calls.
    write_login(&dir, TOKEN, &(NOW_MS + 61_000).to_string());
    *fake.outcome.lock().unwrap() = http(200, BODY);
    assert_eq!(claude.poll(NOW_MS).status, UsageStatus::Ok);
    assert_eq!(*fake.calls.lock().unwrap(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage_claude_rejected_token_waits_for_a_new_login() {
    let dir = temp_claude_dir("rejected");
    write_login(&dir, TOKEN, "4102444800000");
    let fake = FakeFetch::new();
    *fake.outcome.lock().unwrap() = http(401, "");
    let mut claude = reader(&dir, &fake, false);
    assert_eq!(claude.poll(NOW_MS).status, UsageStatus::AuthRejected);
    assert_eq!(claude.poll(NOW_MS).status, UsageStatus::AuthRejected);
    assert_eq!(*fake.calls.lock().unwrap(), 1);
    // The login file changes: one new call.
    let file = std::fs::File::options()
        .write(true)
        .open(dir.join(CREDENTIALS_FILE))
        .unwrap();
    file.set_modified(SystemTime::now() + std::time::Duration::from_secs(5))
        .unwrap();
    *fake.outcome.lock().unwrap() = http(200, BODY);
    assert_eq!(claude.poll(NOW_MS).status, UsageStatus::Ok);
    assert_eq!(*fake.calls.lock().unwrap(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage_claude_curl_command_never_carries_the_token() {
    let command = curl_command();
    let args: Vec<String> = command
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(args
        .iter()
        .all(|a| !a.contains("Bearer") && !a.contains("sk-ant")));
    assert!(command.get_envs().all(|(k, v)| {
        !k.to_string_lossy().contains("sk-ant")
            && v.is_none_or(|v| !v.to_string_lossy().contains("sk-ant"))
    }));
    assert_eq!(args.last().map(String::as_str), Some(USAGE_URL));
    for flag in ["=https", "@-", "--max-redirs"] {
        assert!(args.iter().any(|a| a == flag), "{flag}");
    }
    let token = SecretString::new(TOKEN.as_bytes().to_vec());
    assert_eq!(
        header_block(&token),
        format!(
            "Authorization: Bearer {TOKEN}\nUser-Agent: kelpie/{}\n",
            env!("CARGO_PKG_VERSION")
        )
        .into_bytes()
    );
    assert_eq!(format!("{token:?}"), "SecretString([redacted])");
}

#[test]
fn usage_claude_login_parse_ignores_the_refresh_token() {
    let login = parse_login(
        br#"{"claudeAiOauth":{"accessToken":"abcdefghijklmnopq","refreshToken":"rrrr","expiresAt":1796299200}}"#
            .to_vec(),
    );
    match login {
        Login::Token {
            token,
            expires_at_ms,
        } => {
            assert_eq!(token.expose(), b"abcdefghijklmnopq");
            assert_eq!(expires_at_ms, Some(1_796_299_200_000));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn usage_claude_fresh_statusline_cache_replaces_the_call() {
    let dir = temp_claude_dir("cache").join(".claude");
    std::fs::create_dir_all(&dir).unwrap();
    write_login(&dir, TOKEN, "4102444800000");
    let fake = FakeFetch::new();
    *fake.outcome.lock().unwrap() = http(200, BODY);
    std::fs::create_dir_all(dir.join("statusline")).unwrap();
    let cache = dir.join(STATUSLINE_CACHE);
    std::fs::write(
        &cache,
        r#"{"fiveHour":33,"fiveHourResets":"2026-12-03T15:00:00Z","sevenDay":12,"sevenDayResets":1796601600000,"token":"ignored"}"#,
    )
    .unwrap();
    let now = system_time_ms(SystemTime::now());
    let mut claude = reader(&dir, &fake, true);
    own_statusline(&mut claude, &dir);
    let reading = claude.poll(now);
    assert_eq!(reading.via, Some(UsageVia::Statusline));
    assert_eq!(reading.windows.len(), 2);
    assert_eq!(reading.windows[1].reading.resets_at_ms, 1_796_601_600_000);
    assert_eq!(*fake.calls.lock().unwrap(), 0);

    // Turned off: the network runs.
    claude.set_statusline_cache(false);
    assert_eq!(claude.poll(now).via, Some(UsageVia::Network));
    // On again, but the cache is not newer than the network reading.
    claude.set_statusline_cache(true);
    assert_eq!(claude.poll(now + 1000).via, Some(UsageVia::Network));
    // Older than 15 minutes: ignored.
    let mut fresh_reader = reader(&dir, &fake, true);
    assert_eq!(
        fresh_reader.poll(now + 16 * MINUTE_MS).via,
        Some(UsageVia::Network)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage_claude_fable_name_match() {
    assert!(is_fable_name("Fable"));
    assert!(is_fable_name("fable 5.2"));
    assert!(is_fable_name("FABLE-x"));
    assert!(!is_fable_name("Fabled"));
    assert!(!is_fable_name("Fable_5"));
    assert!(!is_fable_name("My Fable"));
}

#[test]
fn usage_claude_review_status_cases() {
    let dir = temp_claude_dir("status2");
    write_login(&dir, TOKEN, "4102444800000");
    let fake = FakeFetch::new();
    let mut claude = reader(&dir, &fake, false);
    for exit in [6, 7, 28, 35] {
        *fake.outcome.lock().unwrap() = FetchOutcome {
            curl_exit: Some(exit),
            ..FetchOutcome::default()
        };
        assert_eq!(claude.poll(NOW_MS).status, UsageStatus::Offline, "{exit}");
    }
    *fake.outcome.lock().unwrap() = http(403, "");
    let reading = claude.poll(NOW_MS);
    assert_eq!(
        (reading.status, reading.detail.as_deref()),
        (UsageStatus::AuthRejected, Some("HTTP 403"))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage_claude_review_login_edge_cases() {
    let dir = temp_claude_dir("login2");
    let fake = FakeFetch::new();
    let mut claude = reader(&dir, &fake, false);
    for expires in ["0", "-1"] {
        write_login(&dir, TOKEN, expires);
        assert_eq!(
            claude.poll(NOW_MS).status,
            UsageStatus::LoginExpired,
            "{expires}"
        );
    }
    for expires in ["\"tomorrow\"", "{}", "1e300"] {
        write_login(&dir, TOKEN, expires);
        assert_eq!(
            claude.poll(NOW_MS).status,
            UsageStatus::FormatChanged,
            "{expires}"
        );
    }
    write_login(&dir, TOKEN, "null");
    *fake.outcome.lock().unwrap() = http(200, BODY);
    assert_eq!(claude.poll(NOW_MS).status, UsageStatus::Ok);
    assert_eq!(*fake.calls.lock().unwrap(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage_claude_review_new_login_with_same_prefix_and_mtime_is_tried() {
    let dir = temp_claude_dir("rotate");
    write_login(&dir, TOKEN, "4102444800000");
    let path = dir.join(CREDENTIALS_FILE);
    let stamp = std::fs::metadata(&path).unwrap().modified().unwrap();
    let fake = FakeFetch::new();
    *fake.outcome.lock().unwrap() = http(401, "");
    let mut claude = reader(&dir, &fake, false);
    assert_eq!(claude.poll(NOW_MS).status, UsageStatus::AuthRejected);
    let rotated = "sk-ant-oat01-ZYXWVUTSRQPONMLKJIHGFEDCBA_xyz-789";
    write_login(&dir, rotated, "4102444800000");
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    *fake.expected.lock().unwrap() = rotated.as_bytes().to_vec();
    *fake.outcome.lock().unwrap() = http(200, BODY);
    assert_eq!(claude.poll(NOW_MS).status, UsageStatus::Ok);
    assert_eq!(*fake.calls.lock().unwrap(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage_claude_review_parsing_details() {
    // Unicode word boundary, as `(?i)^fable\b` in Rust's regex.
    assert!(!is_fable_name("Fable\u{e9}"));
    assert!(is_fable_name("fable"));
    assert!(is_fable_name("Fable 5"));
    assert!(!is_fable_name("Fabled"));
    // A null utilization drops that window only.
    let windows = parse_usage_body(
        br#"{"five_hour":{"utilization":null,"resets_at":"2026-12-03T15:00:00Z"},"seven_day":{"utilization":3,"resets_at":"2026-12-07T00:00:00Z"}}"#,
        NOW_MS,
    );
    assert_eq!(
        windows.iter().map(|w| w.id.as_str()).collect::<Vec<_>>(),
        vec!["wk"]
    );
    // Cache resets given as numbers are milliseconds.
    let cache = parse_statusline_cache(
        br#"{"fiveHour":10,"fiveHourResets":1796310000000,"sevenDay":20,"sevenDayResets":1800000000}"#,
        NOW_MS,
    );
    assert_eq!(cache.len(), 2);
    assert_eq!(cache[0].reading.resets_at_ms, 1_796_310_000_000);
    assert_eq!(cache[1].reading.resets_at_ms, 1_800_000_000);
}

#[test]
fn usage_claude_review_curl_ignores_user_config_and_env() {
    let command = curl_command();
    let args: Vec<String> = command
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(args.first().map(String::as_str), Some("--disable"));
    for (name, _) in command.get_envs() {
        let name = name.to_string_lossy();
        assert!(
            CURL_ENV
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(&name)),
            "{name}"
        );
    }
}

#[test]
fn saved_usage_is_read_only_for_the_signed_in_account() {
    let saved = |account: &str| {
        format!(
            r#"{{"oauthAccount":{{"accountUuid":"a-1","emailAddress":"never-read"}},
            "cachedUsageUtilization":{{"fetchedAtMs":{NOW_MS},"accountUuid":"{account}",
            "utilization":{{"five_hour":null,"seven_day":{{"utilization":12,"resets_at":"2026-12-07T00:00:00Z"}}}}}}}}"#
        )
    };
    let reading = parse_saved_usage(saved("a-1").as_bytes()).unwrap();
    assert_eq!(reading.via, Some(UsageVia::Saved));
    assert_eq!(reading.windows.len(), 1);
    assert_eq!(reading.windows[0].id, "wk");
    assert_eq!(reading.windows[0].reading.t_ms, NOW_MS);
    // Another account's reading, or none, is not used.
    assert!(parse_saved_usage(saved("b-2").as_bytes()).is_none());
    assert!(parse_saved_usage(&br#"{"oauthAccount":{"accountUuid":"a-1"}}"#[..]).is_none());
}

#[test]
fn local_readings_come_first_and_the_newest_wins() {
    let dir = temp_claude_dir("local").join(".claude");
    std::fs::create_dir_all(dir.join("statusline")).unwrap();
    let now = crate::account_usage::worker::now_ms();
    std::fs::write(
        dir.join("statusline").join(".usage-cache.json"),
        format!(r#"{{"fiveHour":40,"fiveHourResets":{}}}"#, now + HOUR_MS),
    )
    .unwrap();
    // Claude Code's saved reading, beside the Claude folder, five minutes old.
    std::fs::write(
        dir.parent().unwrap().join(".claude.json"),
        format!(
            r#"{{"oauthAccount":{{"accountUuid":"a"}},"cachedUsageUtilization":{{"fetchedAtMs":{},"accountUuid":"a","utilization":{{"five_hour":{{"utilization":30,"resets_at":"2099-01-01T00:00:00Z"}}}}}}}}"#,
            now - 5 * MINUTE_MS
        ),
    )
    .unwrap();
    let calls = Arc::new(Mutex::new(0));
    struct Count(Arc<Mutex<u32>>);
    impl Fetch for Count {
        fn fetch(&mut self, _token: &SecretString) -> FetchOutcome {
            *self.0.lock().unwrap() += 1;
            FetchOutcome::default()
        }
    }
    let mut reader = ClaudeReader::with_fetcher(&dir, true, Box::new(Count(calls.clone())));
    own_statusline(&mut reader, &dir);
    // The statusline cache was just written, so it is newer than the saved one.
    let reading = reader.poll(now);
    assert_eq!(reading.via, Some(UsageVia::Statusline));
    assert_eq!(*calls.lock().unwrap(), 0);
    std::fs::remove_file(dir.join("statusline").join(".usage-cache.json")).unwrap();
    let reading = reader.poll(now);
    assert_eq!(reading.via, Some(UsageVia::Saved));
    assert_eq!(reading.windows[0].reading.t_ms, now - 5 * MINUTE_MS);
    assert_eq!(*calls.lock().unwrap(), 0);
    // Turned off: neither is read.
    reader.set_statusline_cache(false);
    assert!(reader.read_local(now, None).is_none());
}

fn taken(at: i64) -> BTreeMap<String, i64> {
    ["5h", "wk", "fable"]
        .into_iter()
        .map(|id| (id.to_string(), at))
        .collect()
}

#[test]
fn an_account_switch_drops_the_old_figures() {
    let dir = temp_claude_dir("switch").join(".claude");
    std::fs::create_dir_all(dir.join("statusline")).unwrap();
    let now = crate::account_usage::worker::now_ms();
    let state = dir.parent().unwrap().join(".claude.json");
    let saved = |account: &str, fetched: i64| {
        format!(
            r#"{{"oauthAccount":{{"accountUuid":"{account}"}},"cachedUsageUtilization":{{"fetchedAtMs":{fetched},"accountUuid":"{account}","utilization":{{"five_hour":{{"utilization":30,"resets_at":"2099-01-01T00:00:00Z"}}}}}}}}"#
        )
    };
    std::fs::write(&state, saved("a", now - 5 * MINUTE_MS)).unwrap();
    let mut reader = ClaudeReader::with_fetcher(&dir, true, Box::new(FakeFetch::new()));
    let first = reader.poll_gated(now, false, &BTreeMap::new()).unwrap();
    assert!(!first.account_changed);
    // Already taken: the same reading is not offered again, and while it is
    // fresh the endpoint is not called either.
    assert!(reader
        .poll_gated(now, true, &taken(now - 5 * MINUTE_MS))
        .is_none());
    // Account A's statusline figures, written before the switch.
    std::fs::write(
        dir.join("statusline").join(".usage-cache.json"),
        format!(r#"{{"fiveHour":80,"fiveHourResets":{}}}"#, now + HOUR_MS),
    )
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(30));
    // B signs in; its own saved reading is not there yet.
    std::fs::write(&state, r#"{"oauthAccount":{"accountUuid":"b"}}"#).unwrap();
    let switched = reader.poll_gated(now + 1, false, &taken(now)).unwrap();
    assert!(switched.account_changed);
    assert_eq!(switched.status, UsageStatus::Checking);
    assert!(
        switched.windows.is_empty(),
        "A's statusline figures are not B's"
    );
    assert!(reader
        .poll_gated(now + 2, false, &BTreeMap::new())
        .is_none());
}

#[test]
fn local_windows_are_judged_one_by_one() {
    let dir = temp_claude_dir("per-window").join(".claude");
    std::fs::create_dir_all(dir.join("statusline")).unwrap();
    let now = crate::account_usage::worker::now_ms();
    std::fs::write(
        dir.join("statusline").join(".usage-cache.json"),
        format!(
            r#"{{"fiveHour":40,"fiveHourResets":{r},"fiveHourAt":{a},"sevenDay":9,"sevenDayResets":{r},"sevenDayAt":{b}}}"#,
            r = now + HOUR_MS,
            a = now - MINUTE_MS,
            b = now - 2 * MINUTE_MS
        ),
    )
    .unwrap();
    let mut reader = ClaudeReader::with_fetcher(&dir, true, Box::new(FakeFetch::new()));
    own_statusline(&mut reader, &dir);
    // The 5-hour figure was taken; the weekly one never was.
    let mut seen = BTreeMap::new();
    seen.insert("5h".to_string(), now - MINUTE_MS);
    let reading = reader.poll_gated(now, false, &seen).unwrap();
    let ids: Vec<&str> = reading.windows.iter().map(|w| w.id.as_str()).collect();
    assert_eq!(ids, ["wk"]);
}

#[test]
fn statusline_figures_count_only_for_the_account_they_are_stamped_with() {
    let dir = temp_claude_dir("stamped").join(".claude");
    std::fs::create_dir_all(dir.join("statusline")).unwrap();
    let now = crate::account_usage::worker::now_ms();
    let state = dir.parent().unwrap().join(".claude.json");
    std::fs::write(&state, r#"{"oauthAccount":{"accountUuid":"b"}}"#).unwrap();
    let salt = vec![7u8; SALT_BYTES];
    let cache = |account: Option<&str>| {
        let stamp = account.map_or(String::new(), |a| format!(r#","account":"{a}""#));
        std::fs::write(
            dir.join("statusline").join(".usage-cache.json"),
            format!(
                r#"{{"fiveHour":40,"fiveHourResets":{r},"fiveHourAt":{a}{stamp}}}"#,
                r = now + HOUR_MS,
                a = now - MINUTE_MS
            ),
        )
        .unwrap();
    };
    let mut reader = ClaudeReader::with_fetcher(&dir, true, Box::new(FakeFetch::new()));
    reader.set_account_salt(Some(salt.clone()));
    let empty = BTreeMap::new();
    // Stamped for A, or not stamped: not B's.
    cache(Some(&salted_fingerprint(&salt, "a")));
    assert!(reader.poll_gated(now, false, &empty).is_none());
    cache(None);
    assert!(reader.poll_gated(now, false, &empty).is_none());
    // Stamped for B: used.
    cache(Some(&salted_fingerprint(&salt, "b")));
    let reading = reader.poll_gated(now, false, &empty).unwrap();
    assert_eq!(reading.windows[0].reading.used, 40.0);
}

#[test]
fn signing_out_counts_as_a_switch() {
    let dir = temp_claude_dir("signout").join(".claude");
    std::fs::create_dir_all(&dir).unwrap();
    let now = crate::account_usage::worker::now_ms();
    let state = dir.parent().unwrap().join(".claude.json");
    std::fs::write(&state, r#"{"oauthAccount":{"accountUuid":"a"}}"#).unwrap();
    let mut reader = ClaudeReader::with_fetcher(&dir, true, Box::new(FakeFetch::new()));
    reader.set_account_salt(Some(vec![1u8; SALT_BYTES]));
    assert!(!reader.account_now().switched);
    std::thread::sleep(std::time::Duration::from_millis(30));
    // Caught mid-write: not a sign-out.
    std::fs::write(&state, r#"{"oauthAccount":"#).unwrap();
    assert!(!reader.account_now().switched);
    std::thread::sleep(std::time::Duration::from_millis(30));
    std::fs::write(&state, r#"{"numStartups":3}"#).unwrap();
    let account = reader.account_now();
    assert!(account.switched);
    assert!(account.current.is_none());
    let _ = now;
}
