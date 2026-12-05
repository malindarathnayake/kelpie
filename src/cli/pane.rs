use crate::api::schema::{
    Method, OutputMatch, PaneCurrentParams, PaneDirection, PaneEdgesParams,
    PaneFocusDirectionParams, PaneInputSetParams, PaneLayoutParams, PaneListParams,
    PaneMoveDestination, PaneMoveParams, PaneNeighborParams, PaneProcessInfoParams, PaneReadParams,
    PaneReleaseAgentParams, PaneRenameParams, PaneReportAgentParams, PaneReportAgentSessionParams,
    PaneReportMetadataParams, PaneResizeParams, PaneRightClickTarget, PaneSendInputParams,
    PaneSendKeysParams, PaneSendTextParams, PaneSplitParams, PaneSwapParams, PaneTarget,
    PaneWaitForOutputParams, PaneZoomMode, PaneZoomParams, ReadFormat, ReadSource, Request,
    SplitDirection,
};

pub(super) fn run_pane_command(args: &[String]) -> std::io::Result<i32> {
    let Some(subcommand) = args.first().map(|arg| arg.as_str()) else {
        print_pane_help();
        return Ok(2);
    };

    match subcommand {
        "list" => pane_list(&args[1..]),
        "current" => pane_current(&args[1..]),
        "get" => pane_get(&args[1..]),
        "layout" => pane_layout(&args[1..]),
        "process-info" => pane_process_info(&args[1..]),
        "neighbor" => pane_neighbor(&args[1..]),
        "edges" => pane_edges(&args[1..]),
        "focus" => pane_focus(&args[1..]),
        "resize" => pane_resize(&args[1..]),
        "zoom" => pane_zoom(&args[1..]),
        "read" => pane_read(&args[1..]),
        "rename" => pane_rename(&args[1..]),
        "input" => pane_input(&args[1..]),
        "split" => pane_split(&args[1..]),
        "swap" => pane_swap(&args[1..]),
        "move" => pane_move(&args[1..]),
        "close" => pane_close(&args[1..]),
        "reset-input-modes" => pane_reset_input_modes(&args[1..]),
        "send-text" => pane_send_text(&args[1..]),
        "send-keys" => pane_send_keys(&args[1..]),
        "wait-output" => pane_wait_output(&args[1..]),
        "report-agent" => pane_report_agent(&args[1..]),
        "report-agent-session" => pane_report_agent_session(&args[1..]),
        "report-prompt-submitted" => pane_report_prompt_submitted(&args[1..]),
        "release-agent" => pane_release_agent(&args[1..]),
        "report-metadata" => pane_report_metadata(&args[1..]),
        "run" => pane_run(&args[1..]),
        "help" | "--help" | "-h" => {
            print_pane_help();
            Ok(0)
        }
        _ => {
            print_pane_help();
            Ok(2)
        }
    }
}

fn pane_list(args: &[String]) -> std::io::Result<i32> {
    let mut workspace_id = None;

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--workspace" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --workspace");
                    return Ok(2);
                };
                workspace_id = Some(super::normalize_workspace_id(value));
                index += 2;
            }
            other => {
                eprintln!("unknown option: {other}");
                return Ok(2);
            }
        }
    }

    super::print_response(&super::send_request(&Request {
        id: "cli:pane:list".into(),
        method: Method::PaneList(PaneListParams { workspace_id }),
    })?)
}

fn pane_get(args: &[String]) -> std::io::Result<i32> {
    let Some(raw_pane_id) = args.first() else {
        eprintln!("usage: kelpie pane get <pane_id>");
        return Ok(2);
    };
    if args.len() != 1 {
        eprintln!("usage: kelpie pane get <pane_id>");
        return Ok(2);
    }

    super::print_response(&super::send_request(&Request {
        id: "cli:pane:get".into(),
        method: Method::PaneGet(PaneTarget {
            pane_id: super::normalize_pane_id(raw_pane_id),
        }),
    })?)
}

fn pane_current(args: &[String]) -> std::io::Result<i32> {
    let env_pane_id = super::target::caller_pane_id();
    let caller_pane_id = match parse_pane_current_args(args, env_pane_id.as_deref()) {
        Ok(caller_pane_id) => caller_pane_id,
        Err(message) => {
            eprintln!("{message}");
            return Ok(2);
        }
    };

    super::print_response(&super::send_request(&Request {
        id: "cli:pane:current".into(),
        method: Method::PaneCurrent(PaneCurrentParams { caller_pane_id }),
    })?)
}

fn parse_pane_current_args(
    args: &[String],
    env_pane_id: Option<&str>,
) -> Result<Option<String>, String> {
    let mut caller_pane_id = env_pane_id.map(super::normalize_pane_id);
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--pane" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --pane".into());
                };
                caller_pane_id = Some(super::normalize_pane_id(value));
                index += 2;
            }
            "--current" => {
                caller_pane_id = env_pane_id.map(super::normalize_pane_id);
                index += 1;
            }
            other => return Err(format!("unknown option: {other}")),
        }
    }
    Ok(caller_pane_id)
}

fn pane_layout(args: &[String]) -> std::io::Result<i32> {
    let pane_id = match parse_optional_current_pane_args_from_env(args) {
        Ok(pane_id) => pane_id,
        Err(message) => {
            eprintln!("{message}");
            return Ok(2);
        }
    };

    super::print_response(&super::send_request(&Request {
        id: "cli:pane:layout".into(),
        method: Method::PaneLayout(PaneLayoutParams { pane_id }),
    })?)
}

fn pane_process_info(args: &[String]) -> std::io::Result<i32> {
    let pane_id = match parse_optional_current_pane_args_from_env(args) {
        Ok(pane_id) => pane_id,
        Err(message) => {
            eprintln!("{message}");
            return Ok(2);
        }
    };

    super::print_response(&super::send_request(&Request {
        id: "cli:pane:process_info".into(),
        method: Method::PaneProcessInfo(PaneProcessInfoParams { pane_id }),
    })?)
}

fn pane_edges(args: &[String]) -> std::io::Result<i32> {
    let pane_id = match parse_optional_current_pane_args_from_env(args) {
        Ok(pane_id) => pane_id,
        Err(message) => {
            eprintln!("{message}");
            return Ok(2);
        }
    };

    super::print_response(&super::send_request(&Request {
        id: "cli:pane:edges".into(),
        method: Method::PaneEdges(PaneEdgesParams { pane_id }),
    })?)
}

fn pane_neighbor(args: &[String]) -> std::io::Result<i32> {
    let params = match parse_pane_neighbor_args(args) {
        Ok(params) => params,
        Err(message) => {
            eprintln!("{message}");
            return Ok(2);
        }
    };

    super::print_response(&super::send_request(&Request {
        id: "cli:pane:neighbor".into(),
        method: Method::PaneNeighbor(params),
    })?)
}

fn pane_focus(args: &[String]) -> std::io::Result<i32> {
    let params = match parse_pane_focus_args(args) {
        Ok(params) => params,
        Err(message) => {
            eprintln!("{message}");
            return Ok(2);
        }
    };

    super::runtime::pane_focus(params)
}

fn pane_resize(args: &[String]) -> std::io::Result<i32> {
    let params = match parse_pane_resize_args(args) {
        Ok(params) => params,
        Err(message) => {
            eprintln!("{message}");
            return Ok(2);
        }
    };

    super::runtime::pane_resize(params)
}

fn parse_optional_current_pane_args_from_env(args: &[String]) -> Result<Option<String>, String> {
    let env_pane_id = super::target::caller_pane_id();
    parse_optional_current_pane_args(args, env_pane_id.as_deref())
}

fn parse_optional_current_pane_args(
    args: &[String],
    env_pane_id: Option<&str>,
) -> Result<Option<String>, String> {
    let mut pane_id = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--pane" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --pane".into());
                };
                pane_id = Some(super::normalize_pane_id(value));
                index += 2;
            }
            "--current" => {
                pane_id = env_pane_id.map(super::normalize_pane_id);
                index += 1;
            }
            other => return Err(format!("unknown option: {other}")),
        }
    }
    Ok(pane_id)
}

fn parse_pane_neighbor_args(args: &[String]) -> Result<PaneNeighborParams, String> {
    let mut pane_id = None;
    let mut direction = None;

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--pane" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --pane".into());
                };
                pane_id = Some(super::normalize_pane_id(value));
                index += 2;
            }
            "--current" => {
                pane_id = None;
                index += 1;
            }
            "--direction" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --direction".into());
                };
                direction = Some(parse_pane_direction(value)?);
                index += 2;
            }
            other => return Err(format!("unknown option: {other}")),
        }
    }

    let Some(direction) = direction else {
        return Err(
            "usage: kelpie pane neighbor --direction left|right|up|down [--pane ID|--current]"
                .into(),
        );
    };

    Ok(PaneNeighborParams { pane_id, direction })
}

fn parse_pane_focus_args(args: &[String]) -> Result<PaneFocusDirectionParams, String> {
    let params = parse_pane_neighbor_args(args).map_err(|_| {
        "usage: kelpie pane focus --direction left|right|up|down [--pane ID|--current]".to_string()
    })?;
    Ok(PaneFocusDirectionParams {
        pane_id: params.pane_id,
        direction: params.direction,
    })
}

fn parse_pane_resize_args(args: &[String]) -> Result<PaneResizeParams, String> {
    let mut pane_id = None;
    let mut direction = None;
    let mut amount = None;

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--pane" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --pane".into());
                };
                pane_id = Some(super::normalize_pane_id(value));
                index += 2;
            }
            "--current" => {
                pane_id = None;
                index += 1;
            }
            "--direction" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --direction".into());
                };
                direction = Some(parse_pane_direction(value)?);
                index += 2;
            }
            "--amount" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --amount".into());
                };
                let parsed = value
                    .parse::<f32>()
                    .map_err(|_| format!("invalid amount: {value}"))?;
                if !parsed.is_finite() {
                    return Err(format!("invalid amount: {value}"));
                }
                amount = Some(parsed);
                index += 2;
            }
            other => return Err(format!("unknown option: {other}")),
        }
    }

    let Some(direction) = direction else {
        return Err(
            "usage: kelpie pane resize --direction left|right|up|down [--amount FLOAT] [--pane ID|--current]"
                .into(),
        );
    };

    Ok(PaneResizeParams {
        pane_id,
        direction,
        amount,
    })
}

fn pane_zoom(args: &[String]) -> std::io::Result<i32> {
    let params = match parse_pane_zoom_args(args) {
        Ok(params) => params,
        Err(message) => {
            eprintln!("{message}");
            return Ok(2);
        }
    };

    super::runtime::pane_zoom(params)
}

fn parse_pane_zoom_args(args: &[String]) -> Result<PaneZoomParams, String> {
    let mut pane_id = None;
    let mut mode = PaneZoomMode::Toggle;
    let mut mode_seen = false;

    let mut index = 0;
    if args
        .first()
        .is_some_and(|arg| !arg.as_str().starts_with("--"))
    {
        pane_id = args.first().map(|arg| super::normalize_pane_id(arg));
        index = 1;
    }
    while index < args.len() {
        match args[index].as_str() {
            "--pane" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --pane".into());
                };
                pane_id = Some(super::normalize_pane_id(value));
                index += 2;
            }
            "--current" => {
                pane_id = None;
                index += 1;
            }
            "--toggle" => {
                if mode_seen {
                    return Err("provide only one of --toggle, --on, or --off".into());
                }
                mode = PaneZoomMode::Toggle;
                mode_seen = true;
                index += 1;
            }
            "--on" => {
                if mode_seen {
                    return Err("provide only one of --toggle, --on, or --off".into());
                }
                mode = PaneZoomMode::On;
                mode_seen = true;
                index += 1;
            }
            "--off" => {
                if mode_seen {
                    return Err("provide only one of --toggle, --on, or --off".into());
                }
                mode = PaneZoomMode::Off;
                mode_seen = true;
                index += 1;
            }
            other => return Err(format!("unknown option: {other}")),
        }
    }

    Ok(PaneZoomParams { pane_id, mode })
}

fn pane_rename(args: &[String]) -> std::io::Result<i32> {
    let Some(raw_pane_id) = args.first() else {
        eprintln!("usage: kelpie pane rename <pane_id> <label>|--clear");
        return Ok(2);
    };
    if args.len() < 2 {
        eprintln!("usage: kelpie pane rename <pane_id> <label>|--clear");
        return Ok(2);
    }
    let label = if args.len() == 2 && args[1] == "--clear" {
        None
    } else {
        Some(args[1..].join(" "))
    };

    super::runtime::pane_rename(PaneRenameParams {
        pane_id: super::normalize_pane_id(raw_pane_id),
        label,
    })
}

fn pane_read(args: &[String]) -> std::io::Result<i32> {
    let params = match parse_pane_read_args(args) {
        Ok(params) => params,
        Err(message) => {
            eprintln!("{message}");
            return Ok(2);
        }
    };

    let response = super::send_request(&Request {
        id: "cli:pane:read".into(),
        method: Method::PaneRead(params),
    })?;

    super::print_read_response(&response)
}

fn parse_pane_read_args(args: &[String]) -> Result<PaneReadParams, String> {
    const USAGE: &str = "usage: kelpie pane read <pane_id> [--source visible|recent|recent-unwrapped|detection] [--lines N] [--format text|ansi] [--ansi] [--raw]";

    let args = super::expand_equals_args(args, &["--source", "--lines", "--format"]);
    let mut pane_id = None;
    let mut source = ReadSource::Recent;
    let mut lines = None;
    let mut format = ReadFormat::Text;
    let mut strip_ansi = true;

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--source" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --source".into());
                };
                source = super::parse_read_source(value).map_err(|err| err.to_string())?;
                index += 2;
            }
            "--lines" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --lines".into());
                };
                lines =
                    Some(super::parse_u32_flag("--lines", value).map_err(|err| err.to_string())?);
                index += 2;
            }
            "--format" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --format".into());
                };
                format = super::parse_read_format(value).map_err(|err| err.to_string())?;
                index += 2;
            }
            "--ansi" => {
                format = ReadFormat::Ansi;
                index += 1;
            }
            "--raw" => {
                format = ReadFormat::Ansi;
                strip_ansi = false;
                index += 1;
            }
            option if option.starts_with('-') => {
                return Err(format!("unknown option: {option}"));
            }
            positional => {
                if pane_id.is_some() {
                    return Err(format!("unexpected argument: {positional}"));
                }
                pane_id = Some(super::normalize_pane_id(positional));
                index += 1;
            }
        }
    }

    let Some(pane_id) = pane_id else {
        return Err(USAGE.into());
    };

    Ok(PaneReadParams {
        pane_id,
        source,
        lines,
        format,
        strip_ansi,
        intent: crate::api::schema::ReadIntent::Interactive,
    })
}

fn pane_input(args: &[String]) -> std::io::Result<i32> {
    let env_pane_id = super::target::caller_pane_id();
    let params = match parse_pane_input_args(args, env_pane_id.as_deref()) {
        Ok(params) => params,
        Err(message) => {
            eprintln!("{message}");
            return Ok(2);
        }
    };
    super::runtime::pane_input_set(params)
}

fn parse_pane_input_args(
    args: &[String],
    env_pane_id: Option<&str>,
) -> Result<PaneInputSetParams, String> {
    const USAGE: &str =
        "usage: kelpie pane input [<pane_id>|--pane ID|--current] --right-click kelpie|pane";

    let args = super::expand_equals_args(args, &["--pane", "--right-click"]);
    let mut pane_id = None;
    let mut right_click = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--pane" => {
                if pane_id.is_some() {
                    return Err("provide only one pane selector".into());
                }
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --pane".into());
                };
                pane_id = Some(super::normalize_pane_id(value));
                index += 2;
            }
            "--current" => {
                if pane_id.is_some() {
                    return Err("provide only one pane selector".into());
                }
                pane_id = Some(
                    env_pane_id
                        .map(super::normalize_pane_id)
                        .ok_or("--current requires KELPIE_PANE_ID")?,
                );
                index += 1;
            }
            "--right-click" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --right-click".into());
                };
                right_click = Some(parse_right_click_target(value)?);
                index += 2;
            }
            option if option.starts_with('-') => return Err(format!("unknown option: {option}")),
            positional => {
                if pane_id.is_some() {
                    return Err(format!("unexpected argument: {positional}"));
                }
                pane_id = Some(super::normalize_pane_id(positional));
                index += 1;
            }
        }
    }

    Ok(PaneInputSetParams {
        pane_id: pane_id.ok_or(USAGE)?,
        right_click: right_click.ok_or(USAGE)?,
    })
}

fn parse_right_click_target(value: &str) -> Result<PaneRightClickTarget, String> {
    match value {
        "kelpie" => Ok(PaneRightClickTarget::Kelpie),
        "pane" => Ok(PaneRightClickTarget::Pane),
        _ => Err(format!("invalid right-click target: {value}")),
    }
}

fn pane_split(args: &[String]) -> std::io::Result<i32> {
    let env_pane_id = super::target::caller_pane_id();
    let params = match parse_pane_split_args(args, env_pane_id.as_deref()) {
        Ok(params) => params,
        Err(message) => {
            eprintln!("{message}");
            return Ok(2);
        }
    };

    super::runtime::pane_split(params)
}

fn parse_pane_split_args(
    args: &[String],
    env_pane_id: Option<&str>,
) -> Result<PaneSplitParams, String> {
    let args = super::expand_equals_args(args, &["--right-click"]);
    let mut env = std::collections::HashMap::new();
    let mut pane_id = env_pane_id.map(super::normalize_pane_id);
    let mut direction = None;
    let mut ratio = None;
    let mut cwd = None;
    let mut focus = false;
    let mut right_click = PaneRightClickTarget::Kelpie;

    let mut index = 0;
    if args
        .first()
        .is_some_and(|arg| !arg.as_str().starts_with("--"))
    {
        pane_id = args.first().map(|arg| super::normalize_pane_id(arg));
        index = 1;
    }
    while index < args.len() {
        match args[index].as_str() {
            "--pane" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --pane".into());
                };
                pane_id = Some(super::normalize_pane_id(value));
                index += 2;
            }
            "--current" => {
                pane_id = Some(
                    env_pane_id
                        .map(super::normalize_pane_id)
                        .ok_or("--current requires KELPIE_PANE_ID")?,
                );
                index += 1;
            }
            "--direction" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --direction".into());
                };
                direction =
                    Some(super::parse_split_direction(value).map_err(|err| err.to_string())?);
                index += 2;
            }
            "--ratio" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --ratio".into());
                };
                let parsed = value
                    .parse::<f32>()
                    .map_err(|_| format!("invalid ratio: {value}"))?;
                if !parsed.is_finite() {
                    return Err(format!("invalid ratio: {value}"));
                }
                ratio = Some(parsed);
                index += 2;
            }
            "--cwd" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --cwd".into());
                };
                cwd = Some(value.clone());
                index += 2;
            }
            "--right-click" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --right-click".into());
                };
                right_click = parse_right_click_target(value)?;
                index += 2;
            }
            "--focus" => {
                focus = true;
                index += 1;
            }
            "--no-focus" => {
                focus = false;
                index += 1;
            }
            "--env" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --env".into());
                };
                let (key, value) = super::parse_env_assignment(value)?;
                env.insert(key, value);
                index += 2;
            }
            other => return Err(format!("unknown option: {other}")),
        }
    }

    let Some(direction) = direction else {
        return Err(
            "usage: kelpie pane split [<pane_id>|--pane ID|--current] --direction right|down [--ratio FLOAT] [--cwd PATH] [--env KEY=VALUE] [--right-click kelpie|pane] [--focus] [--no-focus]"
                .into(),
        );
    };

    Ok(PaneSplitParams {
        workspace_id: None,
        target_pane_id: pane_id,
        direction,
        ratio,
        cwd,
        focus,
        right_click,
        env,
    })
}

fn pane_swap(args: &[String]) -> std::io::Result<i32> {
    let params = match parse_pane_swap_args(args) {
        Ok(params) => params,
        Err(message) => {
            eprintln!("{message}");
            return Ok(2);
        }
    };

    super::runtime::pane_swap(params)
}

fn pane_move(args: &[String]) -> std::io::Result<i32> {
    let params = match parse_pane_move_args(args) {
        Ok(params) => params,
        Err(message) => {
            eprintln!("{message}");
            return Ok(2);
        }
    };

    super::runtime::pane_move(params)
}

fn parse_pane_move_args(args: &[String]) -> Result<PaneMoveParams, String> {
    let Some(raw_pane_id) = args.first() else {
        return Err(pane_move_usage());
    };
    if raw_pane_id.starts_with('-') {
        return Err(pane_move_usage());
    }

    let pane_id = super::normalize_pane_id(raw_pane_id);
    let mut tab_id = None;
    let mut new_tab = false;
    let mut new_workspace = false;
    let mut workspace_id = None;
    let mut target_pane_id = None;
    let mut split = None;
    let mut ratio = None;
    let mut label = None;
    let mut tab_label = None;
    let mut focus = true;

    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--tab" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --tab".into());
                };
                tab_id = Some(super::normalize_tab_id(value));
                index += 2;
            }
            "--new-tab" => {
                new_tab = true;
                index += 1;
            }
            "--new-workspace" => {
                new_workspace = true;
                index += 1;
            }
            "--workspace" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --workspace".into());
                };
                workspace_id = Some(super::normalize_workspace_id(value));
                index += 2;
            }
            "--target-pane" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --target-pane".into());
                };
                target_pane_id = Some(super::normalize_pane_id(value));
                index += 2;
            }
            "--split" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --split".into());
                };
                split = Some(parse_split_direction(value)?);
                index += 2;
            }
            "--ratio" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --ratio".into());
                };
                let parsed = value
                    .parse::<f32>()
                    .map_err(|_| format!("invalid ratio: {value}"))?;
                if !parsed.is_finite() {
                    return Err(format!("invalid ratio: {value}"));
                }
                ratio = Some(parsed);
                index += 2;
            }
            "--label" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --label".into());
                };
                label = Some(value.clone());
                index += 2;
            }
            "--tab-label" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --tab-label".into());
                };
                tab_label = Some(value.clone());
                index += 2;
            }
            "--focus" => {
                focus = true;
                index += 1;
            }
            "--no-focus" => {
                focus = false;
                index += 1;
            }
            other => return Err(format!("unknown option: {other}")),
        }
    }

    let destination_count =
        usize::from(tab_id.is_some()) + usize::from(new_tab) + usize::from(new_workspace);
    if destination_count != 1 {
        return Err(pane_move_usage());
    }

    let destination = if let Some(tab_id) = tab_id {
        let Some(split) = split else {
            return Err(pane_move_usage());
        };
        if workspace_id.is_some()
            || new_tab
            || new_workspace
            || label.is_some()
            || tab_label.is_some()
        {
            return Err(pane_move_usage());
        }
        PaneMoveDestination::Tab {
            tab_id,
            target_pane_id,
            split,
            ratio,
        }
    } else if new_tab {
        if split.is_some() || target_pane_id.is_some() || new_workspace || tab_label.is_some() {
            return Err(pane_move_usage());
        }
        PaneMoveDestination::NewTab {
            workspace_id,
            label,
        }
    } else {
        if split.is_some() || target_pane_id.is_some() || workspace_id.is_some() || new_tab {
            return Err(pane_move_usage());
        }
        PaneMoveDestination::NewWorkspace { label, tab_label }
    };

    Ok(PaneMoveParams {
        pane_id,
        destination,
        focus,
    })
}

fn pane_move_usage() -> String {
    "usage: kelpie pane move <pane_id> --tab <tab_id> --split right|down [--target-pane ID] [--ratio FLOAT] [--focus|--no-focus]\n       kelpie pane move <pane_id> --new-tab [--workspace ID] [--label TEXT] [--focus|--no-focus]\n       kelpie pane move <pane_id> --new-workspace [--label TEXT] [--tab-label TEXT] [--focus|--no-focus]"
        .into()
}

fn parse_pane_swap_args(args: &[String]) -> Result<PaneSwapParams, String> {
    let mut pane_id = None;
    let mut direction = None;
    let mut source_pane_id = None;
    let mut target_pane_id = None;

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--pane" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --pane".into());
                };
                pane_id = Some(super::normalize_pane_id(value));
                index += 2;
            }
            "--current" => {
                pane_id = None;
                index += 1;
            }
            "--direction" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --direction".into());
                };
                direction = Some(parse_pane_direction(value)?);
                index += 2;
            }
            "--source-pane" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --source-pane".into());
                };
                source_pane_id = Some(super::normalize_pane_id(value));
                index += 2;
            }
            "--target-pane" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --target-pane".into());
                };
                target_pane_id = Some(super::normalize_pane_id(value));
                index += 2;
            }
            other => return Err(format!("unknown option: {other}")),
        }
    }

    let directional = direction.is_some();
    let explicit = source_pane_id.is_some() || target_pane_id.is_some();
    match (directional, explicit) {
        (true, false) => Ok(PaneSwapParams {
            pane_id,
            direction,
            ..PaneSwapParams::default()
        }),
        (false, true) if pane_id.is_none() && source_pane_id.is_some() && target_pane_id.is_some() => {
            Ok(PaneSwapParams {
                source_pane_id,
                target_pane_id,
                ..PaneSwapParams::default()
            })
        }
        _ => Err(
            "usage: kelpie pane swap --direction left|right|up|down [--pane ID|--current]\n       kelpie pane swap --source-pane ID --target-pane ID"
                .into(),
        ),
    }
}

fn parse_split_direction(value: &str) -> Result<SplitDirection, String> {
    match value {
        "right" => Ok(SplitDirection::Right),
        "down" => Ok(SplitDirection::Down),
        _ => Err(format!(
            "invalid split direction: {value} (expected right or down)"
        )),
    }
}

fn parse_pane_direction(value: &str) -> Result<PaneDirection, String> {
    match value {
        "left" => Ok(PaneDirection::Left),
        "right" => Ok(PaneDirection::Right),
        "up" => Ok(PaneDirection::Up),
        "down" => Ok(PaneDirection::Down),
        _ => Err(format!(
            "invalid pane direction: {value} (expected left, right, up, or down)"
        )),
    }
}

fn pane_close(args: &[String]) -> std::io::Result<i32> {
    let Some(raw_pane_id) = args.first() else {
        eprintln!("usage: kelpie pane close <pane_id>");
        return Ok(2);
    };
    if args.len() != 1 {
        eprintln!("usage: kelpie pane close <pane_id>");
        return Ok(2);
    }

    super::runtime::pane_close(super::normalize_pane_id(raw_pane_id))
}

fn pane_reset_input_modes(args: &[String]) -> std::io::Result<i32> {
    match parse_pane_reset_input_modes_args(args, super::target::caller_pane_id()) {
        Ok(pane_id) => super::runtime::pane_reset_input_modes(pane_id),
        Err(message) => {
            eprintln!("{message}");
            eprintln!("usage: kelpie pane reset-input-modes [PANE_ID | --pane <ID> | --current]");
            Ok(2)
        }
    }
}

/// Pane for `pane reset-input-modes`: a positional id, `--pane <id>`, or
/// `--current` (the default), which needs `KELPIE_PANE_ID`.
fn parse_pane_reset_input_modes_args(
    args: &[String],
    env_pane_id: Option<String>,
) -> Result<String, String> {
    let mut pane_id = None;
    let mut index = 0;
    while index < args.len() {
        let selected = match args[index].as_str() {
            "--pane" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --pane".into());
                };
                index += 2;
                super::normalize_pane_id(value)
            }
            "--current" => {
                index += 1;
                env_pane_id
                    .clone()
                    .map(|id| super::normalize_pane_id(&id))
                    .ok_or("--current requires KELPIE_PANE_ID")?
            }
            other if !other.starts_with("--") => {
                index += 1;
                super::normalize_pane_id(other)
            }
            other => return Err(format!("unknown option: {other}")),
        };
        if pane_id.replace(selected).is_some() {
            return Err("provide only one pane selector".into());
        }
    }
    match pane_id {
        Some(pane_id) => Ok(pane_id),
        None => env_pane_id
            .map(|id| super::normalize_pane_id(&id))
            .ok_or_else(|| "no pane given and KELPIE_PANE_ID is not set".into()),
    }
}

fn pane_send_text(args: &[String]) -> std::io::Result<i32> {
    if args.len() < 2 {
        eprintln!("usage: kelpie pane send-text <pane_id> <text>");
        return Ok(2);
    }

    let pane_id = super::normalize_pane_id(&args[0]);
    let text = args[1..].join(" ");
    super::send_ok_request(Method::PaneSendText(PaneSendTextParams { pane_id, text }))
}

fn pane_send_keys(args: &[String]) -> std::io::Result<i32> {
    if args.len() < 2 {
        eprintln!("usage: kelpie pane send-keys <pane_id> <key> [key ...]");
        return Ok(2);
    }

    let pane_id = super::normalize_pane_id(&args[0]);
    let keys = args[1..].to_vec();
    super::send_ok_request(Method::PaneSendKeys(PaneSendKeysParams { pane_id, keys }))
}

fn pane_run(args: &[String]) -> std::io::Result<i32> {
    if args.len() < 2 {
        eprintln!("usage: kelpie pane run <pane_id> <command>");
        return Ok(2);
    }

    let pane_id = super::normalize_pane_id(&args[0]);
    let text = args[1..].join(" ");
    super::send_ok_request(Method::PaneSendInput(PaneSendInputParams {
        pane_id,
        text,
        keys: vec!["Enter".into()],
    }))
}

fn pane_wait_output(args: &[String]) -> std::io::Result<i32> {
    let params = match parse_pane_wait_output_args(args) {
        Ok(params) => params,
        Err(message) => {
            eprintln!("{message}");
            return Ok(2);
        }
    };

    super::print_response(&super::send_request(&Request {
        id: "cli:pane:wait-output".into(),
        method: Method::PaneWaitForOutput(params),
    })?)
}

fn parse_pane_wait_output_args(args: &[String]) -> Result<PaneWaitForOutputParams, String> {
    const USAGE: &str = "usage: kelpie pane wait-output <pane_id> (--match TEXT | --regex PATTERN) [--source visible|recent|recent-unwrapped] [--lines N] [--timeout MS] [--raw]";

    let args = super::expand_equals_args(
        args,
        &["--match", "--regex", "--source", "--lines", "--timeout"],
    );
    let mut pane_id = None;
    let mut source = ReadSource::Recent;
    let mut lines = None;
    let mut timeout_ms = None;
    let mut strip_ansi = true;
    let mut matcher = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            option @ ("--match" | "--regex") => {
                let Some(value) = args.get(index + 1) else {
                    return Err(format!("missing value for {option}"));
                };
                if matcher.is_some() {
                    return Err("--match and --regex are mutually exclusive".into());
                }
                matcher = Some(if option == "--regex" {
                    OutputMatch::Regex {
                        value: value.clone(),
                    }
                } else {
                    OutputMatch::Substring {
                        value: value.clone(),
                    }
                });
                index += 2;
            }
            "--source" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --source".into());
                };
                source = super::parse_read_source(value).map_err(|err| err.to_string())?;
                index += 2;
            }
            "--lines" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --lines".into());
                };
                lines =
                    Some(super::parse_u32_flag("--lines", value).map_err(|err| err.to_string())?);
                index += 2;
            }
            "--timeout" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("missing value for --timeout".into());
                };
                timeout_ms =
                    Some(super::parse_u64_flag("--timeout", value).map_err(|err| err.to_string())?);
                index += 2;
            }
            "--raw" => {
                strip_ansi = false;
                index += 1;
            }
            option if option.starts_with('-') => {
                return Err(format!("unknown option: {option}"));
            }
            positional => {
                if pane_id.is_some() {
                    return Err(format!("unexpected argument: {positional}"));
                }
                pane_id = Some(super::normalize_pane_id(positional));
                index += 1;
            }
        }
    }
    let Some(pane_id) = pane_id else {
        return Err(USAGE.into());
    };
    let Some(matcher) = matcher else {
        return Err("missing required --match or --regex".into());
    };
    Ok(PaneWaitForOutputParams {
        pane_id,
        source,
        lines,
        r#match: matcher,
        timeout_ms,
        strip_ansi,
    })
}

fn pane_report_agent(args: &[String]) -> std::io::Result<i32> {
    const USAGE: &str = "usage: kelpie pane report-agent <pane_id> --source ID --agent LABEL --state idle|working|blocked|unknown [--message TEXT] [--seq N] [--agent-session-id ID] [--agent-session-path PATH] [-- <resume-command...>]";

    let (args, resume_argv) = split_resume_argv(args);
    let args = super::expand_equals_args(
        args,
        &[
            "--source",
            "--agent",
            "--state",
            "--message",
            "--seq",
            "--agent-session-id",
            "--agent-session-path",
        ],
    );
    let mut pane_id = None;
    let mut source = None;
    let mut agent = None;
    let mut state = None;
    let mut message = None;
    let mut seq = None;
    let mut agent_session_id = None;
    let mut agent_session_path = None;

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--source" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --source");
                    return Ok(2);
                };
                source = Some(value.clone());
                index += 2;
            }
            "--agent" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --agent");
                    return Ok(2);
                };
                agent = Some(value.clone());
                index += 2;
            }
            "--state" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --state");
                    return Ok(2);
                };
                state = Some(super::parse_pane_agent_state(value)?);
                index += 2;
            }
            "--message" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --message");
                    return Ok(2);
                };
                message = Some(value.clone());
                index += 2;
            }
            "--seq" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --seq");
                    return Ok(2);
                };
                seq = Some(super::parse_u64_flag("--seq", value)?);
                index += 2;
            }
            "--agent-session-id" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --agent-session-id");
                    return Ok(2);
                };
                agent_session_id = Some(value.clone());
                index += 2;
            }
            "--agent-session-path" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --agent-session-path");
                    return Ok(2);
                };
                agent_session_path = Some(value.clone());
                index += 2;
            }
            option if option.starts_with('-') => {
                eprintln!("unknown option: {option}");
                return Ok(2);
            }
            positional => {
                if pane_id.is_some() {
                    eprintln!("unexpected argument: {positional}");
                    return Ok(2);
                }
                pane_id = Some(super::normalize_pane_id(positional));
                index += 1;
            }
        }
    }

    let Some(pane_id) = pane_id else {
        eprintln!("{USAGE}");
        return Ok(2);
    };
    let Some(source) = source.and_then(|source| {
        let source = source.trim().to_string();
        (!source.is_empty()).then_some(source)
    }) else {
        eprintln!("missing required --source");
        return Ok(2);
    };
    let Some(agent) = agent else {
        eprintln!("missing required --agent");
        return Ok(2);
    };
    let Some(state) = state else {
        eprintln!("missing required --state");
        return Ok(2);
    };

    super::send_ok_request(Method::PaneReportAgent(PaneReportAgentParams {
        pane_id,
        source,
        agent,
        state,
        message,
        seq,
        agent_session_id,
        agent_session_path,
        resume_argv,
    }))
}

fn split_resume_argv(args: &[String]) -> (&[String], Option<Vec<String>>) {
    match args.iter().position(|arg| arg == "--") {
        Some(separator) => (&args[..separator], Some(args[separator + 1..].to_vec())),
        None => (args, None),
    }
}

fn pane_report_agent_session(args: &[String]) -> std::io::Result<i32> {
    const USAGE: &str = "usage: kelpie pane report-agent-session <pane_id> --source ID --agent LABEL [--seq N] [--agent-session-id ID] [--agent-session-path PATH] [--session-start-source SOURCE] [-- <resume-command...>]";

    let (args, resume_argv) = split_resume_argv(args);
    let args = super::expand_equals_args(
        args,
        &[
            "--source",
            "--agent",
            "--seq",
            "--agent-session-id",
            "--agent-session-path",
            "--session-start-source",
        ],
    );
    let mut pane_id = None;
    let mut source = None;
    let mut agent = None;
    let mut seq = None;
    let mut agent_session_id = None;
    let mut agent_session_path = None;
    let mut session_start_source = None;

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--source" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --source");
                    return Ok(2);
                };
                source = Some(value.clone());
                index += 2;
            }
            "--agent" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --agent");
                    return Ok(2);
                };
                agent = Some(value.clone());
                index += 2;
            }
            "--seq" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --seq");
                    return Ok(2);
                };
                seq = Some(super::parse_u64_flag("--seq", value)?);
                index += 2;
            }
            "--agent-session-id" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --agent-session-id");
                    return Ok(2);
                };
                agent_session_id = Some(value.clone());
                index += 2;
            }
            "--agent-session-path" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --agent-session-path");
                    return Ok(2);
                };
                agent_session_path = Some(value.clone());
                index += 2;
            }
            "--session-start-source" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --session-start-source");
                    return Ok(2);
                };
                session_start_source = Some(value.clone());
                index += 2;
            }
            option if option.starts_with('-') => {
                eprintln!("unknown option: {option}");
                return Ok(2);
            }
            positional => {
                if pane_id.is_some() {
                    eprintln!("unexpected argument: {positional}");
                    return Ok(2);
                }
                pane_id = Some(super::normalize_pane_id(positional));
                index += 1;
            }
        }
    }

    let Some(pane_id) = pane_id else {
        eprintln!("{USAGE}");
        return Ok(2);
    };
    let Some(source) = source.and_then(|source| {
        let source = source.trim().to_string();
        (!source.is_empty()).then_some(source)
    }) else {
        eprintln!("missing required --source");
        return Ok(2);
    };
    let Some(agent) = agent else {
        eprintln!("missing required --agent");
        return Ok(2);
    };

    super::send_ok_request(Method::PaneReportAgentSession(
        PaneReportAgentSessionParams {
            pane_id,
            source,
            agent,
            seq,
            agent_session_id,
            agent_session_path,
            session_start_source,
            resume_argv,
        },
    ))
}

/// Largest hook payload read from stdin; a larger prompt can never match a submission
/// (at most 8192 bytes), so nothing is reported.
const MAX_PROMPT_HOOK_INPUT_BYTES: u64 = 1024 * 1024;
/// Upper bound on the hook's whole server exchange (status check and report); past it the
/// command exits 0 silently. Claude waits at most 10 s for the hook.
const PROMPT_HOOK_REPORT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Where the Antigravity CLI prompt hook keeps the pane's last reported turn record
/// (`AgyHookTurn::Prompt`): one small file per server socket and pane under Kelpie's
/// state directory. It holds only the conversation id and the prompt hash.
fn agy_turn_path(pane_id: &str) -> std::path::PathBuf {
    let socket = crate::session::active_api_socket_path();
    let key =
        crate::supervisor::submit::text_sha256_16(&format!("{}\u{0}{pane_id}", socket.display()));
    crate::config::state_dir()
        .join("agy-prompt-turns")
        .join(key)
}

/// A turn record untouched this long belongs to a turn that ended without a
/// `Stop` (interrupted): the same prompt again is a new turn. Each model call
/// of a running turn rewrites the record, so a long turn stays current.
const AGY_TURN_IDLE: std::time::Duration = std::time::Duration::from_secs(10 * 60);
/// Records older than this are swept when a new turn is recorded.
const AGY_TURN_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 60 * 60);
/// At most this many records are kept (newest first).
const AGY_TURN_MAX_FILES: usize = 256;

/// Records `record` as the pane's current agy turn. False when it already was, so the
/// model call is a repeat within a reported turn. A record that cannot be read counts as
/// new, so a broken state directory degrades to reporting every model call.
fn record_agy_turn(path: &std::path::Path, record: &str) -> bool {
    let recent = std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < AGY_TURN_IDLE);
    let repeat = recent && std::fs::read_to_string(path).is_ok_and(|previous| previous == record);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
        if !repeat {
            sweep_agy_turns(dir, path);
        }
    }
    // Rewritten on every model call so a running turn stays recent.
    let _ = std::fs::write(path, record);
    !repeat
}

/// Removes turn records of panes long gone and bounds the directory.
fn sweep_agy_turns(dir: &std::path::Path, keep: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut records: Vec<(std::time::SystemTime, std::path::PathBuf)> = entries
        .flatten()
        .filter(|entry| entry.path() != keep)
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
        .collect();
    records.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    for (index, (modified, path)) in records.iter().enumerate() {
        let old = modified.elapsed().is_ok_and(|age| age > AGY_TURN_MAX_AGE);
        if old || index + 1 >= AGY_TURN_MAX_FILES {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Fork (B1): run by the Claude integration's `UserPromptSubmit` hook with the hook JSON
/// on stdin. Sends only `prompt_ack_sha256_16` of the prompt, never the text. Prints
/// nothing on success (Claude adds hook stdout to the prompt context). The server exchange
/// is bounded by `PROMPT_HOOK_REPORT_TIMEOUT`; a slow or stuck server exits 0 silently.
/// Antigravity CLI runs it on every `PreInvocation` and on `Stop`; it reports the first
/// model call of each turn only (`agy_hook_turn`, `record_agy_turn`).
fn pane_report_prompt_submitted(args: &[String]) -> std::io::Result<i32> {
    use std::io::Read;

    const USAGE: &str =
        "usage: kelpie pane report-prompt-submitted <pane_id> --source ID --agent LABEL < hook.json";
    let args = super::expand_equals_args(args, &["--source", "--agent"]);
    let mut pane_id = None;
    let mut source = None;
    let mut agent = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            flag @ ("--source" | "--agent") => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for {flag}");
                    return Ok(2);
                };
                let slot = if flag == "--source" {
                    &mut source
                } else {
                    &mut agent
                };
                *slot = Some(value.trim().to_string()).filter(|value| !value.is_empty());
                index += 2;
            }
            option if option.starts_with('-') => {
                eprintln!("unknown option: {option}");
                return Ok(2);
            }
            positional => {
                if pane_id.is_some() {
                    eprintln!("{USAGE}");
                    return Ok(2);
                }
                pane_id = Some(super::normalize_pane_id(positional));
                index += 1;
            }
        }
    }
    let (Some(pane_id), Some(source), Some(agent)) = (pane_id, source, agent) else {
        eprintln!("{USAGE}");
        return Ok(2);
    };

    let Some(hook_agent) = crate::detect::parse_agent_label(&agent) else {
        return Ok(0);
    };
    let mut input = Vec::new();
    std::io::stdin()
        .take(MAX_PROMPT_HOOK_INPUT_BYTES + 1)
        .read_to_end(&mut input)?;
    if input.len() as u64 > MAX_PROMPT_HOOK_INPUT_BYTES {
        return Ok(0);
    }
    let Ok(text) = std::str::from_utf8(&input) else {
        return Ok(0);
    };
    let prompt_sha256_16 = if hook_agent == crate::detect::Agent::Antigravity {
        use crate::supervisor::submit::{agy_hook_turn, AgyHookTurn};
        let turn_path = agy_turn_path(&pane_id);
        match agy_hook_turn(text) {
            AgyHookTurn::Prompt { record, sha256_16 } => {
                if !record_agy_turn(&turn_path, &record) {
                    return Ok(0);
                }
                sha256_16
            }
            AgyHookTurn::TurnEnded => {
                let _ = std::fs::remove_file(&turn_path);
                return Ok(0);
            }
            AgyHookTurn::Ignore => return Ok(0),
        }
    } else {
        let Some(hash) = crate::supervisor::submit::hook_prompt_sha256_16(text, hook_agent) else {
            return Ok(0);
        };
        hash
    };
    drop(input);
    super::send_ok_request_bounded(
        Method::PaneReportPromptSubmitted(
            crate::api::schema::supervisor::PaneReportPromptSubmittedParams {
                pane_id,
                source,
                agent,
                prompt_sha256_16,
            },
        ),
        PROMPT_HOOK_REPORT_TIMEOUT,
    )
}

fn pane_release_agent(args: &[String]) -> std::io::Result<i32> {
    let Some(raw_pane_id) = args.first() else {
        eprintln!("usage: kelpie pane release-agent <pane_id> --source ID --agent LABEL [--seq N]");
        return Ok(2);
    };

    let pane_id = super::normalize_pane_id(raw_pane_id);
    let mut source = None;
    let mut agent = None;
    let mut seq = None;

    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--source" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --source");
                    return Ok(2);
                };
                source = Some(value.clone());
                index += 2;
            }
            "--agent" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --agent");
                    return Ok(2);
                };
                agent = Some(value.clone());
                index += 2;
            }
            "--seq" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --seq");
                    return Ok(2);
                };
                seq = Some(super::parse_u64_flag("--seq", value)?);
                index += 2;
            }
            other => {
                eprintln!("unknown option: {other}");
                return Ok(2);
            }
        }
    }

    let Some(source) = source.and_then(|source| {
        let source = source.trim().to_string();
        (!source.is_empty()).then_some(source)
    }) else {
        eprintln!("missing required --source");
        return Ok(2);
    };
    let Some(agent) = agent else {
        eprintln!("missing required --agent");
        return Ok(2);
    };

    super::send_ok_request(Method::PaneReleaseAgent(PaneReleaseAgentParams {
        pane_id,
        source,
        agent,
        seq,
    }))
}

fn pane_report_metadata(args: &[String]) -> std::io::Result<i32> {
    let Some(raw_pane_id) = args.first() else {
        eprintln!("usage: kelpie pane report-metadata <pane_id> --source ID [--agent LABEL] [--applies-to-source ID] [--title TEXT|--clear-title] [--display-agent TEXT|--clear-display-agent] [--state-label STATUS=TEXT] [--clear-state-labels] [--token NAME=VALUE] [--clear-token NAME] [--seq N] [--ttl-ms N]");
        return Ok(2);
    };

    let pane_id = super::normalize_pane_id(raw_pane_id);
    let mut source = None;
    let mut agent = None;
    let mut applies_to_source = None;
    let mut title = None;
    let mut display_agent = None;
    let mut state_labels = std::collections::HashMap::new();
    let mut tokens = std::collections::HashMap::new();
    let mut clear_title = false;
    let mut clear_display_agent = false;
    let mut clear_state_labels = false;
    let mut seq = None;
    let mut ttl_ms = None;

    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--source" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --source");
                    return Ok(2);
                };
                source = Some(value.clone());
                index += 2;
            }
            "--agent" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --agent");
                    return Ok(2);
                };
                agent = Some(value.clone());
                index += 2;
            }
            "--applies-to-source" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --applies-to-source");
                    return Ok(2);
                };
                applies_to_source = Some(value.clone());
                index += 2;
            }
            "--title" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --title");
                    return Ok(2);
                };
                title = Some(value.clone());
                index += 2;
            }
            "--clear-title" => {
                clear_title = true;
                index += 1;
            }
            "--display-agent" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --display-agent");
                    return Ok(2);
                };
                display_agent = Some(value.clone());
                index += 2;
            }
            "--clear-display-agent" => {
                clear_display_agent = true;
                index += 1;
            }
            "--state-label" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --state-label");
                    return Ok(2);
                };
                let Some((status, label)) = value.split_once('=') else {
                    eprintln!("expected --state-label STATUS=TEXT");
                    return Ok(2);
                };
                let status = status.trim().to_ascii_lowercase();
                if !matches!(
                    status.as_str(),
                    "idle" | "working" | "blocked" | "done" | "unknown"
                ) {
                    eprintln!("unknown state label: {status}");
                    return Ok(2);
                }
                state_labels.insert(status, label.to_string());
                index += 2;
            }
            "--clear-state-labels" => {
                clear_state_labels = true;
                index += 1;
            }
            "--token" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --token");
                    return Ok(2);
                };
                let (key, value) = match super::parse_token_assignment(value) {
                    Ok(token) => token,
                    Err(message) => {
                        eprintln!("{message}");
                        return Ok(2);
                    }
                };
                tokens.insert(key, value);
                index += 2;
            }
            "--clear-token" => {
                let Some(key) = args.get(index + 1) else {
                    eprintln!("missing value for --clear-token");
                    return Ok(2);
                };
                tokens.insert(key.clone(), None);
                index += 2;
            }
            "--seq" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --seq");
                    return Ok(2);
                };
                seq = Some(super::parse_u64_flag("--seq", value)?);
                index += 2;
            }
            "--ttl-ms" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --ttl-ms");
                    return Ok(2);
                };
                ttl_ms = Some(super::parse_u64_flag("--ttl-ms", value)?);
                index += 2;
            }
            other => {
                eprintln!("unknown option: {other}");
                return Ok(2);
            }
        }
    }

    let Some(source) = source.and_then(|source| {
        let source = source.trim().to_string();
        (!source.is_empty()).then_some(source)
    }) else {
        eprintln!("missing required --source");
        return Ok(2);
    };
    if applies_to_source
        .as_deref()
        .is_some_and(|source| source.trim().is_empty())
    {
        eprintln!("missing value for --applies-to-source");
        return Ok(2);
    }
    if title.is_some() && clear_title
        || display_agent.is_some() && clear_display_agent
        || !state_labels.is_empty() && clear_state_labels
    {
        eprintln!("cannot set and clear the same metadata field");
        return Ok(2);
    }
    if title.is_none()
        && display_agent.is_none()
        && state_labels.is_empty()
        && tokens.is_empty()
        && !clear_title
        && !clear_display_agent
        && !clear_state_labels
    {
        eprintln!("missing metadata field to set or clear");
        return Ok(2);
    }

    super::send_ok_request(Method::PaneReportMetadata(PaneReportMetadataParams {
        pane_id,
        source,
        agent,
        applies_to_source,
        title,
        display_agent,
        state_labels,
        tokens,
        clear_title,
        clear_display_agent,
        clear_state_labels,
        seq,
        ttl_ms,
    }))
}

fn print_pane_help() {
    eprintln!("kelpie pane commands:");
    eprintln!("  kelpie pane list [--workspace <workspace_id>]");
    eprintln!("  kelpie pane current [--pane ID|--current]");
    eprintln!("  kelpie pane get <pane_id>");
    eprintln!("  kelpie pane layout [--pane ID|--current]");
    eprintln!("  kelpie pane process-info [--pane ID|--current]");
    eprintln!("  kelpie pane neighbor --direction left|right|up|down [--pane ID|--current]");
    eprintln!("  kelpie pane edges [--pane ID|--current]");
    eprintln!("  kelpie pane focus --direction left|right|up|down [--pane ID|--current]");
    eprintln!(
        "  kelpie pane resize --direction left|right|up|down [--amount FLOAT] [--pane ID|--current]"
    );
    eprintln!("  kelpie pane zoom [<pane_id>|--pane ID|--current] [--toggle|--on|--off]");
    eprintln!("  kelpie pane rename <pane_id> <label>|--clear");
    eprintln!("  kelpie pane read <pane_id> [--source visible|recent|recent-unwrapped] [--lines N] [--format text|ansi] [--ansi]");
    eprintln!("  kelpie pane input [<pane_id>|--pane ID|--current] --right-click kelpie|pane");
    eprintln!(
        "  kelpie pane split [<pane_id>|--pane ID|--current] --direction right|down [--ratio FLOAT] [--cwd PATH] [--env KEY=VALUE] [--right-click kelpie|pane] [--focus] [--no-focus]"
    );
    eprintln!("  kelpie pane swap --direction left|right|up|down [--pane ID|--current]");
    eprintln!("  kelpie pane swap --source-pane ID --target-pane ID");
    eprintln!("  kelpie pane move <pane_id> --tab <tab_id> --split right|down [--target-pane ID] [--ratio FLOAT] [--focus|--no-focus]");
    eprintln!("  kelpie pane move <pane_id> --new-tab [--workspace ID] [--label TEXT] [--focus|--no-focus]");
    eprintln!("  kelpie pane move <pane_id> --new-workspace [--label TEXT] [--tab-label TEXT] [--focus|--no-focus]");
    eprintln!("  kelpie pane close <pane_id>");
    eprintln!("  kelpie pane send-text <pane_id> <text>");
    eprintln!("  kelpie pane send-keys <pane_id> <key> [key ...]");
    eprintln!("  kelpie pane wait-output <pane_id> (--match TEXT | --regex PATTERN) [--source visible|recent|recent-unwrapped] [--lines N] [--timeout MS] [--raw]");
    eprintln!("  kelpie pane report-agent <pane_id> --source ID --agent LABEL --state idle|working|blocked|unknown [--message TEXT] [--seq N] [--agent-session-id ID] [--agent-session-path PATH]");
    eprintln!("  kelpie pane report-agent-session <pane_id> --source ID --agent LABEL [--seq N] [--agent-session-id ID] [--agent-session-path PATH]");
    eprintln!(
        "  kelpie pane report-prompt-submitted <pane_id> --source ID --agent LABEL < hook.json"
    );
    eprintln!("  kelpie pane release-agent <pane_id> --source ID --agent LABEL [--seq N]");
    eprintln!("  kelpie pane report-metadata <pane_id> --source ID [--agent LABEL] [--applies-to-source ID] [--title TEXT|--clear-title] [--display-agent TEXT|--clear-display-agent] [--state-label STATUS=TEXT] [--clear-state-labels] [--token NAME=VALUE] [--clear-token NAME] [--seq N] [--ttl-ms N]");
    eprintln!("  kelpie pane run <pane_id> <command>");
}

#[cfg(test)]
mod reset_input_modes_args_tests {
    use super::parse_pane_reset_input_modes_args;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn pane_selectors_resolve_like_other_pane_verbs() {
        let env = Some("w1:p9".to_string());
        assert_eq!(
            parse_pane_reset_input_modes_args(&args(&["w1:p2"]), env.clone()),
            Ok("w1:p2".into())
        );
        assert_eq!(
            parse_pane_reset_input_modes_args(&args(&["--pane", "w1:p3"]), env.clone()),
            Ok("w1:p3".into())
        );
        assert_eq!(
            parse_pane_reset_input_modes_args(&args(&["--current"]), env.clone()),
            Ok("w1:p9".into())
        );
        assert_eq!(
            parse_pane_reset_input_modes_args(&[], env.clone()),
            Ok("w1:p9".into())
        );
        assert!(parse_pane_reset_input_modes_args(&[], None).is_err());
        assert!(parse_pane_reset_input_modes_args(&args(&["--current"]), None).is_err());
        assert!(
            parse_pane_reset_input_modes_args(&args(&["w1:p2", "--current"]), env.clone()).is_err()
        );
        assert!(parse_pane_reset_input_modes_args(&args(&["--pane"]), env.clone()).is_err());
        assert!(parse_pane_reset_input_modes_args(&args(&["--bogus"]), env).is_err());
    }

    #[test]
    fn request_round_trips_through_the_api_schema() {
        let request = crate::api::schema::Request {
            id: "cli:pane:reset-input-modes".into(),
            method: crate::api::schema::Method::PaneResetInputModes(
                crate::api::schema::PaneTarget {
                    pane_id: "w1:p2".into(),
                },
            ),
        };
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["method"], "pane.reset_input_modes");
        assert_eq!(json["params"]["pane_id"], "w1:p2");
        let back: crate::api::schema::Request = serde_json::from_value(json).unwrap();
        assert_eq!(back, request);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn agy_turn_record_reports_each_turn_once() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "kelpie-agy-turn-test-{}-{nanos}",
            std::process::id()
        ));
        let path = dir.join("nested").join("turn");
        assert!(record_agy_turn(&path, "conv\naaaa"), "first call of a turn");
        assert!(!record_agy_turn(&path, "conv\naaaa"), "repeat model call");
        assert!(record_agy_turn(&path, "conv\nbbbb"), "a new prompt");
        assert!(record_agy_turn(&path, "other\nbbbb"), "a new conversation");
        // Stop removes the record, so an identical next prompt is reported again.
        std::fs::remove_file(&path).unwrap();
        assert!(record_agy_turn(&path, "other\nbbbb"));
        // A record left by an interrupted turn goes stale: the same prompt is new.
        let age = |path: &std::path::Path, by: std::time::Duration| {
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - by - std::time::Duration::from_secs(1))
                .unwrap();
        };
        age(&path, AGY_TURN_IDLE);
        assert!(record_agy_turn(&path, "other\nbbbb"), "stale record");
        // Old records of other panes are swept when a new turn is recorded.
        let gone = path.with_file_name("gone");
        std::fs::write(&gone, "x").unwrap();
        age(&gone, AGY_TURN_MAX_AGE);
        assert!(record_agy_turn(&path, "other\ncccc"));
        assert!(!gone.exists(), "old record swept");
        let _ = std::fs::remove_dir_all(&dir);
        assert_ne!(agy_turn_path("w1:p1"), agy_turn_path("w1:p2"));
    }

    #[test]
    fn parse_pane_split_args_accepts_ratio() {
        let params = parse_pane_split_args(
            &args(&["issue-1", "--direction", "right", "--ratio", "0.333"]),
            None,
        )
        .unwrap();

        assert_eq!(params.target_pane_id, Some("issue-1".into()));
        assert_eq!(params.direction, crate::api::schema::SplitDirection::Right);
        assert_eq!(params.ratio, Some(0.333));
        assert_eq!(params.right_click, PaneRightClickTarget::Kelpie);
    }

    #[test]
    fn parse_pane_split_args_accepts_pane_right_click_target() {
        let params = parse_pane_split_args(
            &args(&["--direction", "right", "--right-click", "pane"]),
            None,
        )
        .unwrap();

        assert_eq!(params.right_click, PaneRightClickTarget::Pane);
    }

    #[test]
    fn parse_pane_input_args_requires_and_uses_calling_pane() {
        let params = parse_pane_input_args(
            &args(&["--current", "--right-click", "pane"]),
            Some("issue-1:p1"),
        )
        .unwrap();

        assert_eq!(params.pane_id, "issue-1:p1");
        assert_eq!(params.right_click, PaneRightClickTarget::Pane);
        assert!(
            parse_pane_input_args(&args(&["--current", "--right-click", "pane"]), None).is_err()
        );
    }

    #[test]
    fn parse_pane_input_args_rejects_conflicting_selectors() {
        assert!(parse_pane_input_args(
            &args(&["pane-a", "--pane", "pane-b", "--right-click", "pane"]),
            None,
        )
        .is_err());
        assert!(parse_pane_input_args(
            &args(&["--pane", "pane-a", "--current", "--right-click", "pane",]),
            Some("pane-b"),
        )
        .is_err());
    }

    #[test]
    fn parse_pane_split_args_accepts_equals_right_click_target() {
        let params =
            parse_pane_split_args(&args(&["--direction", "right", "--right-click=pane"]), None)
                .unwrap();

        assert_eq!(params.right_click, PaneRightClickTarget::Pane);
    }

    #[test]
    fn parse_pane_split_args_accepts_current_target() {
        let params = parse_pane_split_args(
            &args(&["--direction", "down", "--current"]),
            Some("issue-1"),
        )
        .unwrap();

        assert_eq!(params.target_pane_id, Some("issue-1".into()));
        assert_eq!(params.direction, crate::api::schema::SplitDirection::Down);
    }

    #[test]
    fn parse_pane_split_args_current_without_env_is_rejected() {
        assert!(parse_pane_split_args(&args(&["--direction", "down", "--current"]), None).is_err());
    }

    #[test]
    fn parse_pane_split_args_omitted_target_uses_caller() {
        let params = parse_pane_split_args(
            &args(&["--no-focus", "--direction", "right", "--cwd", "/var/tmp"]),
            Some("w1:p2"),
        )
        .unwrap();

        assert_eq!(params.target_pane_id, Some("w1:p2".into()));
        assert!(!params.focus);
    }

    #[test]
    fn parse_pane_split_args_without_caller_keeps_focused_fallback() {
        let params = parse_pane_split_args(&args(&["--direction", "down"]), None).unwrap();

        assert_eq!(params.target_pane_id, None);
    }

    #[test]
    fn parse_pane_split_args_explicit_target_overrides_caller() {
        for target in [args(&["w2:p3"]), args(&["--pane", "w2:p3"])] {
            let mut input = target;
            input.extend(args(&["--direction", "right"]));
            let params = parse_pane_split_args(&input, Some("w1:p2")).unwrap();

            assert_eq!(params.target_pane_id, Some("w2:p3".into()));
        }
    }

    #[test]
    fn parse_pane_current_args_uses_env_pane_by_default() {
        let pane_id = parse_pane_current_args(&args(&[]), Some("issue-1")).unwrap();

        assert_eq!(pane_id, Some("issue-1".into()));
    }

    #[test]
    fn parse_pane_current_args_accepts_explicit_pane() {
        let pane_id =
            parse_pane_current_args(&args(&["--pane", "issue-2"]), Some("issue-1")).unwrap();

        assert_eq!(pane_id, Some("issue-2".into()));
    }

    #[test]
    fn parse_pane_current_args_current_keeps_env_pane() {
        let pane_id = parse_pane_current_args(&args(&["--current"]), Some("issue-1")).unwrap();

        assert_eq!(pane_id, Some("issue-1".into()));
    }

    #[test]
    fn parse_pane_current_args_without_env_falls_back_to_focused_pane() {
        let pane_id = parse_pane_current_args(&args(&[]), None).unwrap();

        assert_eq!(pane_id, None);
    }

    #[test]
    fn parse_pane_swap_args_accepts_directional_current() {
        let params = parse_pane_swap_args(&args(&["--direction", "right"])).unwrap();

        assert_eq!(params.pane_id, None);
        assert_eq!(params.direction, Some(PaneDirection::Right));
        assert_eq!(params.source_pane_id, None);
        assert_eq!(params.target_pane_id, None);
    }

    #[test]
    fn parse_pane_swap_args_accepts_explicit_source_and_target() {
        let params = parse_pane_swap_args(&args(&[
            "--source-pane",
            "issue-1",
            "--target-pane",
            "issue-2",
        ]))
        .unwrap();

        assert_eq!(params.direction, None);
        assert_eq!(params.source_pane_id, Some("issue-1".into()));
        assert_eq!(params.target_pane_id, Some("issue-2".into()));
    }

    #[test]
    fn parse_pane_swap_args_rejects_mixed_forms() {
        let err = parse_pane_swap_args(&args(&[
            "--direction",
            "left",
            "--source-pane",
            "issue-1",
            "--target-pane",
            "issue-2",
        ]))
        .unwrap_err();

        assert!(err.contains("usage: kelpie pane swap"));
    }

    #[test]
    fn parse_pane_move_args_accepts_existing_tab_destination() {
        let params = parse_pane_move_args(&args(&[
            "issue-1",
            "--tab",
            "issue:2",
            "--split",
            "right",
            "--target-pane",
            "issue-3",
            "--ratio",
            "0.25",
            "--no-focus",
        ]))
        .unwrap();

        assert_eq!(params.pane_id, "issue-1");
        assert!(!params.focus);
        assert_eq!(
            params.destination,
            PaneMoveDestination::Tab {
                tab_id: "issue:2".into(),
                target_pane_id: Some("issue-3".into()),
                split: SplitDirection::Right,
                ratio: Some(0.25),
            }
        );
    }

    #[test]
    fn parse_pane_move_args_rejects_target_pane_without_tab() {
        let err =
            parse_pane_move_args(&args(&["issue-1", "--target-pane", "issue-2"])).unwrap_err();

        assert!(err.contains("usage: kelpie pane move"));
    }

    #[test]
    fn parse_pane_move_args_rejects_non_finite_ratio() {
        let err = parse_pane_move_args(&args(&[
            "issue-1", "--tab", "issue:2", "--split", "right", "--ratio", "NaN",
        ]))
        .unwrap_err();

        assert!(err.contains("invalid ratio"));
    }

    #[test]
    fn parse_pane_zoom_args_defaults_to_current_toggle() {
        let params = parse_pane_zoom_args(&args(&[])).unwrap();

        assert_eq!(params.pane_id, None);
        assert_eq!(params.mode, PaneZoomMode::Toggle);
    }

    #[test]
    fn parse_pane_zoom_args_accepts_positional_pane_and_on() {
        let params = parse_pane_zoom_args(&args(&["issue-1", "--on"])).unwrap();

        assert_eq!(params.pane_id, Some("issue-1".into()));
        assert_eq!(params.mode, PaneZoomMode::On);
    }

    #[test]
    fn parse_pane_zoom_args_accepts_pane_option_and_off() {
        let params = parse_pane_zoom_args(&args(&["--pane", "issue-2", "--off"])).unwrap();

        assert_eq!(params.pane_id, Some("issue-2".into()));
        assert_eq!(params.mode, PaneZoomMode::Off);
    }

    #[test]
    fn parse_pane_zoom_args_rejects_multiple_modes() {
        let err = parse_pane_zoom_args(&args(&["--on", "--off"])).unwrap_err();

        assert!(err.contains("provide only one"));
    }

    #[test]
    fn parse_pane_neighbor_args_accepts_directional_current() {
        let params = parse_pane_neighbor_args(&args(&["--direction", "down"])).unwrap();

        assert_eq!(params.pane_id, None);
        assert_eq!(params.direction, PaneDirection::Down);
    }

    #[test]
    fn parse_optional_current_pane_args_accepts_current_target() {
        let pane_id =
            parse_optional_current_pane_args(&args(&["--current"]), Some("issue-1")).unwrap();

        assert_eq!(pane_id, Some("issue-1".into()));
    }

    #[test]
    fn parse_optional_current_pane_args_current_without_env_keeps_focused_fallback() {
        let pane_id = parse_optional_current_pane_args(&args(&["--current"]), None).unwrap();

        assert_eq!(pane_id, None);
    }

    #[test]
    fn parse_optional_current_pane_args_omitted_target_keeps_focused_fallback() {
        let pane_id = parse_optional_current_pane_args(&args(&[]), Some("issue-1")).unwrap();

        assert_eq!(pane_id, None);
    }

    #[test]
    fn parse_optional_current_pane_args_accepts_explicit_pane() {
        let pane_id =
            parse_optional_current_pane_args(&args(&["--pane", "issue-2"]), Some("issue-1"))
                .unwrap();

        assert_eq!(pane_id, Some("issue-2".into()));
    }

    #[test]
    fn parse_pane_focus_args_accepts_directional_current() {
        let params = parse_pane_focus_args(&args(&["--direction", "up"])).unwrap();

        assert_eq!(params.pane_id, None);
        assert_eq!(params.direction, PaneDirection::Up);
    }

    #[test]
    fn parse_pane_resize_args_accepts_amount_and_pane() {
        let params = parse_pane_resize_args(&args(&[
            "--pane",
            "issue-2",
            "--direction",
            "left",
            "--amount",
            "0.125",
        ]))
        .unwrap();

        assert_eq!(params.pane_id, Some("issue-2".into()));
        assert_eq!(params.direction, PaneDirection::Left);
        assert_eq!(params.amount, Some(0.125));
    }

    #[test]
    fn parse_pane_read_args_defaults_with_bare_pane_id() {
        let params = parse_pane_read_args(&args(&["issue-1"])).unwrap();

        assert_eq!(params.pane_id, "issue-1");
        assert_eq!(params.source, ReadSource::Recent);
        assert_eq!(params.lines, None);
        assert_eq!(params.format, ReadFormat::Text);
        assert!(params.strip_ansi);
    }

    #[test]
    fn parse_pane_read_args_accepts_space_separated_options() {
        let params = parse_pane_read_args(&args(&[
            "issue-1", "--source", "visible", "--lines", "5", "--ansi",
        ]))
        .unwrap();

        assert_eq!(params.pane_id, "issue-1");
        assert_eq!(params.source, ReadSource::Visible);
        assert_eq!(params.lines, Some(5));
        assert_eq!(params.format, ReadFormat::Ansi);
    }

    #[test]
    fn parse_pane_read_args_accepts_reordered_equals_options() {
        let params =
            parse_pane_read_args(&args(&["--source=visible", "--lines=5", "issue-1"])).unwrap();

        assert_eq!(params.pane_id, "issue-1");
        assert_eq!(params.source, ReadSource::Visible);
        assert_eq!(params.lines, Some(5));
    }

    #[test]
    fn parse_pane_wait_output_args_accepts_space_separated_options() {
        let params = parse_pane_wait_output_args(&args(&[
            "issue-1",
            "--match",
            "ready",
            "--timeout",
            "5000",
        ]))
        .unwrap();

        assert_eq!(params.pane_id, "issue-1");
        assert_eq!(
            params.r#match,
            OutputMatch::Substring {
                value: "ready".into()
            }
        );
        assert_eq!(params.timeout_ms, Some(5000));
        assert_eq!(params.source, ReadSource::Recent);
        assert!(params.strip_ansi);
    }

    #[test]
    fn parse_pane_wait_output_args_accepts_reordered_equals_options() {
        let params =
            parse_pane_wait_output_args(&args(&["--match=a=b", "--timeout=100", "issue-1"]))
                .unwrap();

        assert_eq!(params.pane_id, "issue-1");
        assert_eq!(
            params.r#match,
            OutputMatch::Substring {
                value: "a=b".into()
            }
        );
        assert_eq!(params.timeout_ms, Some(100));
    }

    #[test]
    fn parse_pane_wait_output_args_requires_matcher() {
        let err = parse_pane_wait_output_args(&args(&["issue-1"])).unwrap_err();
        assert!(err.contains("missing required --match or --regex"));
    }

    #[test]
    fn parse_pane_wait_output_args_rejects_conflicting_matchers() {
        let err = parse_pane_wait_output_args(&args(&["issue-1", "--match", "a", "--regex", "b"]))
            .unwrap_err();
        assert!(err.contains("mutually exclusive"));
    }
}
