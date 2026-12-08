//! Expiry-only inspection of the processes owned by a candidate agent terminal.
//! Configuration values are compared in memory and never logged.
use std::io::{BufRead, Read};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
struct McpCommand {
    name: String,
    argv: Vec<String>,
}

fn basename(value: &str) -> &str {
    value.rsplit(['/', '\\']).next().unwrap_or(value)
}

fn expanded(value: &str, home: &Path) -> String {
    value.strip_prefix("~/").map_or_else(
        || value.to_owned(),
        |rest| home.join(rest).to_string_lossy().into_owned(),
    )
}

fn executable_path(value: &str) -> Option<PathBuf> {
    let path = Path::new(value);
    if path.is_absolute() || value.contains(['/', '\\']) {
        return std::fs::canonicalize(path).ok();
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).find_map(|dir| std::fs::canonicalize(dir.join(value)).ok())
    })
}

fn same_executable(actual: &str, configured: &str) -> bool {
    actual == configured
        || (!configured.contains(['/', '\\']) && basename(actual) == configured)
        || (cfg!(windows)
            && !configured.contains(['/', '\\'])
            && basename(actual)
                .trim_end_matches(".exe")
                .eq_ignore_ascii_case(configured.trim_end_matches(".exe")))
        || executable_path(actual)
            .zip(executable_path(configured))
            .is_some_and(|(a, b)| a == b)
}

fn interpreter_matches(actual: &str, declared: &str) -> bool {
    if same_executable(actual, declared) {
        return true;
    }
    let actual = basename(actual).to_ascii_lowercase();
    let declared = basename(declared).to_ascii_lowercase();
    let python = |name: &str| {
        name.strip_prefix("python").is_some_and(|suffix| {
            suffix.is_empty() || suffix.chars().all(|c| c.is_ascii_digit() || c == '.')
        })
    };
    python(actual.trim_end_matches(".exe")) && python(declared.trim_end_matches(".exe"))
}

fn shebang_interpreter(command: &str) -> Option<String> {
    let path = executable_path(command)?;
    let file = std::fs::File::open(path).ok()?;
    let mut first = String::new();
    std::io::BufReader::new(file.take(1024))
        .read_line(&mut first)
        .ok()?;
    let mut words = first.strip_prefix("#!")?.split_whitespace();
    let interpreter = words.next()?;
    if basename(interpreter) == "env" {
        let program = words.next()?;
        (!program.starts_with('-') && words.next().is_none()).then(|| program.to_owned())
    } else {
        words.next().is_none().then(|| interpreter.to_owned())
    }
}

fn command_matches(argv: &[String], command: &[String]) -> bool {
    if command.is_empty() || argv.is_empty() {
        return false;
    }
    if argv.len() == command.len() && same_executable(&argv[0], &command[0]) {
        return argv[1..]
            .iter()
            .zip(&command[1..])
            .enumerate()
            .all(|(i, (actual, expected))| {
                actual == expected
                    || i == 0
                        && Path::new(expected).is_absolute()
                        && same_executable(actual, expected)
            });
    }
    // A configured executable script appears in the kernel as interpreter + script.
    // Verify the script's shebang and exact remaining arguments, not the interpreter name alone.
    argv.len() == command.len() + 1
        && argv
            .get(1)
            .is_some_and(|script| same_executable(script, &command[0]))
        && argv[2..] == command[1..]
        && shebang_interpreter(&command[0])
            .is_some_and(|interpreter| interpreter_matches(&argv[0], &interpreter))
}

fn add_json_commands(value: &serde_json::Value, home: &Path, out: &mut Vec<McpCommand>) {
    if let Some(servers) = value
        .get("mcpServers")
        .and_then(serde_json::Value::as_object)
    {
        for (name, server) in servers {
            let Some(command) = server.get("command").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let mut argv = vec![expanded(command, home)];
            if let Some(args) = server.get("args").and_then(serde_json::Value::as_array) {
                argv.extend(
                    args.iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(|s| expanded(s, home)),
                );
            }
            out.push(McpCommand {
                name: name.clone(),
                argv,
            });
        }
    }
}

fn read_small(path: &Path) -> Option<String> {
    (std::fs::metadata(path).ok()?.len() <= 4 * 1024 * 1024)
        .then(|| std::fs::read_to_string(path).ok())
        .flatten()
}

/// Which agents' MCP configuration may vouch for a helper process. An agent's
/// helpers are recognized from its own configuration, never from another agent's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct McpSources {
    claude: bool,
    codex: bool,
}

impl McpSources {
    fn for_agent(agent: crate::detect::Agent) -> Self {
        match agent {
            crate::detect::Agent::Claude => Self {
                claude: true,
                codex: false,
            },
            crate::detect::Agent::Codex => Self {
                claude: false,
                codex: true,
            },
            _ => Self {
                claude: true,
                codex: true,
            },
        }
    }
}

fn configured_mcp_commands(cwd: &Path, sources: McpSources) -> Vec<McpCommand> {
    // Windows normally has no HOME; the shared lookup falls back to the user profile.
    let Ok(home) = crate::integration::home_dir() else {
        return Vec::new();
    };
    let codex_home = crate::integration::codex_dir().unwrap_or_else(|_| home.join(".codex"));
    mcp_commands_from(&home, &codex_home, cwd, sources)
}

fn mcp_commands_from(
    home: &Path,
    codex_home: &Path,
    cwd: &Path,
    sources: McpSources,
) -> Vec<McpCommand> {
    let mut out = Vec::new();
    let claude_files = [home.join(".claude.json"), cwd.join(".mcp.json")];
    for path in claude_files.into_iter().filter(|_| sources.claude) {
        if let Some(value) =
            read_small(&path).and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        {
            add_json_commands(&value, home, &mut out);
            if let Some(projects) = value.get("projects").and_then(serde_json::Value::as_object) {
                for (path, project) in projects {
                    if cwd.starts_with(path) {
                        add_json_commands(project, home, &mut out);
                    }
                }
            }
        }
    }
    let codex_files = [
        codex_home.join("config.toml"),
        cwd.join(".codex/config.toml"),
    ];
    for path in codex_files.into_iter().filter(|_| sources.codex) {
        if let Some(value) = read_small(&path).and_then(|s| toml::from_str::<toml::Value>(&s).ok())
        {
            if let Some(servers) = value.get("mcp_servers").and_then(toml::Value::as_table) {
                for (name, server) in servers {
                    let Some(command) = server.get("command").and_then(toml::Value::as_str) else {
                        continue;
                    };
                    let mut argv = vec![expanded(command, home)];
                    if let Some(args) = server.get("args").and_then(toml::Value::as_array) {
                        argv.extend(
                            args.iter()
                                .filter_map(toml::Value::as_str)
                                .map(|s| expanded(s, home)),
                        );
                    }
                    out.push(McpCommand {
                        name: name.clone(),
                        argv,
                    });
                }
            }
        }
    }
    out
}

fn intrinsic_helper(argv: &[String]) -> bool {
    let Some(program) = argv.first().map(|s| basename(s)) else {
        return false;
    };
    match program {
        "node_repl" => argv[1..].is_empty() || argv[1..] == ["--require-browser-access"],
        "codex-code-mode-host" => argv[1..] == ["--listen", "grpc+stdio://"],
        "codex" | "codex.exe" => private_codex_server(argv),
        _ => false,
    }
}

fn private_codex_server(argv: &[String]) -> bool {
    argv.get(1).is_some_and(|arg| arg == "app-server")
        && (argv.len() == 2
            || argv[2..] == ["--listen", "stdio://"]
            || argv[2..] == ["--listen=stdio://"])
}

fn parent<'a>(
    process: &crate::platform::OwnedProcess,
    tree: &'a [crate::platform::OwnedProcess],
) -> Option<&'a crate::platform::OwnedProcess> {
    tree.iter().find(|p| p.pid == process.parent_pid)
}

fn intrinsic_tool_host_parent(
    process: &crate::platform::OwnedProcess,
    tree: &[crate::platform::OwnedProcess],
    agent_pid: u32,
) -> bool {
    if process.parent_pid == agent_pid {
        return true;
    }
    // Recent Codex runs its built-in tool hosts under its own app-server child.
    // Accept only that one verified hop, never arbitrary descendants of a helper.
    if process
        .argv
        .first()
        .is_none_or(|arg| !matches!(basename(arg), "node_repl" | "codex-code-mode-host"))
    {
        return false;
    }
    let Some(owner) = parent(process, tree) else {
        return false;
    };
    let Some(agent) = tree.iter().find(|entry| entry.pid == agent_pid) else {
        return false;
    };
    if owner.parent_pid != agent_pid || !private_codex_server(&owner.argv) {
        return false;
    }
    let Some((owner_executable, agent_executable)) = owner.argv.first().zip(agent.argv.first())
    else {
        return false;
    };
    matches!(basename(agent_executable), "codex" | "codex.exe")
        && executable_path(owner_executable)
            .zip(executable_path(agent_executable))
            .is_some_and(|(owner, agent)| owner == agent)
}

/// npm rewrites argv to a single process title. Accept only its literal exec form;
/// configured arguments containing whitespace cannot be recovered unambiguously.
fn npm_launch(argv: &[String]) -> Option<Vec<String>> {
    let first = argv.first()?;
    let mut args = match basename(first) {
        "npx" | "npx.cmd" => argv[1..].to_vec(),
        "npm" | "npm.cmd" if argv.get(1).is_some_and(|a| a == "exec") => argv[2..].to_vec(),
        _ if argv.len() == 1 => first
            .strip_prefix("npm exec ")?
            .split_whitespace()
            .map(str::to_owned)
            .collect(),
        _ => return None,
    };
    while args
        .first()
        .is_some_and(|a| matches!(a.as_str(), "-y" | "--yes" | "--"))
    {
        args.remove(0);
    }
    (!args.is_empty() && args.iter().all(|a| !a.chars().any(char::is_whitespace))).then_some(args)
}

fn user_data_dir(args: &[String]) -> Option<&str> {
    args.iter().enumerate().find_map(|(i, arg)| {
        arg.strip_prefix("--user-data-dir=").or_else(|| {
            (arg == "--user-data-dir")
                .then(|| args.get(i + 1).map(String::as_str))
                .flatten()
        })
    })
}

fn without_profile(args: &[String]) -> Vec<&str> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--user-data-dir" {
            i += 2;
            continue;
        }
        if !args[i].starts_with("--user-data-dir=") {
            out.push(args[i].as_str());
        }
        i += 1;
    }
    out
}

/// This adapter is declared in Codex configuration and delegates a named server
/// to the same server declaration in Claude configuration. Its profile supervisor
/// is accepted only in that configured ancestry and with the declared npx tail.
fn imported_bridge<'a>(
    process: &crate::platform::OwnedProcess,
    commands: &'a [McpCommand],
) -> Option<(&'a str, PathBuf)> {
    let command = commands
        .iter()
        .find(|c| command_matches(&process.argv, &c.argv))?;
    let script = command.argv.get(1)?;
    if basename(script) != "claude-mcp-launch.mjs"
        || command.argv.len() != 3
        || command.argv[2] != command.name
    {
        return None;
    }
    Some((&command.name, Path::new(script).parent()?.to_path_buf()))
}

fn profile_supervisor(
    process: &crate::platform::OwnedProcess,
    tree: &[crate::platform::OwnedProcess],
    commands: &[McpCommand],
) -> bool {
    let Some(owner) = parent(process, tree) else {
        return false;
    };
    let Some((name, bin)) = imported_bridge(owner, commands) else {
        return false;
    };
    let argv = &process.argv;
    if argv.len() < 6
        || !interpreter_matches(&argv[0], "python3")
        || !same_executable(
            &argv[1],
            &bin.join("playwright-profile-launch.py").to_string_lossy(),
        )
    {
        return false;
    }
    let Some(home) = bin.parent() else {
        return false;
    };
    if Path::new(&argv[2]) != home.join("playwright-mcp-profile")
        || Path::new(&argv[3]) != home.join("playwright-mcp-profiles")
    {
        return false;
    }
    let Some(launch) = npm_launch(&argv[4..]) else {
        return false;
    };
    commands
        .iter()
        .filter(|c| c.name == name)
        .any(|c| npm_launch(&c.argv).as_ref() == Some(&launch))
}

fn allowed_profile(
    profile: &str,
    process: &crate::platform::OwnedProcess,
    tree: &[crate::platform::OwnedProcess],
    commands: &[McpCommand],
) -> bool {
    let Some(owner) = parent(process, tree) else {
        return false;
    };
    let (legacy, slots) = if profile_supervisor(owner, tree, commands) {
        (PathBuf::from(&owner.argv[2]), PathBuf::from(&owner.argv[3]))
    } else if let Some((_, bin)) = imported_bridge(owner, commands) {
        let Some(home) = bin.parent() else {
            return false;
        };
        (
            home.join("playwright-mcp-profile"),
            home.join("playwright-mcp-profiles"),
        )
    } else {
        return false;
    };
    let path = Path::new(profile);
    if path == legacy {
        return true;
    }
    path.strip_prefix(slots)
        .ok()
        .filter(|p| p.components().count() == 1)
        .and_then(|p| p.to_str())
        .and_then(|s| s.strip_prefix("profile-"))
        .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

fn configured_npm_launch(
    process: &crate::platform::OwnedProcess,
    tree: &[crate::platform::OwnedProcess],
    commands: &[McpCommand],
) -> Option<Vec<String>> {
    let launch = npm_launch(&process.argv)?;
    commands
        .iter()
        .filter_map(|c| npm_launch(&c.argv))
        .find(|expected| {
            launch == *expected
                || (without_profile(&launch) == without_profile(expected)
                    && user_data_dir(expected).is_some()
                    && user_data_dir(&launch)
                        .is_some_and(|profile| allowed_profile(profile, process, tree, commands)))
        })
        .map(|_| launch)
}

fn npm_entrypoint(script: &str, package: &str) -> bool {
    let Some(script) = executable_path(script) else {
        return false;
    };
    let name = package
        .rfind('@')
        .filter(|i| *i > 0)
        .map_or(package, |i| &package[..i]);
    script.ancestors().skip(1).take(6).any(|directory| {
        let Some(value) = read_small(&directory.join("package.json"))
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        else {
            return false;
        };
        if value.get("name").and_then(serde_json::Value::as_str) != Some(name) {
            return false;
        }
        let Some(bin) = value.get("bin") else {
            return false;
        };
        let targets: Vec<&str> = if let Some(path) = bin.as_str() {
            vec![path]
        } else {
            bin.as_object()
                .map(|bins| {
                    bins.values()
                        .filter_map(serde_json::Value::as_str)
                        .collect()
                })
                .unwrap_or_default()
        };
        targets
            .into_iter()
            .any(|path| std::fs::canonicalize(directory.join(path)).ok().as_ref() == Some(&script))
    })
}

fn npm_entry_launch(
    process: &crate::platform::OwnedProcess,
    tree: &[crate::platform::OwnedProcess],
    commands: &[McpCommand],
) -> Option<Vec<String>> {
    if !process
        .argv
        .first()
        .is_some_and(|a| matches!(basename(a), "node" | "node.exe"))
    {
        return None;
    }
    let launch = configured_npm_launch(parent(process, tree)?, tree, commands)?;
    let script = process.argv.get(1)?;
    (npm_entrypoint(script, &launch[0]) && process.argv[2..] == launch[1..]).then_some(launch)
}

fn automation_browser(
    process: &crate::platform::OwnedProcess,
    tree: &[crate::platform::OwnedProcess],
    commands: &[McpCommand],
) -> bool {
    if process
        .argv
        .first()
        .is_none_or(|a| basename(a) != "Google Chrome")
        || !process.argv.iter().any(|a| a == "--remote-debugging-pipe")
    {
        return false;
    }
    let Some(launch) = parent(process, tree).and_then(|p| npm_entry_launch(p, tree, commands))
    else {
        return false;
    };
    launch[0].starts_with("@playwright/mcp@")
        && user_data_dir(&process.argv).is_some()
        && user_data_dir(&process.argv) == user_data_dir(&launch)
}

fn recognized_helper(
    process: &crate::platform::OwnedProcess,
    tree: &[crate::platform::OwnedProcess],
    commands: &[McpCommand],
    agent_pid: u32,
) -> bool {
    if descends_from(process, tree, agent_pid)
        && commands
            .iter()
            .any(|c| command_matches(&process.argv, &c.argv))
    {
        return true;
    }
    if intrinsic_helper(&process.argv) && intrinsic_tool_host_parent(process, tree, agent_pid) {
        return true;
    }
    if profile_supervisor(process, tree, commands)
        || configured_npm_launch(process, tree, commands).is_some()
        || npm_entry_launch(process, tree, commands).is_some()
        || automation_browser(process, tree, commands)
    {
        return true;
    }
    if process
        .argv
        .first()
        .is_some_and(|a| basename(a).starts_with("Google Chrome Helper"))
        && process.argv.iter().any(|a| a.starts_with("--type="))
    {
        return parent(process, tree).is_some_and(|p| automation_browser(p, tree, commands));
    }
    false
}

/// Without a validated registration the native idle check cannot run, and a
/// daemon-backed conversation must not be released on screen state alone.
fn required_codex_backend(
    needed: bool,
    registered: impl FnOnce() -> Option<super::codex_sleep::Backend>,
) -> Option<Option<super::codex_sleep::Backend>> {
    if needed {
        Some(Some(registered()?))
    } else {
        Some(None)
    }
}

/// A configured command only vouches for a process the agent started. The same
/// command run by hand from the pane's shell is the user's job, not a helper.
fn descends_from(
    process: &crate::platform::OwnedProcess,
    tree: &[crate::platform::OwnedProcess],
    ancestor: u32,
) -> bool {
    let mut current = process.parent_pid;
    for _ in 0..tree.len() {
        if current == ancestor {
            return true;
        }
        match tree.iter().find(|p| p.pid == current) {
            Some(next) => current = next.parent_pid,
            None => return false,
        }
    }
    false
}

fn classify_idle_tree(
    tree: &[crate::platform::OwnedProcess],
    shell_pid: u32,
    agent_pid: u32,
    commands: &[McpCommand],
) -> Result<Vec<(u32, u64)>, u32> {
    let mut identities = Vec::new();
    for process in tree {
        if process.pid != agent_pid
            && process.pid != shell_pid
            && !recognized_helper(process, tree, commands, agent_pid)
        {
            return Err(process.pid);
        }
        identities.push((process.pid, process.start_token));
    }
    identities.sort_unstable();
    Ok(identities)
}

#[derive(Debug, Clone)]
pub(super) struct IdleProcesses {
    pub frontend: (u32, u64),
    pub exclusive: Vec<(u32, u64)>,
    pub protected: Vec<(u32, u64)>,
    pub backend: Option<super::codex_sleep::Backend>,
}

/// The leading CLI option is unambiguous; text in a prompt or another option's
/// value is never evidence of private execution. This does not change launch mode.
fn explicit_private_codex_frontend(argv: &[String]) -> bool {
    argv.first()
        .is_some_and(|arg| matches!(basename(arg), "codex" | "codex.exe"))
        && argv.get(1).is_some_and(|arg| arg == "--no-daemon")
        && !argv
            .iter()
            .skip(2)
            .take_while(|arg| arg.as_str() != "--")
            .any(|arg| arg == "--remote" || arg.starts_with("--remote="))
}

fn codex_needs_registered_backend(
    tree: &[crate::platform::OwnedProcess],
    agent_pid: u32,
) -> Option<bool> {
    let frontend = tree.iter().find(|process| process.pid == agent_pid)?;
    if !explicit_private_codex_frontend(&frontend.argv) {
        return Some(true);
    }
    // A listening server beneath a purported private frontend is contradictory.
    // Protect it as usual, but do not use the private path to approve this tree.
    (!tree.iter().any(|process| shared_codex_role(&process.argv))).then_some(false)
}

/// A public listening/managed Codex server is not owned by the pane that spawned it.
/// Recognizing a role protects it; that alone never authorizes a sleep transition.
fn shared_codex_role(argv: &[String]) -> bool {
    if argv
        .first()
        .is_none_or(|arg| !matches!(basename(arg), "codex" | "codex.exe"))
        || argv.get(1).is_none_or(|arg| arg != "app-server")
    {
        return false;
    }
    argv.get(2).is_some_and(|arg| arg == "daemon")
        || argv.iter().any(|arg| arg == "--managed-daemon")
        || argv.iter().enumerate().any(|(i, arg)| {
            (arg == "--listen" && argv.get(i + 1).is_none_or(|value| value != "stdio://"))
                || arg
                    .strip_prefix("--listen=")
                    .is_some_and(|value| value != "stdio://")
        })
}

pub(super) fn registered_codex_backend() -> Option<super::codex_sleep::Backend> {
    let home = crate::integration::codex_dir().ok()?;
    ["daemon.pid", "app-server.pid"]
        .into_iter()
        .find_map(|name| {
            read_small(&home.join("app-server-daemon").join(name))
                .and_then(|text| codex_backend_from_record(&home, text))
        })
}

fn codex_updater_role(argv: &[String]) -> bool {
    argv.first()
        .is_some_and(|arg| matches!(basename(arg), "codex" | "codex.exe"))
        && argv[1..] == ["app-server", "daemon", "pid-update-loop"]
}

/// Codex launches its global updater beside the daemon, not beneath it. Its own
/// native PID registration proves identity; it is never a thread-query backend.
pub(super) fn registered_codex_updater() -> Option<(u32, u64)> {
    let home = crate::integration::codex_dir().ok()?;
    ["daemon-updater.pid", "app-server-updater.pid"]
        .into_iter()
        .find_map(|name| {
            let record: serde_json::Value =
                serde_json::from_str(&read_small(&home.join("app-server-daemon").join(name))?)
                    .ok()?;
            let pid = u32::try_from(record.get("pid")?.as_u64()?).ok()?;
            if !crate::platform::codex_process_identity_matches(pid, &record) {
                return None;
            }
            let token = crate::platform::process_start_token(pid)?;
            let tree = crate::platform::owned_process_tree(pid)?;
            let root = tree
                .iter()
                .find(|p| p.pid == pid && p.start_token == token)?;
            (codex_updater_role(&root.argv)
                && crate::platform::process_start_token(pid) == Some(token))
            .then_some((pid, token))
        })
}

fn codex_backend_from_record(
    home: &Path,
    registration: String,
) -> Option<super::codex_sleep::Backend> {
    let record: serde_json::Value = serde_json::from_str(&registration).ok()?;
    let pid = u32::try_from(record.get("pid")?.as_u64()?).ok()?;
    if !crate::platform::codex_process_identity_matches(pid, &record) {
        return None;
    }
    let token = crate::platform::process_start_token(pid)?;
    let tree = crate::platform::owned_process_tree(pid)?;
    let root = tree
        .iter()
        .find(|process| process.pid == pid && process.start_token == token)?;
    if !shared_codex_role(&root.argv) || crate::platform::process_start_token(pid) != Some(token) {
        return None;
    }
    let socket =
        std::fs::canonicalize(home.join("app-server-control/app-server-control.sock")).ok()?;
    Some(super::codex_sleep::Backend {
        process: (pid, token),
        executable: executable_path(root.argv.first()?)?,
        socket_identity: crate::platform::native_socket_identity(&socket).ok()?,
        socket,
        registration,
    })
}

pub(super) fn protect_shared_tree(
    tree: &[crate::platform::OwnedProcess],
    previous: &[(u32, u64)],
) -> Vec<(u32, u64)> {
    let mut protected: std::collections::HashSet<_> = previous.iter().copied().collect();
    for process in tree {
        if shared_codex_role(&process.argv) {
            protected.insert((process.pid, process.start_token));
        }
    }
    loop {
        let before = protected.len();
        for process in tree {
            if tree.iter().any(|owner| {
                owner.pid == process.parent_pid
                    && protected.contains(&(owner.pid, owner.start_token))
            }) {
                protected.insert((process.pid, process.start_token));
            }
        }
        if protected.len() == before {
            break;
        }
    }
    let mut protected: Vec<_> = protected.into_iter().collect();
    protected.sort_unstable();
    protected
}

/// Also catches a daemon reparented outside the pane and old cleanup records.
pub(super) fn current_shared_protection(previous: &[(u32, u64)]) -> Vec<(u32, u64)> {
    let mut protected = registered_codex_backend()
        .and_then(|backend| crate::platform::owned_process_tree(backend.process.0))
        .map_or_else(
            || previous.to_vec(),
            |tree| protect_shared_tree(&tree, previous),
        );
    if let Some((pid, token)) = registered_codex_updater() {
        if let Some(tree) = crate::platform::owned_process_tree(pid)
            .filter(|tree| tree.iter().any(|p| p.pid == pid && p.start_token == token))
        {
            protected = protect_shared_tree(&tree, &protected);
        }
    }
    protected
}

/// Returns only exclusive identities. A shared backend requires a separate native idle check.
pub(super) fn owned_idle_processes(
    shell_pid: u32,
    expected: crate::detect::Agent,
    cwd: &Path,
) -> Option<IdleProcesses> {
    let job = crate::platform::foreground_job(shell_pid)?;
    let (agent, _, agent_pid) = crate::detect::identify_agent_process_in_job(&job)?;
    if agent != expected {
        return None;
    }
    let commands = configured_mcp_commands(cwd, McpSources::for_agent(expected));
    let tree = crate::platform::owned_process_tree(shell_pid)?;
    let needs_backend = expected == crate::detect::Agent::Codex
        && codex_needs_registered_backend(&tree, agent_pid)?;
    let backend = required_codex_backend(needs_backend, registered_codex_backend)?;
    let registered_protection = current_shared_protection(&[]);
    if tree.iter().any(|process| {
        shared_codex_role(&process.argv)
            && !registered_protection.contains(&(process.pid, process.start_token))
    }) {
        // Preserve unknown listening servers, but do not treat them as this daemon.
        return None;
    }
    let protected = protect_shared_tree(&tree, &registered_protection);
    if tree
        .iter()
        .any(|p| protected.contains(&(p.pid, p.start_token)))
        && backend.is_none()
    {
        return None;
    }
    let exclusive: Vec<_> = tree
        .into_iter()
        .filter(|p| !protected.contains(&(p.pid, p.start_token)))
        .collect();
    let identities = classify_idle_tree(&exclusive, shell_pid, agent_pid, &commands).ok()?;
    Some(IdleProcesses {
        frontend: (agent_pid, crate::platform::process_start_token(agent_pid)?),
        exclusive: identities,
        protected,
        backend,
    })
}

pub(super) fn identities_still_match(root: u32, snapshot: &IdleProcesses) -> bool {
    let Some(tree) = crate::platform::owned_process_tree(root) else {
        return false;
    };
    let protected = protect_shared_tree(&tree, &current_shared_protection(&snapshot.protected));
    let mut current: Vec<_> = tree
        .into_iter()
        .map(|p| (p.pid, p.start_token))
        .filter(|id| !protected.contains(id))
        .collect();
    current.sort_unstable();
    current == snapshot.exclusive
        && snapshot
            .backend
            .as_ref()
            .is_none_or(|backend| registered_codex_backend().as_ref() == Some(backend))
}

pub(super) fn identity_alive(pid: u32, token: u64) -> bool {
    crate::platform::process_start_token(pid).map_or_else(
        || crate::platform::process_exists(pid),
        |current| current == token,
    )
}

pub(super) fn live_exclusive_identities(
    identities: &[(u32, u64)],
    previous: &[(u32, u64)],
) -> Vec<(u32, u64)> {
    let mut protected = current_shared_protection(previous);
    let mut seen = std::collections::HashSet::new();
    for (pid, token) in identities {
        if seen.contains(pid) {
            continue;
        }
        if crate::platform::process_start_token(*pid) == Some(*token) {
            if let Some(tree) = crate::platform::owned_process_tree(*pid) {
                seen.extend(tree.iter().map(|process| process.pid));
                protected = protect_shared_tree(&tree, &protected);
            }
        }
    }
    identities
        .iter()
        .copied()
        .filter(|id| !protected.contains(id) && identity_alive(id.0, id.1))
        .collect()
}

fn signalable_processes(
    identities: &[(u32, u64)],
    mut token: impl FnMut(u32) -> Option<u64>,
) -> Vec<u32> {
    identities
        .iter()
        .filter_map(|(pid, saved)| (token(*pid) == Some(*saved)).then_some(*pid))
        .collect()
}

pub(super) fn finish_owned_cleanup(identities: &[(u32, u64)], protected: &[(u32, u64)]) -> bool {
    for signal in [
        crate::platform::Signal::Terminate,
        crate::platform::Signal::Kill,
    ] {
        let candidates = live_exclusive_identities(identities, protected);
        let remaining = signalable_processes(&candidates, crate::platform::process_start_token);
        if remaining.is_empty() {
            break;
        }
        crate::platform::signal_processes(&remaining, signal);
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
        while std::time::Instant::now() < deadline
            && candidates
                .iter()
                .any(|(pid, token)| identity_alive(*pid, *token))
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    live_exclusive_identities(identities, protected).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn private_codex_does_not_query_an_unrelated_shared_daemon() {
        let mut tree = vec![
            process(100, 1, args(&["zsh"])),
            process(101, 100, args(&["codex", "--no-daemon", "test prompt"])),
            process(102, 101, args(&["node_repl"])),
        ];
        let unrelated = vec![
            process(200, 1, args(&["codex", "app-server", "--managed-daemon"])),
            process(201, 200, args(&["node", "shared-other-task.js"])),
        ];
        let protected = protect_shared_tree(&tree, &protect_shared_tree(&unrelated, &[]));
        assert_eq!(protected, vec![(200, 200), (201, 201)]);
        assert_eq!(codex_needs_registered_backend(&tree, 101), Some(false));
        assert_eq!(classify_idle_tree(&tree, 100, 101, &[]).unwrap().len(), 3);
        tree.push(process(103, 101, args(&["node", "unfinished-work.js"])));
        assert_eq!(classify_idle_tree(&tree, 100, 101, &[]), Err(103));
        tree.pop();
        tree[1].argv = args(&["codex", "test prompt"]);
        assert_eq!(codex_needs_registered_backend(&tree, 101), Some(true));
        assert_eq!(protect_shared_tree(&tree, &protected), protected);
    }

    #[test]
    fn private_codex_proof_rejects_argument_ambiguity_and_shared_children() {
        for argv in [
            args(&["codex", "explain --no-daemon"]),
            args(&["codex", "--", "--no-daemon"]),
            args(&["codex", "-c", "--no-daemon"]),
            args(&["codex", "--no-daemon", "--remote", "ws://host"]),
            args(&["codex", "--no-daemon", "--remote=ws://host"]),
        ] {
            assert!(!explicit_private_codex_frontend(&argv), "{argv:?}");
        }
        let tree = vec![
            process(100, 1, args(&["zsh"])),
            process(101, 100, args(&["codex", "--no-daemon"])),
            process(
                102,
                101,
                args(&["codex", "app-server", "--listen", "unix://"]),
            ),
        ];
        assert_eq!(codex_needs_registered_backend(&tree, 101), None);
        assert_eq!(protect_shared_tree(&tree, &[]), vec![(102, 102)]);
    }

    #[test]
    fn registered_updater_role_is_exact_and_remains_protected() {
        assert!(codex_updater_role(&args(&[
            "codex",
            "app-server",
            "daemon",
            "pid-update-loop"
        ])));
        for argv in [
            args(&[]),
            args(&["codex"]),
            args(&["codex", "app-server", "daemon", "restart"]),
            args(&[
                "codex",
                "app-server",
                "daemon",
                "pid-update-loop",
                "unexpected",
            ]),
            args(&["other", "app-server", "daemon", "pid-update-loop"]),
        ] {
            assert!(!codex_updater_role(&argv));
        }
        let tree = vec![
            process(100, 1, args(&["codex", "resume", "conversation"])),
            process(101, 100, args(&["codex", "app-server", "--managed-daemon"])),
            process(
                102,
                100,
                args(&["codex", "app-server", "daemon", "pid-update-loop"]),
            ),
            process(103, 102, args(&["node", "updater-child"])),
        ];
        let protected = protect_shared_tree(&tree, &[(101, 101), (102, 102)]);
        assert_eq!(protected, vec![(101, 101), (102, 102), (103, 103)]);
        let exclusive: Vec<_> = tree
            .into_iter()
            .filter(|p| !protected.contains(&(p.pid, p.start_token)))
            .collect();
        assert_eq!(
            classify_idle_tree(&exclusive, 100, 100, &[]),
            Ok(vec![(100, 100)])
        );
    }

    #[test]
    #[ignore = "read-only diagnosis of an explicitly selected live Codex frontend"]
    fn inspect_live_codex_sleep_preconditions() {
        let root: u32 = std::env::var("KELPIE_SLEEP_INSPECT_PID")
            .unwrap()
            .parse()
            .unwrap();
        let cwd = std::env::current_dir().unwrap();
        let job = crate::platform::foreground_job(root).expect("foreground job");
        let (agent, _, frontend) =
            crate::detect::identify_agent_process_in_job(&job).expect("agent frontend");
        assert_eq!(agent, crate::detect::Agent::Codex);
        let tree = crate::platform::owned_process_tree(root).expect("process tree");
        let registered = registered_codex_backend();
        let protection = current_shared_protection(&[]);
        let protected = protect_shared_tree(&tree, &protection);
        eprintln!(
            "root={root} frontend={frontend} registered_backend={:?} needs_backend={:?}",
            registered.as_ref().map(|b| b.process.0),
            codex_needs_registered_backend(&tree, frontend)
        );
        for process in &tree {
            if shared_codex_role(&process.argv)
                && !protection.contains(&(process.pid, process.start_token))
            {
                eprintln!(
                    "UNREGISTERED_SHARED_ROLE pid={} argv={:?}",
                    process.pid, process.argv
                );
            }
        }
        let exclusive: Vec<_> = tree
            .into_iter()
            .filter(|p| !protected.contains(&(p.pid, p.start_token)))
            .collect();
        let classified = classify_idle_tree(
            &exclusive,
            root,
            frontend,
            &configured_mcp_commands(&cwd, McpSources::for_agent(crate::detect::Agent::Codex)),
        );
        if let Err(pid) = classified {
            let p = exclusive.iter().find(|p| p.pid == pid).unwrap();
            eprintln!("UNRECOGNIZED pid={} argv={:?}", p.pid, p.argv);
        }
        eprintln!("classified={classified:?}");
        if let Ok(path) = std::env::var("KELPIE_SLEEP_INSPECT_ANSI") {
            let ansi = std::fs::read_to_string(path).unwrap();
            eprintln!(
                "styled draft={:?}",
                crate::supervisor::draft::derive_draft(
                    Some(&ansi),
                    crate::supervisor::profile::profile_for(crate::detect::Agent::Codex),
                    false,
                    None,
                    Some(1)
                )
            );
        }
        assert!(
            owned_idle_processes(root, crate::detect::Agent::Codex, &cwd).is_some(),
            "live ownership precheck refused"
        );
    }

    #[test]
    #[ignore = "read-only qualification against an explicitly selected private Codex frontend"]
    fn inspect_live_private_codex_sleep_ownership() {
        let root: u32 = std::env::var("KELPIE_SLEEP_INSPECT_PID")
            .unwrap()
            .parse()
            .unwrap();
        let cwd = std::env::current_dir().unwrap();
        let backend =
            registered_codex_backend().expect("exercise coexistence with a shared daemon");
        let ownership = owned_idle_processes(root, crate::detect::Agent::Codex, &cwd)
            .expect("recognized private tree");
        assert!(
            ownership.backend.is_none(),
            "private frontend must not query the unrelated daemon"
        );
        assert!(ownership.protected.contains(&backend.process));
        assert!(!ownership.exclusive.contains(&backend.process));
        assert!(identities_still_match(root, &ownership));
        eprintln!(
            "Private Codex frontend {}: {} exclusive processes; shared daemon {} protected",
            ownership.frontend.0,
            ownership.exclusive.len(),
            backend.process.0
        );
    }

    #[test]
    fn cleanup_never_signals_an_unreadable_or_reused_identity() {
        assert_eq!(
            signalable_processes(&[(10, 100), (20, 200), (30, 300)], |pid| match pid {
                10 => Some(100),
                20 => None,
                _ => Some(999),
            }),
            vec![10]
        );
    }

    #[test]
    fn arbitrary_node_and_python_jobs_are_not_idle_helpers() {
        assert!(!intrinsic_helper(&args(&["node", "server.js"])));
        assert!(!intrinsic_helper(&args(&["python3", "train.py"])));
        assert!(!intrinsic_helper(&args(&["claude", "-p", "work"])));
    }

    #[test]
    fn configured_mcp_identity_requires_the_exact_command_arguments() {
        let configured = args(&["node", "/tools/mcp.js", "readonly"]);
        assert!(command_matches(
            &args(&["/usr/bin/node", "/tools/mcp.js", "readonly"]),
            &configured
        ));
        assert!(!command_matches(
            &args(&["node", "/work/build.js", "readonly"]),
            &configured
        ));
        assert!(!command_matches(
            &args(&["node", "/tools/mcp.js", "write"]),
            &configured
        ));
        assert!(!command_matches(
            &args(&["node", "/tools/mcp.js", "readonly", "--build"]),
            &configured
        ));
    }

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "kelpie-idle-helpers-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&root).unwrap();
            Self(root)
        }
        fn file(&self, path: &str, content: &str) -> String {
            let path = self.0.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
            path.to_string_lossy().into_owned()
        }
        fn path(&self, path: &str) -> String {
            self.0.join(path).to_string_lossy().into_owned()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn mcp_commands_are_read_from_the_given_home_and_codex_home() {
        let f = Fixture::new();
        f.file(
            "home/.claude.json",
            r#"{"mcpServers":{"notes":{"command":"node","args":["~/tools/notes.js"]}}}"#,
        );
        f.file(
            "codex/config.toml",
            "[mcp_servers.files]\ncommand = \"files-mcp\"\nargs = [\"--readonly\"]\n",
        );
        let home = f.0.join("home");
        let both = McpSources {
            claude: true,
            codex: true,
        };
        let from =
            |sources| mcp_commands_from(&home, &f.0.join("codex"), &f.0.join("work"), sources);
        let commands = from(both);
        let argv: Vec<_> = commands.iter().map(|c| c.argv.clone()).collect();
        assert_eq!(
            argv,
            vec![
                vec![
                    "node".to_owned(),
                    home.join("tools/notes.js").to_string_lossy().into_owned()
                ],
                args(&["files-mcp", "--readonly"]),
            ]
        );
        assert!(mcp_commands_from(&f.0.join("empty"), &f.0.join("empty"), &f.0, both).is_empty());
        // Each agent's helpers are recognized from its own configuration only.
        let names = |agent| -> Vec<String> {
            from(McpSources::for_agent(agent))
                .into_iter()
                .map(|c| c.name)
                .collect()
        };
        assert_eq!(names(crate::detect::Agent::Claude), ["notes"]);
        assert_eq!(names(crate::detect::Agent::Codex), ["files"]);
    }

    #[test]
    fn daemon_backed_codex_needs_a_validated_registration_to_sleep() {
        assert!(required_codex_backend(true, || None).is_none());
        assert_eq!(required_codex_backend(false, || None), Some(None));
    }

    #[test]
    fn configured_command_run_outside_the_agent_is_not_an_idle_helper() {
        let command = McpCommand {
            name: "notes".into(),
            argv: args(&["node", "/tools/mcp.js"]),
        };
        // 1 shell, 2 agent, 3 helper started by the agent, 4 the same command
        // started from the shell, 5 a grandchild of the agent.
        let tree = vec![
            process(1, 0, args(&["zsh"])),
            process(2, 1, args(&["claude"])),
            process(3, 2, args(&["node", "/tools/mcp.js"])),
            process(4, 1, args(&["node", "/tools/mcp.js"])),
            process(5, 3, args(&["node", "/tools/mcp.js"])),
        ];
        let commands = [command];
        assert!(recognized_helper(&tree[2], &tree, &commands, 2));
        assert!(recognized_helper(&tree[4], &tree, &commands, 2));
        assert!(!recognized_helper(&tree[3], &tree, &commands, 2));
        assert_eq!(classify_idle_tree(&tree, 1, 2, &commands), Err(4));
    }

    #[test]
    fn codex_registration_that_cannot_be_validated_offers_no_backend() {
        let f = Fixture::new();
        for record in ["not json", "{}", r#"{"pid":4294967295}"#] {
            assert!(codex_backend_from_record(&f.0, record.into()).is_none());
        }
    }

    fn process(pid: u32, parent_pid: u32, argv: Vec<String>) -> crate::platform::OwnedProcess {
        crate::platform::OwnedProcess {
            pid,
            parent_pid,
            start_token: u64::from(pid),
            argv,
        }
    }

    #[test]
    fn configured_script_launch_matches_its_shebang_interpreter() {
        let f = Fixture::new();
        let python = f.file(
            "bin/repo-context-mcp",
            "#!/usr/bin/env python3\n# server entrypoint\n",
        );
        let node = f.file(
            "bin/foreman-mcp",
            "#!/usr/bin/env node\n// server entrypoint\n",
        );
        assert!(command_matches(
            &args(&["/Library/Frameworks/Python.framework/Python", &python]),
            &args(&[&python])
        ));
        assert!(command_matches(&args(&["node", &node]), &args(&[&node])));
        assert!(!command_matches(
            &args(&["node", &python]),
            &args(&[&python])
        ));
        assert!(!command_matches(
            &args(&["python3", &python, "train"]),
            &args(&[&python])
        ));
    }

    fn codex_app_server_tree(f: &Fixture) -> Vec<crate::platform::OwnedProcess> {
        let codex = f.file("bin/codex", "native executable fixture");
        vec![
            process(100, 1, args(&["zsh"])),
            process(101, 100, args(&[&codex])),
            process(
                102,
                101,
                args(&[&codex, "app-server", "--listen", "stdio://"]),
            ),
            process(103, 102, args(&["node_repl", "--require-browser-access"])),
            process(
                104,
                102,
                args(&["codex-code-mode-host", "--listen", "grpc+stdio://"]),
            ),
        ]
    }

    #[test]
    fn codex_app_server_can_own_its_exact_intrinsic_tool_hosts() {
        let f = Fixture::new();
        let tree = codex_app_server_tree(&f);
        assert_eq!(
            classify_idle_tree(&tree, 100, 101, &[]).unwrap().len(),
            tree.len()
        );
    }

    #[test]
    fn shared_codex_daemons_and_their_children_are_protected_in_any_ancestry() {
        let f = Fixture::new();
        for parent in [101, 102] {
            let mut tree = codex_app_server_tree(&f);
            let argv = vec![
                tree[1].argv[0].clone(),
                "app-server".into(),
                "--listen".into(),
                "unix://".into(),
                "--managed-daemon".into(),
            ];
            assert!(!intrinsic_helper(&argv));
            tree.push(process(105, parent, argv));
            tree.push(process(
                106,
                105,
                args(&["node", "another-conversation-job.js"]),
            ));
            let protected = protect_shared_tree(&tree, &[]);
            assert_eq!(protected, vec![(105, 105), (106, 106)]);
            let mut exclusive: Vec<_> = tree
                .into_iter()
                .filter(|p| !protected.contains(&(p.pid, p.start_token)))
                .collect();
            assert!(classify_idle_tree(&exclusive, 100, 101, &[]).is_ok());
            exclusive.push(process(
                107,
                101,
                args(&["node", "this-conversation-job.js"]),
            ));
            assert_eq!(classify_idle_tree(&exclusive, 100, 101, &[]), Err(107));
        }
    }

    #[test]
    fn protected_identity_survives_reparenting_but_does_not_adopt_a_reused_pid() {
        let previous = [(105, 105), (106, 106)];
        let mut tree = vec![
            process(106, 1, args(&["node", "server.js"])),
            process(107, 106, args(&["node", "child.js"])),
        ];
        assert!(protect_shared_tree(&tree, &previous).contains(&(107, 107)));
        tree[0].start_token = 999;
        assert!(!protect_shared_tree(&tree, &previous).contains(&(107, 107)));
    }

    #[test]
    fn codex_app_server_ownership_does_not_authorize_other_jobs_or_ancestry() {
        let f = Fixture::new();
        let tree = codex_app_server_tree(&f);
        let mut wrong_parent = tree.clone();
        wrong_parent[3].parent_pid = 100;
        assert_eq!(classify_idle_tree(&wrong_parent, 100, 101, &[]), Err(103));
        let mut wrong_executable = tree.clone();
        wrong_executable[2].argv[0] = f.file("other/codex", "different executable");
        assert_eq!(
            classify_idle_tree(&wrong_executable, 100, 101, &[]),
            Err(103)
        );
        let mut non_codex_agent = tree.clone();
        non_codex_agent[1].argv[0] = f.file("bin/claude", "different agent");
        assert_eq!(
            classify_idle_tree(&non_codex_agent, 100, 101, &[]),
            Err(103)
        );
        let mut other_codex_command = tree.clone();
        other_codex_command[2].argv[1] = "exec".into();
        assert_eq!(
            classify_idle_tree(&other_codex_command, 100, 101, &[]),
            Err(102)
        );
        for argv in [
            args(&["node", "server.js"]),
            args(&["python3", "build.py"]),
            args(&["node_repl", "--script", "work.js"]),
            args(&["codex", "exec", "work"]),
        ] {
            let mut other_job = tree.clone();
            other_job[3].argv = argv;
            assert_eq!(classify_idle_tree(&other_job, 100, 101, &[]), Err(103));
        }
        let mut nested = tree;
        nested.push(process(105, 103, args(&["node_repl"])));
        assert_eq!(classify_idle_tree(&nested, 100, 101, &[]), Err(105));
    }

    fn browser_fixture(f: &Fixture) -> (Vec<McpCommand>, Vec<crate::platform::OwnedProcess>) {
        let importer = f.file(
            ".codex/bin/claude-mcp-launch.mjs",
            "// configured launcher\n",
        );
        let supervisor = f.file(
            ".codex/bin/playwright-profile-launch.py",
            "#!/usr/bin/env python3\n",
        );
        let script = f.file(
            "cache/node_modules/@playwright/mcp/cli.js",
            "#!/usr/bin/env node\n",
        );
        f.file(
            "cache/node_modules/@playwright/mcp/package.json",
            r#"{"name":"@playwright/mcp","bin":{"playwright-mcp":"cli.js"}}"#,
        );
        let declared_profile = f.path(".claude/playwright-mcp-profile");
        let legacy = f.path(".codex/playwright-mcp-profile");
        let slots = f.path(".codex/playwright-mcp-profiles");
        let profile = f.path(".codex/playwright-mcp-profiles/profile-4");
        let declaration = args(&[
            "npx",
            "@playwright/mcp@latest",
            "--user-data-dir",
            &declared_profile,
        ]);
        let commands = vec![
            McpCommand {
                name: "playwright".into(),
                argv: args(&["node", &importer, "playwright"]),
            },
            McpCommand {
                name: "playwright".into(),
                argv: declaration,
            },
        ];
        let tree = vec![
            process(100, 1, args(&["zsh"])),
            process(101, 100, args(&["codex"])),
            process(102, 101, args(&["node", &importer, "playwright"])),
            process(
                103,
                102,
                args(&[
                    "Python",
                    &supervisor,
                    &legacy,
                    &slots,
                    "npx",
                    "-y",
                    "@playwright/mcp@latest",
                    "--user-data-dir",
                    &declared_profile,
                ]),
            ),
            process(
                104,
                103,
                vec![format!(
                    "npm exec @playwright/mcp@latest --user-data-dir {profile}"
                )],
            ),
            process(
                105,
                104,
                args(&["node", &script, "--user-data-dir", &profile]),
            ),
            process(
                106,
                105,
                args(&[
                    "/Applications/Google Chrome.app/Google Chrome",
                    "--remote-debugging-pipe",
                    &format!("--user-data-dir={profile}"),
                ]),
            ),
            process(
                107,
                106,
                args(&["Google Chrome Helper (Renderer)", "--type=renderer"]),
            ),
        ];
        (commands, tree)
    }

    #[test]
    fn configured_npm_profile_supervisor_and_declared_bin_are_idle_helpers() {
        let f = Fixture::new();
        let (commands, tree) = browser_fixture(&f);
        assert_eq!(
            classify_idle_tree(&tree, 100, 101, &commands)
                .unwrap()
                .len(),
            tree.len()
        );
    }

    #[test]
    fn old_importer_profile_rewrite_is_bounded_to_its_own_profile() {
        let f = Fixture::new();
        let (commands, mut tree) = browser_fixture(&f);
        tree.retain(|p| p.pid != 103);
        let profile = f.path(".codex/playwright-mcp-profile");
        let npm = tree.iter_mut().find(|p| p.pid == 104).unwrap();
        npm.parent_pid = 102;
        npm.argv = vec![format!(
            "npm exec @playwright/mcp@latest --user-data-dir {profile}"
        )];
        let child = tree.iter_mut().find(|p| p.pid == 105).unwrap();
        child.argv[3] = profile.clone();
        tree.iter_mut().find(|p| p.pid == 106).unwrap().argv[2] =
            format!("--user-data-dir={profile}");
        assert!(classify_idle_tree(&tree, 100, 101, &commands).is_ok());
        tree.iter_mut().find(|p| p.pid == 104).unwrap().argv =
            vec!["npm exec @playwright/mcp@latest --user-data-dir /other/profile".into()];
        assert_eq!(classify_idle_tree(&tree, 100, 101, &commands), Err(104));
    }

    #[test]
    fn mcp_ancestry_does_not_authorize_arbitrary_jobs_or_extra_agents() {
        let f = Fixture::new();
        let (commands, tree) = browser_fixture(&f);
        for argv in [
            args(&["node", "server.js"]),
            args(&["python3", "train.py"]),
            args(&["cargo", "test"]),
            args(&["java", "-jar", "app.jar"]),
            args(&["claude", "-p", "work"]),
            args(&["codex", "exec", "work"]),
        ] {
            let mut current = tree.clone();
            current.push(process(200, 102, argv));
            assert_eq!(classify_idle_tree(&current, 100, 101, &commands), Err(200));
        }
    }

    #[test]
    fn unrelated_node_entrypoint_or_browser_profile_is_rejected() {
        let f = Fixture::new();
        let (commands, tree) = browser_fixture(&f);
        let mut other = tree.clone();
        other.iter_mut().find(|p| p.pid == 105).unwrap().argv[1] = f.file(
            "cache/node_modules/@playwright/mcp/build.js",
            "// not a declared binary\n",
        );
        assert_eq!(classify_idle_tree(&other, 100, 101, &commands), Err(105));
        let mut other = tree;
        other.iter_mut().find(|p| p.pid == 106).unwrap().argv[2] =
            "--user-data-dir=/personal/browser".into();
        assert_eq!(classify_idle_tree(&other, 100, 101, &commands), Err(106));
    }
}
