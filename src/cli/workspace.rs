use std::collections::HashMap;

use crate::api::schema::{
    Method, WorkspaceActivityFilter, WorkspaceCreateParams, WorkspaceRenameParams,
    WorkspaceReportMetadataParams, WorkspaceSearchParams,
};

const WORKSPACE_LIST_USAGE: &str = "usage: kelpie workspace list [--agent NAME]... [--activity active|recent|stale] [--search TEXT] [--stale-after DURATION]";

pub(super) fn run_workspace_command(args: &[String]) -> std::io::Result<i32> {
    let Some(subcommand) = args.first().map(|arg| arg.as_str()) else {
        print_workspace_help();
        return Ok(2);
    };

    match subcommand {
        "list" => workspace_list(&args[1..]),
        "create" => workspace_create(&args[1..]),
        "get" => workspace_get(&args[1..]),
        "focus" => workspace_focus(&args[1..]),
        "rename" => workspace_rename(&args[1..]),
        "report-metadata" => workspace_report_metadata(&args[1..]),
        "close" => workspace_close(&args[1..]),
        "help" | "--help" | "-h" => {
            print_workspace_help();
            Ok(0)
        }
        _ => {
            print_workspace_help();
            Ok(2)
        }
    }
}

fn workspace_list(args: &[String]) -> std::io::Result<i32> {
    if args.is_empty() {
        return super::runtime::workspace_list();
    }
    // The same validated value the sidebar uses.
    let ui = crate::config::Config::load().config.ui;
    let params = match parse_workspace_search_args(args, ui.filter_stale_after_ms()) {
        Ok(mut params) => {
            // Always sent, like the cutoff: the server has no view of this config.
            params.agentless_stale = Some(ui.filter_agentless_stale);
            params
        }
        Err(message) => {
            eprintln!("{message}");
            eprintln!("{WORKSPACE_LIST_USAGE}");
            return Ok(2);
        }
    };
    let response = super::send_request(&crate::api::schema::Request {
        id: "cli:workspace:search".into(),
        method: Method::WorkspaceSearch(params),
    })?;
    if response_is_unknown_search_method(&response) {
        eprintln!("{}", old_server_hint());
        return Ok(1);
    }
    let status = super::print_response(&response)?;
    if status == 0
        && response
            .pointer("/result/workspaces")
            .and_then(serde_json::Value::as_array)
            .is_some_and(Vec::is_empty)
    {
        eprintln!("no workspaces match");
    }
    Ok(status)
}

/// Filter flags of `kelpie workspace list`, checked before any request is sent.
fn parse_workspace_search_args(
    args: &[String],
    default_stale_after_ms: u64,
) -> Result<WorkspaceSearchParams, String> {
    use crate::workspace_filter as filter;

    let mut params = WorkspaceSearchParams::default();
    let mut stale_after_ms = None;
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        let value = || {
            args.get(index + 1)
                .map(String::as_str)
                .ok_or_else(|| format!("missing value for {flag}"))
        };
        match flag {
            "--agent" => params.agents.push(value()?.to_owned()),
            "--activity" => {
                let value = value()?;
                params.activity = Some(
                    match filter::ActivityGroup::parse(value)
                        .ok_or_else(|| format!("unknown activity: {value}"))?
                    {
                        filter::ActivityGroup::Active => WorkspaceActivityFilter::Active,
                        filter::ActivityGroup::Recent => WorkspaceActivityFilter::Recent,
                        filter::ActivityGroup::Stale => WorkspaceActivityFilter::Stale,
                    },
                );
            }
            "--search" => {
                let text = filter::validate_text(value()?)
                    .map_err(|message| format!("--search: {message}"))?;
                params.text = Some(text.to_owned());
            }
            "--stale-after" => {
                let value = value()?;
                let parsed = crate::config::StaleAfterConfig::parse(value)
                    .map(crate::config::StaleAfterConfig::as_millis)
                    .filter(|ms| {
                        (filter::MIN_STALE_AFTER_MS..=filter::MAX_STALE_AFTER_MS).contains(ms)
                    })
                    .ok_or_else(|| {
                        format!("--stale-after must be a duration from 1m to 30d, got {value}")
                    })?;
                stale_after_ms = Some(parsed);
            }
            other => return Err(format!("unknown option: {other}")),
        }
        index += 2;
    }
    filter::parse_agent_names(&params.agents)?;
    params.stale_after_ms = Some(stale_after_ms.unwrap_or(default_stale_after_ms));
    Ok(params)
}

/// What to do about a server without `workspace.search`. The restart guidance and the
/// unfiltered command both name the server this command reached (a `--machine`
/// target, an explicit session or the local default), so following the hint never
/// stops or lists a different server.
fn old_server_hint() -> String {
    format!(
        "this kelpie server does not support workspace filters.\n{}\nOr run `{} workspace list` without filters.",
        super::target::restart_guidance(),
        super::target::command_prefix(),
    )
}

/// An older server rejects the unknown method while parsing the request, with
/// `invalid_request` naming the variant. Any other error is reported as it is.
fn response_is_unknown_search_method(response: &serde_json::Value) -> bool {
    let Some(error) = response.get("error") else {
        return false;
    };
    error.get("code").and_then(serde_json::Value::as_str) == Some("invalid_request")
        && error
            .get("message")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|message| {
                message.contains("unknown variant") && message.contains("workspace.search")
            })
}

fn workspace_create(args: &[String]) -> std::io::Result<i32> {
    let mut cwd = None;
    let mut focus = false;
    let mut label = None;
    let mut env = HashMap::new();

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--cwd" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --cwd");
                    return Ok(2);
                };
                cwd = Some(value.clone());
                index += 2;
            }
            "--label" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --label");
                    return Ok(2);
                };
                label = Some(value.clone());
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
                    eprintln!("missing value for --env");
                    return Ok(2);
                };
                let (key, value) = match super::parse_env_assignment(value) {
                    Ok(pair) => pair,
                    Err(err) => {
                        eprintln!("{err}");
                        return Ok(2);
                    }
                };
                env.insert(key, value);
                index += 2;
            }
            other => {
                eprintln!("unknown option: {other}");
                return Ok(2);
            }
        }
    }

    super::runtime::workspace_create(WorkspaceCreateParams {
        source_workspace_id: None,
        cwd,
        focus,
        label,
        env,
    })
}

fn workspace_get(args: &[String]) -> std::io::Result<i32> {
    let Some(raw_workspace_id) = args.first() else {
        eprintln!("usage: kelpie workspace get <workspace_id>");
        return Ok(2);
    };
    if args.len() != 1 {
        eprintln!("usage: kelpie workspace get <workspace_id>");
        return Ok(2);
    }

    super::runtime::workspace_get(super::normalize_workspace_id(raw_workspace_id))
}

fn workspace_focus(args: &[String]) -> std::io::Result<i32> {
    let Some(raw_workspace_id) = args.first() else {
        eprintln!("usage: kelpie workspace focus <workspace_id>");
        return Ok(2);
    };
    if args.len() != 1 {
        eprintln!("usage: kelpie workspace focus <workspace_id>");
        return Ok(2);
    }

    super::runtime::workspace_focus(super::normalize_workspace_id(raw_workspace_id))
}

fn workspace_rename(args: &[String]) -> std::io::Result<i32> {
    if args.len() < 2 {
        eprintln!("usage: kelpie workspace rename <workspace_id> <label>");
        return Ok(2);
    }

    super::runtime::workspace_rename(WorkspaceRenameParams {
        workspace_id: super::normalize_workspace_id(&args[0]),
        label: args[1..].join(" "),
    })
}

fn workspace_report_metadata(args: &[String]) -> std::io::Result<i32> {
    let Some(raw_workspace_id) = args.first() else {
        eprintln!("usage: kelpie workspace report-metadata <workspace_id> --source ID [--token NAME=VALUE] [--clear-token NAME] [--seq N] [--ttl-ms N]");
        return Ok(2);
    };
    let workspace_id = super::normalize_workspace_id(raw_workspace_id);
    let mut source = None;
    let mut tokens = HashMap::new();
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
    let Some(source) = source.filter(|source| !source.trim().is_empty()) else {
        eprintln!("missing required --source");
        return Ok(2);
    };
    if tokens.is_empty() {
        eprintln!("missing token to set or clear");
        return Ok(2);
    }
    super::send_ok_request(Method::WorkspaceReportMetadata(
        WorkspaceReportMetadataParams {
            workspace_id,
            source,
            tokens,
            seq,
            ttl_ms,
        },
    ))
}

fn workspace_close(args: &[String]) -> std::io::Result<i32> {
    let (raw_workspace_id, close_group) = match args {
        [workspace_id] => (workspace_id, false),
        [workspace_id, flag] if flag == "--group" => (workspace_id, true),
        _ => {
            eprintln!("usage: kelpie workspace close <workspace_id> [--group]");
            return Ok(2);
        }
    };

    super::runtime::workspace_close(crate::api::schema::WorkspaceCloseParams {
        workspace_id: super::normalize_workspace_id(raw_workspace_id),
        close_group,
    })
}

fn print_workspace_help() {
    eprintln!("kelpie workspace commands:");
    eprintln!("  kelpie workspace list [--agent NAME]... [--activity active|recent|stale] [--search TEXT] [--stale-after DURATION]");
    eprintln!("  kelpie workspace create [--cwd PATH] [--label TEXT] [--env KEY=VALUE] [--focus] [--no-focus]");
    eprintln!("  kelpie workspace get <workspace_id>");
    eprintln!("  kelpie workspace focus <workspace_id>");
    eprintln!("  kelpie workspace rename <workspace_id> <label>");
    eprintln!("  kelpie workspace report-metadata <workspace_id> --source ID [--token NAME=VALUE] [--clear-token NAME] [--seq N] [--ttl-ms N]");
    eprintln!("  kelpie workspace close <workspace_id> [--group]");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    const DAY_MS: u64 = 86_400_000;

    #[test]
    fn filter_flags_build_search_params() {
        let params = parse_workspace_search_args(
            &args(&[
                "--agent",
                "claude",
                "--agent",
                "other",
                "--activity",
                "stale",
                "--search",
                " api ",
            ]),
            DAY_MS,
        )
        .expect("valid flags");
        assert_eq!(params.agents, ["claude", "other"]);
        assert_eq!(params.activity, Some(WorkspaceActivityFilter::Stale));
        assert_eq!(params.text.as_deref(), Some("api"));
        assert_eq!(params.stale_after_ms, Some(DAY_MS), "config default");
        let params =
            parse_workspace_search_args(&args(&["--stale-after", "90m"]), DAY_MS).expect("90m");
        assert_eq!(params.stale_after_ms, Some(90 * 60_000));
    }

    #[test]
    fn bad_flags_fail_before_any_request() {
        for (input, expected) in [
            (&["--activity", "foo"][..], "unknown activity: foo"),
            (&["--agent", "droid"], "unknown agent: droid"),
            (&["--agent"], "missing value for --agent"),
            (&["--search", "   "], "--search: text must be"),
            (&["--stale-after", "10s"], "--stale-after must be"),
            (&["--stale-after", "31d"], "--stale-after must be"),
            (&["--bogus", "x"], "unknown option: --bogus"),
        ] {
            let error = parse_workspace_search_args(&args(input), DAY_MS).expect_err(expected);
            assert!(error.starts_with(expected), "{input:?}: {error}");
        }
    }

    #[test]
    fn only_the_unknown_method_error_means_an_old_server() {
        let old = serde_json::json!({"id": "x", "error": {
            "code": "invalid_request",
            "message": "invalid request: unknown variant `workspace.search`, expected one of `ping`, `server.stop` at line 1 column 40"
        }});
        assert!(response_is_unknown_search_method(&old));
        let bad_agent = serde_json::json!({"id": "x", "error": {
            "code": "invalid_request",
            "message": "unknown agent: droid; known: pi, claude"
        }});
        assert!(!response_is_unknown_search_method(&bad_agent));
        let success = serde_json::json!({"id": "x", "result": {"workspaces": []}});
        assert!(!response_is_unknown_search_method(&success));
    }

    #[test]
    fn the_old_server_hint_names_the_targeted_machine() {
        let hint = super::super::target::with_test_client(
            crate::api::client::ApiClient::local(),
            old_server_hint,
        );
        assert!(
            hint.contains("restart the server on machine 'test-machine' (session remote-session)"),
            "{hint}"
        );
        assert!(
            !hint.contains("server stop"),
            "no local stop command: {hint}"
        );
        assert!(
            !hint.contains("session stop"),
            "no local stop command: {hint}"
        );
        assert!(hint.contains("kelpie --machine "), "{hint}");
        assert!(
            hint.ends_with(" workspace list` without filters."),
            "{hint}"
        );
    }
}
