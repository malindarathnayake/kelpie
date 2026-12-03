//! Worked examples E1–E11 (spec 0.3.1 §6.3, recomputed for §15) and rule
//! boundaries. Expected values were computed independently of this module.

use super::*;
use crate::protocol::account_usage::{CollectingReason, UsageForecast};

const UTC: FixedZone = FixedZone(0);

fn at(day: u8, hour: u8, minute: u8, second: u8) -> i64 {
    at_month(time::Month::December, day, hour, minute, second)
}

fn at_month(month: time::Month, day: u8, hour: u8, minute: u8, second: u8) -> i64 {
    let date = time::Date::from_calendar_date(2026, month, day).unwrap();
    let clock = time::Time::from_hms(hour, minute, second).unwrap();
    time::PrimitiveDateTime::new(date, clock)
        .assume_utc()
        .unix_timestamp()
        * 1000
}

fn reading(t_ms: i64, used: f64, resets_at_ms: i64) -> Reading {
    Reading {
        t_ms,
        used,
        resets_at_ms,
    }
}

fn run(segment: &[Reading], window_ms: i64, now_ms: i64, previous_hit: bool) -> WindowForecast {
    forecast(
        &ForecastInput {
            segment,
            last_accepted: segment,
            window_ms,
            previous_hit,
            surge_per_minute: false,
        },
        &ForecastClock {
            now_ms,
            stale_after_ms: None,
            zone: &UTC,
        },
    )
}

const FIVE_HOURS: i64 = 5 * HOUR_MS;
const WEEK: i64 = 7 * DAY_MS;

fn hit_parts(result: &WindowForecast) -> (u64, u64) {
    match result.forecast {
        UsageForecast::Hit { at_ms, early_ms } => (at_ms, early_ms),
        other => panic!("expected a hit, got {other:?}"),
    }
}

#[test]
fn usage_forecast_e1_session_hit_rounds_to_the_reset() {
    let reset = at(3, 15, 0, 0);
    let segment = [
        reading(at(3, 12, 40, 0), 40.0, reset),
        reading(at(3, 13, 40, 0), 70.0, reset),
    ];
    let result = run(&segment, FIVE_HOURS, at(3, 13, 40, 0), false);
    let (at_ms, early_ms) = hit_parts(&result);
    // T_hit 14:53:20 rounds to 15:00, which is R.
    assert_eq!(at_ms as i64, reset);
    assert_eq!(early_ms, 400_000);
    assert_eq!(result.hit_at_ms, Some(at(3, 14, 53, 20)));
}

#[test]
fn usage_forecast_e2_weekly_hit_uses_usable_hours() {
    let reset = at(7, 0, 0, 0);
    let segment = [
        reading(at(2, 0, 0, 0), 50.0, reset),
        reading(at(3, 0, 0, 0), 60.0, reset),
    ];
    let result = run(&segment, WEEK, at(3, 0, 0, 0), false);
    let (at_ms, early_ms) = hit_parts(&result);
    // T_hit Sat 12:34:17.143 → Sat 12:30.
    assert_eq!(at_ms as i64, at(5, 12, 30, 0));
    assert_eq!(early_ms, 127_542_857);
    assert_eq!(result.even_diff, Some(17));
    assert_eq!(result.budget_per_day, Some(10.0));
    assert!(!result.first_day);
}

#[test]
fn usage_forecast_e3_weekly_on_pace() {
    let reset = at(7, 0, 0, 0);
    let segment = [
        reading(at(2, 0, 0, 0), 26.0, reset),
        reading(at(3, 0, 0, 0), 30.0, reset),
    ];
    let result = run(&segment, WEEK, at(3, 0, 0, 0), false);
    assert_eq!(
        result.forecast,
        UsageForecast::OnPace {
            percent_at_reset: 64
        }
    );
    assert_eq!(result.even_diff, Some(-13));
    assert_eq!(result.budget_per_day, Some(17.0));
}

#[test]
fn usage_forecast_e4_weekly_below_one_percent_is_early() {
    let start = at_month(time::Month::November, 30, 0, 0, 0);
    let reset = start + WEEK;
    let segment = [
        reading(start + 9 * HOUR_MS, 0.5, reset),
        reading(start + 10 * HOUR_MS, 0.99, reset),
    ];
    let result = run(&segment, WEEK, start + 10 * HOUR_MS, false);
    assert_eq!(
        result.forecast,
        UsageForecast::Collecting {
            reason: CollectingReason::EarlyWindow
        }
    );
    assert!(result.first_day);
}

#[test]
fn usage_forecast_e5_agy_single_sample_override_is_red_hit() {
    let reset = at(2, 2, 58, 38);
    let t = at(1, 23, 5, 38);
    let used = (1.0 - 0.19224) * 100.0;
    let result = run(&[reading(t, used, reset)], FIVE_HOURS, t, false);
    let (at_ms, early_ms) = hit_parts(&result);
    assert_eq!(at_ms as i64, at(1, 23, 30, 0));
    assert!((early_ms as i64 - 13_023_274).abs() <= 1, "{early_ms}");
    assert!(early_ms as f64 / FIVE_HOURS as f64 >= 0.20);

    // The weekly bucket from the same capture has one sample below 35%.
    let weekly_reset = t + WEEK - (6 * HOUR_MS + 6 * MINUTE_MS);
    let weekly = run(&[reading(t, 26.58, weekly_reset)], WEEK, t, false);
    assert_eq!(
        weekly.forecast,
        UsageForecast::Collecting {
            reason: CollectingReason::FewSamples
        }
    );
}

#[test]
fn usage_forecast_e6_hysteresis_holds_a_hit_down_to_95() {
    // One sample, override gate: rho = u / 2 h, u_R = 2.5 u.
    let reset = at(3, 15, 0, 0);
    let t = at(3, 12, 0, 0);
    let entered = run(&[reading(t, 40.4, reset)], FIVE_HOURS, t, false);
    assert!(entered.is_hit());

    let held = run(&[reading(t, 38.8, reset)], FIVE_HOURS, t, true);
    assert_eq!(hit_parts(&held), (reset as u64, 0));

    let not_held = run(&[reading(t, 38.8, reset)], FIVE_HOURS, t, false);
    assert_eq!(
        not_held.forecast,
        UsageForecast::OnPace {
            percent_at_reset: 97
        }
    );

    let released = run(&[reading(t, 37.6, reset)], FIVE_HOURS, t, true);
    assert_eq!(
        released.forecast,
        UsageForecast::OnPace {
            percent_at_reset: 94
        }
    );
}

#[test]
fn usage_forecast_e7_expired_window_has_no_forecast() {
    let reset = at(3, 15, 0, 0);
    let result = run(
        &[reading(at(3, 14, 0, 0), 88.0, reset)],
        FIVE_HOURS,
        reset + 1000,
        false,
    );
    assert_eq!(result, WindowForecast::default());
}

#[test]
fn usage_forecast_e8_surge_runs_out_before_the_reset() {
    let reset = at(3, 17, 0, 0);
    let segment = [
        reading(at(3, 12, 30, 0), 20.0, reset),
        reading(at(3, 13, 10, 0), 22.0, reset),
        reading(at(3, 13, 30, 0), 40.0, reset),
    ];
    let result = run(&segment, FIVE_HOURS, at(3, 13, 30, 0), false);
    let surge = result.surge.expect("surge");
    assert_eq!(surge.per_hour, 54.0);
    // 14:36:40 rounds to 14:30.
    assert_eq!(surge.at_ms as i64, at(3, 14, 30, 0));
}

#[test]
fn usage_forecast_surge_needs_a_two_point_rise_and_an_old_enough_base() {
    let reset = at(3, 17, 0, 0);
    let t = at(3, 13, 30, 0);
    // Base only 19 minutes old.
    let young = [
        reading(t - 19 * MINUTE_MS, 20.0, reset),
        reading(t, 40.0, reset),
    ];
    assert_eq!(run(&young, FIVE_HOURS, t, false).surge, None);
    // Rise below 2 points.
    let flat = [
        reading(t - 30 * MINUTE_MS, 39.0, reset),
        reading(t, 40.9, reset),
    ];
    assert_eq!(run(&flat, FIVE_HOURS, t, false).surge, None);
    // Runs out after the reset.
    let late = [
        reading(t - 60 * MINUTE_MS, 30.0, at(3, 14, 0, 0)),
        reading(t, 40.0, at(3, 14, 0, 0)),
    ];
    assert_eq!(run(&late, FIVE_HOURS, t, false).surge, None);
    // Runs out 7.5 h after the reading: shown up to 6 h after it, not later.
    let reset = at(5, 0, 0, 0);
    let segment = [
        reading(t - 30 * MINUTE_MS, 68.0, reset),
        reading(t, 70.0, reset),
    ];
    let surge_at = |now: i64| {
        forecast(
            &ForecastInput {
                segment: &segment,
                last_accepted: &segment,
                window_ms: WEEK,
                previous_hit: false,
                surge_per_minute: false,
            },
            &ForecastClock {
                now_ms: now,
                stale_after_ms: None,
                zone: &UTC,
            },
        )
        .surge
    };
    assert_eq!(surge_at(t + 6 * HOUR_MS).map(|s| s.per_hour), Some(4.0));
    assert_eq!(surge_at(t + 6 * HOUR_MS + 1), None);
}

#[test]
fn usage_forecast_e9_daily_budget_rounds_down_and_needs_a_usable_day() {
    let reset = at(7, 0, 0, 0);
    let t = at(3, 0, 0, 0);
    let segment = [reading(t - DAY_MS, 94.0, reset), reading(t, 95.0, reset)];
    // 5 · 16 / 64 = 1.25 → 1.2.
    assert_eq!(run(&segment, WEEK, t, false).budget_per_day, Some(1.2));
    // Sunday 10:00: 14 usable hours left.
    let sunday = at(6, 10, 0, 0);
    let late = [
        reading(sunday - DAY_MS, 50.0, reset),
        reading(sunday, 51.0, reset),
    ];
    assert_eq!(run(&late, WEEK, sunday, false).budget_per_day, None);
    // Session windows never carry a budget.
    let session = [
        reading(t - HOUR_MS, 10.0, t + HOUR_MS),
        reading(t, 20.0, t + HOUR_MS),
    ];
    assert_eq!(run(&session, FIVE_HOURS, t, false).budget_per_day, None);
}

#[test]
fn usage_forecast_e11_first_day_counts_as_a_whole_day() {
    let start = at_month(time::Month::November, 30, 0, 0, 0);
    let reset = start + WEEK;
    let segment = [
        reading(start + 9 * HOUR_MS, 6.0, reset),
        reading(start + 10 * HOUR_MS, 8.0, reset),
    ];
    let result = run(&segment, WEEK, start + 10 * HOUR_MS, false);
    assert!(result.first_day);
    assert_eq!(
        result.forecast,
        UsageForecast::OnPace {
            percent_at_reset: 63
        }
    );
    assert_eq!(result.even_diff, Some(6));
}

#[test]
fn usage_forecast_session_gate_boundaries() {
    let reset = at(3, 15, 0, 0);
    let start = reset - FIVE_HOURS;
    let two = |t: i64, used: f64| [reading(t - MINUTE_MS, used, reset), reading(t, used, reset)];
    let early = UsageForecast::Collecting {
        reason: CollectingReason::EarlyWindow,
    };
    let t = start + 15 * MINUTE_MS;
    assert_ne!(run(&two(t, 5.0), FIVE_HOURS, t, false).forecast, early);
    assert_eq!(
        run(&two(t - 1000, 5.0), FIVE_HOURS, t - 1000, false).forecast,
        early
    );
    assert_eq!(run(&two(t, 4.99), FIVE_HOURS, t, false).forecast, early);

    // Override gate: one sample at u = 25 and e = 5 min.
    let t = start + 5 * MINUTE_MS;
    assert!(run(&[reading(t, 25.0, reset)], FIVE_HOURS, t, false).is_hit());
    assert_eq!(
        run(
            &[reading(t - 1000, 25.0, reset)],
            FIVE_HOURS,
            t - 1000,
            false
        )
        .forecast,
        early
    );
    assert_eq!(
        run(&[reading(t, 24.99, reset)], FIVE_HOURS, t, false).forecast,
        early
    );

    // Gate met with one sample and no override: few samples.
    let t = start + 20 * MINUTE_MS;
    assert_eq!(
        run(&[reading(t, 10.0, reset)], FIVE_HOURS, t, false).forecast,
        UsageForecast::Collecting {
            reason: CollectingReason::FewSamples
        }
    );
}

#[test]
fn usage_forecast_weekly_gate_boundaries() {
    let reset = at(7, 0, 0, 0);
    let t = at(3, 0, 0, 0);
    let two = |used: f64| [reading(t - DAY_MS, used, reset), reading(t, used, reset)];
    assert_ne!(
        run(&two(1.0), WEEK, t, false).forecast,
        UsageForecast::Collecting {
            reason: CollectingReason::EarlyWindow
        }
    );
    assert_eq!(
        run(&two(0.99), WEEK, t, false).forecast,
        UsageForecast::Collecting {
            reason: CollectingReason::EarlyWindow
        }
    );
    // Single-sample override needs u ≥ 35 and 6 clock hours.
    let six = reset - WEEK + 6 * HOUR_MS;
    assert_ne!(
        run(&[reading(six, 35.0, reset)], WEEK, six, false).forecast,
        UsageForecast::Collecting {
            reason: CollectingReason::FewSamples
        }
    );
    assert_eq!(
        run(&[reading(six - 1000, 35.0, reset)], WEEK, six - 1000, false).forecast,
        UsageForecast::Collecting {
            reason: CollectingReason::FewSamples
        }
    );
    assert!(matches!(
        run(&[reading(t, 35.0, reset)], WEEK, t, false).forecast,
        UsageForecast::OnPace { .. } | UsageForecast::Hit { .. }
    ));
    assert_eq!(
        run(&[reading(t, 34.99, reset)], WEEK, t, false).forecast,
        UsageForecast::Collecting {
            reason: CollectingReason::FewSamples
        }
    );
}

#[test]
fn usage_forecast_reached_stale_and_moving_reset() {
    let reset = at(3, 15, 0, 0);
    let t = at(3, 13, 0, 0);
    assert_eq!(
        run(&[reading(t, 100.0, reset)], FIVE_HOURS, t, false).forecast,
        UsageForecast::Reached
    );

    let segment = [reading(t - HOUR_MS, 40.0, reset), reading(t, 50.0, reset)];
    let stale = |now: i64| {
        forecast(
            &ForecastInput {
                segment: &segment,
                last_accepted: &segment,
                window_ms: FIVE_HOURS,
                previous_hit: false,
                surge_per_minute: false,
            },
            &ForecastClock {
                now_ms: now,
                stale_after_ms: Some(10 * MINUTE_MS),
                zone: &UTC,
            },
        )
        .forecast
    };
    let stale_forecast = UsageForecast::Collecting {
        reason: CollectingReason::Stale,
    };
    assert_ne!(stale(t + 10 * MINUTE_MS), stale_forecast);
    assert_eq!(stale(t + 10 * MINUTE_MS + 1), stale_forecast);

    let moving = [
        reading(t - 20 * MINUTE_MS, 40.0, reset - 10 * MINUTE_MS),
        reading(t - 10 * MINUTE_MS, 41.0, reset - 5 * MINUTE_MS),
        reading(t, 42.0, reset),
    ];
    let result = forecast(
        &ForecastInput {
            segment: &moving[2..],
            last_accepted: &moving,
            window_ms: FIVE_HOURS,
            previous_hit: false,
            surge_per_minute: false,
        },
        &ForecastClock {
            now_ms: t,
            stale_after_ms: None,
            zone: &UTC,
        },
    );
    assert_eq!(
        result.forecast,
        UsageForecast::Collecting {
            reason: CollectingReason::MovingReset
        }
    );
}

#[test]
fn usage_forecast_fable_is_capped_by_an_earlier_weekly_hit() {
    let fable_reset = at(8, 0, 0, 0);
    let wk = WindowForecast {
        forecast: UsageForecast::Hit {
            at_ms: at(5, 12, 30, 0) as u64,
            early_ms: 0,
        },
        hit_at_ms: Some(at(5, 12, 34, 17)),
        ..WindowForecast::default()
    };
    let mut fable = WindowForecast {
        forecast: UsageForecast::OnPace {
            percent_at_reset: 40,
        },
        ..WindowForecast::default()
    };
    assert!(apply_cap(&mut fable, fable_reset, &wk, &UTC));
    assert_eq!(
        hit_parts(&fable),
        (
            at(5, 12, 30, 0) as u64,
            (fable_reset - at(5, 12, 34, 17)) as u64
        )
    );

    // A Fable hit that comes first keeps its own time.
    let mut early_fable = WindowForecast {
        forecast: UsageForecast::Hit {
            at_ms: at(4, 10, 0, 0) as u64,
            early_ms: 1,
        },
        hit_at_ms: Some(at(4, 10, 0, 0)),
        ..WindowForecast::default()
    };
    assert!(!apply_cap(&mut early_fable, fable_reset, &wk, &UTC));
    // A weekly run-out after the Fable reset changes nothing.
    let mut short = WindowForecast {
        forecast: UsageForecast::OnPace {
            percent_at_reset: 10,
        },
        ..WindowForecast::default()
    };
    assert!(!apply_cap(&mut short, at(5, 0, 0, 0), &wk, &UTC));
}

#[test]
fn usage_forecast_usable_time_follows_local_dates() {
    // UTC+5:30: usable 08:00–24:00 local is 02:30–18:30 UTC.
    let zone = FixedZone(5 * HOUR_MS + 30 * MINUTE_MS);
    let day = at(3, 0, 0, 0);
    assert_eq!(usable_ms(&zone, day, day + DAY_MS), 16 * HOUR_MS);
    assert_eq!(usable_ms(&zone, day, day + 2 * HOUR_MS + 30 * MINUTE_MS), 0);
    assert_eq!(
        add_usable_ms(&zone, day, HOUR_MS, day + DAY_MS),
        Some(day + 3 * HOUR_MS + 30 * MINUTE_MS)
    );
    assert_eq!(add_usable_ms(&zone, day, 17 * HOUR_MS, day + DAY_MS), None);
    // A DST-like zone: offset +1 h from Dec 3 12:00 UTC.
    struct Shift(i64);
    impl LocalZone for Shift {
        fn offset_ms_at(&self, utc_ms: i64) -> i64 {
            if utc_ms >= self.0 {
                HOUR_MS
            } else {
                0
            }
        }
    }
    let zone = Shift(at(3, 12, 0, 0));
    // Dec 3 usable 08:00–23:00 UTC (local 08:00–24:00 after the shift): 15 h.
    assert_eq!(
        usable_ms(&zone, day, day + DAY_MS + 6 * HOUR_MS),
        15 * HOUR_MS
    );
}

#[test]
fn usage_forecast_run_out_rounds_to_the_nearest_half_hour() {
    let reset = at(4, 0, 0, 0);
    assert_eq!(
        round_run_out(&UTC, at(3, 21, 44, 59), reset),
        at(3, 21, 30, 0)
    );
    assert_eq!(
        round_run_out(&UTC, at(3, 21, 45, 0), reset),
        at(3, 22, 0, 0)
    );
    assert_eq!(
        round_run_out(&UTC, at(3, 23, 50, 0), at(3, 23, 55, 0)),
        at(3, 23, 55, 0)
    );
}

#[test]
fn usage_forecast_e10_drops_and_reset_blips_need_confirmation() {
    let reset = at(3, 15, 0, 0);
    let t0 = at(3, 12, 0, 0);
    let mut tracker = WindowTracker::new(FIVE_HOURS);
    assert_eq!(
        tracker.observe(reading(t0, 50.0, reset), t0),
        Observed::Accepted { new_segment: true }
    );
    // A 2-point drop is noise: the last value is kept.
    let t1 = t0 + 5 * MINUTE_MS;
    assert_eq!(
        tracker.observe(reading(t1, 48.0, reset), t1),
        Observed::Accepted { new_segment: false }
    );
    assert_eq!(tracker.latest().unwrap().used, 50.0);
    // A 3-point drop is held, and still held 9 minutes later.
    let t2 = t1 + 5 * MINUTE_MS;
    assert_eq!(
        tracker.observe(reading(t2, 47.0, reset), t2),
        Observed::Held
    );
    let t3 = t2 + 9 * MINUTE_MS;
    assert_eq!(
        tracker.observe(reading(t3, 10.0, reset), t3),
        Observed::Held
    );
    assert_eq!(tracker.latest().unwrap().t_ms, t1);
    // Confirmed 10 minutes after the held reading: new segment from the held one.
    let t4 = t2 + 10 * MINUTE_MS;
    assert_eq!(
        tracker.observe(reading(t4, 12.0, reset), t4),
        Observed::Accepted { new_segment: true }
    );
    let segment: Vec<f64> = tracker
        .accepted()
        .filter(|a| a.segment == 1)
        .map(|a| a.reading.used)
        .collect();
    assert_eq!(segment, vec![47.0, 12.0]);

    // A drop that recovers clears the hold.
    let mut tracker = WindowTracker::new(FIVE_HOURS);
    tracker.observe(reading(t0, 50.0, reset), t0);
    assert_eq!(
        tracker.observe(reading(t1, 40.0, reset), t1),
        Observed::Held
    );
    assert_eq!(
        tracker.observe(reading(t2, 51.0, reset), t2),
        Observed::Accepted { new_segment: false }
    );
    let t5 = t1 + 11 * MINUTE_MS;
    assert_eq!(
        tracker.observe(reading(t5, 40.0, reset), t5),
        Observed::Held
    );

    // A reset-time blip is held until a second reading 10 min later agrees.
    let mut tracker = WindowTracker::new(FIVE_HOURS);
    tracker.observe(reading(t0, 50.0, reset), t0);
    let moved = reset + HOUR_MS;
    assert_eq!(
        tracker.observe(reading(t1, 51.0, moved), t1),
        Observed::Held
    );
    assert_eq!(
        tracker.observe(reading(t2, 52.0, reset), t2),
        Observed::Accepted { new_segment: false }
    );
    let t6 = t1 + 10 * MINUTE_MS;
    assert_eq!(
        tracker.observe(reading(t6, 53.0, moved + 60_000), t6),
        Observed::Held
    );
    let t7 = t6 + 10 * MINUTE_MS;
    assert_eq!(
        tracker.observe(reading(t7, 54.0, moved), t7),
        Observed::Accepted { new_segment: true }
    );

    // Once the old reset has passed, a new reset time applies at once.
    let mut tracker = WindowTracker::new(FIVE_HOURS);
    tracker.observe(reading(t0, 50.0, reset), t0);
    let after = reset + MINUTE_MS;
    assert_eq!(
        tracker.observe(reading(after, 1.0, reset + FIVE_HOURS), after),
        Observed::Accepted { new_segment: true }
    );

    // Older or repeated readings are ignored.
    assert_eq!(
        tracker.observe(reading(after, 2.0, reset + FIVE_HOURS), after),
        Observed::Ignored
    );
    assert_eq!(
        tracker.observe(reading(after + 1, f64::NAN, reset), after),
        Observed::Ignored
    );
}

#[test]
fn usage_forecast_tracker_hysteresis_resets_on_a_new_segment() {
    let reset = at(3, 15, 0, 0);
    let t = at(3, 12, 0, 0);
    let clock = |now: i64| ForecastClock {
        now_ms: now,
        stale_after_ms: None,
        zone: &UTC,
    };
    let mut tracker = WindowTracker::new(FIVE_HOURS);
    tracker.observe(reading(t, 40.4, reset), t);
    assert!(tracker.forecast(&clock(t), false).is_hit());
    // A new window: the old hit does not hold a 97% projection.
    let next_reset = reset + FIVE_HOURS;
    let next = next_reset - 3 * HOUR_MS;
    assert_eq!(
        tracker.observe(reading(next, 38.8, next_reset), next),
        Observed::Accepted { new_segment: true }
    );
    assert_eq!(
        tracker.forecast(&clock(next), false).forecast,
        UsageForecast::OnPace {
            percent_at_reset: 97
        }
    );
}

fn accepted(t_ms: i64, used: f64, resets_at_ms: i64, segment: u32) -> Accepted {
    Accepted {
        reading: reading(t_ms, used, resets_at_ms),
        segment,
    }
}

#[test]
fn usage_forecast_sparkline_buckets_and_carry() {
    let bucket = 15 * MINUTE_MS;
    let now = at(3, 12, 0, 0);
    let current = now.div_euclid(bucket) * bucket;
    let far = now + DAY_MS;
    let readings = [
        accepted(current - 5 * bucket, 10.0, far, 0),
        accepted(current - 5 * bucket + MINUTE_MS, 12.4, far, 0),
        accepted(current - 3 * bucket, 20.0, far, 0),
        accepted(current - bucket, 30.6, far, 0),
    ];
    let spark = sparkline(&readings, bucket, now, SparkCarry::OneBucket);
    assert_eq!(spark.len(), SPARK_MAX_BUCKETS);
    let tail = &spark[SPARK_MAX_BUCKETS - 6..];
    assert_eq!(
        tail,
        &[Some(12), Some(12), Some(20), Some(20), Some(31), Some(31)]
    );

    // Two empty buckets: only the first is carried for Claude and agy.
    let gap = [accepted(current - 3 * bucket, 20.0, far, 0)];
    let spark = sparkline(&gap, bucket, now, SparkCarry::OneBucket);
    assert_eq!(
        &spark[SPARK_MAX_BUCKETS - 4..],
        &[Some(20), Some(20), None, None]
    );
    let spark = sparkline(&gap, bucket, now, SparkCarry::Unlimited);
    assert_eq!(
        &spark[SPARK_MAX_BUCKETS - 4..],
        &[Some(20), Some(20), Some(20), Some(20)]
    );

    // Never across a segment break, never past the reading's reset.
    let split = [
        accepted(current - 3 * bucket, 60.0, far, 0),
        accepted(current, 1.0, far, 1),
    ];
    let spark = sparkline(&split, bucket, now, SparkCarry::Unlimited);
    assert_eq!(
        &spark[SPARK_MAX_BUCKETS - 4..],
        &[Some(60), Some(60), Some(60), Some(1)]
    );
    let ends = [accepted(current - 3 * bucket, 60.0, current - bucket, 0)];
    let spark = sparkline(&ends, bucket, now, SparkCarry::Unlimited);
    assert_eq!(
        &spark[SPARK_MAX_BUCKETS - 4..],
        &[Some(60), Some(60), None, None]
    );

    // A reading before the first bucket seeds the carry.
    let seed = [accepted(current - 28 * bucket, 5.0, far, 0)];
    let spark = sparkline(&seed, bucket, now, SparkCarry::OneBucket);
    assert_eq!(spark[0], Some(5));
    assert_eq!(spark[1], None);
}

#[test]
fn usage_forecast_review_hold_and_confirm_cases() {
    let reset = at(3, 17, 0, 0);
    let t0 = at(3, 12, 0, 0);
    // A drop that also moves the reset is confirmed by a later drop alone.
    let mut tracker = WindowTracker::new(FIVE_HOURS);
    tracker.observe(reading(t0, 100.0, reset), t0);
    let t1 = t0 + 5 * MINUTE_MS;
    assert_eq!(
        tracker.observe(reading(t1, 20.0, reset + HOUR_MS), t1),
        Observed::Held
    );
    let t2 = t1 + 10 * MINUTE_MS;
    assert_eq!(
        tracker.observe(reading(t2, 21.0, reset), t2),
        Observed::Accepted { new_segment: true }
    );
    assert_eq!(tracker.latest().unwrap().used, 21.0);

    // Crossing the old reset keeps the held first reading of the new window.
    let old_reset = at(3, 12, 0, 0);
    let new_reset = at(3, 16, 0, 0);
    let mut tracker = WindowTracker::new(FIVE_HOURS);
    let a = at(3, 11, 45, 0);
    tracker.observe(reading(a, 50.0, old_reset), a);
    let b = at(3, 11, 50, 0);
    assert_eq!(
        tracker.observe(reading(b, 10.0, new_reset), b),
        Observed::Held
    );
    let c = at(3, 12, 0, 0);
    assert_eq!(
        tracker.observe(reading(c, 12.0, new_reset), c),
        Observed::Accepted { new_segment: true }
    );
    let segment: Vec<f64> = tracker
        .accepted()
        .filter(|x| x.segment == 1)
        .map(|x| x.reading.used)
        .collect();
    assert_eq!(segment, vec![10.0, 12.0]);

    // An event older than the hold does not clear it.
    let mut tracker = WindowTracker::new(FIVE_HOURS);
    tracker.observe(reading(t0, 50.0, reset), t0);
    assert_eq!(
        tracker.observe(reading(t0 + 10 * MINUTE_MS, 40.0, reset), t0),
        Observed::Held
    );
    assert_eq!(
        tracker.observe(reading(t0 + 5 * MINUTE_MS, 50.0, reset), t0),
        Observed::Ignored
    );
    assert_eq!(
        tracker.observe(reading(t0 + 20 * MINUTE_MS, 41.0, reset), t0),
        Observed::Accepted { new_segment: true }
    );

    // The noise rule applies after a confirmed reset move.
    let mut tracker = WindowTracker::new(FIVE_HOURS);
    tracker.observe(reading(t0, 60.0, reset), t0);
    let moved = reset + HOUR_MS;
    tracker.observe(reading(t0 + 5 * MINUTE_MS, 51.0, moved), t0);
    assert_eq!(
        tracker.observe(reading(t0 + 15 * MINUTE_MS, 49.0, moved), t0),
        Observed::Accepted { new_segment: true }
    );
    assert_eq!(tracker.latest().unwrap().used, 51.0);

    // A decimal drop of exactly 3 points is held.
    let mut tracker = WindowTracker::new(FIVE_HOURS);
    tracker.observe(reading(t0, 4.1, reset), t0);
    assert_eq!(
        tracker.observe(reading(t0 + MINUTE_MS, 1.1, reset), t0),
        Observed::Held
    );

    // Out-of-range timestamps are ignored.
    assert_eq!(
        tracker.observe(reading(i64::MAX, 1.0, reset), t0),
        Observed::Ignored
    );
}

#[test]
fn usage_forecast_review_exact_thresholds() {
    // Three-hour session, 35% at 63 minutes: projects exactly 100%.
    let start = at(3, 12, 0, 0);
    let three_hours = 3 * HOUR_MS;
    let t = start + 63 * MINUTE_MS;
    assert!(run(
        &[reading(t, 35.0, start + three_hours)],
        three_hours,
        t,
        false
    )
    .is_hit());
    // Five-hour session with a previous hit, 30.4% at 96 minutes: exactly 95%.
    let t = start + 96 * MINUTE_MS;
    assert!(run(&[reading(t, 30.4, start + FIVE_HOURS)], FIVE_HOURS, t, true).is_hit());
    // A 2-point rise from a decimal base is a surge.
    let reset = at(3, 23, 0, 0);
    let surge = [
        reading(at(3, 12, 0, 0), 62.1, reset),
        reading(at(3, 12, 20, 0), 64.1, reset),
    ];
    let result = run(&surge, FIVE_HOURS + 6 * HOUR_MS, at(3, 12, 20, 0), false);
    assert_eq!(result.surge.map(|s| s.at_ms as i64), Some(at(3, 18, 30, 0)));
    // 99.9% with 16 usable hours left is a 0.1% daily budget.
    assert_eq!(daily_budget(99.9, 16 * HOUR_MS), Some(0.1));
}

#[test]
fn usage_forecast_review_reached_keeps_pace_fields_and_moving_reset_needs_three() {
    let reset = at(7, 0, 0, 0) + WEEK;
    let monday = at(7, 10, 0, 0);
    let result = run(&[reading(monday, 100.0, reset)], WEEK, monday, false);
    assert_eq!(result.forecast, UsageForecast::Reached);
    assert!(result.first_day);
    assert_eq!(result.even_diff, Some(98));

    let t = at(3, 12, 0, 0);
    let two_resets = [
        reading(t - 12 * HOUR_MS, 40.0, at(3, 15, 0, 0)),
        reading(t - 6 * HOUR_MS, 40.0, at(3, 16, 0, 0)),
        reading(t, 40.0, at(3, 15, 0, 0)),
    ];
    let result = forecast(
        &ForecastInput {
            segment: &two_resets[2..],
            last_accepted: &two_resets,
            window_ms: FIVE_HOURS,
            previous_hit: false,
            surge_per_minute: false,
        },
        &ForecastClock {
            now_ms: t,
            stale_after_ms: None,
            zone: &UTC,
        },
    );
    assert!(result.is_hit());
}

/// A zone with one DST change at `at`: `before` then `after` (offsets in ms).
struct Change {
    at: i64,
    before: i64,
    after: i64,
}

impl LocalZone for Change {
    fn offset_ms_at(&self, utc_ms: i64) -> i64 {
        if utc_ms >= self.at {
            self.after
        } else {
            self.before
        }
    }
}

#[test]
fn usage_forecast_review_dst_gap_and_overlap() {
    // Santiago-like: at 04:00Z local midnight jumps to 01:00 (−4 h → −3 h).
    let gap = Change {
        at: at_month(time::Month::September, 6, 4, 0, 0),
        before: -4 * HOUR_MS,
        after: -3 * HOUR_MS,
    };
    let from = at_month(time::Month::September, 5, 12, 0, 0);
    let to = at_month(time::Month::September, 6, 4, 0, 0);
    assert_eq!(usable_ms(&gap, from, to), 16 * HOUR_MS);

    // New York-like fall back at 06:00Z (−4 h → −5 h): 06:31Z is the second
    // 01:31 local; the nearest half hour is 06:30Z.
    let overlap = Change {
        at: at_month(time::Month::November, 1, 6, 0, 0),
        before: -4 * HOUR_MS,
        after: -5 * HOUR_MS,
    };
    let eta = at_month(time::Month::November, 1, 6, 31, 0);
    assert_eq!(
        round_run_out(&overlap, eta, eta + DAY_MS),
        at_month(time::Month::November, 1, 6, 30, 0)
    );
}

#[test]
fn usage_forecast_review_helpers_and_extremes() {
    let day = at(3, 0, 0, 0);
    assert_eq!(
        add_usable_ms(&UTC, day + 2 * HOUR_MS, 0, day + 6 * HOUR_MS),
        Some(day + 2 * HOUR_MS)
    );
    assert_eq!(usable_ms(&UTC, day, day + 65 * DAY_MS), 65 * 16 * HOUR_MS);
    assert_eq!(
        run(&[reading(0, 50.0, i64::MIN)], FIVE_HOURS, 0, false),
        WindowForecast::default()
    );
    assert_eq!(
        round_run_out(&UTC, i64::MAX - 1, i64::MAX),
        9_223_372_036_854_000_000
    );
}

#[test]
fn usage_forecast_review_weekly_tracker_keeps_old_buckets() {
    let start = at_month(time::Month::November, 30, 0, 0, 0);
    let reset = start + WEEK;
    let mut tracker = WindowTracker::new(WEEK);
    let end = start + 6 * DAY_MS;
    let mut t = start;
    while t <= end {
        tracker.observe(reading(t, 20.0, reset), t);
        t += MINUTE_MS;
    }
    let spark = tracker.sparkline(end, SparkCarry::OneBucket);
    // 24 six-hour buckets from Monday 00:00 to Sunday 00:00 all hold 20%.
    assert!(
        spark[SPARK_MAX_BUCKETS - 25..]
            .iter()
            .all(|v| *v == Some(20)),
        "{spark:?}"
    );
}
