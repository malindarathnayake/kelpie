//! Fork: the account usage store and tab bar meter (spec 0.3.1 §7, §7.1).

use super::*;
use crate::client::shell::usage::build_meter;
use crate::config::UsageGlyphs;
use crate::protocol::account_usage::{
    UsageDocument, UsageForecast, UsageSource, UsageSourceAgent, UsageState, UsageStatus,
    UsageWindow, UsageWindowKind,
};
use crossterm::event::MouseEvent;

const MIN: u64 = 60_000;
const HOUR: u64 = 60 * MIN;
/// 2024-10-01 12:00 UTC.
const NOON: u64 = 19_997 * 24 * HOUR + 12 * HOUR;

fn at(hour: u64, minute: u64) -> u64 {
    NOON - 12 * HOUR + hour * HOUR + minute * MIN
}

fn window(id: &str, used: f64, forecast: UsageForecast, now: u64) -> UsageWindow {
    let (kind, secs) = if id == "wk" {
        (UsageWindowKind::Weekly, 7 * 86_400)
    } else {
        (UsageWindowKind::Session, 5 * 3_600)
    };
    UsageWindow {
        id: id.into(),
        label: id.into(),
        kind,
        window_secs: secs,
        used_percent: used,
        resets_at_ms: now + 3 * HOUR,
        observed_at_ms: now,
        forecast,
        capped_by: None,
        own_percent_at_reset: None,
        bucket_secs: 0,
        spark: Vec::new(),
        surge: None,
        budget_per_day: None,
        first_day: false,
        even_diff: None,
        panel_only: false,
    }
}

fn source(agent: UsageSourceAgent, status: UsageStatus, windows: Vec<UsageWindow>) -> UsageSource {
    UsageSource {
        agent,
        status,
        detail: None,
        scope: None,
        via: None,
        observed_at_ms: None,
        checked_at_ms: None,
        next_check_at_ms: None,
        stale_after_ms: Some(10 * MIN),
        inactive: false,
        windows,
    }
}

fn document(sources: Vec<UsageSource>) -> UsageDocument {
    UsageDocument {
        revision: 1,
        server_now_ms: NOON,
        state: UsageState::On,
        sources,
    }
}

fn hit(hour: u64, minute: u64, early_ms: u64) -> UsageForecast {
    UsageForecast::Hit {
        at_ms: at(hour, minute),
        early_ms,
    }
}

/// The mockup data of §7.1.
fn mockup(now: u64) -> UsageDocument {
    document(vec![
        source(
            UsageSourceAgent::Claude,
            UsageStatus::Ok,
            vec![
                window("5h", 62.0, hit(14, 20, 40 * MIN), now),
                window(
                    "wk",
                    41.0,
                    UsageForecast::OnPace {
                        percent_at_reset: 68,
                    },
                    now,
                ),
            ],
        ),
        source(
            UsageSourceAgent::Codex,
            UsageStatus::Ok,
            vec![
                window(
                    "5h",
                    31.0,
                    UsageForecast::OnPace {
                        percent_at_reset: 58,
                    },
                    now,
                ),
                window("wk", 18.0, UsageForecast::Unknown, now),
            ],
        ),
        source(
            UsageSourceAgent::Agy,
            UsageStatus::Ok,
            vec![
                window("5h", 81.0, hit(22, 40, 4 * HOUR), now),
                window("wk", 27.0, UsageForecast::Unknown, now),
            ],
        ),
    ])
}

fn tiers(document: &UsageDocument, glyphs: UsageGlyphs) -> Vec<String> {
    build_meter(document, NOON, 0, glyphs, &Palette::catppuccin())
        .map(|meter| meter.tiers.iter().map(|tier| tier.text()).collect())
        .unwrap_or_default()
}

#[test]
fn usage_meter_tiers_match_the_spec_examples() {
    let meter = build_meter(
        &mockup(NOON),
        NOON,
        0,
        UsageGlyphs::Unicode,
        &Palette::catppuccin(),
    )
    .unwrap();
    let text: Vec<String> = meter.tiers.iter().map(|tier| tier.text()).collect();
    assert_eq!(
        text,
        vec![
            "✻ 5h 62% ↗14:20  wk 41%  │  ⌬ 5h 31% →58%  wk 18%  │  ↥ 5h 81% ↗22:40  wk 27%",
            "✻ 5h 62% ↗14:20 │ ⌬ 5h 31% →58% │ ↥ 5h 81% ↗22:40",
            "✻62%↗ ⌬31% ↥81%↗",
            "↥81%↗ +2",
        ]
    );
    let widths: Vec<u16> = meter.tiers.iter().map(|tier| tier.width).collect();
    assert_eq!(widths, vec![77, 49, 16, 8]);
    assert_eq!(meter.fit(48).map(|tier| tier.width), Some(16));
    assert_eq!(meter.fit(7), None);
    assert_eq!(
        tiers(&mockup(NOON), UsageGlyphs::Ascii)[1],
        "* 5h 62% >14:20 │ x 5h 31% =58% │ ^ 5h 81% >22:40"
    );
}

#[test]
fn usage_meter_state_forms() {
    let one = |source| tiers(&document(vec![source]), UsageGlyphs::Unicode);
    // Stale: the reading is older than stale_after.
    let mut stale = window("5h", 62.0, hit(14, 20, 40 * MIN), NOON - 20 * MIN);
    stale.resets_at_ms = NOON + HOUR;
    assert_eq!(
        one(source(
            UsageSourceAgent::Claude,
            UsageStatus::Ok,
            vec![stale]
        ))[0],
        "✻ 5h ~62%"
    );
    // Reached.
    let mut reached = window("5h", 100.0, UsageForecast::Reached, NOON);
    reached.resets_at_ms = at(15, 0);
    assert_eq!(
        one(source(
            UsageSourceAgent::Claude,
            UsageStatus::Ok,
            vec![reached]
        )),
        vec!["✻ 5h 100% !15:00", "✻ 5h 100% !15:00", "✻100%!", "✻100%!"]
    );
    // Every window past its reset.
    let mut expired = window("5h", 40.0, UsageForecast::Unknown, NOON - 4 * HOUR);
    expired.resets_at_ms = NOON - HOUR;
    assert_eq!(
        one(source(
            UsageSourceAgent::Claude,
            UsageStatus::Ok,
            vec![expired]
        )),
        vec!["✻ 5h --", "✻ --", "✻--", "✻--"]
    );
    let status = |agent, status| one(source(agent, status, Vec::new()));
    assert_eq!(
        status(UsageSourceAgent::Claude, UsageStatus::Checking),
        vec!["✻ ...", "✻ ..."]
    );
    assert_eq!(
        status(UsageSourceAgent::Claude, UsageStatus::NotSignedIn),
        vec!["✻ sign in"]
    );
    assert_eq!(
        status(UsageSourceAgent::Codex, UsageStatus::NoSessions),
        vec!["⌬ no sessions"]
    );
    assert_eq!(
        status(UsageSourceAgent::Claude, UsageStatus::LoginExpired),
        vec!["✻ login?", "✻ login?"]
    );
    assert_eq!(
        status(UsageSourceAgent::Agy, UsageStatus::SpentTokens),
        vec!["↥ off!", "↥ off!"]
    );
    assert_eq!(
        status(UsageSourceAgent::Claude, UsageStatus::Offline),
        vec!["✻ ?", "✻ ?"]
    );
    assert!(status(UsageSourceAgent::Agy, UsageStatus::NotInstalled).is_empty());
    let off = UsageDocument {
        state: UsageState::Off,
        ..mockup(NOON)
    };
    assert!(tiers(&off, UsageGlyphs::Unicode).is_empty());
}

#[test]
fn usage_meter_percent_colours_follow_the_owner_levels() {
    let palette = Palette::catppuccin();
    let colour = |used: f64| {
        let doc = document(vec![source(
            UsageSourceAgent::Claude,
            UsageStatus::Ok,
            vec![window("5h", used, UsageForecast::Unknown, NOON)],
        )]);
        let meter = build_meter(&doc, NOON, 0, UsageGlyphs::Unicode, &palette).unwrap();
        let (_, style) = meter.tiers[0]
            .spans
            .iter()
            .find(|(text, _)| text.ends_with('%'))
            .cloned()
            .unwrap();
        (style.fg, style.add_modifier.contains(Modifier::BOLD))
    };
    assert_eq!(colour(55.0), (Some(palette.text), false));
    assert_eq!(colour(69.0), (Some(palette.text), false));
    assert_eq!(colour(70.0), (Some(palette.peach), false));
    assert_eq!(colour(89.0), (Some(palette.peach), false));
    assert_eq!(colour(90.0), (Some(palette.red), true));
}

fn usage_state(supported: bool) -> ClientShellState {
    let mut config = ClientShellConfig::from_config(&Config::default());
    config.hide_tab_bar_when_single_tab = true;
    let mut state = ClientShellState::new(config);
    state.set_snapshot(Box::new(snapshot()));
    state.set_pane_surface(surface());
    state.set_endpoint_account_usage_supported(&ClientEndpointId::Local, supported);
    state
}

pub(super) fn live_document() -> UsageDocument {
    let now = crate::supervisor::now_ms();
    UsageDocument {
        server_now_ms: now,
        ..document(vec![source(
            UsageSourceAgent::Claude,
            UsageStatus::Ok,
            vec![window("5h", 62.0, UsageForecast::Unknown, now)],
        )])
    }
}

#[test]
fn usage_meter_renders_in_the_tab_bar_and_opens_settings() {
    let mut state = usage_state(true);
    // One tab and hide_tab_bar_when_single_tab: no bar until usage is on.
    let before = state.compose(120, 30).unwrap();
    assert!(!frame_rows(&before).join("\n").contains("5h 62%"));
    assert!(state.receive_account_usage(&ClientEndpointId::Local, live_document()));
    let frame = state.compose(120, 30).unwrap();
    let text = frame_rows(&frame).join("\n");
    assert!(text.contains("✻ 5h 62%"), "{text}");
    let meter = state.hits.usage_meter;
    assert!(!meter.is_empty());

    state.handle_raw_events(vec![crate::raw_input::RawInputEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: meter.x,
        row: meter.y,
        modifiers: KeyModifiers::empty(),
    })]);
    assert!(matches!(
        state.overlay,
        Some(ClientShellOverlay::Settings(_))
    ));

    // No meter at 64 columns or fewer.
    let mut narrow = usage_state(true);
    narrow.config.mobile_width_threshold = 0;
    narrow.receive_account_usage(&ClientEndpointId::Local, live_document());
    let text = frame_rows(&narrow.compose(64, 30).unwrap()).join("\n");
    assert!(!text.contains("5h 62%"), "{text}");
    assert!(narrow.hits.usage_meter.is_empty());
}

#[test]
fn usage_meter_ignores_a_server_without_the_capability() {
    let mut state = usage_state(false);
    assert!(!state.receive_account_usage(&ClientEndpointId::Local, live_document()));
    let text = frame_rows(&state.compose(120, 30).unwrap()).join("\n");
    assert!(!text.contains("5h 62%"));
    assert!(state.hits.usage_meter.is_empty());
}

// ---- U10: sidebar `agents | usage` tabs (§7.2) ----

use crate::client::shell::usage_sidebar::{age, build_sidebar, duration, SidebarBottomTab};

fn sidebar_lines(document: &UsageDocument, width: u16) -> Vec<String> {
    build_sidebar(
        document,
        width,
        NOON,
        0,
        UsageGlyphs::Unicode,
        &Palette::catppuccin(),
    )
    .unwrap()
    .items
    .iter()
    .flat_map(|item| item.iter().map(|line| line.text()))
    .collect()
}

#[test]
fn usage_sidebar_blocks_match_the_owner_mockup() {
    // The owner's 2026-12-03 screenshot data at 26 columns (24 usable).
    let mut codex_wk = window(
        "wk",
        9.0,
        UsageForecast::Collecting {
            reason: crate::protocol::account_usage::CollectingReason::FewSamples,
        },
        NOON - HOUR,
    );
    codex_wk.resets_at_ms = NOON + 2 * 24 * HOUR;
    let codex = UsageSource {
        observed_at_ms: Some(NOON - HOUR),
        stale_after_ms: None,
        ..source(UsageSourceAgent::Codex, UsageStatus::Ok, vec![codex_wk])
    };
    let claude = UsageSource {
        next_check_at_ms: Some(at(18, 24)),
        ..source(
            UsageSourceAgent::Claude,
            UsageStatus::RateLimited,
            Vec::new(),
        )
    };
    let agy = UsageSource {
        scope: Some("Gemini Models".into()),
        ..source(
            UsageSourceAgent::Agy,
            UsageStatus::Ok,
            vec![
                window("wk", 99.0, hit(18, 0, 115 * HOUR), NOON),
                window(
                    "5h",
                    56.0,
                    UsageForecast::OnPace {
                        percent_at_reset: 86,
                    },
                    NOON,
                ),
            ],
        )
    };
    let doc = document(vec![claude, codex, agy]);
    let lines = sidebar_lines(&doc, 24);
    assert_eq!(
        lines,
        [
            "✻ Claude           never",
            "  check paused",
            "  next check 18:24",
            "",
            "⌬ Codex           1h ago",
            "  wk █─────────────   9%",
            &lines[6],
            "",
            "↥ agy  Gemini Models now",
            "  5h ████████──────  56%",
            "  86% at reset",
            "  wk █████████████─  99%",
            "  hits 18:00, 4.8d early",
        ]
    );
    assert!(lines[6].starts_with("  collecting, resets "), "{lines:?}");
    // 20 usable columns: shorter bars and forecasts.
    let narrow = sidebar_lines(&doc, 20);
    assert!(
        narrow.contains(&"  wk █████████─  99%".to_string()),
        "{narrow:?}"
    );
    assert!(narrow.contains(&"  hits 18:00".to_string()), "{narrow:?}");
    // Wide: the status fits on one line.
    let wide = sidebar_lines(&doc, 28);
    assert!(
        wide.contains(&"  check paused · next 18:24".to_string()),
        "{wide:?}"
    );
}

#[test]
fn usage_sidebar_states_and_messages() {
    let mut expired = window("5h", 40.0, UsageForecast::Unknown, NOON - 4 * HOUR);
    expired.resets_at_ms = at(11, 0);
    let mut stale = window("wk", 41.0, UsageForecast::Unknown, NOON - 30 * MIN);
    stale.resets_at_ms = NOON + 50 * HOUR;
    let doc = document(vec![
        source(
            UsageSourceAgent::Claude,
            UsageStatus::Ok,
            vec![expired, stale],
        ),
        source(UsageSourceAgent::Codex, UsageStatus::NoSessions, Vec::new()),
        source(UsageSourceAgent::Agy, UsageStatus::SpentTokens, Vec::new()),
    ]);
    assert_eq!(
        sidebar_lines(&doc, 24),
        [
            "✻ Claude         30m ago",
            "  5h ──────────────   --",
            "  awaiting reading",
            "  wk ██████──────── ~41%",
            "  stale 30m ago",
            "",
            "⌬ Codex            never",
            "  no Codex sessions",
            "",
            "↥ agy              never",
            "  spent tokens; off",
        ]
    );
    assert_eq!(duration(40 * MIN), "40m");
    assert_eq!(duration(4 * HOUR + 5 * MIN), "4h5m");
    assert_eq!(duration(12 * HOUR), "12h");
    assert_eq!(duration(36 * HOUR), "1.5d");
    assert_eq!(age(30_000), "now");
    assert_eq!(age(3 * HOUR), "3h ago");
}

#[test]
fn usage_sidebar_off_keeps_todays_header_and_on_shows_tabs() {
    // Off (or an older server): the agents header renders exactly as before.
    let mut plain = usage_state(false);
    let mut off = usage_state(true);
    off.receive_account_usage(
        &ClientEndpointId::Local,
        UsageDocument {
            state: UsageState::Off,
            ..live_document()
        },
    );
    let plain_text = frame_rows(&plain.compose(120, 40).unwrap()).join("\n");
    let off_text = frame_rows(&off.compose(120, 40).unwrap()).join("\n");
    assert_eq!(plain_text, off_text);
    assert!(!plain_text.contains("agents │ usage"));

    let mut state = usage_state(true);
    state.receive_account_usage(&ClientEndpointId::Local, live_document());
    let text = frame_rows(&state.compose(120, 40).unwrap()).join("\n");
    assert!(text.contains("agents │ usage"), "{text}");
    let tab = state.hits.sidebar_tab_usage;
    assert!(!tab.is_empty());
    state.handle_raw_events(vec![crate::raw_input::RawInputEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: tab.x,
        row: tab.y,
        modifiers: KeyModifiers::empty(),
    })]);
    assert_eq!(state.sidebar_bottom_tab, SidebarBottomTab::Usage);
    let text = frame_rows(&state.compose(120, 40).unwrap()).join("\n");
    assert!(text.contains("✻ Claude"), "{text}");
}

#[test]
fn usage_meter_review_fable_stale_and_status_rules() {
    let one = |sources| tiers(&document(sources), UsageGlyphs::Unicode);
    // Fable binding on its own projection is shown.
    let fable = UsageWindow {
        label: "fable".into(),
        ..window("fable", 82.0, hit(18, 0, 20 * HOUR), NOON)
    };
    let shown = one(vec![source(
        UsageSourceAgent::Claude,
        UsageStatus::Ok,
        vec![
            window(
                "wk",
                30.0,
                UsageForecast::OnPace {
                    percent_at_reset: 60,
                },
                NOON,
            ),
            fable,
        ],
    )]);
    assert!(shown[0].contains("Fb 82%"), "{shown:?}");
    // A stale hit never leads over a fresh one.
    let mut stale = window("5h", 50.0, hit(14, 0, HOUR), NOON - 30 * MIN);
    stale.resets_at_ms = NOON + HOUR;
    let fresh = window("wk", 40.0, hit(15, 0, 50 * HOUR), NOON);
    assert_eq!(
        one(vec![source(
            UsageSourceAgent::Claude,
            UsageStatus::Ok,
            vec![stale, fresh]
        )])[1],
        "✻ wk 40% ↗15:00"
    );
    // agy gone from PATH: zero cells even with an old reading.
    assert!(one(vec![source(
        UsageSourceAgent::Agy,
        UsageStatus::NotInstalled,
        vec![window("5h", 20.0, UsageForecast::Unknown, NOON)],
    )])
    .is_empty());
    // A Codex source still checking keeps its restored reading fresh.
    assert_eq!(
        one(vec![source(
            UsageSourceAgent::Codex,
            UsageStatus::Checking,
            vec![window("wk", 18.0, UsageForecast::Unknown, NOON)],
        )])[1],
        "⌬ wk 18%"
    );
}

// ---- U11: settings › usage (§7.3) ----

use crate::client::shell::usage_panel::{long_time, panel_duration, panel_lines, UsagePanelState};

fn panel_text(state: &UsagePanelState, width: usize) -> Vec<String> {
    let (header, body) = panel_lines(state, width, NOON, &Palette::catppuccin());
    std::iter::once(header.text())
        .chain(body.iter().map(|line| line.text()))
        .collect()
}

fn panel_state(document: Option<UsageDocument>) -> UsagePanelState {
    UsagePanelState {
        document,
        supported: true,
        local_enabled: true,
        codex_sessions: Some("/home/me/.codex/sessions".into()),
        ..UsagePanelState::default()
    }
}

#[test]
fn usage_panel_lines_follow_the_spec_wording() {
    let mut doc = mockup(NOON);
    doc.sources[0].checked_at_ms = Some(NOON - 2 * MIN);
    doc.sources[1].observed_at_ms = Some(NOON - 6 * MIN);
    let text = panel_text(&panel_state(Some(doc)), 120);
    assert!(
        text[0].starts_with(" usage meter  on   t turns it off; reads Claude Code's login"),
        "{text:?}"
    );
    assert!(
        text.contains(&" ✻ Claude  updated 2m ago".to_string()),
        "{text:?}"
    );
    assert!(
        text.contains(&" ⌬ Codex  from last session 6m ago".to_string()),
        "{text:?}"
    );
    let five = text.iter().find(|l| l.starts_with("   5-hour")).unwrap();
    assert!(
        five.ends_with("62%                        hits 100% at 14:20, 40m before reset (15:00)"),
        "{five}"
    );
    assert!(text
        .iter()
        .any(|l| l.contains("on pace for 68% at reset (15:00)")));
    let joined = text
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(joined.contains("Collected by the server, shown only in your Kelpie windows."));

    let off = panel_text(
        &panel_state(Some(UsageDocument {
            state: UsageState::Off,
            ..mockup(NOON)
        })),
        120,
    );
    assert!(
        off[1].starts_with(" usage meter is off. Set [usage] enabled = true"),
        "{off:?}"
    );
    let old = UsagePanelState {
        supported: false,
        ..panel_state(None)
    };
    assert_eq!(
        panel_text(&old, 120)[1],
        " this server does not report usage (needs Kelpie 0.3.1 or later)"
    );
    let remote = UsagePanelState {
        remote_label: Some("buildbox".into()),
        ..panel_state(Some(mockup(NOON)))
    };
    assert!(panel_text(&remote, 120)[0].starts_with(" usage on buildbox"));
    let sessions = panel_text(
        &panel_state(Some(document(vec![source(
            UsageSourceAgent::Codex,
            UsageStatus::NoSessions,
            Vec::new(),
        )]))),
        120,
    );
    assert!(sessions
        .iter()
        .any(|l| l.contains("no Codex sessions found in /home/me/.codex/sessions")));

    assert_eq!(long_time(at(14, 20), NOON, 0), "14:20");
    assert_eq!(long_time(at(14, 20) + 2 * 24 * HOUR, NOON, 0), "Thu 14:20");
    assert_eq!(
        long_time(at(14, 20) + 9 * 24 * HOUR, NOON, 0),
        "10-10 14:20"
    );
    assert_eq!(panel_duration(40 * MIN), "40m");
    assert_eq!(panel_duration(2 * HOUR + 10 * MIN), "2h10m");
    assert_eq!(panel_duration(26 * HOUR), "1d 2h");
}

fn prefix(key: char) -> Vec<crate::raw_input::RawInputEvent> {
    use crate::input::TerminalKey;
    vec![
        crate::raw_input::RawInputEvent::Key(TerminalKey::new(
            KeyCode::Char('b'),
            KeyModifiers::CONTROL,
        )),
        crate::raw_input::RawInputEvent::Key(TerminalKey::new(
            KeyCode::Char(key),
            KeyModifiers::NONE,
        )),
    ]
}

fn press(key: char) -> Vec<crate::raw_input::RawInputEvent> {
    vec![crate::raw_input::RawInputEvent::Key(
        crate::input::TerminalKey::new(KeyCode::Char(key), KeyModifiers::NONE),
    )]
}

#[test]
fn usage_panel_opens_on_prefix_u_refreshes_and_toggles() {
    let path = std::env::temp_dir().join(format!(
        "kelpie-usage-panel-{}-{}.toml",
        std::process::id(),
        crate::supervisor::now_ms()
    ));
    std::fs::write(&path, "[usage]\nenabled = true\n").unwrap();
    let mut state = usage_state(true);
    state.config.local_config_path = path.clone();
    state.receive_account_usage(&ClientEndpointId::Local, live_document());
    state.handle_raw_events(prefix('u'));
    match state.overlay.as_ref() {
        Some(ClientShellOverlay::Settings(settings)) => {
            assert_eq!(settings.section, ClientSettingsSection::Usage)
        }
        other => panic!("settings not open: {other:?}"),
    }
    let text = frame_rows(&state.compose(120, 40).unwrap()).join("\n");
    assert!(text.contains("usage meter  on"), "{text}");

    let outcome = state.handle_raw_events(press('r'));
    assert!(outcome.requests.iter().any(|message| matches!(
        message,
        ClientMessage::EndpointControl { kind, data }
            if kind == crate::protocol::endpoint::ACCOUNT_USAGE_SUBSCRIBE_KIND
                && data.contains("\"refresh\":true")
    )));

    state.handle_raw_events(press('t'));
    let written = std::fs::read_to_string(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    assert!(written.contains("enabled = false"), "{written}");
}

// ---- U10/U11 review fixes ----

fn panel_cells(state: &UsagePanelState, width: u16, height: u16) -> Vec<String> {
    let area = Rect::new(0, 0, width, height);
    let mut buffer = Buffer::empty(area);
    crate::client::shell::usage_panel::render_usage_section(
        &mut buffer,
        Rect::new(0, 0, width, height - 1),
        Rect::new(0, height - 1, width, 1),
        state,
        NOON,
        &Palette::catppuccin(),
    );
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect()
}

#[test]
fn usage_panel_review_rendering_edges() {
    // A Unicode model label no longer splits a character.
    let mut doc = mockup(NOON);
    doc.sources[1].windows.push(UsageWindow {
        id: "codex:assistant".into(),
        label: "Assistanté model".into(),
        panel_only: true,
        ..window("5h", 10.0, UsageForecast::Unknown, NOON)
    });
    let text = panel_text(&panel_state(Some(doc)), 120);
    assert!(
        text.iter().any(|l| l.starts_with("   Assistanté")),
        "{text:?}"
    );

    // 0% and 100% still draw the percent and the sentence (empty bar spans).
    let edges = document(vec![source(
        UsageSourceAgent::Claude,
        UsageStatus::Ok,
        vec![
            window(
                "5h",
                0.0,
                UsageForecast::OnPace {
                    percent_at_reset: 0,
                },
                NOON,
            ),
            window("wk", 100.0, UsageForecast::Reached, NOON),
        ],
    )]);
    let cells = panel_cells(&panel_state(Some(edges)), 120, 20).join("\n");
    let row = |needle: &str| {
        cells
            .lines()
            .find(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("{needle} missing: {cells}"))
            .to_string()
    };
    assert!(row("on pace for 0% at reset").contains("░   0%"), "{cells}");
    assert!(row("limit reached, resets").contains("█ 100%"), "{cells}");

    // Narrow panel: percent stays on the bar row, the sentence wraps under it.
    let narrow = panel_text(&panel_state(Some(mockup(NOON))), 34);
    let five = narrow
        .iter()
        .position(|l| l.starts_with("   5-hour"))
        .unwrap();
    assert!(narrow[five].ends_with("62%"), "{narrow:?}");
    assert!(
        narrow[five + 1].starts_with("     hits 100% at 14:20"),
        "{narrow:?}"
    );

    // Scroll is clamped to what the last render could show.
    let state = UsagePanelState {
        scroll: 500,
        ..panel_state(Some(mockup(NOON)))
    };
    panel_cells(&state, 120, 12);
    assert!(state.max_scroll.get() > 0 && state.max_scroll.get() < 500);

    // Fable capped by the weekly limit keeps its own projection.
    let fable = UsageWindow {
        capped_by: Some("wk".into()),
        own_percent_at_reset: Some(39),
        ..window("fable", 20.0, hit(18, 0, 20 * HOUR), NOON)
    };
    let capped = panel_text(
        &panel_state(Some(document(vec![source(
            UsageSourceAgent::Claude,
            UsageStatus::Ok,
            vec![fable],
        )]))),
        140,
    );
    assert!(
        capped.iter().any(|l| l.contains(
            "on pace for 39% of its own limit, but the weekly limit runs out first (18:00)"
        )),
        "{capped:?}"
    );

    // Spark mapping (§6.4): 10% → ▁, null → ·, ASCII levels.
    use crate::client::shell::usage_sidebar::spark_text;
    assert_eq!(
        spark_text(&[Some(10), None, Some(100)], 4, UsageGlyphs::Unicode),
        " ▁·█"
    );
    assert_eq!(
        spark_text(&[Some(0), None, Some(100)], 3, UsageGlyphs::Ascii),
        " _#"
    );
}

#[test]
fn usage_sidebar_shows_a_reached_model_limit() {
    let reached = UsageWindow {
        id: "codex:assistant".into(),
        label: "private-model".into(),
        panel_only: true,
        ..window("5h", 100.0, UsageForecast::Reached, NOON)
    };
    let lines = sidebar_lines(
        &document(vec![source(
            UsageSourceAgent::Codex,
            UsageStatus::Ok,
            vec![window("wk", 30.0, UsageForecast::Unknown, NOON), reached],
        )]),
        26,
    );
    assert!(
        lines.contains(&"  ! reached, resets 15:00".to_string()),
        "{lines:?}"
    );
    assert!(!format!("{lines:?}").contains("private-model"));
}

#[test]
fn usage_toggle_is_guarded_and_tracks_a_pending_change() {
    let path = std::env::temp_dir().join(format!(
        "kelpie-usage-toggle-{}-{}.toml",
        std::process::id(),
        crate::supervisor::now_ms()
    ));
    std::fs::write(&path, "[usage]\nenabled = false\n").unwrap();

    // Old server: `t` writes nothing.
    let mut old = usage_state(false);
    old.config.local_config_path = path.clone();
    old.handle_raw_events(prefix('u'));
    old.compose(120, 40);
    old.handle_raw_events(press('t'));
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("enabled = false"));

    // Direct `kelpie --remote` attach: `t` writes nothing here either.
    let mut direct = usage_state(true);
    direct.config.local_config_path = path.clone();
    direct.config.direct_remote_target = Some("buildbox".into());
    direct.handle_raw_events(prefix('u'));
    let text = frame_rows(&direct.compose(120, 40).unwrap()).join("\n");
    assert!(text.contains("usage on buildbox"), "{text}");
    direct.handle_raw_events(press('t'));
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("enabled = false"));

    // Two presses before the server answers end where they started.
    let mut state = usage_state(true);
    state.config.local_config_path = path.clone();
    let mut off = live_document();
    off.state = UsageState::Off;
    state.receive_account_usage(&ClientEndpointId::Local, off);
    state.handle_raw_events(prefix('u'));
    state.compose(120, 40);
    state.handle_raw_events(press('t'));
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("enabled = true"));
    state.compose(120, 40);
    state.handle_raw_events(press('t'));
    let written = std::fs::read_to_string(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    assert!(written.contains("enabled = false"), "{written}");
}

#[test]
fn settings_tab_row_fits_every_section_on_the_theme_section() {
    let mut state = usage_state(true);
    state.handle_raw_events(prefix('s'));
    state.compose(160, 40);
    let usage_tab = state
        .hits
        .settings_tabs
        .iter()
        .find(|(_, section)| *section == ClientSettingsSection::Usage)
        .map(|(rect, _)| rect.width);
    assert_eq!(usage_tab, Some(7), "{:?}", state.hits.settings_tabs);
}

#[test]
fn usage_sidebar_review_fixes() {
    // A stale 100% keeps its percent sign within the width.
    let mut stale = window("wk", 100.0, UsageForecast::Unknown, NOON - 30 * MIN);
    stale.resets_at_ms = NOON + 50 * HOUR;
    let lines = sidebar_lines(
        &document(vec![source(
            UsageSourceAgent::Claude,
            UsageStatus::Ok,
            vec![stale],
        )]),
        24,
    );
    assert_eq!(lines[1], "  wk █████████████ ~100%", "{lines:?}");
    assert!(
        lines
            .iter()
            .all(|line| crate::client::shell::render::display_width(line) <= 24),
        "{lines:?}"
    );

    // 99.6% reads 100% and fills the bar; 89.6% reads 90%.
    let lines = sidebar_lines(
        &document(vec![source(
            UsageSourceAgent::Codex,
            UsageStatus::Ok,
            vec![window("wk", 99.6, UsageForecast::Unknown, NOON)],
        )]),
        24,
    );
    assert_eq!(lines[1], "  wk ██████████████ 100%", "{lines:?}");

    // agy off PATH: one block, not one per group.
    let missing = |scope: &str| UsageSource {
        scope: Some(scope.into()),
        ..source(UsageSourceAgent::Agy, UsageStatus::NotInstalled, Vec::new())
    };
    let lines = sidebar_lines(
        &document(vec![
            missing("Gemini Models"),
            missing("Claude and GPT models"),
        ]),
        24,
    );
    assert_eq!(lines, ["↥ agy", "  not found on PATH"]);

    // A retry just past midnight keeps its clock time; ASCII uses `-`.
    let claude = UsageSource {
        next_check_at_ms: Some(NOON + 12 * HOUR + 5 * MIN),
        ..source(
            UsageSourceAgent::Claude,
            UsageStatus::RateLimited,
            Vec::new(),
        )
    };
    let ascii = build_sidebar(
        &document(vec![claude]),
        30,
        NOON,
        0,
        UsageGlyphs::Ascii,
        &Palette::catppuccin(),
    )
    .unwrap();
    let text: Vec<String> = ascii
        .items
        .iter()
        .flat_map(|item| item.iter().map(|line| line.text()))
        .collect();
    assert_eq!(text[1], "  check paused - next 00:05", "{text:?}");
}

#[test]
fn usage_sidebar_hides_agents_not_running_and_shows_fable() {
    let fable = UsageWindow {
        label: "Fable".into(),
        ..window("fable", 12.0, UsageForecast::Unknown, NOON)
    };
    let mut fable = fable;
    fable.id = "fable".into();
    let claude = source(
        UsageSourceAgent::Claude,
        UsageStatus::Ok,
        vec![window("wk", 30.0, UsageForecast::Unknown, NOON), fable],
    );
    let codex = UsageSource {
        inactive: true,
        ..source(
            UsageSourceAgent::Codex,
            UsageStatus::Ok,
            vec![window("wk", 9.0, UsageForecast::Unknown, NOON)],
        )
    };
    let lines = sidebar_lines(&document(vec![claude, codex]), 24);
    // The Fable weekly limit shows beside the weekly one, even at 12%.
    assert!(lines.iter().any(|l| l.contains("12%")), "{lines:?}");
    assert!(lines.iter().any(|l| l.contains("30%")), "{lines:?}");
    // Codex has no pane open: not in the sidebar.
    assert!(!lines.iter().any(|l| l.contains("Codex")), "{lines:?}");
}
