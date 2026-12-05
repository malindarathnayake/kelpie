//! Fork: the owner-private public IP for the system meter (spec 0.3.5 §2, §4).
//!
//! The address is the server's egress address as Cloudflare's trace endpoint
//! sees it. The lookup runs curl on its own short-lived thread, one at a time,
//! through the host-facts runner (absolute path from PATH, capped stdout,
//! parent deadline with kill and reap) with the usage meter's curl rules:
//! `--disable` first, HTTPS only, no redirects, a body cap and an environment
//! allowlist. A success is kept for [`IP_INTERVAL`]; a failure clears the
//! address and backs off, doubling from [`FIRST_BACKOFF`] to at most
//! [`MAX_BACKOFF`], each wait jittered so many servers never retry together.
//!
//! The address is owner-private (AGENTS.md exception). Nothing here logs it,
//! the `Debug` output of every type holding it is redacted, and it leaves the
//! server only on the endpoint control lane, to shells that subscribed.

use std::hash::BuildHasher;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::account_usage::sources::claude::CURL_ENV;
use crate::host_facts::run_bounded;

const TRACE_URL: &str = "https://1.1.1.1/cdn-cgi/trace";
/// How long a successful lookup is kept before the next one (spec §4).
pub(crate) const IP_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// First wait after a failure; it doubles with each failure in a row.
const FIRST_BACKOFF: Duration = Duration::from_secs(60);
/// Longest wait after failures (spec §4).
pub(crate) const MAX_BACKOFF: Duration = Duration::from_secs(30 * 60);
/// Least time between two lookups after an opt-out and opt-in, so toggling
/// the setting cannot hammer the endpoint.
pub(crate) const MIN_START_GAP: Duration = Duration::from_secs(30);
/// How soon the worker looks again while a lookup runs.
pub(crate) const PENDING_POLL: Duration = Duration::from_millis(200);
/// Largest trace body accepted (spec §4).
const MAX_BODY_BYTES: usize = 4 * 1024;
/// Parent-side limit on one lookup; curl's own `--max-time` is 10 s.
const CURL_DEADLINE: Duration = Duration::from_secs(15);

/// A known public address and when it was looked up (server clock).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct IpReading {
    pub ip: IpAddr,
    pub checked_at_ms: u64,
}

impl std::fmt::Debug for IpReading {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IpReading")
            .field("ip", &"<redacted>")
            .field("checked_at_ms", &self.checked_at_ms)
            .finish()
    }
}

/// One HTTP answer: the status curl wrote after the body, and the body.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct TraceResponse {
    pub status: Option<u16>,
    pub body: Vec<u8>,
}

impl std::fmt::Debug for TraceResponse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TraceResponse")
            .field("status", &self.status)
            .field("body", &format_args!("<{} bytes>", self.body.len()))
            .finish()
    }
}

/// Makes one lookup. Called on the lookup thread, never on the worker thread.
pub(crate) trait IpSource: Send + Sync + 'static {
    /// `None` when curl was missing, failed, or overran its deadline, or when
    /// `revoked` was set before curl started (the lookup was forgotten).
    fn fetch(&self, revoked: &AtomicBool) -> Option<TraceResponse>;
    /// The provider is gone: a lookup not yet started should not start.
    fn cancel(&self) {}
}

/// Held while a lookup's curl runs, by every meter worker in the process: a
/// worker restarted mid-lookup waits for the old curl instead of starting a
/// second one.
static CURL_RUNNING: Mutex<()> = Mutex::new(());

/// The real lookup through curl.
#[derive(Default)]
pub(crate) struct CurlTrace {
    cancelled: AtomicBool,
}

impl IpSource for CurlTrace {
    fn fetch(&self, revoked: &AtomicBool) -> Option<TraceResponse> {
        let stopped = || self.cancelled.load(Ordering::Acquire) || revoked.load(Ordering::Acquire);
        let _running = CURL_RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
        if stopped() {
            return None;
        }
        let program = super::find_on_path("curl")?;
        if stopped() {
            return None;
        }
        let max_body = MAX_BODY_BYTES.to_string();
        // `--disable` first so no `.curlrc` can add a trace file, another URL
        // or retries. Without `-f` an HTTP error still exits 0 and its status
        // reaches the parser, which accepts only 200.
        let args = [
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
            "-o",
            "-",
            "-w",
            "\n%{http_code}",
            TRACE_URL,
        ];
        let run = run_bounded(&program, &args, CURL_DEADLINE, |command| {
            command.env_clear();
            for name in CURL_ENV {
                if let Some(value) = std::env::var_os(name) {
                    command.env(name, value);
                }
            }
        });
        run.success_stdout().map(split_trailer)
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

/// Splits `body\n<status>` written by `-w`.
fn split_trailer(output: &str) -> TraceResponse {
    let (body, status) = output.rsplit_once('\n').unwrap_or(("", output));
    TraceResponse {
        status: status.trim().parse::<u16>().ok().filter(|code| *code != 0),
        body: body.as_bytes().to_vec(),
    }
}

/// The address in a trace answer: HTTP 200, a body of at most
/// [`MAX_BODY_BYTES`], and exactly one `ip=` line that parses as an address.
/// Anything else is no address.
pub(crate) fn parse_trace(response: &TraceResponse) -> Option<IpAddr> {
    if response.status != Some(200) || response.body.len() > MAX_BODY_BYTES {
        return None;
    }
    let body = std::str::from_utf8(&response.body).ok()?;
    let mut values = body.split('\n').filter_map(|line| line.strip_prefix("ip="));
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    value.strip_suffix('\r').unwrap_or(value).parse().ok()
}

/// What a poll found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IpPoll {
    /// A lookup is running: ask again after [`PENDING_POLL`].
    Pending,
    /// The address as known now (`None` before the first success and after a
    /// failure), and when a new lookup is due.
    Done {
        reading: Option<IpReading>,
        next: Instant,
    },
}

/// Bumped for every IP document the server builds a change from, across
/// worker restarts, so a client can drop older documents.
static GENERATION: AtomicU64 = AtomicU64::new(0);

pub(crate) fn next_generation() -> u64 {
    GENERATION.fetch_add(1, Ordering::Relaxed) + 1
}

/// Draws the jitter for a failure backoff.
pub(crate) type Jitter = Box<dyn FnMut() -> u64 + Send>;

fn random_jitter() -> Jitter {
    let state = std::collections::hash_map::RandomState::new();
    let mut counter = 0u64;
    Box::new(move || {
        counter = counter.wrapping_add(1);
        state.hash_one(counter)
    })
}

/// When any provider in the process last started a lookup: a replacement
/// worker (meter turned off and on) keeps [`MIN_START_GAP`] too.
static LAST_START: Mutex<Option<Instant>> = Mutex::new(None);

/// Whether lookups may start, shared by the server's reload and the
/// provider. An opt-out closes it and revokes the lookup it holds under the
/// same lock, so a lookup the worker starts from a stale setting is revoked
/// before curl runs.
#[derive(Default)]
pub(crate) struct IpGateState {
    allowed: bool,
    current: Option<Arc<AtomicBool>>,
}

pub(crate) type IpGate = Arc<Mutex<IpGateState>>;

pub(crate) fn new_ip_gate(allowed: bool) -> IpGate {
    Arc::new(Mutex::new(IpGateState {
        allowed,
        current: None,
    }))
}

/// Opens or closes the gate; closing revokes the lookup in flight.
pub(crate) fn set_ip_gate(gate: &IpGate, allowed: bool) {
    let mut state = gate.lock().unwrap_or_else(PoisonError::into_inner);
    state.allowed = allowed;
    if !allowed {
        if let Some(current) = state.current.take() {
            current.store(true, Ordering::Release);
        }
    }
}

struct InFlight {
    result: mpsc::Receiver<Option<IpReading>>,
    /// When the worker last polled this lookup.
    polled: Instant,
    /// Set when the lookup is forgotten, so a lookup still waiting to start
    /// never runs curl.
    revoked: Arc<AtomicBool>,
}

/// Runs lookups off the worker thread and keeps the schedule: at most one
/// lookup per interval, the failure backoff, and both kept across idle
/// spells and opt-outs so subscribers or a toggled setting cannot look up
/// faster. Starts are at least [`MIN_START_GAP`] apart process-wide.
pub(crate) struct IpProvider<S: IpSource> {
    source: Arc<S>,
    in_flight: Option<InFlight>,
    reading: Option<IpReading>,
    failures: u32,
    last_start: Option<Instant>,
    next_start: Option<Instant>,
    jitter: Jitter,
    starts: &'static Mutex<Option<Instant>>,
    gate: Option<IpGate>,
}

impl<S: IpSource> Drop for IpProvider<S> {
    fn drop(&mut self) {
        self.source.cancel();
    }
}

impl<S: IpSource> IpProvider<S> {
    pub(crate) fn new(source: S) -> Self {
        Self::with_jitter(source, random_jitter())
    }

    pub(crate) fn with_jitter(source: S, jitter: Jitter) -> Self {
        Self::with_parts(source, jitter, &LAST_START)
    }

    fn with_parts(source: S, jitter: Jitter, starts: &'static Mutex<Option<Instant>>) -> Self {
        Self {
            starts,
            source: Arc::new(source),
            in_flight: None,
            reading: None,
            failures: 0,
            last_start: None,
            next_start: None,
            jitter,
            gate: None,
        }
    }

    /// Lookups started from now on register with `gate`.
    pub(crate) fn set_gate(&mut self, gate: IpGate) {
        self.gate = Some(gate);
    }

    /// Collects a finished lookup or starts one when one is due. `interval`
    /// is how long a success is kept.
    pub(crate) fn poll(&mut self, now: Instant, interval: Duration) -> IpPoll {
        if let Some(in_flight) = &mut self.in_flight {
            let gap = now.saturating_duration_since(in_flight.polled);
            in_flight.polled = now;
            match in_flight.result.try_recv() {
                Err(TryRecvError::Empty) => return IpPoll::Pending,
                // Unpolled for longer than an answer is kept (nobody
                // subscribed meanwhile): the answer may be that old, so
                // look up afresh below.
                Ok(Some(_)) if gap > interval => {
                    self.in_flight = None;
                    self.reading = None;
                    self.next_start = None;
                }
                Ok(Some(reading)) => {
                    self.in_flight = None;
                    self.reading = Some(reading);
                    self.failures = 0;
                    self.next_start = Some(now + interval);
                }
                // A failed lookup, or the thread died without an answer.
                Ok(None) | Err(TryRecvError::Disconnected) => {
                    self.in_flight = None;
                    self.failed(now);
                    return self.done(now);
                }
            }
            if self.reading.is_some() {
                return self.done(now);
            }
        }
        if self.next_start.is_none_or(|at| at <= now) {
            return self.start(now);
        }
        self.done(now)
    }

    /// The owner turned the address off: a running lookup's answer is
    /// dropped unread and the address forgotten. A failure backoff stays; a
    /// later opt-in looks up again once [`MIN_START_GAP`] has passed since the
    /// last lookup started.
    pub(crate) fn forget(&mut self) {
        if let Some(in_flight) = self.in_flight.take() {
            in_flight.revoked.store(true, Ordering::Release);
        }
        self.reading = None;
        if self.failures == 0 {
            self.next_start = self.last_start.map(|start| start + MIN_START_GAP);
        }
    }

    fn done(&self, now: Instant) -> IpPoll {
        IpPoll::Done {
            reading: self.reading,
            next: self.next_start.unwrap_or(now),
        }
    }

    fn start(&mut self, now: Instant) -> IpPoll {
        {
            let mut last = self.starts.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(earliest) = last.map(|start| start + MIN_START_GAP) {
                if earliest > now {
                    self.next_start = Some(earliest);
                    return self.done(now);
                }
            }
            *last = Some(now);
        }
        let (sender, result) = mpsc::channel();
        let revoked = Arc::new(AtomicBool::new(false));
        if let Some(gate) = &self.gate {
            let mut state = gate.lock().unwrap_or_else(PoisonError::into_inner);
            if !state.allowed {
                revoked.store(true, Ordering::Release);
            }
            state.current = Some(Arc::clone(&revoked));
        }
        let source = Arc::clone(&self.source);
        let thread_revoked = Arc::clone(&revoked);
        let spawned = crate::thread_spawn::spawn_named("kelpie-ip-lookup", move || {
            let reading = source.fetch(&thread_revoked).and_then(|response| {
                Some(IpReading {
                    ip: parse_trace(&response)?,
                    checked_at_ms: epoch_ms(),
                })
            });
            // The worker may have stopped or forgotten this lookup.
            let _ = sender.send(reading);
        });
        self.last_start = Some(now);
        if spawned.is_err() {
            self.failed(now);
            return self.done(now);
        }
        self.in_flight = Some(InFlight {
            result,
            polled: now,
            revoked,
        });
        IpPoll::Pending
    }

    fn failed(&mut self, now: Instant) {
        self.failures = self.failures.saturating_add(1);
        self.reading = None;
        let delay = backoff(self.failures, (self.jitter)());
        self.next_start = Some(now + delay);
    }
}

/// The wait after `failures` failures in a row: a base of [`FIRST_BACKOFF`]
/// doubling per failure up to [`MAX_BACKOFF`], drawn from its upper half by
/// the high 32 bits of `draw` (0 gives half the base, all ones the base).
fn backoff(failures: u32, draw: u64) -> Duration {
    let factor = 1u32 << failures.saturating_sub(1).min(16);
    let base = FIRST_BACKOFF.saturating_mul(factor).min(MAX_BACKOFF);
    let base_ms = u64::try_from(base.as_millis()).unwrap_or(u64::MAX);
    let half = base_ms / 2;
    let span = u128::from(base_ms - half);
    let share = span * u128::from(draw >> 32) / u128::from(u32::MAX);
    Duration::from_millis(half + u64::try_from(share).unwrap_or(0))
}

fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;

    const INTERVAL: Duration = Duration::from_secs(900);

    fn ok(body: &str) -> Option<TraceResponse> {
        Some(TraceResponse {
            status: Some(200),
            body: body.as_bytes().to_vec(),
        })
    }

    const TRACE: &str = "fl=1\nh=1.1.1.1\nip=203.0.113.7\nts=1\nvisit_scheme=https\n";

    /// Answers from a script; with a gate, each lookup waits for a send.
    #[derive(Default)]
    struct FakeSource {
        answers: Mutex<VecDeque<Option<TraceResponse>>>,
        gate: Mutex<Option<mpsc::Receiver<()>>>,
        calls: AtomicUsize,
        /// Lookups that got past the revocation check ("ran curl").
        ran: AtomicUsize,
        cancelled: AtomicBool,
    }

    impl IpSource for Arc<FakeSource> {
        fn fetch(&self, revoked: &AtomicBool) -> Option<TraceResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let gate = self.gate.lock().unwrap().take();
            if let Some(gate) = gate {
                let _ = gate.recv();
            }
            if revoked.load(Ordering::Acquire) {
                return None;
            }
            self.ran.fetch_add(1, Ordering::SeqCst);
            self.answers.lock().unwrap().pop_front().flatten()
        }

        fn cancel(&self) {
            self.cancelled.store(true, Ordering::SeqCst);
        }
    }

    fn provider(
        answers: Vec<Option<TraceResponse>>,
    ) -> (IpProvider<Arc<FakeSource>>, Arc<FakeSource>) {
        let source = Arc::new(FakeSource {
            answers: Mutex::new(answers.into()),
            ..FakeSource::default()
        });
        // The largest draw: every backoff is its full base. Its own start
        // gap clock, so parallel tests do not share one.
        let provider = IpProvider::with_parts(
            Arc::clone(&source),
            Box::new(|| u64::MAX),
            Box::leak(Box::new(Mutex::new(None))),
        );
        (provider, source)
    }

    /// Waits until the lookup thread has sent its answer and exited (it
    /// drops its handle on the source last).
    fn wait_for_thread(provider: &IpProvider<Arc<FakeSource>>) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&provider.source) > 1 {
            assert!(Instant::now() < deadline, "lookup thread never ended");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Polls at `now` until the lookup thread has answered.
    fn settle(
        provider: &mut IpProvider<Arc<FakeSource>>,
        now: Instant,
    ) -> (Option<IpReading>, Instant) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match provider.poll(now, INTERVAL) {
                IpPoll::Done { reading, next } => return (reading, next),
                IpPoll::Pending if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                IpPoll::Pending => panic!("lookup never finished"),
            }
        }
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn parses_the_one_ip_line() {
        assert_eq!(parse_trace(&ok(TRACE).unwrap()), Some(ip("203.0.113.7")));
        assert_eq!(
            parse_trace(&ok("ip=2001:db8::1\r\nloc=NZ\r\n").unwrap()),
            Some(ip("2001:db8::1"))
        );
        assert_eq!(
            parse_trace(&ok("ip=203.0.113.7").unwrap()),
            Some(ip("203.0.113.7"))
        );
    }

    #[test]
    fn rejects_anything_but_one_clean_address_in_a_200() {
        for body in [
            "",
            "loc=NZ\n",
            "ip=203.0.113.7\nip=203.0.113.8\n",
            "ip=example.com\n",
            "ip= 203.0.113.7\n",
            "ip=203.0.113.7 \n",
            "ip=203.0.113.7\u{1b}[2J\n",
            "IP=203.0.113.7\n",
        ] {
            assert_eq!(parse_trace(&ok(body).unwrap()), None, "{body:?}");
        }
        let mut response = ok(TRACE).unwrap();
        response.status = Some(403);
        assert_eq!(parse_trace(&response), None);
        response.status = None;
        assert_eq!(parse_trace(&response), None);
        let mut long = ok(TRACE).unwrap();
        long.body.extend(std::iter::repeat_n(b'x', MAX_BODY_BYTES));
        assert_eq!(parse_trace(&long), None);
        let invalid = TraceResponse {
            status: Some(200),
            body: vec![b'i', b'p', b'=', 0xff, b'\n'],
        };
        assert_eq!(parse_trace(&invalid), None);
    }

    #[test]
    fn splits_the_status_trailer() {
        let response = split_trailer("ip=203.0.113.7\n\n200");
        assert_eq!(response.status, Some(200));
        assert_eq!(response.body, b"ip=203.0.113.7\n");
        assert_eq!(split_trailer("000").status, None);
        assert_eq!(split_trailer("").status, None);
    }

    #[test]
    fn debug_output_hides_the_address() {
        let reading = IpReading {
            ip: ip("203.0.113.7"),
            checked_at_ms: 5,
        };
        let poll = IpPoll::Done {
            reading: Some(reading),
            next: Instant::now(),
        };
        for text in [
            format!("{reading:?}"),
            format!("{poll:?}"),
            format!("{:?}", ok(TRACE).unwrap()),
        ] {
            assert!(!text.contains("203.0.113.7"), "{text}");
        }
    }

    #[test]
    fn a_success_is_kept_for_the_interval() {
        let (mut provider, source) = provider(vec![ok(TRACE), ok("ip=203.0.113.9\n")]);
        let start = Instant::now();
        assert_eq!(provider.poll(start, INTERVAL), IpPoll::Pending);
        let (reading, next) = settle(&mut provider, start);
        assert_eq!(reading.map(|r| r.ip), Some(ip("203.0.113.7")));
        assert!(reading.unwrap().checked_at_ms > 0);
        assert_eq!(next, start + INTERVAL);

        let (again, _) = settle(&mut provider, start + INTERVAL - Duration::from_secs(1));
        assert_eq!(again, reading, "no new lookup inside the interval");
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);

        let (fresh, _) = settle(&mut provider, start + INTERVAL);
        assert_eq!(fresh.map(|r| r.ip), Some(ip("203.0.113.9")));
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn failures_clear_the_address_and_back_off_up_to_the_cap() {
        let (mut provider, source) = provider(vec![ok(TRACE)]);
        let mut now = Instant::now();
        let (reading, _) = settle(&mut provider, now);
        assert!(reading.is_some());
        now += INTERVAL;
        let mut waits = Vec::new();
        for _ in 0..8 {
            // The script is empty: every further lookup fails.
            let (reading, next) = settle(&mut provider, now);
            assert_eq!(reading, None, "a failure clears the address");
            waits.push(next - now);
            now = next;
        }
        assert_eq!(waits[0], FIRST_BACKOFF);
        assert_eq!(waits[1], FIRST_BACKOFF * 2);
        assert_eq!(waits[2], FIRST_BACKOFF * 4);
        assert!(waits.iter().all(|wait| *wait <= MAX_BACKOFF));
        assert_eq!(*waits.last().unwrap(), MAX_BACKOFF);
        assert_eq!(source.calls.load(Ordering::SeqCst), 9);
    }

    #[test]
    fn backoff_is_jittered_within_its_upper_half() {
        for failures in 1..20 {
            let base = FIRST_BACKOFF
                .saturating_mul(1 << (failures - 1).min(16))
                .min(MAX_BACKOFF);
            assert_eq!(backoff(failures, 0), base / 2);
            assert_eq!(backoff(failures, u64::MAX), base);
            for draw in [1, 7, 1 << 40, u64::MAX] {
                let wait = backoff(failures, draw);
                assert!(wait >= base / 2 && wait <= base, "{failures} {draw}");
            }
        }
    }

    #[test]
    fn a_lookup_forgotten_while_running_is_dropped_unread() {
        // The revoked lookup takes no answer; the next one gets this.
        let (mut provider, source) = provider(vec![ok("ip=203.0.113.9\n")]);
        let (gate_tx, gate_rx) = mpsc::channel();
        *source.gate.lock().unwrap() = Some(gate_rx);
        let start = Instant::now();
        assert_eq!(provider.poll(start, INTERVAL), IpPoll::Pending);
        let deadline = Instant::now() + Duration::from_secs(5);
        while source.calls.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "lookup never started");
            std::thread::sleep(Duration::from_millis(2));
        }
        provider.forget();
        gate_tx.send(()).unwrap();
        wait_for_thread(&provider);
        assert_eq!(source.ran.load(Ordering::SeqCst), 0, "revoked before curl");
        // Before the gap no new lookup starts.
        let (reading, next) = settle(&mut provider, start + Duration::from_secs(1));
        assert_eq!(reading, None);
        assert_eq!(next, start + MIN_START_GAP);
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);
        // Opted in again past the gap: a new lookup.
        let (reading, _) = settle(&mut provider, start + MIN_START_GAP);
        assert_eq!(reading.map(|r| r.ip), Some(ip("203.0.113.9")));
    }

    #[test]
    fn closing_the_gate_revokes_a_lookup_before_the_worker_hears() {
        let (mut provider, source) = provider(vec![ok("ip=203.0.113.9
")]);
        let gate = new_ip_gate(true);
        provider.set_gate(Arc::clone(&gate));
        let (gate_tx, gate_rx) = mpsc::channel();
        *source.gate.lock().unwrap() = Some(gate_rx);
        assert_eq!(provider.poll(Instant::now(), INTERVAL), IpPoll::Pending);
        let deadline = Instant::now() + Duration::from_secs(5);
        while source.calls.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "lookup never started");
            std::thread::sleep(Duration::from_millis(2));
        }
        // The server's reload closes the gate; the worker has not run yet.
        set_ip_gate(&gate, false);
        gate_tx.send(()).unwrap();
        wait_for_thread(&provider);
        assert_eq!(source.ran.load(Ordering::SeqCst), 0, "revoked before curl");
        // A lookup the worker starts from a stale setting is revoked too.
        let state = gate.lock().unwrap();
        assert!(!state.allowed && state.current.is_none());
    }

    #[test]
    fn forgetting_keeps_a_failure_backoff() {
        let (mut provider, source) = provider(vec![None]);
        let start = Instant::now();
        let (_, next) = settle(&mut provider, start);
        assert_eq!(next, start + FIRST_BACKOFF);
        provider.forget();
        let (reading, after) = settle(&mut provider, start + MIN_START_GAP);
        assert_eq!(reading, None);
        assert_eq!(after, start + FIRST_BACKOFF);
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn an_answer_left_unread_past_the_interval_is_replaced() {
        let (mut provider, source) = provider(vec![ok(TRACE), ok("ip=203.0.113.9\n")]);
        let start = Instant::now();
        assert_eq!(provider.poll(start, INTERVAL), IpPoll::Pending);
        wait_for_thread(&provider);
        // Collected long after it ended: dropped, and a new lookup starts.
        let late = start + INTERVAL + Duration::from_secs(60);
        assert_eq!(provider.poll(late, INTERVAL), IpPoll::Pending);
        let (reading, _) = settle(&mut provider, late);
        assert_eq!(reading.map(|r| r.ip), Some(ip("203.0.113.9")));
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn starts_keep_the_gap_across_providers_and_after_a_failure() {
        let starts: &'static Mutex<Option<Instant>> = Box::leak(Box::new(Mutex::new(None)));
        let source = Arc::new(FakeSource::default());
        let mut first = IpProvider::with_parts(Arc::clone(&source), Box::new(|| 0), starts);
        let start = Instant::now();
        assert_eq!(first.poll(start, INTERVAL), IpPoll::Pending);
        // A replacement provider (meter turned off and on) waits the gap.
        let mut second = IpProvider::with_parts(Arc::clone(&source), Box::new(|| 0), starts);
        let soon = start + Duration::from_secs(1);
        assert_eq!(
            second.poll(soon, INTERVAL),
            IpPoll::Done {
                reading: None,
                next: start + MIN_START_GAP,
            }
        );
        // An expired failure backoff does not bypass the gap after forget.
        first.failures = 3;
        first.next_start = Some(start);
        first.forget();
        assert!(matches!(
            first.poll(soon, INTERVAL),
            IpPoll::Done { next, .. } if next == start + MIN_START_GAP
        ));
        assert_eq!(
            second.poll(start + MIN_START_GAP, INTERVAL),
            IpPoll::Pending
        );
    }

    #[test]
    fn dropping_the_provider_cancels_its_source() {
        let (provider, source) = provider(Vec::new());
        drop(provider);
        assert!(source.cancelled.load(Ordering::SeqCst));
    }

    #[test]
    fn generations_increase() {
        let first = next_generation();
        assert!(next_generation() > first);
    }

    /// Live lookup through the real curl. Run by hand:
    /// `cargo test --bin kelpie -- --ignored live_trace_lookup`.
    #[test]
    #[ignore = "needs network access"]
    fn live_trace_lookup() {
        let response = CurlTrace::default()
            .fetch(&AtomicBool::new(false))
            .expect("curl ran");
        assert!(
            parse_trace(&response).is_some(),
            "status {:?}",
            response.status
        );
    }
}
