//! Claude plan usage (spec 0.3.1 §5.1, §9 S1–S5, §15.8).
//!
//! Reads Claude Code's own login read-only, never refreshes, writes or copies
//! it, and asks the usage endpoint through curl with the token on stdin only.
//! Local readings come first and cost no request: the statusline cache that
//! `kelpie statusline` (or another script) writes, and the last reading
//! Claude Code saved in `.claude.json`. The endpoint is called only when
//! neither is fresh.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{percent, SourceReading, WindowReading};
use std::collections::BTreeMap;

use crate::account_usage::forecast::{Reading, DAY_MS, HOUR_MS, MINUTE_MS};
use crate::protocol::account_usage::{UsageStatus, UsageVia, UsageWindowKind};

/// The only endpoint this reader calls ([CWE-918]: compile-time constant).
const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage?skip_spend=1";
const CREDENTIALS_FILE: &str = ".credentials.json";
const MAX_CREDENTIALS_BYTES: u64 = 64 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024;
/// Room for the `\n<code> <retry-after>` trailer after the body.
const MAX_TRAILER_BYTES: usize = 256;
const TOKEN_MIN_CHARS: usize = 16;
const TOKEN_MAX_CHARS: usize = 4096;
/// A login that expires within this is treated as expired.
const EXPIRY_MARGIN_MS: i64 = 60_000;
const STATUSLINE_CACHE: &str = "statusline/.usage-cache.json";
const STATUSLINE_MAX_BYTES: u64 = 64 * 1024;
/// A local reading this recent is used instead of a network call.
pub const LOCAL_FRESH_MS: i64 = 15 * MINUTE_MS;
/// Claude Code's own state file; only `cachedUsageUtilization` and
/// `oauthAccount.accountUuid` are read from it.
const CLAUDE_STATE_FILE: &str = ".claude.json";
const CLAUDE_STATE_MAX_BYTES: u64 = 32 * 1024 * 1024;
const SESSION_MS: i64 = 5 * HOUR_MS;
const WEEK_MS: i64 = 7 * DAY_MS;

/// A token that is never printed, serialized or kept after use: `Debug` is
/// redacted, there is no `Display`, and the bytes are zeroed on drop ([CWE-522]).
pub struct SecretString(Vec<u8>);

impl SecretString {
    fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    fn expose(&self) -> &[u8] {
        &self.0
    }

    /// SHA-256 of the whole token, kept to recognize a rejected token. A
    /// new login always changes it, even when it shares a prefix.
    fn fingerprint(&self) -> [u8; 32] {
        Sha256::digest(&self.0).into()
    }
}

fn zero(bytes: &mut [u8]) {
    for byte in bytes.iter_mut() {
        // SAFETY: `byte` is a valid, exclusive reference into the slice.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

impl Drop for SecretString {
    fn drop(&mut self) {
        zero(&mut self.0);
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretString([redacted])")
    }
}

impl<'de> Deserialize<'de> for SecretString {
    /// Copies the token straight from the input when it has no JSON escapes.
    /// An escaped token passes through serde_json's scratch buffer, which is
    /// not zeroed (accepted residual: valid tokens need no escapes).
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = SecretString;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a token string")
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<SecretString, E> {
                Ok(SecretString::new(value.as_bytes().to_vec()))
            }
            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<SecretString, E> {
                Ok(SecretString::new(value.into_bytes()))
            }
        }
        deserializer.deserialize_str(Visitor)
    }
}

/// Only the two fields Kelpie needs; `refreshToken` is never a field, so it
/// is never deserialized.
#[derive(Deserialize)]
struct CredentialsFile {
    #[serde(rename = "claudeAiOauth")]
    oauth: Option<OauthFields>,
}

#[derive(Deserialize)]
struct OauthFields {
    #[serde(rename = "accessToken")]
    access_token: Option<SecretString>,
    #[serde(rename = "expiresAt")]
    expires_at: Option<Value>,
}

/// What reading the login gave.
#[derive(Debug)]
enum Login {
    Token {
        token: SecretString,
        expires_at_ms: Option<i64>,
    },
    Missing,
    /// The login file exists but could not be read.
    Unreadable,
    /// The macOS Keychain refused or timed out.
    KeychainDenied,
    Malformed,
}

fn parse_login(mut bytes: Vec<u8>) -> Login {
    let parsed = serde_json::from_slice::<CredentialsFile>(&bytes);
    zero(&mut bytes);
    let Ok(file) = parsed else {
        return Login::Malformed;
    };
    let Some(oauth) = file.oauth else {
        return Login::Malformed;
    };
    let Some(token) = oauth.access_token else {
        return Login::Malformed;
    };
    // Absent or null: no expiry. Zero or less: expired. Anything else that
    // is not a sane number: an unknown format, so no call is made.
    let expires_at_ms = match oauth.expires_at {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_f64().filter(|v| v.is_finite()) {
            Some(v) if v <= 0.0 => Some(i64::MIN),
            // Seconds when below 10^12 (UNVERIFIED unit, spec §5.1).
            Some(v) if v < 1e12 => Some((v * 1000.0) as i64),
            Some(v) if v < 1e15 => Some(v as i64),
            _ => return Login::Malformed,
        },
    };
    Login::Token {
        token,
        expires_at_ms,
    }
}

/// `^[A-Za-z0-9._~+/=-]{16,4096}$`: anything else could break the header
/// block ([CWE-93]).
fn token_is_valid(token: &[u8]) -> bool {
    (TOKEN_MIN_CHARS..=TOKEN_MAX_CHARS).contains(&token.len())
        && token.iter().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-')
        })
}

/// The header lines curl reads from stdin with `-H @-`.
fn header_block(token: &SecretString) -> Vec<u8> {
    let mut block = Vec::with_capacity(token.expose().len() + 64);
    block.extend_from_slice(b"Authorization: Bearer ");
    block.extend_from_slice(token.expose());
    block.extend_from_slice(b"\nUser-Agent: kelpie/");
    block.extend_from_slice(env!("CARGO_PKG_VERSION").as_bytes());
    block.push(b'\n');
    block
}

/// Variables curl may need (proxies, CA bundles, Windows networking); every
/// other variable of the server is withheld from curl.
pub(crate) const CURL_ENV: &[&str] = &[
    "PATH",
    "SYSTEMROOT",
    "WINDIR",
    "TEMP",
    "TMP",
    "TMPDIR",
    "HOME",
    "USERPROFILE",
    "LANG",
    "LC_ALL",
    "http_proxy",
    "HTTP_PROXY",
    "https_proxy",
    "HTTPS_PROXY",
    "all_proxy",
    "ALL_PROXY",
    "no_proxy",
    "NO_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "CURL_CA_BUNDLE",
];
/// Parent-side limit on one call; curl's own `--max-time` is 10 s.
const CURL_DEADLINE: Duration = Duration::from_secs(15);
/// curl's exit codes for a timeout and an oversized response.
const CURL_TIMEOUT_EXIT: i32 = 28;
const CURL_TOO_LARGE_EXIT: i32 = 63;

/// The curl invocation; the token is never in its arguments or environment
/// ([CWE-214]). `--disable` comes first so no `.curlrc` can add a trace
/// file, another URL or retries ([CWE-532], [CWE-918]).
fn curl_command() -> Command {
    let max_body = MAX_BODY_BYTES.to_string();
    let mut command = crate::noninteractive_process::curl_command();
    command.env_clear();
    for name in CURL_ENV {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command.args([
        "--disable",
        "-sS",
        "--proto",
        "=https",
        "--max-redirs",
        "0",
        "--connect-timeout",
        "5",
        "--max-time",
        "10",
        "--max-filesize",
        &max_body,
        "-H",
        "@-",
        "-o",
        "-",
        "-w",
        "\n%{http_code} %header{retry-after}",
        USAGE_URL,
    ]);
    command
}

/// What one call returned.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FetchOutcome {
    /// curl could not be started.
    pub spawn_failed: bool,
    pub curl_exit: Option<i32>,
    pub http_status: Option<u16>,
    pub retry_after_secs: Option<u64>,
    pub body: Vec<u8>,
}

/// Makes the call; tests substitute a fake.
pub trait Fetch: Send {
    fn fetch(&mut self, token: &SecretString) -> FetchOutcome;
}

/// The real call through curl.
#[derive(Debug, Default)]
pub struct CurlFetch;

impl Fetch for CurlFetch {
    fn fetch(&mut self, token: &SecretString) -> FetchOutcome {
        let started = Instant::now();
        let failed = FetchOutcome {
            spawn_failed: true,
            ..FetchOutcome::default()
        };
        let spawned = curl_command()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut child) = spawned else {
            return failed;
        };
        let cap = (MAX_BODY_BYTES + MAX_TRAILER_BYTES) as u64;
        let reader = child.stdout.take().map(|stdout| {
            std::thread::Builder::new()
                .name("kelpie-usage-curl".into())
                .spawn(move || {
                    let mut output = Vec::new();
                    let _ = stdout.take(cap + 1).read_to_end(&mut output);
                    output
                })
        });
        let reader = match reader {
            Some(Ok(handle)) => Some(handle),
            Some(Err(_)) => {
                let _ = child.kill();
                let _ = child.wait();
                return failed;
            }
            None => None,
        };
        if let Some(mut stdin) = child.stdin.take() {
            // The block is far smaller than a pipe buffer, so this cannot block.
            let mut block = header_block(token);
            let _ = stdin.write_all(&block);
            zero(&mut block);
        }
        // One parent-side deadline: curl is killed only when it overruns.
        let deadline = started + CURL_DEADLINE;
        let (exit, timed_out) = loop {
            match child.try_wait() {
                Ok(Some(status)) => break (status.code(), false),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break (None, true);
                }
            }
        };
        let output = reader
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default();
        if timed_out {
            return FetchOutcome {
                curl_exit: Some(CURL_TIMEOUT_EXIT),
                ..FetchOutcome::default()
            };
        }
        if output.len() as u64 > cap {
            return FetchOutcome {
                curl_exit: Some(CURL_TOO_LARGE_EXIT),
                ..FetchOutcome::default()
            };
        }
        let mut outcome = parse_curl_output(&output, crate::account_usage::worker::now_ms());
        outcome.curl_exit = exit;
        outcome
    }
}

/// `Retry-After` as delay-seconds or an HTTP date (RFC 9110 §10.2.3).
fn parse_retry_after(value: &str, now_ms: i64) -> Option<u64> {
    let value = value.trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Some(secs);
    }
    let at =
        time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc2822).ok()?;
    let at_ms = i64::try_from(at.unix_timestamp_nanos() / 1_000_000).ok()?;
    Some(u64::try_from((at_ms - now_ms).max(0) / 1000).unwrap_or(0))
}

/// Splits `body\n<code> <retry-after>` written by `-w`.
fn parse_curl_output(output: &[u8], now_ms: i64) -> FetchOutcome {
    let Some(split) = output.iter().rposition(|byte| *byte == b'\n') else {
        return FetchOutcome::default();
    };
    let trailer = String::from_utf8_lossy(&output[split + 1..]);
    let (code, rest) = trailer.split_once(' ').unwrap_or((&trailer, ""));
    let http_status = code.trim().parse::<u16>().ok().filter(|code| *code != 0);
    let retry_after_secs = parse_retry_after(rest, now_ms);
    FetchOutcome {
        http_status,
        retry_after_secs,
        body: output[..split].to_vec(),
        ..FetchOutcome::default()
    }
}

/// The `/api/oauth/usage` body: 5h, wk and the Fable scoped weekly row.
pub fn parse_usage_body(body: &[u8], observed_ms: i64) -> Vec<WindowReading> {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return Vec::new();
    };
    let mut windows = Vec::new();
    let mut add = |id: &str, kind, window_ms, used: Option<f64>, reset: Option<i64>| {
        if let (Some(used), Some(resets_at_ms)) = (used, reset) {
            windows.push(WindowReading {
                id: id.to_string(),
                label: id.to_string(),
                kind,
                window_ms,
                reading: Reading {
                    t_ms: observed_ms,
                    used,
                    resets_at_ms,
                },
                reached: false,
                panel_only: false,
                scope: None,
            });
        }
    };
    for (key, id, kind, window_ms) in [
        ("five_hour", "5h", UsageWindowKind::Session, SESSION_MS),
        ("seven_day", "wk", UsageWindowKind::Weekly, WEEK_MS),
    ] {
        if let Some(window) = value.get(key) {
            add(
                id,
                kind,
                window_ms,
                percent(window.get("utilization")),
                window.get("resets_at").and_then(parse_reset_string),
            );
        }
    }
    let fable = value
        .get("limits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|row| {
            row.get("kind").and_then(Value::as_str) == Some("weekly_scoped")
                && row.get("is_active").and_then(Value::as_bool) != Some(false)
                && row
                    .pointer("/scope/model/display_name")
                    .and_then(Value::as_str)
                    .is_some_and(is_fable_name)
        });
    if let Some(row) = fable {
        add(
            "fable",
            UsageWindowKind::ScopedWeekly,
            WEEK_MS,
            percent(row.get("percent")),
            row.get("resets_at").and_then(parse_reset_string),
        );
    }
    windows
}

/// `(?i)^fable\b`, with a Unicode word boundary as in Rust's regex.
fn is_fable_name(name: &str) -> bool {
    name.len() >= 5
        && name.as_bytes()[..5].eq_ignore_ascii_case(b"fable")
        && name[5..]
            .chars()
            .next()
            .is_none_or(|next| !next.is_alphanumeric() && next != '_')
}

/// RFC 3339 only for the network body (§5.1).
fn parse_reset_string(value: &Value) -> Option<i64> {
    value.as_str().and_then(super::parse_rfc3339_ms)
}

/// The statusline cache (§15.8): `fiveHour`, `fiveHourResets`, `sevenDay`,
/// `sevenDayResets`; resets as ISO text or milliseconds.
fn parse_statusline_cache(body: &[u8], observed_ms: i64) -> Vec<WindowReading> {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return Vec::new();
    };
    let mut windows = Vec::new();
    for (used_key, reset_key, at_key, id, kind, window_ms) in [
        (
            "fiveHour",
            "fiveHourResets",
            "fiveHourAt",
            "5h",
            UsageWindowKind::Session,
            SESSION_MS,
        ),
        (
            "sevenDay",
            "sevenDayResets",
            "sevenDayAt",
            "wk",
            UsageWindowKind::Weekly,
            WEEK_MS,
        ),
    ] {
        let used = percent(value.get(used_key));
        let reset = value.get(reset_key).and_then(parse_cache_reset);
        // `kelpie statusline` stamps each window; another writer does not.
        // Not clamped here: the reader drops a time in the future first.
        let stamped = value.get("fiveHourAt").is_some() || value.get("sevenDayAt").is_some();
        let observed_ms = match value
            .get(at_key)
            .and_then(Value::as_i64)
            .filter(|at| *at > 0)
        {
            Some(at) => at,
            // Kept from an older writer beside stamped windows: its time is
            // unknown, and the file's time is not its.
            None if stamped => continue,
            None => observed_ms,
        };
        if let (Some(used), Some(resets_at_ms)) = (used, reset) {
            windows.push(WindowReading {
                id: id.to_string(),
                label: id.to_string(),
                kind,
                window_ms,
                reading: Reading {
                    t_ms: observed_ms,
                    used,
                    resets_at_ms,
                },
                reached: false,
                panel_only: false,
                scope: None,
            });
        }
    }
    windows
}

#[cfg(test)]
pub(crate) fn parse_statusline_cache_for_test(body: &[u8]) -> Vec<WindowReading> {
    parse_statusline_cache(body, 0)
}

/// The cache stores resets as ISO text or as milliseconds.
fn parse_cache_reset(value: &Value) -> Option<i64> {
    match value {
        Value::String(text) => super::parse_rfc3339_ms(text),
        Value::Number(_) => value
            .as_f64()
            .filter(|ms| ms.is_finite() && *ms > 0.0 && *ms < 1e15)
            .map(|ms| ms as i64),
        _ => None,
    }
}

fn system_time_ms(time: SystemTime) -> i64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// A token the endpoint rejected; no call is made until the login changes.
#[derive(Debug)]
struct Rejected {
    fingerprint: [u8; 32],
    modified: Option<SystemTime>,
}

/// Reads Claude usage; one per worker.
/// Reads the macOS Keychain login; tests substitute a stub.
type KeychainRead = fn() -> Result<Option<Vec<u8>>, ()>;

pub struct ClaudeReader {
    claude_dir: PathBuf,
    statusline_cache: bool,
    fetcher: Box<dyn Fetch>,
    keychain: KeychainRead,
    rejected: Option<Rejected>,
    last_network_ms: Option<i64>,
    /// `.claude.json`'s modified time and reading, so an unchanged file is
    /// not parsed again.
    saved: Option<(SystemTime, Option<SourceReading>)>,
    /// The signed-in account as a hash of `oauthAccount.accountUuid`; in
    /// memory only, the id itself is never kept.
    account: Option<String>,
    /// Per-install salt for the fingerprint the worker saves; `None` until
    /// the worker has one (then nothing about the account is saved).
    account_salt: Option<Vec<u8>>,
    /// The signed-in account's salted fingerprint, `None` when
    /// `.claude.json` is missing, unreadable or names no account.
    signed_in: Option<String>,
    /// `.claude.json`'s modified time, as last read.
    state_ms: Option<i64>,
    /// When `.claude.json` showed another account: statusline figures
    /// written before then are the old account's.
    switched_at_ms: Option<i64>,
    /// A switch the worker has not been told about yet.
    account_switched: bool,
}

impl std::fmt::Debug for ClaudeReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaudeReader").finish_non_exhaustive()
    }
}

impl ClaudeReader {
    /// The production reader: always curl and the real Keychain.
    pub fn new(claude_dir: &Path, statusline_cache: bool) -> Self {
        Self::with_parts(
            claude_dir,
            statusline_cache,
            Box::new(CurlFetch),
            crate::platform::claude_keychain_credentials,
        )
    }

    #[cfg(test)]
    fn with_fetcher(claude_dir: &Path, statusline_cache: bool, fetcher: Box<dyn Fetch>) -> Self {
        Self::with_parts(claude_dir, statusline_cache, fetcher, || Ok(None))
    }

    fn with_parts(
        claude_dir: &Path,
        statusline_cache: bool,
        fetcher: Box<dyn Fetch>,
        keychain: KeychainRead,
    ) -> Self {
        Self {
            claude_dir: claude_dir.to_path_buf(),
            statusline_cache,
            fetcher,
            keychain,
            rejected: None,
            last_network_ms: None,
            saved: None,
            account: None,
            account_salt: None,
            signed_in: None,
            state_ms: None,
            switched_at_ms: None,
            account_switched: false,
        }
    }

    pub fn set_account_salt(&mut self, salt: Option<Vec<u8>>) {
        self.account_salt = salt;
        // Parsed again, so the salted fingerprint is made.
        self.saved = None;
    }

    /// The signed-in account now, whether it changed since the last look,
    /// and when `.claude.json` last changed.
    pub fn account_now(&mut self) -> AccountNow {
        self.refresh_saved();
        AccountNow {
            known: self.account_salt.is_some(),
            current: self.signed_in.clone(),
            switched: std::mem::take(&mut self.account_switched),
            state_ms: self.state_ms,
        }
    }

    /// Statusline figures written before `at_ms` are another account's.
    pub fn set_switch_cutoff(&mut self, at_ms: i64) {
        self.switched_at_ms = Some(self.switched_at_ms.map_or(at_ms, |known| known.max(at_ms)));
    }

    pub fn set_statusline_cache(&mut self, enabled: bool) {
        self.statusline_cache = enabled;
    }

    /// The newest fresh local reading: the statusline cache or the reading
    /// Claude Code saved, whichever is newer; `None` costs no request either.
    /// Only readings observed after `after_ms` count: the worker passes the
    /// newest reading it already took, so an older one never wins a beat.
    #[cfg(test)]
    pub fn read_local(&mut self, now_ms: i64, after_ms: Option<i64>) -> Option<SourceReading> {
        local_reading(self.local_windows(now_ms, after_ms))
    }

    /// Fresh local windows, window by window the newer of the statusline
    /// cache and the saved reading, each with where it came from.
    fn local_windows(
        &mut self,
        now_ms: i64,
        after_ms: Option<i64>,
    ) -> Vec<(WindowReading, UsageVia)> {
        if !self.statusline_cache {
            return Vec::new();
        }
        // The saved reading first: reading it notices a switch, which the
        // statusline figures are then judged against.
        let saved = self
            .read_saved(now_ms, after_ms)
            .map(|reading| reading.windows)
            .unwrap_or_default();
        let statusline = self
            .read_statusline_cache(now_ms, after_ms)
            .unwrap_or_default();
        let mut out: Vec<(WindowReading, UsageVia)> = Vec::new();
        let all = statusline
            .into_iter()
            .map(|w| (w, UsageVia::Statusline))
            .chain(saved.into_iter().map(|w| (w, UsageVia::Saved)));
        for (window, via) in all {
            match out.iter_mut().find(|(w, _)| w.id == window.id) {
                Some((kept, _)) if kept.reading.t_ms >= window.reading.t_ms => {}
                Some(kept) => *kept = (window, via),
                None => out.push((window, via)),
            }
        }
        out
    }

    /// A fresh local reading when there is one, else the endpoint when
    /// `network` allows; `None` when neither.
    pub fn poll_gated(
        &mut self,
        now_ms: i64,
        network: bool,
        taken: &BTreeMap<String, i64>,
    ) -> Option<SourceReading> {
        // The account is checked even with local readings off: it decides
        // whose figures are on screen.
        self.refresh_saved();
        let local = self.local_windows(now_ms, None);
        // Taken after the reads: a switch noticed during them is in this
        // reading, which then holds only the new account's windows.
        let switched = std::mem::take(&mut self.account_switched);
        // Local windows older than the last endpoint answer are not a
        // reading at all (unless a switch made that answer the old account's).
        let local: Vec<_> = local
            .into_iter()
            .filter(|(w, _)| switched || taken.get("*").is_none_or(|at| w.reading.t_ms > *at))
            .collect();
        let reading = if local.is_empty() {
            network.then(|| self.poll_network(now_ms))
        } else {
            // A fresh reading already taken still stands for the account's
            // usage: no endpoint call until it expires. Each window is judged
            // against what the worker took for it, and against its last
            // endpoint answer (`*`). After a switch nothing was taken.
            let floor = |id: &str| {
                [taken.get(id), taken.get("*")]
                    .into_iter()
                    .flatten()
                    .max()
                    .copied()
            };
            local_reading(
                local
                    .into_iter()
                    .filter(|(w, _)| switched || floor(&w.id).is_none_or(|at| w.reading.t_ms > at))
                    .collect(),
            )
        };
        if !switched {
            return reading;
        }
        Some(SourceReading {
            account_changed: true,
            ..reading.unwrap_or_else(|| SourceReading::status(UsageStatus::Checking))
        })
    }

    /// One check: a fresh local reading when there is one, else the endpoint.
    pub fn poll(&mut self, now_ms: i64) -> SourceReading {
        self.poll_gated(now_ms, true, &BTreeMap::new())
            .unwrap_or_else(|| SourceReading::status(UsageStatus::Unknown))
    }

    fn poll_network(&mut self, now_ms: i64) -> SourceReading {
        let path = self.claude_dir.join(CREDENTIALS_FILE);
        // The Keychain item is the default profile's login: a custom
        // profile's call must not use another account's token.
        let keychain = if custom_profile() {
            no_keychain
        } else {
            self.keychain
        };
        let (login, modified) = read_login(&path, keychain);
        let (token, expires_at_ms) = match login {
            Login::Token {
                token,
                expires_at_ms,
            } => (token, expires_at_ms),
            Login::Missing => return SourceReading::status(UsageStatus::NotSignedIn),
            Login::Unreadable => {
                return SourceReading {
                    detail: Some("login file unreadable".to_string()),
                    ..SourceReading::status(UsageStatus::Error)
                }
            }
            Login::KeychainDenied => return SourceReading::status(UsageStatus::KeychainDenied),
            Login::Malformed => return SourceReading::status(UsageStatus::FormatChanged),
        };
        if !token_is_valid(token.expose()) {
            return SourceReading::status(UsageStatus::FormatChanged);
        }
        if expires_at_ms.is_some_and(|at| at <= now_ms + EXPIRY_MARGIN_MS) {
            return SourceReading::status(UsageStatus::LoginExpired);
        }
        let fingerprint = token.fingerprint();
        if let Some(rejected) = &self.rejected {
            if rejected.fingerprint == fingerprint && rejected.modified == modified {
                return SourceReading::status(UsageStatus::AuthRejected);
            }
            self.rejected = None;
        }
        let before = self.account.clone();
        let outcome = self.fetcher.fetch(&token);
        drop(token);
        // Another account signed in during the call: the answer may be the
        // previous account's, so it is not used.
        self.refresh_saved();
        if before.is_some() && self.account != before {
            // The call still counts as made; the switch goes with it.
            self.account_switched = false;
            return SourceReading {
                via: Some(UsageVia::Network),
                account_changed: true,
                ..SourceReading::status(UsageStatus::Checking)
            };
        }
        // Stamped when the answer arrived: a local reading saved during the
        // call is not newer than it.
        let arrived = crate::account_usage::worker::now_ms().max(now_ms);
        let reading = map_outcome(&outcome, arrived);
        if reading.status == UsageStatus::AuthRejected {
            self.rejected = Some(Rejected {
                fingerprint,
                modified,
            });
        }
        if reading.status == UsageStatus::Ok {
            self.last_network_ms = Some(arrived);
        }
        SourceReading {
            via: Some(UsageVia::Network),
            ..reading
        }
    }

    fn read_statusline_cache(
        &self,
        now_ms: i64,
        after_ms: Option<i64>,
    ) -> Option<Vec<WindowReading>> {
        let path = self.claude_dir.join(STATUSLINE_CACHE);
        // A link is refused; type, size and time come from the opened handle,
        // so a file swapped in between is judged by what is read ([CWE-59]).
        if !std::fs::symlink_metadata(&path).ok()?.is_file() {
            return None;
        }
        let file = std::fs::File::open(&path).ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || metadata.len() > STATUSLINE_MAX_BYTES {
            return None;
        }
        let modified_ms = system_time_ms(metadata.modified().ok()?);
        // Nothing in it is fresh when the file itself is older.
        if now_ms - modified_ms >= LOCAL_FRESH_MS {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(STATUSLINE_MAX_BYTES)
            .read_to_end(&mut bytes)
            .ok()?;
        // Each window carries when its figures last changed, so a redraw
        // with the same figures, or one kept from another account, is old.
        let mut windows = parse_statusline_cache(&bytes, modified_ms);
        // The writer stamps the account; with a salt to check it, figures
        // stamped for another account, or not at all, are not used.
        let stamped = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|v| v.get("account")?.as_str().map(str::to_string));
        let own =
            self.account_salt.is_some() && self.signed_in.is_some() && stamped == self.signed_in;
        // Without a salt the owner cannot be checked: not used at all.
        if !own {
            return None;
        }
        // An own-stamped file needs no switch cutoff.
        let switched_at = (!own).then_some(self.switched_at_ms).flatten();
        windows.retain(|w| {
            let at = w.reading.t_ms;
            now_ms - at < LOCAL_FRESH_MS
                && at <= now_ms + MINUTE_MS
                && [self.last_network_ms, switched_at, after_ms]
                    .into_iter()
                    .flatten()
                    .all(|floor| at > floor)
        });
        for window in &mut windows {
            window.reading.t_ms = window.reading.t_ms.min(now_ms);
        }
        (!windows.is_empty()).then_some(windows)
    }
}

impl ClaudeReader {
    /// `$CLAUDE_CONFIG_DIR/.claude.json` for a custom profile; only the
    /// default profile uses `~/.claude.json`, so one profile never shows
    /// another account's reading.
    fn saved_path(&self) -> Option<PathBuf> {
        state_path(&self.claude_dir)
    }

    /// Parses `.claude.json` when it changed: the saved reading and the
    /// signed-in account, noting a switch to another account.
    fn refresh_saved(&mut self) -> Option<SourceReading> {
        let opened = self
            .saved_path()
            .and_then(|path| std::fs::File::open(path).ok())
            .and_then(|file| {
                let metadata = file.metadata().ok()?;
                (metadata.is_file() && metadata.len() <= CLAUDE_STATE_MAX_BYTES).then_some(())?;
                Some((file, metadata.modified().ok()?))
            });
        let Some((file, modified)) = opened else {
            // Missing or unreadable (often mid-rewrite): the last account
            // read stands; signing out shows as a file without one.
            self.state_ms = None;
            self.saved = None;
            return None;
        };
        self.state_ms = Some(system_time_ms(modified));
        if let Some((at, reading)) = &self.saved {
            if *at == modified {
                return reading.clone();
            }
        }
        // Streamed: the rest of the file is skipped, never kept.
        let Some((account, reading)) =
            parse_saved_state(std::io::BufReader::new(file.take(CLAUDE_STATE_MAX_BYTES)))
        else {
            // Not JSON (caught mid-write): judged again on the next look.
            return None;
        };
        self.signed_in = match (&account, &self.account_salt) {
            (Some(id), Some(salt)) => Some(salted_fingerprint(salt, id)),
            _ => None,
        };
        // Signing out counts as a switch: the figures were the old account's.
        let account = account.map(|id| account_fingerprint(&id));
        if self.account.is_some() && account != self.account {
            self.switched_at_ms = Some(system_time_ms(modified));
            self.account_switched = true;
            self.last_network_ms = None;
            self.rejected = None;
        }
        self.account = account;
        self.saved = Some((modified, reading.clone()));
        reading
    }

    /// The reading Claude Code saved after its own usage check, when it is
    /// fresh, newer than this reader's last network answer and `after_ms`,
    /// and for the signed-in account.
    fn read_saved(&mut self, now_ms: i64, after_ms: Option<i64>) -> Option<SourceReading> {
        let reading = self.refresh_saved()?;
        let fetched = reading.windows.iter().map(|w| w.reading.t_ms).max()?;
        let fresh = now_ms - fetched < LOCAL_FRESH_MS && fetched <= now_ms + MINUTE_MS;
        let newer = [self.last_network_ms, after_ms]
            .into_iter()
            .flatten()
            .all(|floor| fetched > floor);
        (fresh && newer).then_some(reading)
    }
}

/// `cachedUsageUtilization` from Claude Code's `.claude.json`: the usage
/// endpoint's answer with `fetchedAtMs`, kept only when its `accountUuid`
/// matches `oauthAccount.accountUuid`. No other key is read or kept.
#[cfg(test)]
fn parse_saved_usage(reader: impl Read) -> Option<SourceReading> {
    parse_saved_state(reader).and_then(|(_, reading)| reading)
}

/// A reading from local windows; its source is that of the newest.
fn local_reading(windows: Vec<(WindowReading, UsageVia)>) -> Option<SourceReading> {
    let via = windows
        .iter()
        .max_by_key(|(w, _)| w.reading.t_ms)
        .map(|(_, via)| *via)?;
    Some(SourceReading {
        via: Some(via),
        ..SourceReading::ok(windows.into_iter().map(|(w, _)| w).collect())
    })
}

pub(crate) const SALT_FILE: &str = "account-salt";
pub(crate) const SALT_BYTES: usize = 32;

fn custom_profile() -> bool {
    std::env::var_os("CLAUDE_CONFIG_DIR").is_some_and(|dir| !dir.is_empty())
}

fn no_keychain() -> Result<Option<Vec<u8>>, ()> {
    Ok(None)
}

/// `$CLAUDE_CONFIG_DIR/.claude.json` for a custom profile; only the default
/// profile uses `~/.claude.json`, so one profile never shows another
/// account's reading.
pub(crate) fn state_path(claude_dir: &Path) -> Option<PathBuf> {
    let path = if custom_profile() {
        claude_dir.join(CLAUDE_STATE_FILE)
    } else {
        claude_dir.parent()?.join(CLAUDE_STATE_FILE)
    };
    std::fs::symlink_metadata(&path)
        .is_ok_and(|m| m.is_file())
        .then_some(path)
}

/// The per-install salt, when it exists and is whole; never made here.
pub(crate) fn read_account_salt(usage_dir: &Path) -> Option<Vec<u8>> {
    crate::account_usage::history::read_small(&usage_dir.join(SALT_FILE), 64)
        .ok()
        .flatten()
        .filter(|salt| salt.len() == SALT_BYTES)
}

/// The signed-in account's salted fingerprint, for the statusline writer:
/// `None` without a salt or a signed-in account.
pub(crate) fn signed_in_fingerprint(claude_dir: &Path, usage_dir: &Path) -> Option<String> {
    let salt = read_account_salt(usage_dir)?;
    let file = std::fs::File::open(state_path(claude_dir)?).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > CLAUDE_STATE_MAX_BYTES {
        return None;
    }
    let (account, _) =
        parse_saved_state(std::io::BufReader::new(file.take(CLAUDE_STATE_MAX_BYTES)))?;
    Some(salted_fingerprint(&salt, &account?))
}

/// What the worker learns about the signed-in Claude account.
#[derive(Clone, Debug, Default)]
pub struct AccountNow {
    /// A salt is set, so `current` can be compared with a saved one.
    pub known: bool,
    /// The signed-in account's salted fingerprint.
    pub current: Option<String>,
    /// The account changed since the reader last looked.
    pub switched: bool,
    /// When `.claude.json` last changed.
    pub state_ms: Option<i64>,
}

/// The fingerprint saved in `latest.json` and history: salted per install,
/// so it says nothing about the account outside this machine.
pub fn salted_fingerprint(salt: &[u8], account: &str) -> String {
    let digest = Sha256::new()
        .chain_update(salt)
        .chain_update(account.as_bytes())
        .finalize();
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// A hash of an account id: enough to notice a switch; in memory only.
fn account_fingerprint(account: &str) -> String {
    let digest = Sha256::digest(account.as_bytes());
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// The signed-in account and its saved reading from `.claude.json`.
/// `None` when the file is not JSON; else the signed-in account id (none
/// when signed out) and the saved reading.
fn parse_saved_state(reader: impl Read) -> Option<(Option<String>, Option<SourceReading>)> {
    #[derive(Deserialize)]
    struct State {
        #[serde(rename = "cachedUsageUtilization")]
        // Read apart from the account, so an odd value here does not hide
        // who is signed in.
        cached: Option<Value>,
        #[serde(rename = "oauthAccount")]
        account: Option<Account>,
    }
    #[derive(Deserialize)]
    struct Cached {
        #[serde(rename = "fetchedAtMs")]
        fetched_at_ms: Option<i64>,
        #[serde(rename = "accountUuid")]
        account_uuid: Option<String>,
        utilization: Option<Value>,
    }
    #[derive(Deserialize)]
    struct Account {
        #[serde(rename = "accountUuid")]
        account_uuid: Option<String>,
    }
    let state = serde_json::from_reader::<_, State>(reader).ok()?;
    let signed_in = state.account.and_then(|account| account.account_uuid);
    let reading = (|| {
        let cached: Cached = serde_json::from_value(state.cached?).ok()?;
        let signed_in = signed_in.as_deref()?;
        if cached.account_uuid.as_deref() != Some(signed_in) {
            return None;
        }
        let fetched = cached.fetched_at_ms.filter(|ms| *ms > 0)?;
        let body = serde_json::to_vec(&cached.utilization?).ok()?;
        let windows = parse_usage_body(&body, fetched);
        (!windows.is_empty()).then(|| SourceReading {
            via: Some(UsageVia::Saved),
            ..SourceReading::ok(windows)
        })
    })();
    Some((signed_in, reading))
}

fn read_login(path: &Path, keychain: KeychainRead) -> (Login, Option<SystemTime>) {
    let from_keychain = |otherwise: Login| match keychain() {
        Ok(Some(bytes)) => (parse_login(bytes), None),
        Ok(None) => (otherwise, None),
        Err(()) => (Login::KeychainDenied, None),
    };
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() && metadata.len() <= MAX_CREDENTIALS_BYTES => {
            let modified = metadata.modified().ok();
            let mut bytes = Vec::new();
            let read = std::fs::File::open(path)
                .and_then(|file| file.take(MAX_CREDENTIALS_BYTES).read_to_end(&mut bytes));
            if read.is_err() {
                zero(&mut bytes);
                return from_keychain(Login::Unreadable);
            }
            (parse_login(bytes), modified)
        }
        Ok(_) => (Login::Malformed, None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => from_keychain(Login::Missing),
        Err(_) => from_keychain(Login::Unreadable),
    }
}

/// Status from one call (§5.1, §8).
fn map_outcome(outcome: &FetchOutcome, now_ms: i64) -> SourceReading {
    if outcome.spawn_failed {
        return SourceReading {
            detail: Some("curl unavailable".to_string()),
            ..SourceReading::status(UsageStatus::Error)
        };
    }
    // The trailer is trusted only when curl exited normally.
    match outcome.curl_exit {
        Some(0) if outcome.http_status.is_some() => {}
        Some(0) => {
            return SourceReading {
                detail: Some("no HTTP status".to_string()),
                ..SourceReading::status(UsageStatus::Error)
            };
        }
        Some(6 | 7 | 28 | 35) => return SourceReading::status(UsageStatus::Offline),
        Some(code) => {
            return SourceReading {
                detail: Some(format!("curl {code}")),
                ..SourceReading::status(UsageStatus::Error)
            };
        }
        None => {
            return SourceReading {
                detail: Some("curl ended early".to_string()),
                ..SourceReading::status(UsageStatus::Error)
            };
        }
    }
    let code = outcome.http_status.unwrap_or(0);
    match code {
        200 => {
            let windows = parse_usage_body(&outcome.body, now_ms);
            if windows.is_empty() {
                SourceReading::status(UsageStatus::FormatChanged)
            } else {
                SourceReading::ok(windows)
            }
        }
        401 | 403 => SourceReading {
            detail: Some(format!("HTTP {code}")),
            ..SourceReading::status(UsageStatus::AuthRejected)
        },
        429 => SourceReading {
            retry_after_secs: outcome.retry_after_secs,
            ..SourceReading::status(UsageStatus::RateLimited)
        },
        500..=599 => SourceReading {
            detail: Some(format!("HTTP {code}")),
            ..SourceReading::status(UsageStatus::Unavailable)
        },
        _ => SourceReading {
            detail: Some(format!("HTTP {code}")),
            ..SourceReading::status(UsageStatus::Error)
        },
    }
}

#[cfg(test)]
mod tests;
