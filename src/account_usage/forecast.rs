//! Pure forecast, pace and sparkline maths for one usage window (spec 0.3.1
//! §6 and §15.2–§15.6).
//!
//! No I/O and no clock reads: every function takes `now` and a [`LocalZone`],
//! so tests pin every rule. Times are Unix milliseconds, usage is percent and
//! rates are percentage points per hour (per *usable* hour for weekly windows).
//!
//! Tier: standard. It runs in the server worker once per accepted reading,
//! never per frame; clients receive the results as plain numbers.

use std::collections::VecDeque;

use crate::protocol::account_usage::{
    CollectingReason, UsageForecast, UsageSurge, ON_PACE_MAX_PERCENT, SPARK_MAX_BUCKETS,
};

pub const MINUTE_MS: i64 = 60_000;
pub const HOUR_MS: i64 = 60 * MINUTE_MS;
pub const DAY_MS: i64 = 24 * HOUR_MS;

/// Windows up to this length are the session class; longer ones are weekly.
const SESSION_MAX_WINDOW_MS: i64 = 12 * HOUR_MS;
/// A reset time that moves by more than this is a different window.
const RESET_JITTER_MS: i64 = 120 * 1000;
/// A held drop or reset move is confirmed by a reading at least this much later.
const CONFIRM_AFTER_MS: i64 = 10 * MINUTE_MS;
/// A reading this many points below the last one is a possible reset.
const DROP_POINTS: f64 = 3.0;
/// Usable hours are 08:00–24:00 local time.
const USABLE_START_MS: i64 = 8 * HOUR_MS;
const USABLE_DAY_MS: i64 = 16 * HOUR_MS;
/// Days `usable_ms` and `add_usable_ms` walk at most; usage windows are a week,
/// so this only bounds the work done on nonsense input.
const MAX_USABLE_DAYS: i64 = 400;
/// Readings and resets outside `0..=this` (year 5138) are not timestamps.
const MAX_TIMESTAMP_MS: i64 = 100_000_000_000_000;
/// Slack for float comparisons against inclusive thresholds (§6.2, §15.2,
/// §15.4), so a value that is exactly on a gate in decimal still passes.
const EPSILON: f64 = 1e-9;
/// Run-out times are rounded to the nearest half hour (§15.6).
const RUN_OUT_ROUND_MS: i64 = 30 * MINUTE_MS;
/// Any rate-derived span beyond this many hours is "never" for a usage window.
const MAX_FORECAST_HOURS: f64 = 10_000.0;

const SURGE_LOOKBACK_MS: i64 = 90 * MINUTE_MS;
const SURGE_MIN_BASE_AGE_MS: i64 = 20 * MINUTE_MS;
const SURGE_MIN_RISE: f64 = 2.0;
const SURGE_MAX_LEFT_MS: i64 = 8 * HOUR_MS;
const SURGE_MAX_READING_AGE_MS: i64 = 6 * HOUR_MS;

const SESSION_BUCKET_MS: i64 = 15 * MINUTE_MS;
const WEEKLY_BUCKET_MS: i64 = 6 * HOUR_MS;
/// Accepted readings kept in memory per window, on top of the time horizon.
const MAX_TRACKED_READINGS: usize = 4096;

/// One observation of a window: when it was taken, percent used and the reset.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reading {
    pub t_ms: i64,
    pub used: f64,
    pub resets_at_ms: i64,
}

/// An accepted reading and the segment it belongs to (§6.1, §15.2).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Accepted {
    pub reading: Reading,
    pub segment: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowClass {
    Session,
    Weekly,
}

impl WindowClass {
    pub fn of(window_ms: i64) -> Self {
        if window_ms <= SESSION_MAX_WINDOW_MS {
            Self::Session
        } else {
            Self::Weekly
        }
    }

    pub fn bucket_ms(self) -> i64 {
        match self {
            Self::Session => SESSION_BUCKET_MS,
            Self::Weekly => WEEKLY_BUCKET_MS,
        }
    }
}

/// Offset of local time from UTC, in milliseconds, at a UTC instant. The
/// worker passes the server's zone; over SSH that is the remote machine's zone
/// (§15.3, accepted).
pub trait LocalZone {
    fn offset_ms_at(&self, utc_ms: i64) -> i64;
}

/// A zone with one fixed offset.
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub struct FixedZone(pub i64);

#[cfg(test)]
impl LocalZone for FixedZone {
    fn offset_ms_at(&self, _utc_ms: i64) -> i64 {
        self.0
    }
}

fn hours(ms: i64) -> f64 {
    ms as f64 / HOUR_MS as f64
}

/// Milliseconds for a positive, finite number of hours below the forecast cap.
fn ms_from_hours(value: f64) -> Option<i64> {
    (value.is_finite() && (0.0..MAX_FORECAST_HOURS).contains(&value))
        .then(|| (value * HOUR_MS as f64).round() as i64)
}

/// Which instant a local time maps to when it occurs twice (DST overlap).
#[derive(Clone, Copy)]
enum Repeated {
    Earliest,
    Nearest(i64),
}

/// The UTC instant of a local time. A local time inside a DST gap maps to
/// the instant the clock jumps; one that occurs twice maps per `repeated`.
fn local_to_utc(zone: &dyn LocalZone, local_ms: i64, repeated: Repeated) -> i64 {
    // DST changes are months apart and at most a few hours, so the offsets six
    // hours either side of the first guess are the two that can apply.
    let guess = local_ms.saturating_sub(zone.offset_ms_at(local_ms));
    let before = local_ms.saturating_sub(zone.offset_ms_at(guess.saturating_sub(6 * HOUR_MS)));
    let after = local_ms.saturating_sub(zone.offset_ms_at(guess.saturating_add(6 * HOUR_MS)));
    let maps = |utc: i64| utc.saturating_add(zone.offset_ms_at(utc)) == local_ms;
    match (maps(before), maps(after)) {
        (true, true) if before != after => match repeated {
            Repeated::Earliest => before.min(after),
            Repeated::Nearest(hint) => {
                if before.abs_diff(hint) <= after.abs_diff(hint) {
                    before
                } else {
                    after
                }
            }
        },
        (true, _) => before,
        (_, true) => after,
        // In a gap: the later candidate is when the clock jumps past it.
        (false, false) => before.max(after),
    }
}

fn local_day(zone: &dyn LocalZone, utc_ms: i64) -> i64 {
    (utc_ms + zone.offset_ms_at(utc_ms)).div_euclid(DAY_MS)
}

/// Usable span of one local day, built from the local date so a DST change
/// moves the bounds instead of shifting every later day.
fn usable_span(zone: &dyn LocalZone, day: i64) -> (i64, i64) {
    (
        local_to_utc(zone, day * DAY_MS + USABLE_START_MS, Repeated::Earliest),
        local_to_utc(zone, (day + 1) * DAY_MS, Repeated::Earliest),
    )
}

/// Usable milliseconds in `[from, to)`.
pub fn usable_ms(zone: &dyn LocalZone, from: i64, to: i64) -> i64 {
    if to <= from {
        return 0;
    }
    let first = local_day(zone, from) - 1;
    let last = (local_day(zone, to) + 1).min(first + MAX_USABLE_DAYS);
    (first..=last)
        .map(|day| {
            let (start, end) = usable_span(zone, day);
            (end.min(to) - start.max(from)).max(0)
        })
        .sum()
}

/// The instant reached after `amount` usable milliseconds from `from`, or
/// `None` when that is at or after `limit`.
pub fn add_usable_ms(zone: &dyn LocalZone, from: i64, amount: i64, limit: i64) -> Option<i64> {
    if amount <= 0 {
        return (from < limit).then_some(from);
    }
    let mut left = amount;
    let first = local_day(zone, from) - 1;
    for day in first..first + MAX_USABLE_DAYS {
        let (start, end) = usable_span(zone, day);
        if start >= limit {
            return None;
        }
        let lo = start.max(from);
        let hi = end.min(limit);
        if hi <= lo {
            continue;
        }
        if hi - lo >= left {
            let at = lo + left;
            return (at < limit).then_some(at);
        }
        left -= hi - lo;
    }
    None
}

/// Rounds a run-out time to the nearest local half hour, then clamps it to
/// the reset (§15.6).
pub fn round_run_out(zone: &dyn LocalZone, at_ms: i64, resets_at_ms: i64) -> i64 {
    let local = at_ms.saturating_add(zone.offset_ms_at(at_ms));
    let rounded = local
        .saturating_add(RUN_OUT_ROUND_MS / 2)
        .div_euclid(RUN_OUT_ROUND_MS)
        .saturating_mul(RUN_OUT_ROUND_MS);
    local_to_utc(zone, rounded, Repeated::Nearest(at_ms)).min(resets_at_ms)
}

/// Clock and zone a forecast is computed against.
#[derive(Clone, Copy)]
pub struct ForecastClock<'z> {
    pub now_ms: i64,
    /// A polled source's reading older than this is stale; `None` for sources
    /// that only change when the agent runs (Codex).
    pub stale_after_ms: Option<i64>,
    pub zone: &'z dyn LocalZone,
}

/// Everything the forecast needs about one window.
#[derive(Clone, Copy)]
pub struct ForecastInput<'a> {
    /// Accepted readings of the current segment, oldest first.
    pub segment: &'a [Reading],
    /// The last three accepted readings across segments, oldest first, for
    /// the moving-reset rule.
    pub last_accepted: &'a [Reading],
    pub window_ms: i64,
    /// The previous forecast for this segment was a hit (hysteresis).
    pub previous_hit: bool,
    /// Codex: the surge counts only the last reading per minute.
    pub surge_per_minute: bool,
}

/// The server-side result for one window.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct WindowForecast {
    pub forecast: UsageForecast,
    /// Unrounded run-out instant behind a `Hit`, for the Fable coupling.
    pub hit_at_ms: Option<i64>,
    pub first_day: bool,
    pub even_diff: Option<i16>,
    pub budget_per_day: Option<f64>,
    pub surge: Option<UsageSurge>,
}

impl WindowForecast {
    pub fn is_hit(&self) -> bool {
        matches!(self.forecast, UsageForecast::Hit { .. })
    }
}

fn is_timestamp(ms: i64) -> bool {
    (0..=MAX_TIMESTAMP_MS).contains(&ms)
}

fn collecting(reason: CollectingReason) -> UsageForecast {
    UsageForecast::Collecting { reason }
}

fn wire_ms(value: i64) -> u64 {
    value.max(0) as u64
}

/// Computes the forecast, pace, budget and surge for one window (§6.2, §15.3–§15.6).
pub fn forecast(input: &ForecastInput<'_>, clock: &ForecastClock<'_>) -> WindowForecast {
    let Some(latest) = input.segment.last().copied() else {
        return WindowForecast::default();
    };
    let now = clock.now_ms;
    let zone = clock.zone;
    let (t, u, reset) = (latest.t_ms, latest.used, latest.resets_at_ms);
    let window = input.window_ms.clamp(1, 366 * DAY_MS);
    // Expired (the client shows `--`, never the old value, E7) or not a time.
    if !is_timestamp(t) || !is_timestamp(reset) || !is_timestamp(now) || now >= reset {
        return WindowForecast::default();
    }
    let start = reset - window;
    let class = WindowClass::of(window);

    let mut result = WindowForecast::default();
    let weekly_total = usable_ms(zone, start, reset);
    let elapsed_clock = (t - start).clamp(0, window);
    let usable_elapsed = usable_ms(zone, start, now);
    let even = match class {
        WindowClass::Session => 100.0 * elapsed_clock as f64 / window as f64,
        WindowClass::Weekly if weekly_total > 0 => {
            100.0 * usable_elapsed as f64 / weekly_total as f64
        }
        WindowClass::Weekly => 0.0,
    };
    result.even_diff = Some((u - even).round().clamp(-100.0, 100.0) as i16);
    if class == WindowClass::Weekly {
        result.first_day = usable_elapsed < USABLE_DAY_MS;
    }
    if u >= 100.0 - EPSILON {
        result.forecast = UsageForecast::Reached;
        return result;
    }
    result.surge = surge(input, &latest, clock);
    if class == WindowClass::Weekly {
        result.budget_per_day = daily_budget(u, usable_ms(zone, now, reset));
    }

    if clock.stale_after_ms.is_some_and(|after| now - t > after) {
        // A stale percentage carries no forecast of any kind (§8).
        result.forecast = collecting(CollectingReason::Stale);
        result.surge = None;
        return result;
    }
    if is_moving_reset(input.last_accepted) {
        result.forecast = collecting(CollectingReason::MovingReset);
        return result;
    }

    let rate = match class {
        WindowClass::Session => session_rate(input.segment, u, elapsed_clock),
        WindowClass::Weekly => weekly_rate(
            input.segment,
            u,
            elapsed_clock,
            usable_elapsed.max(USABLE_DAY_MS).min(weekly_total),
            zone,
        ),
    };
    let rate = match rate {
        Ok(rate) => rate,
        Err(reason) => {
            result.forecast = collecting(reason);
            return result;
        }
    };

    let (projected, run_out) = match class {
        WindowClass::Session => (
            u + rate * hours(reset - t),
            (rate > 0.0)
                .then(|| ms_from_hours((100.0 - u) / rate))
                .flatten()
                .map(|left| t + left),
        ),
        WindowClass::Weekly => (
            u + rate * hours(usable_ms(zone, now, reset)),
            (rate > 0.0)
                .then(|| ms_from_hours((100.0 - u) / rate))
                .flatten()
                .and_then(|left| add_usable_ms(zone, now, left, reset)),
        ),
    };

    let reaches = projected >= 100.0 - EPSILON;
    let hit = reaches || (input.previous_hit && projected >= 95.0 - EPSILON);
    if hit {
        // Held by hysteresis below 100, or rounding past the reset: clamp to R.
        let run_out = match run_out {
            Some(at) if reaches && at < reset => at,
            _ => reset,
        };
        result.hit_at_ms = Some(run_out);
        result.forecast = UsageForecast::Hit {
            at_ms: wire_ms(round_run_out(zone, run_out, reset)),
            early_ms: wire_ms(reset - run_out),
        };
    } else {
        result.forecast = UsageForecast::OnPace {
            percent_at_reset: projected
                .min(f64::from(ON_PACE_MAX_PERCENT))
                .round()
                .max(0.0) as u8,
        };
    }
    result
}

/// Session rate per clock hour (§6.2 session column).
fn session_rate(segment: &[Reading], used: f64, elapsed: i64) -> Result<f64, CollectingReason> {
    let gate = elapsed >= 15 * MINUTE_MS && used >= 5.0;
    let override_gate = used >= 25.0 && elapsed >= 5 * MINUTE_MS;
    if !gate && !override_gate {
        return Err(CollectingReason::EarlyWindow);
    }
    if segment.len() < 2 && !override_gate {
        return Err(CollectingReason::FewSamples);
    }
    let average = used / hours(elapsed);
    let recent = recent_rate(segment, HOUR_MS, 15 * MINUTE_MS, |a, b| b - a);
    Ok(blend(recent, average, 0.5))
}

/// Weekly rate per usable hour (§15.3).
fn weekly_rate(
    segment: &[Reading],
    used: f64,
    elapsed_clock: i64,
    usable_elapsed: i64,
    zone: &dyn LocalZone,
) -> Result<f64, CollectingReason> {
    if used < 1.0 || usable_elapsed <= 0 {
        return Err(CollectingReason::EarlyWindow);
    }
    let override_gate = used >= 35.0 && elapsed_clock >= 6 * HOUR_MS;
    if segment.len() < 2 && !override_gate {
        return Err(CollectingReason::FewSamples);
    }
    let average = used / hours(usable_elapsed);
    let recent = recent_rate(segment, DAY_MS, 6 * HOUR_MS, |a, b| usable_ms(zone, a, b));
    Ok(blend(recent, average, 0.25))
}

fn blend(recent: Option<f64>, average: f64, weight: f64) -> f64 {
    match recent {
        Some(recent) => weight * recent + (1.0 - weight) * average,
        None => average,
    }
}

/// Rate over the segment's readings in the last `lookback`, when they span at
/// least `min_span` as measured by `span` (§6.2 step 6).
fn recent_rate(
    segment: &[Reading],
    lookback: i64,
    min_span: i64,
    span: impl Fn(i64, i64) -> i64,
) -> Option<f64> {
    let last = segment.last()?;
    let first = segment.iter().find(|r| r.t_ms >= last.t_ms - lookback)?;
    let span = span(first.t_ms, last.t_ms);
    (span >= min_span && span > 0).then(|| ((last.used - first.used) / hours(span)).max(0.0))
}

/// The last three accepted readings each moved the reset by more than the
/// jitter, with no drop of 5 points or more (§6.2 step 3).
fn is_moving_reset(last: &[Reading]) -> bool {
    let [a, b, c] = last else {
        return false;
    };
    let moved =
        |x: &Reading, y: &Reading| (y.resets_at_ms - x.resets_at_ms).abs() > RESET_JITTER_MS;
    moved(a, b) && moved(b, c) && moved(a, c) && b.used > a.used - 5.0 && c.used > b.used - 5.0
}

/// Percent a day that would last until the reset, rounded down (§15.5).
fn daily_budget(used: f64, usable_left: i64) -> Option<f64> {
    if usable_left < USABLE_DAY_MS {
        return None;
    }
    let budget = (100.0 - used).max(0.0) * USABLE_DAY_MS as f64 / usable_left as f64;
    Some(round_down_rate(budget))
}

/// Integer when ≥ 10, else one decimal, always rounded down.
fn round_down_rate(value: f64) -> f64 {
    if value >= 10.0 {
        (value + EPSILON).floor()
    } else {
        (value * 10.0 + EPSILON).floor() / 10.0
    }
}

/// A recent burn rate that runs out within 8 hours and before the reset (§15.4).
fn surge(
    input: &ForecastInput<'_>,
    latest: &Reading,
    clock: &ForecastClock<'_>,
) -> Option<UsageSurge> {
    let (t, reset) = (latest.t_ms, latest.resets_at_ms);
    if clock.now_ms - t > SURGE_MAX_READING_AGE_MS {
        return None;
    }
    let mut samples: Vec<Reading> = input
        .segment
        .iter()
        .filter(|r| r.t_ms >= t - SURGE_LOOKBACK_MS)
        .copied()
        .collect();
    if input.surge_per_minute {
        // Keep the last reading of each minute.
        let mut kept: Vec<Reading> = Vec::with_capacity(samples.len());
        for reading in samples {
            match kept.last_mut() {
                Some(prev)
                    if prev.t_ms.div_euclid(MINUTE_MS) == reading.t_ms.div_euclid(MINUTE_MS) =>
                {
                    *prev = reading;
                }
                _ => kept.push(reading),
            }
        }
        samples = kept;
    }
    let current = samples.iter().map(|r| r.used).fold(latest.used, f64::max);
    if current >= 100.0 {
        return None;
    }
    let base = samples
        .iter()
        .rev()
        .find(|r| r.t_ms <= t - SURGE_MIN_BASE_AGE_MS)?;
    let rise = current - base.used;
    if rise < SURGE_MIN_RISE - EPSILON {
        return None;
    }
    let per_hour = rise / hours(t - base.t_ms);
    let left = ms_from_hours((100.0 - current) / per_hour)?;
    if left > SURGE_MAX_LEFT_MS {
        return None;
    }
    let at = t + left;
    if at <= clock.now_ms || at >= reset {
        return None;
    }
    Some(UsageSurge {
        per_hour,
        at_ms: wire_ms(round_run_out(clock.zone, at, reset)),
    })
}

/// Fable coupling (§6.2 step 11): when `cap` (Claude `wk`) runs out before
/// `target` does, the target inherits that run-out time. Returns true when the
/// target is now capped.
pub fn apply_cap(
    target: &mut WindowForecast,
    target_resets_at_ms: i64,
    cap: &WindowForecast,
    zone: &dyn LocalZone,
) -> bool {
    let Some(cap_at) = cap.hit_at_ms.filter(|_| cap.is_hit()) else {
        return false;
    };
    if matches!(
        target.forecast,
        UsageForecast::Reached
            | UsageForecast::Unknown
            | UsageForecast::Collecting {
                reason: CollectingReason::Stale
            }
    ) || cap_at >= target_resets_at_ms
        || target.hit_at_ms.is_some_and(|own| own <= cap_at)
    {
        return false;
    }
    target.hit_at_ms = Some(cap_at);
    target.forecast = UsageForecast::Hit {
        at_ms: wire_ms(round_run_out(zone, cap_at, target_resets_at_ms)),
        early_ms: wire_ms(target_resets_at_ms - cap_at),
    };
    true
}

/// How a sparkline carries a value into empty buckets (§6.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SparkCarry {
    /// Claude and agy: at most one empty bucket.
    OneBucket,
    /// Codex: usage changes only when the agent runs on this machine.
    Unlimited,
}

/// The last [`SPARK_MAX_BUCKETS`] buckets ending at the bucket holding `now`,
/// oldest first: the last reading in each bucket, carried forward inside one
/// segment and never past that reading's reset.
pub fn sparkline(
    readings: &[Accepted],
    bucket_ms: i64,
    now_ms: i64,
    carry: SparkCarry,
) -> Vec<Option<u8>> {
    let bucket_ms = bucket_ms.max(1);
    let current = now_ms.div_euclid(bucket_ms);
    let first = current - (SPARK_MAX_BUCKETS as i64 - 1);
    let mut values: Vec<Option<Accepted>> = vec![None; SPARK_MAX_BUCKETS];
    let mut seed: Option<Accepted> = None;
    for reading in readings {
        let bucket = reading.reading.t_ms.div_euclid(bucket_ms);
        if bucket < first {
            seed = Some(*reading);
        } else if bucket <= current {
            values[(bucket - first) as usize] = Some(*reading);
        }
    }
    let max_gap = match carry {
        SparkCarry::OneBucket => 1,
        SparkCarry::Unlimited => usize::MAX,
    };
    let mut out = Vec::with_capacity(SPARK_MAX_BUCKETS);
    let mut source = seed.map(|s| {
        (
            s,
            (first - 1 - s.reading.t_ms.div_euclid(bucket_ms)) as usize,
        )
    });
    for (index, value) in values.iter().enumerate() {
        if let Some(reading) = *value {
            source = Some((reading, 0));
            out.push(Some(spark_value(reading.reading.used)));
            continue;
        }
        // A new segment starts at its first reading, so a carry never
        // crosses one; it stops at the carried reading's reset.
        let bucket_start = (first + index as i64) * bucket_ms;
        let carried = match source.as_mut() {
            Some((reading, gap))
                if *gap < max_gap && bucket_start < reading.reading.resets_at_ms =>
            {
                *gap += 1;
                Some(spark_value(reading.reading.used))
            }
            Some((_, gap)) => {
                *gap = gap.saturating_add(1);
                None
            }
            None => None,
        };
        out.push(carried);
    }
    out
}

fn spark_value(used: f64) -> u8 {
    used.clamp(0.0, 100.0).round() as u8
}

/// What happened to a reading handed to [`WindowTracker::observe`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Observed {
    /// Applied; `new_segment` when it started a new window or confirmed a reset.
    Accepted { new_segment: bool },
    /// A possible reset or reset-time blip, waiting for a confirming reading.
    /// Held readings never reach a surface or the history.
    Held,
    /// Not newer than the last accepted reading, or not a number.
    Ignored,
}

/// A reading waiting for confirmation: a drop of 3+ points, a moved reset
/// time, or both.
#[derive(Clone, Copy, Debug)]
struct Hold {
    reading: Reading,
    drop: bool,
    moved: bool,
}

fn same_reset(a: &Reading, b: &Reading) -> bool {
    (a.resets_at_ms - b.resets_at_ms).abs() <= RESET_JITTER_MS
}

/// In-memory state of one window: accepted readings, the pending hold and the
/// hysteresis flag (§15.2, §6.2 step 9).
#[derive(Debug)]
pub struct WindowTracker {
    window_ms: i64,
    accepted: VecDeque<Accepted>,
    segment: u32,
    hold: Option<Hold>,
    previous_hit: bool,
}

impl WindowTracker {
    pub fn new(window_ms: i64) -> Self {
        Self {
            window_ms: window_ms.clamp(1, 366 * DAY_MS),
            accepted: VecDeque::new(),
            segment: 0,
            hold: None,
            previous_hit: false,
        }
    }

    pub fn class(&self) -> WindowClass {
        WindowClass::of(self.window_ms)
    }

    pub fn latest(&self) -> Option<Reading> {
        self.accepted.back().map(|a| a.reading)
    }

    /// The reading waiting for confirmation, if any.
    pub fn held(&self) -> Option<Reading> {
        self.hold.map(|hold| hold.reading)
    }

    /// The first accepted reading of the current segment.
    pub fn segment_start(&self) -> Option<Reading> {
        self.accepted
            .iter()
            .find(|a| a.segment == self.segment)
            .map(|a| a.reading)
    }

    #[cfg(test)]
    pub fn accepted(&self) -> impl Iterator<Item = &Accepted> {
        self.accepted.iter()
    }

    /// A reading another worker already accepted: a drop or a moved reset
    /// starts a new segment at once. False when not newer than the last.
    pub fn accept_published(&mut self, reading: Reading) -> bool {
        if !reading.used.is_finite()
            || reading.used < 0.0
            || !is_timestamp(reading.t_ms)
            || !is_timestamp(reading.resets_at_ms)
        {
            return false;
        }
        self.hold = None;
        match self.latest() {
            Some(last) if reading.t_ms <= last.t_ms => false,
            Some(last)
                if reading.t_ms - last.t_ms <= self.window_ms
                    && same_reset(&reading, &last)
                    && reading.used > last.used - DROP_POINTS + EPSILON =>
            {
                self.push(reading);
                true
            }
            _ => {
                self.start_segment(reading);
                true
            }
        }
    }

    /// Applies the confirmation rules of §15.2 to a new reading.
    pub fn observe(&mut self, reading: Reading, now_ms: i64) -> Observed {
        if !reading.used.is_finite()
            || reading.used < 0.0
            || !is_timestamp(reading.t_ms)
            || !is_timestamp(reading.resets_at_ms)
        {
            return Observed::Ignored;
        }
        let Some(last) = self.latest() else {
            self.start_segment(reading);
            return Observed::Accepted { new_segment: true };
        };
        // Older than what was already applied or held: out of order.
        if reading.t_ms <= last.t_ms || self.hold.is_some_and(|h| reading.t_ms <= h.reading.t_ms) {
            return Observed::Ignored;
        }
        if reading.t_ms - last.t_ms > self.window_ms {
            self.hold = None;
            self.start_segment(reading);
            return Observed::Accepted { new_segment: true };
        }
        let moved = !same_reset(&reading, &last);
        let drop = reading.used <= last.used - DROP_POINTS + EPSILON;
        if moved && now_ms >= last.resets_at_ms {
            // The old window is over: a held reading of the new one starts it.
            let held = self
                .hold
                .take()
                .filter(|hold| hold.moved && same_reset(&hold.reading, &reading));
            match held {
                Some(hold) => {
                    self.start_segment(hold.reading);
                    self.push_after(reading, hold.reading);
                }
                None => self.start_segment(reading),
            }
            return Observed::Accepted { new_segment: true };
        }
        if !moved && !drop {
            self.hold = None;
            // A drop of less than 3 points is noise: keep the last value.
            self.push_after(reading, last);
            return Observed::Accepted { new_segment: false };
        }
        let matching = self.hold.filter(|hold| {
            (drop && hold.drop) || (moved && hold.moved && same_reset(&hold.reading, &reading))
        });
        match matching {
            Some(hold) if reading.t_ms - hold.reading.t_ms >= CONFIRM_AFTER_MS => {
                self.hold = None;
                self.start_segment(hold.reading);
                self.push_after(reading, hold.reading);
                Observed::Accepted { new_segment: true }
            }
            Some(_) => Observed::Held,
            None => {
                self.hold = Some(Hold {
                    reading,
                    drop,
                    moved,
                });
                Observed::Held
            }
        }
    }

    /// Pushes `reading` after `previous` in the same segment, keeping the
    /// previous value when the reading is under 3 points below it.
    fn push_after(&mut self, reading: Reading, previous: Reading) {
        let noise =
            reading.used < previous.used && reading.used > previous.used - DROP_POINTS + EPSILON;
        let used = if noise { previous.used } else { reading.used };
        self.push(Reading { used, ..reading });
    }

    fn start_segment(&mut self, reading: Reading) {
        if !self.accepted.is_empty() {
            self.segment = self.segment.wrapping_add(1);
        }
        self.previous_hit = false;
        self.push(reading);
    }

    fn push(&mut self, reading: Reading) {
        self.accepted.push_back(Accepted {
            reading,
            segment: self.segment,
        });
        let bucket = self.class().bucket_ms();
        let horizon = self.window_ms.max(SPARK_MAX_BUCKETS as i64 * bucket) + bucket;
        if self.accepted.len() > MAX_TRACKED_READINGS {
            self.thin(reading.t_ms, bucket);
        }
        while self.accepted.len() > MAX_TRACKED_READINGS
            || self
                .accepted
                .front()
                .is_some_and(|first| first.reading.t_ms < reading.t_ms - horizon)
        {
            self.accepted.pop_front();
        }
    }

    /// Keeps every reading of the last day and the last reading per segment
    /// and sparkline bucket before that.
    fn thin(&mut self, latest_ms: i64, bucket_ms: i64) {
        let keep_all_after = latest_ms - DAY_MS;
        let mut kept: VecDeque<Accepted> = VecDeque::with_capacity(self.accepted.len());
        for item in self.accepted.drain(..) {
            let old = item.reading.t_ms < keep_all_after;
            match kept.back_mut() {
                Some(last)
                    if old
                        && last.segment == item.segment
                        && last.reading.t_ms.div_euclid(bucket_ms)
                            == item.reading.t_ms.div_euclid(bucket_ms) =>
                {
                    *last = item;
                }
                _ => kept.push_back(item),
            }
        }
        self.accepted = kept;
    }

    /// Forecast for the current segment; updates the hysteresis flag.
    pub fn forecast(
        &mut self,
        clock: &ForecastClock<'_>,
        surge_per_minute: bool,
    ) -> WindowForecast {
        let segment: Vec<Reading> = self
            .accepted
            .iter()
            .filter(|a| a.segment == self.segment)
            .map(|a| a.reading)
            .collect();
        let last_accepted: Vec<Reading> = self
            .accepted
            .iter()
            .rev()
            .take(3)
            .rev()
            .map(|a| a.reading)
            .collect();
        let result = forecast(
            &ForecastInput {
                segment: &segment,
                last_accepted: &last_accepted,
                window_ms: self.window_ms,
                previous_hit: self.previous_hit,
                surge_per_minute,
            },
            clock,
        );
        self.previous_hit = result.is_hit();
        result
    }

    pub fn sparkline(&self, now_ms: i64, carry: SparkCarry) -> Vec<Option<u8>> {
        let readings: Vec<Accepted> = self.accepted.iter().copied().collect();
        sparkline(&readings, self.class().bucket_ms(), now_ms, carry)
    }
}

#[cfg(test)]
mod tests;
