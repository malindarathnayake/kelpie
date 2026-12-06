//! Integrations removed in Kelpie 0.3.5: omp, Devin, Droid, Kimi, Kilo, Qoder CLI
//! and Mastra Code (retired `IntegrationTarget` variants), plus the CLI-only Letta
//! integration. They can no longer be installed. For this one release
//! `kelpie integration uninstall <label>` still removes an earlier install;
//! delete this module, `agent_resume::RETIRED_INTEGRATION_SOURCES` and the
//! ignored sound fields in 0.3.6.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::api::schema::IntegrationTarget;

use super::command::hook_command;
#[cfg(windows)]
use super::command::powershell_encoded_hook_command;
use super::config_edit::{
    hooks_object_if_present, join_toml_lines, remove_flat_command_hook, remove_hook_commands,
};
use super::config_file::{check_config_targets, write_config};
use super::env::PI_CODING_AGENT_DIR_ENV_VAR;
use super::env::{config_dir_from_env_or_home, expand_tilde_path, home_dir, xdg_config_dir};
use super::file_ops::remove_legacy_bash_hook_file;
use super::registry::{integration_target_label, parse_integration_version};

/// The release that removed these integrations.
const RETIRED_IN: &str = "0.3.5";

pub(crate) const OMP_CONFIG_DIR_ENV_VAR: &str = "PI_CONFIG_DIR";
pub(crate) const KIMI_CODE_HOME_ENV_VAR: &str = "KIMI_CODE_HOME";
pub(crate) const QODERCLI_CONFIG_DIR_ENV_VAR: &str = "QODER_CONFIG_DIR";
const OMP_EXTENSION_INSTALL_NAME: &str = "kelpie-omp-agent-state.ts";
const KIMI_HOOK_INSTALL_NAME: &str = if cfg!(windows) {
    "kelpie-agent-state.ps1"
} else {
    "kelpie-agent-state.sh"
};
const KIMI_CONFIG_BLOCK_BEGIN: &str = "# >>> kelpie kimi integration";
const KIMI_CONFIG_BLOCK_END: &str = "# <<< kelpie kimi integration";
const DEVIN_HOOK_INSTALL_NAME: &str = if cfg!(windows) {
    "kelpie-agent-state.ps1"
} else {
    "kelpie-agent-state.sh"
};
const DEVIN_HOOK_EVENTS: [(&str, &str); 6] = [
    ("SessionStart", "session"),
    ("UserPromptSubmit", "session"),
    ("PreToolUse", "session"),
    ("PostToolUse", "session"),
    ("PermissionRequest", "session"),
    ("Stop", "session"),
];
const DEVIN_REMOVED_LIFECYCLE_HOOK_EVENTS: [(&str, &str); 6] = [
    ("UserPromptSubmit", "working"),
    ("PreToolUse", "working"),
    ("PostToolUse", "working"),
    ("PermissionRequest", "blocked"),
    ("Stop", "idle"),
    ("SessionEnd", "release"),
];
const DROID_HOOK_INSTALL_NAME: &str = if cfg!(windows) {
    "kelpie-agent-state.ps1"
} else {
    "kelpie-agent-state.sh"
};
const DROID_HOOK_EVENTS: [(&str, &str); 1] = [("SessionStart", "session")];
const DROID_REMOVED_LIFECYCLE_HOOK_EVENTS: [(&str, &str); 9] = [
    ("SessionStart", "idle"),
    ("UserPromptSubmit", "working"),
    ("PreToolUse", "working"),
    ("PostToolUse", "working"),
    ("Notification", "blocked"),
    ("Stop", "idle"),
    ("SubagentStop", "working"),
    ("PreCompact", "working"),
    ("SessionEnd", "release"),
];
const KILO_PLUGIN_INSTALL_NAME: &str = "kelpie-agent-state.js";
const QODERCLI_HOOK_INSTALL_NAME: &str = if cfg!(windows) {
    "kelpie-agent-state.ps1"
} else {
    "kelpie-agent-state.sh"
};
const QODERCLI_HOOK_EVENTS: [(&str, &str); 1] = [("SessionStart", "session")];
const QODERCLI_REMOVED_LIFECYCLE_HOOK_EVENTS: [(&str, &str); 12] = [
    ("SessionStart", "idle"),
    ("UserPromptSubmit", "working"),
    ("PreToolUse", "working"),
    ("PostToolUse", "working"),
    ("PostToolUseFailure", "working"),
    ("SubagentStart", "working"),
    ("SubagentStop", "working"),
    ("PreCompact", "working"),
    ("Notification", "blocked"),
    ("PermissionRequest", "blocked"),
    ("Stop", "idle"),
    ("SessionEnd", "release"),
];
const LETTA_HOOK_INSTALL_NAME: &str = if cfg!(windows) {
    "kelpie-agent-session.ps1"
} else {
    "kelpie-agent-session.sh"
};
const MASTRACODE_HOOK_INSTALL_NAME: &str = if cfg!(windows) {
    "kelpie-agent-state.ps1"
} else {
    "kelpie-agent-state.sh"
};
const MASTRACODE_REMOVED_HOOK_EVENTS: [(&str, &str); 2] =
    [("SessionStart", "idle"), ("SessionEnd", "release")];
const MASTRACODE_HOOK_EVENTS: [(&str, &str); 11] = [
    ("SessionStart", "session"),
    ("UserPromptSubmit", "working"),
    ("AgentStart", "working"),
    ("PreToolUse", "working"),
    ("PermissionRequest", "blocked"),
    ("PermissionResult", "working"),
    ("SubagentStart", "working"),
    ("SubagentEnd", "working"),
    ("Interrupt", "idle"),
    ("AgentEnd", "idle"),
    ("Stop", "idle"),
];

/// An integration removed in Kelpie 0.3.5.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetiredIntegration {
    Target(IntegrationTarget),
    /// Letta was a CLI-only target outside the frozen `IntegrationTarget` enum.
    Letta,
}

impl RetiredIntegration {
    pub(crate) fn all() -> impl Iterator<Item = Self> {
        IntegrationTarget::RETIRED
            .into_iter()
            .map(Self::Target)
            .chain([Self::Letta])
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Target(target) => integration_target_label(target),
            Self::Letta => "letta",
        }
    }

    /// The hook, plugin or extension file an earlier install wrote.
    pub(crate) fn hook_path(self) -> io::Result<PathBuf> {
        Ok(match self {
            Self::Target(IntegrationTarget::Omp) => {
                omp_extension_dir()?.join(OMP_EXTENSION_INSTALL_NAME)
            }
            Self::Target(IntegrationTarget::Devin) => devin_dir()?.join(DEVIN_HOOK_INSTALL_NAME),
            Self::Target(IntegrationTarget::Droid) => {
                droid_dir()?.join("hooks").join(DROID_HOOK_INSTALL_NAME)
            }
            Self::Target(IntegrationTarget::Kimi) => {
                kimi_dir()?.join("hooks").join(KIMI_HOOK_INSTALL_NAME)
            }
            Self::Target(IntegrationTarget::Kilo) => {
                kilo_dir()?.join("plugin").join(KILO_PLUGIN_INSTALL_NAME)
            }
            Self::Target(IntegrationTarget::Qodercli) => qodercli_dir()?
                .join("hooks")
                .join(QODERCLI_HOOK_INSTALL_NAME),
            Self::Target(IntegrationTarget::Mastracode) => mastracode_dir()?
                .join("hooks")
                .join(MASTRACODE_HOOK_INSTALL_NAME),
            Self::Letta => letta_dir()?.join("hooks").join(LETTA_HOOK_INSTALL_NAME),
            Self::Target(target) => {
                return Err(io::Error::other(format!(
                    "{} integration is not retired",
                    integration_target_label(target)
                )))
            }
        })
    }
}

/// A retired integration whose hook file is still on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RetiredIntegrationStatus {
    pub label: &'static str,
    pub path: PathBuf,
    pub installed_version: Option<u32>,
}

/// Retired integrations that still have a hook file on disk. A symlink counts
/// as present so that status points the user at it; uninstall refuses it.
pub(crate) fn installed_retired_integrations() -> Vec<RetiredIntegrationStatus> {
    RetiredIntegration::all()
        .filter_map(|integration| {
            let hook_path = integration.hook_path().ok()?;
            let mut candidates = vec![hook_path.clone()];
            if uses_legacy_bash_hook(integration) && legacy_hook_path(&hook_path) != hook_path {
                candidates.push(legacy_hook_path(&hook_path));
            }
            candidates.into_iter().find_map(|path| {
                let metadata = fs::symlink_metadata(&path).ok()?;
                // Only a regular file is read (a FIFO could block); links and other
                // types are still listed so the user is pointed at them.
                let header = metadata
                    .is_file()
                    .then(|| read_hook_header(&path))
                    .flatten();
                if header
                    .as_deref()
                    .is_some_and(|header| foreign_hook(header, integration.label()))
                {
                    return None;
                }
                Some(RetiredIntegrationStatus {
                    label: integration.label(),
                    installed_version: header.as_deref().and_then(parse_integration_version),
                    path,
                })
            })
        })
        .collect()
}

/// Bytes of a hook file read to find its `KELPIE_INTEGRATION_*` markers.
const HOOK_HEADER_BYTES: u64 = 4096;

fn read_hook_header(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(HOOK_HEADER_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Whether the hook names another integration in its `KELPIE_INTEGRATION_ID`
/// marker: a supported agent sharing the config directory (for example
/// `QODER_CONFIG_DIR` and `CLAUDE_CONFIG_DIR` set to one directory).
fn foreign_hook(header: &str, label: &str) -> bool {
    header.lines().any(|line| {
        line.trim_start_matches(['#', '/', ' '])
            .strip_prefix("KELPIE_INTEGRATION_ID=")
            .is_some_and(|id| id.trim() != label)
    })
}

/// Refuses when the hook file belongs to another integration, or when its header cannot
/// be read to tell, before any change.
fn refuse_foreign(path: &Path, label: &str) -> io::Result<()> {
    let is_file = fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file());
    let header = is_file.then(|| read_hook_header(path)).flatten();
    match removal_refusal(is_file, header.as_deref(), label) {
        Some(reason) => Err(io::Error::other(format!(
            "refusing to remove {}: {reason}",
            path.display()
        ))),
        None => Ok(()),
    }
}

/// Why a regular hook file must not be removed: another integration's marker, or an
/// unreadable header (it could be a supported agent's hook in a shared directory).
fn removal_refusal(is_file: bool, header: Option<&str>, label: &str) -> Option<&'static str> {
    match (is_file, header) {
        (false, _) => None,
        (true, None) => Some(
            "its header cannot be read to confirm it is this integration's hook; delete it by hand",
        ),
        (true, Some(header)) if foreign_hook(header, label) => {
            Some("it belongs to another kelpie integration")
        }
        (true, Some(_)) => None,
    }
}

/// Refuses when a directory between the config directory and the hook is a link,
/// so a removal cannot land in a directory shared with something else.
fn refuse_linked_parent(path: &Path) -> io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    match fs::symlink_metadata(parent) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(io::Error::other(format!(
            "refusing to remove files in {}: it is a symbolic link or junction; delete the kelpie hook by hand",
            parent.display()
        ))),
        _ => Ok(()),
    }
}

/// The error for an install of a retired integration. Returned before any file
/// is touched.
pub(crate) fn install_error(label: &str) -> io::Error {
    io::Error::other(format!(
        "{label} integration is no longer supported in Kelpie {RETIRED_IN}; run `kelpie integration uninstall {label}` to remove an earlier install"
    ))
}

/// One line telling the user to remove retired installs, or `None` when there
/// are none.
pub(crate) fn retired_installs_notice() -> Option<String> {
    let installed = installed_retired_integrations();
    if installed.is_empty() {
        return None;
    }
    let commands = installed
        .iter()
        .map(|status| format!("kelpie integration uninstall {}", status.label))
        .collect::<Vec<_>>();
    Some(format!(
        "kelpie {RETIRED_IN} no longer supports installed integrations; run {}.",
        commands.join(", ")
    ))
}

/// Removes an earlier install of a retired integration. Refuses, before
/// changing anything, when the hook path is a symbolic link or junction.
pub(crate) fn uninstall(integration: RetiredIntegration) -> io::Result<Vec<String>> {
    let label = integration.label();
    let hook_path = integration.hook_path()?;
    refuse_linked_parent(&hook_path)?;
    refuse_link(&hook_path)?;
    refuse_foreign(&hook_path, label)?;
    if uses_legacy_bash_hook(integration) {
        refuse_link(&legacy_hook_path(&hook_path))?;
        refuse_foreign(&legacy_hook_path(&hook_path), label)?;
    }

    let (removed, mut messages) = match integration {
        RetiredIntegration::Target(IntegrationTarget::Omp) => {
            let result = uninstall_omp()?;
            let message = if result.removed_extension {
                format!(
                    "removed omp integration extension at {}",
                    result.extension_path.display()
                )
            } else {
                format!(
                    "no omp integration extension found at {}",
                    result.extension_path.display()
                )
            };
            (result.removed_extension, vec![message])
        }
        RetiredIntegration::Target(IntegrationTarget::Kilo) => {
            let result = uninstall_kilo()?;
            let message = if result.removed_plugin {
                format!(
                    "removed kilo integration plugin at {}",
                    result.plugin_path.display()
                )
            } else {
                format!(
                    "no kilo integration plugin found at {}",
                    result.plugin_path.display()
                )
            };
            (result.removed_plugin, vec![message])
        }
        RetiredIntegration::Target(IntegrationTarget::Kimi) => {
            let result = uninstall_kimi()?;
            let messages = vec![
                hook_message(label, result.removed_hook_file, &result.hook_path),
                entries_message(label, result.updated_config, &result.config_path),
            ];
            (result.removed_hook_file, messages)
        }
        RetiredIntegration::Target(IntegrationTarget::Devin) => {
            let result = uninstall_devin()?;
            let messages = vec![
                hook_message(label, result.removed_hook_file, &result.hook_path),
                entries_message(label, result.updated_settings, &result.settings_path),
            ];
            (result.removed_hook_file, messages)
        }
        RetiredIntegration::Target(IntegrationTarget::Droid) => {
            let result = uninstall_droid()?;
            let legacy = if result.updated_hooks {
                format!(
                    "removed legacy kelpie droid hook entries from {}",
                    result.hooks_path.display()
                )
            } else {
                format!(
                    "no legacy kelpie droid hook entries found in {}",
                    result.hooks_path.display()
                )
            };
            let messages = vec![
                hook_message(label, result.removed_hook_file, &result.hook_path),
                legacy,
                entries_message(label, result.updated_settings, &result.settings_path),
            ];
            (result.removed_hook_file, messages)
        }
        RetiredIntegration::Target(IntegrationTarget::Qodercli) => {
            let result = uninstall_qodercli()?;
            let messages = vec![
                hook_message(label, result.removed_hook_file, &result.hook_path),
                entries_message(label, result.updated_settings, &result.settings_path),
            ];
            (result.removed_hook_file, messages)
        }
        RetiredIntegration::Target(IntegrationTarget::Mastracode) => {
            let result = uninstall_mastracode()?;
            let messages = vec![
                hook_message(label, result.removed_hook_file, &result.hook_path),
                entries_message(label, result.updated_hooks, &result.hooks_path),
            ];
            (result.removed_hook_file, messages)
        }
        RetiredIntegration::Letta => {
            let result = uninstall_letta()?;
            let messages = vec![
                hook_message(label, result.removed_hook_file, &result.hook_path),
                entries_message(label, result.updated_settings, &result.settings_path),
            ];
            (result.removed_hook_file, messages)
        }
        RetiredIntegration::Target(_) => {
            return Err(io::Error::other(format!(
                "{label} integration is not retired"
            )))
        }
    };
    if removed {
        messages.push(format!("{label} support was removed in {RETIRED_IN}"));
    }
    Ok(messages)
}

fn hook_message(label: &str, removed: bool, path: &Path) -> String {
    if removed {
        format!("removed {label} hook at {}", path.display())
    } else {
        format!("no {label} hook found at {}", path.display())
    }
}

fn entries_message(label: &str, updated: bool, path: &Path) -> String {
    if updated {
        format!(
            "removed kelpie {label} hook entries from {}",
            path.display()
        )
    } else {
        format!("no kelpie {label} hook entries found in {}", path.display())
    }
}

fn uses_legacy_bash_hook(integration: RetiredIntegration) -> bool {
    matches!(
        integration,
        RetiredIntegration::Target(
            IntegrationTarget::Kimi
                | IntegrationTarget::Devin
                | IntegrationTarget::Droid
                | IntegrationTarget::Qodercli
        )
    )
}

/// The bash hook an earlier Windows install may have left next to the
/// PowerShell hook; see `file_ops::remove_legacy_bash_hook_file`.
fn legacy_hook_path(hook_path: &Path) -> PathBuf {
    hook_path.with_file_name("kelpie-agent-state.sh")
}

/// Uninstall deletes files, so a symbolic link or junction planted at a hook
/// path must not redirect it to another file [CWE-59]. `symlink_metadata` does
/// not follow the link; on Windows a junction also reports as a symlink.
fn refuse_link(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(io::Error::other(format!(
            "refusing to remove {}: it is a symbolic link or junction, not a file Kelpie installed; delete it by hand",
            path.display()
        ))),
        Ok(metadata) if !metadata.is_file() => Err(io::Error::other(format!(
            "refusing to remove {}: it is not a regular file; delete it by hand",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn remove_hook_file(path: &Path) -> io::Result<bool> {
    refuse_link(path)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn remove_legacy_hook_file(hook_path: &Path) -> io::Result<bool> {
    refuse_link(&legacy_hook_path(hook_path))?;
    remove_legacy_bash_hook_file(hook_path)
}

#[derive(Debug)]
struct OmpUninstallResult {
    extension_path: PathBuf,
    removed_extension: bool,
}

#[derive(Debug)]
struct KimiUninstallResult {
    hook_path: PathBuf,
    config_path: PathBuf,
    removed_hook_file: bool,
    updated_config: bool,
}

#[derive(Debug)]
struct DevinUninstallResult {
    hook_path: PathBuf,
    settings_path: PathBuf,
    removed_hook_file: bool,
    updated_settings: bool,
}

#[derive(Debug)]
struct DroidUninstallResult {
    hook_path: PathBuf,
    hooks_path: PathBuf,
    settings_path: PathBuf,
    removed_hook_file: bool,
    updated_hooks: bool,
    updated_settings: bool,
}

#[derive(Debug)]
struct KiloUninstallResult {
    plugin_path: PathBuf,
    removed_plugin: bool,
}

#[derive(Debug)]
struct QodercliUninstallResult {
    hook_path: PathBuf,
    settings_path: PathBuf,
    removed_hook_file: bool,
    updated_settings: bool,
}

#[derive(Debug)]
struct LettaUninstallResult {
    hook_path: PathBuf,
    settings_path: PathBuf,
    removed_hook_file: bool,
    updated_settings: bool,
}

#[derive(Debug)]
struct MastracodeUninstallResult {
    hook_path: PathBuf,
    hooks_path: PathBuf,
    removed_hook_file: bool,
    updated_hooks: bool,
}

pub(crate) fn omp_extension_dir() -> io::Result<PathBuf> {
    if let Some(value) =
        std::env::var_os(PI_CODING_AGENT_DIR_ENV_VAR).filter(|value| !value.is_empty())
    {
        return expand_tilde_path(PathBuf::from(value)).map(|path| path.join("extensions"));
    }

    let config_dir = std::env::var_os(OMP_CONFIG_DIR_ENV_VAR)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| ".omp".into());
    Ok(home_dir()?
        .join(config_dir)
        .join("agent")
        .join("extensions"))
}

pub(crate) fn kimi_dir() -> io::Result<PathBuf> {
    config_dir_from_env_or_home(KIMI_CODE_HOME_ENV_VAR, &[".kimi-code"])
}

pub(crate) fn devin_dir() -> io::Result<PathBuf> {
    if let Some(value) = std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        return expand_tilde_path(PathBuf::from(value)).map(|path| path.join("devin"));
    }

    #[cfg(windows)]
    if let Some(value) = std::env::var_os("APPDATA").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(value).join("devin"));
    }

    Ok(home_dir()?.join(".config").join("devin"))
}

pub(crate) fn droid_dir() -> io::Result<PathBuf> {
    Ok(home_dir()?.join(".factory"))
}

pub(crate) fn kilo_dir() -> io::Result<PathBuf> {
    Ok(xdg_config_dir()?.join("kilo"))
}

pub(crate) fn qodercli_dir() -> io::Result<PathBuf> {
    config_dir_from_env_or_home(QODERCLI_CONFIG_DIR_ENV_VAR, &[".qoder"])
}

pub(crate) fn letta_dir() -> io::Result<PathBuf> {
    Ok(home_dir()?.join(".letta"))
}

pub(crate) fn mastracode_dir() -> io::Result<PathBuf> {
    Ok(home_dir()?.join(".mastracode"))
}

fn uninstall_omp() -> io::Result<OmpUninstallResult> {
    let extension_path = omp_extension_dir()?.join(OMP_EXTENSION_INSTALL_NAME);
    let removed_extension = remove_hook_file(&extension_path)?;

    Ok(OmpUninstallResult {
        extension_path,
        removed_extension,
    })
}

fn uninstall_kimi() -> io::Result<KimiUninstallResult> {
    let kimi_dir = kimi_dir()?;
    check_config_targets(&kimi_dir, &["config.toml"])?;
    let hook_path = kimi_dir.join("hooks").join(KIMI_HOOK_INSTALL_NAME);
    let config_path = kimi_dir.join("config.toml");
    let mut updated_config = false;

    if config_path.is_file() {
        let existing_config = fs::read_to_string(&config_path)?;
        let new_config = remove_kimi_config_block(&existing_config).ok_or_else(|| {
            io::Error::other(format!(
                "the kelpie block in {} has no end marker; remove it by hand",
                config_path.display()
            ))
        })?;
        if new_config != existing_config {
            write_config(&config_path, new_config)?;
            updated_config = true;
        }
    }

    let removed_hook_file = remove_hook_file(&hook_path)? | remove_legacy_hook_file(&hook_path)?;

    Ok(KimiUninstallResult {
        hook_path,
        config_path,
        removed_hook_file,
        updated_config,
    })
}

fn uninstall_devin() -> io::Result<DevinUninstallResult> {
    let devin_dir = devin_dir()?;
    check_config_targets(&devin_dir, &["config.json"])?;
    let hook_path = devin_dir.join(DEVIN_HOOK_INSTALL_NAME);
    let settings_path = devin_dir.join("config.json");
    let mut updated_settings = false;

    if settings_path.is_file() {
        let mut settings = serde_json::from_str::<Value>(&fs::read_to_string(&settings_path)?)
            .map_err(|err| {
                io::Error::other(format!(
                    "failed to parse {}: {err}",
                    settings_path.display()
                ))
            })?;

        if let Some(hooks) = hooks_object_if_present(
            &mut settings,
            &settings_path,
            "devin settings",
            "devin settings hooks",
        )? {
            for (event, action) in DEVIN_REMOVED_LIFECYCLE_HOOK_EVENTS {
                updated_settings |= remove_hook_commands(hooks, event, &hook_path, Some(action))?;
            }
            for (event, action) in DEVIN_HOOK_EVENTS {
                updated_settings |= remove_hook_commands(hooks, event, &hook_path, Some(action))?;
            }
        }

        if updated_settings {
            write_config(&settings_path, serde_json::to_string_pretty(&settings)?)?;
        }
    }

    let removed_hook_file = remove_hook_file(&hook_path)? | remove_legacy_hook_file(&hook_path)?;

    Ok(DevinUninstallResult {
        hook_path,
        settings_path,
        removed_hook_file,
        updated_settings,
    })
}

fn uninstall_droid() -> io::Result<DroidUninstallResult> {
    let droid_dir = droid_dir()?;
    check_config_targets(&droid_dir, &["settings.json", "hooks.json"])?;
    let hook_path = droid_dir.join("hooks").join(DROID_HOOK_INSTALL_NAME);
    let hooks_path = droid_dir.join("hooks.json");
    let settings_path = droid_dir.join("settings.json");
    let mut updated_hooks = false;
    let mut updated_settings = false;
    if hooks_path.is_file() {
        let mut hooks_file = serde_json::from_str::<Value>(&fs::read_to_string(&hooks_path)?)
            .map_err(|err| {
                io::Error::other(format!("failed to parse {}: {err}", hooks_path.display()))
            })?;

        if let Some(hooks) = hooks_object_if_present(
            &mut hooks_file,
            &hooks_path,
            "droid hooks file",
            "droid hooks file hooks",
        )? {
            updated_hooks |= remove_hook_commands(hooks, "SessionStart", &hook_path, None)?;
            for (event, action) in DROID_REMOVED_LIFECYCLE_HOOK_EVENTS {
                updated_hooks |= remove_hook_commands(hooks, event, &hook_path, Some(action))?;
            }
            for (event, action) in DROID_HOOK_EVENTS {
                updated_hooks |= remove_hook_commands(hooks, event, &hook_path, Some(action))?;
            }
        }

        if updated_hooks {
            write_config(&hooks_path, serde_json::to_string_pretty(&hooks_file)?)?;
        }
    }

    if settings_path.is_file() {
        let mut settings = serde_json::from_str::<Value>(&fs::read_to_string(&settings_path)?)
            .map_err(|err| {
                io::Error::other(format!(
                    "failed to parse {}: {err}",
                    settings_path.display()
                ))
            })?;
        if let Some(hooks) = hooks_object_if_present(
            &mut settings,
            &settings_path,
            "droid settings",
            "droid settings hooks",
        )? {
            updated_settings = remove_hook_commands(hooks, "SessionStart", &hook_path, None)?;
            for (event, action) in DROID_REMOVED_LIFECYCLE_HOOK_EVENTS {
                updated_settings |= remove_hook_commands(hooks, event, &hook_path, Some(action))?;
            }
            for (event, action) in DROID_HOOK_EVENTS {
                updated_settings |= remove_hook_commands(hooks, event, &hook_path, Some(action))?;
            }
        }

        if updated_settings {
            write_config(&settings_path, serde_json::to_string_pretty(&settings)?)?;
        }
    }

    let removed_hook_file = remove_hook_file(&hook_path)? | remove_legacy_hook_file(&hook_path)?;

    Ok(DroidUninstallResult {
        hook_path,
        hooks_path,
        settings_path,
        removed_hook_file,
        updated_hooks,
        updated_settings,
    })
}

fn uninstall_kilo() -> io::Result<KiloUninstallResult> {
    let plugin_path = kilo_dir()?.join("plugin").join(KILO_PLUGIN_INSTALL_NAME);
    let removed_plugin = remove_hook_file(&plugin_path)?;

    Ok(KiloUninstallResult {
        plugin_path,
        removed_plugin,
    })
}

fn uninstall_qodercli() -> io::Result<QodercliUninstallResult> {
    let dir = qodercli_dir()?;
    check_config_targets(&dir, &["settings.json"])?;
    let hook_path = dir.join("hooks").join(QODERCLI_HOOK_INSTALL_NAME);
    let settings_path = dir.join("settings.json");
    let mut updated_settings = false;

    if settings_path.is_file() {
        let mut settings = serde_json::from_str::<Value>(&fs::read_to_string(&settings_path)?)
            .map_err(|err| {
                io::Error::other(format!(
                    "failed to parse {}: {err}",
                    settings_path.display()
                ))
            })?;

        if let Some(hooks) = hooks_object_if_present(
            &mut settings,
            &settings_path,
            "qodercli settings",
            "qodercli settings hooks",
        )? {
            for (event, action) in QODERCLI_REMOVED_LIFECYCLE_HOOK_EVENTS {
                updated_settings |= remove_hook_commands(hooks, event, &hook_path, Some(action))?;
            }
            for (event, action) in QODERCLI_HOOK_EVENTS {
                updated_settings |= remove_hook_commands(hooks, event, &hook_path, Some(action))?;
            }
        }

        if updated_settings {
            write_config(&settings_path, serde_json::to_string_pretty(&settings)?)?;
        }
    }

    let removed_hook_file = remove_hook_file(&hook_path)? | remove_legacy_hook_file(&hook_path)?;

    Ok(QodercliUninstallResult {
        hook_path,
        settings_path,
        removed_hook_file,
        updated_settings,
    })
}

fn uninstall_letta() -> io::Result<LettaUninstallResult> {
    let dir = letta_dir()?;
    check_config_targets(&dir, &["settings.json"])?;
    let hook_path = dir.join("hooks").join(LETTA_HOOK_INSTALL_NAME);
    let settings_path = dir.join("settings.json");
    let mut updated_settings = false;

    if settings_path.is_file() {
        let mut settings = serde_json::from_str::<Value>(&fs::read_to_string(&settings_path)?)
            .map_err(|err| {
                io::Error::other(format!(
                    "failed to parse {}: {err}",
                    settings_path.display()
                ))
            })?;

        if let Some(hooks) = hooks_object_if_present(
            &mut settings,
            &settings_path,
            "letta settings",
            "letta settings hooks",
        )? {
            updated_settings |=
                remove_hook_commands(hooks, "SessionStart", &hook_path, Some("session"))?;
        }

        if updated_settings {
            write_config(&settings_path, serde_json::to_string_pretty(&settings)?)?;
        }
    }

    let removed_hook_file = remove_hook_file(&hook_path)?;

    Ok(LettaUninstallResult {
        hook_path,
        settings_path,
        removed_hook_file,
        updated_settings,
    })
}

fn mastracode_hook_command(hook_path: &Path, action: &str) -> String {
    #[cfg(windows)]
    {
        powershell_encoded_hook_command(hook_path, action)
    }
    #[cfg(not(windows))]
    {
        hook_command(hook_path, Some(action))
    }
}

fn uninstall_mastracode() -> io::Result<MastracodeUninstallResult> {
    let mastracode_home = mastracode_dir()?;
    check_config_targets(&mastracode_home, &["hooks.json"])?;
    let hook_path = mastracode_home
        .join("hooks")
        .join(MASTRACODE_HOOK_INSTALL_NAME);
    let hooks_path = mastracode_home.join("hooks.json");
    let mut updated_hooks = false;

    if hooks_path.is_file() {
        let mut hooks_file = serde_json::from_str::<Value>(&fs::read_to_string(&hooks_path)?)
            .map_err(|err| {
                io::Error::other(format!("failed to parse {}: {err}", hooks_path.display()))
            })?;
        let hooks = hooks_file.as_object_mut().ok_or_else(|| {
            io::Error::other(format!(
                "mastracode hooks file at {} must be a JSON object",
                hooks_path.display()
            ))
        })?;

        for (event, action) in MASTRACODE_HOOK_EVENTS
            .into_iter()
            .chain(MASTRACODE_REMOVED_HOOK_EVENTS)
        {
            updated_hooks |=
                remove_flat_command_hook(hooks, event, &hook_command(&hook_path, Some(action)))?;
            updated_hooks |= remove_flat_command_hook(
                hooks,
                event,
                &mastracode_hook_command(&hook_path, action),
            )?;
        }

        if updated_hooks {
            write_config(&hooks_path, serde_json::to_string_pretty(&hooks_file)?)?;
        }
    }

    let removed_hook_file = remove_hook_file(&hook_path)?;

    Ok(MastracodeUninstallResult {
        hook_path,
        hooks_path,
        removed_hook_file,
        updated_hooks,
    })
}

/// The config without Kelpie's block; `None` when the block has no end marker, so
/// nothing after it is dropped.
fn remove_kimi_config_block(content: &str) -> Option<String> {
    let trailing_newline = content.ends_with('\n');
    let mut lines = Vec::new();
    let mut in_block = false;
    let mut removed_block = false;

    for line in content.lines() {
        if line.trim() == KIMI_CONFIG_BLOCK_BEGIN {
            in_block = true;
            removed_block = true;
            continue;
        }
        if in_block {
            if line.trim() == KIMI_CONFIG_BLOCK_END {
                in_block = false;
            }
            continue;
        }
        lines.push(line.to_string());
    }

    if in_block {
        return None;
    }
    if !removed_block {
        return Some(content.to_string());
    }

    let mut result = join_toml_lines(lines, trailing_newline);
    while result.ends_with("\n\n") {
        result.pop();
    }
    Some(if result == "\n" {
        String::new()
    } else {
        result
    })
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use serde_json::json;

    use super::*;
    use crate::integration::integration_env_lock;

    const ENV_VARS: [&str; 6] = [
        "HOME",
        "XDG_CONFIG_HOME",
        PI_CODING_AGENT_DIR_ENV_VAR,
        OMP_CONFIG_DIR_ENV_VAR,
        KIMI_CODE_HOME_ENV_VAR,
        QODERCLI_CONFIG_DIR_ENV_VAR,
    ];

    /// A temporary HOME and XDG config dir. Hold `integration_env_lock` while
    /// it lives.
    struct TempHome {
        base: PathBuf,
        home: PathBuf,
        xdg: PathBuf,
        saved: Vec<(&'static str, Option<OsString>)>,
    }

    impl TempHome {
        fn new(name: &str) -> Self {
            let saved = ENV_VARS
                .into_iter()
                .map(|key| (key, std::env::var_os(key)))
                .collect();
            let base = std::env::temp_dir().join(format!(
                "kelpie-retired-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let home = base.join("home");
            let xdg = base.join("xdg");
            fs::create_dir_all(&home).unwrap();
            fs::create_dir_all(&xdg).unwrap();
            for key in ENV_VARS {
                std::env::remove_var(key);
            }
            std::env::set_var("HOME", &home);
            std::env::set_var("XDG_CONFIG_HOME", &xdg);
            Self {
                base,
                home,
                xdg,
                saved,
            }
        }

        fn is_empty(&self) -> bool {
            [&self.home, &self.xdg]
                .into_iter()
                .all(|dir| fs::read_dir(dir).unwrap().next().is_none())
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            for (key, value) in &self.saved {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    fn write(path: &Path, contents: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    #[test]
    fn kimi_block_without_end_marker_is_left_alone() {
        let config = format!(
            "{KIMI_CONFIG_BLOCK_BEGIN}
[[hooks]]
model = \"keep\"
"
        );
        assert_eq!(remove_kimi_config_block(&config), None);
        let closed = format!(
            "a = 1
{KIMI_CONFIG_BLOCK_BEGIN}
x
{KIMI_CONFIG_BLOCK_END}
b = 2
"
        );
        assert_eq!(
            remove_kimi_config_block(&closed).as_deref(),
            Some(
                "a = 1
b = 2
"
            )
        );
    }

    #[test]
    fn an_unreadable_hook_header_stops_removal() {
        // MEDIUM 7: a regular file whose marker cannot be read may be a supported
        // agent's hook in a shared directory.
        assert!(removal_refusal(true, None, "qoder")
            .is_some_and(|reason| reason.contains("cannot be read")));
        assert!(
            removal_refusal(true, Some("# KELPIE_INTEGRATION_ID=claude"), "qoder")
                .is_some_and(|reason| reason.contains("another kelpie integration"))
        );
        assert_eq!(
            removal_refusal(true, Some("# KELPIE_INTEGRATION_ID=qoder"), "qoder"),
            None
        );
        assert_eq!(removal_refusal(true, Some("no marker"), "qoder"), None);
        assert_eq!(removal_refusal(false, None, "qoder"), None);
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_hook_is_not_removed() {
        use std::os::unix::fs::PermissionsExt;
        let _lock = integration_env_lock();
        let _home = TempHome::new("unreadable");
        let integration = RetiredIntegration::Target(IntegrationTarget::Droid);
        let hook = integration.hook_path().unwrap();
        write(
            &hook,
            "# KELPIE_INTEGRATION_ID=claude
",
        );
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::File::open(&hook).is_ok() {
            // Running as root: the file stays readable.
            return;
        }
        let err = uninstall(integration).unwrap_err();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(err.to_string().contains("cannot be read"), "{err}");
        assert!(hook.exists());
    }

    #[test]
    fn a_hook_of_another_integration_is_neither_listed_nor_removed() {
        let _lock = integration_env_lock();
        let _home = TempHome::new("foreign");
        let integration = RetiredIntegration::Target(IntegrationTarget::Droid);
        let hook = integration.hook_path().unwrap();
        let claude_hook = "# KELPIE_INTEGRATION_ID=claude
# KELPIE_INTEGRATION_VERSION=12
";
        write(&hook, claude_hook);
        assert!(installed_retired_integrations()
            .iter()
            .all(|status| status.label != "droid"));
        let err = uninstall(integration).unwrap_err();
        assert!(
            err.to_string().contains("another kelpie integration"),
            "{err}"
        );
        assert_eq!(fs::read_to_string(&hook).unwrap(), claude_hook);
        // Its own hook is listed.
        write(
            &hook,
            "# KELPIE_INTEGRATION_ID=droid
# KELPIE_INTEGRATION_VERSION=5
",
        );
        assert!(installed_retired_integrations()
            .iter()
            .any(|status| status.label == "droid" && status.installed_version == Some(5)));
    }

    fn nested_hooks(command: &str) -> Value {
        json!({"hooks": {"SessionStart": [
            {"matcher": "*", "hooks": [{"type": "command", "command": command}]},
            {"matcher": "*", "hooks": [{"type": "command", "command": "echo keep"}]}
        ]}})
    }

    /// Plants what a 0.3.0 install left on disk, with one user hook next to
    /// Kelpie's in every config file. Returns the config files to check.
    fn plant_install(integration: RetiredIntegration) -> Vec<PathBuf> {
        let hook = integration.hook_path().unwrap();
        write(&hook, "# KELPIE_INTEGRATION_VERSION=5\n");
        let session = hook_command(&hook, Some("session"));
        let config = match integration {
            RetiredIntegration::Target(IntegrationTarget::Omp | IntegrationTarget::Kilo) => {
                return Vec::new();
            }
            RetiredIntegration::Target(IntegrationTarget::Kimi) => {
                let path = kimi_dir().unwrap().join("config.toml");
                write(
                    &path,
                    &format!(
                        "default_model = \"keep\"\n\n{KIMI_CONFIG_BLOCK_BEGIN}\n[[hooks]]\nevent = \"Stop\"\ncommand = \"x\"\n{KIMI_CONFIG_BLOCK_END}\n"
                    ),
                );
                path
            }
            RetiredIntegration::Target(IntegrationTarget::Devin) => {
                devin_dir().unwrap().join("config.json")
            }
            RetiredIntegration::Target(IntegrationTarget::Droid) => {
                droid_dir().unwrap().join("settings.json")
            }
            RetiredIntegration::Target(IntegrationTarget::Qodercli) => {
                qodercli_dir().unwrap().join("settings.json")
            }
            RetiredIntegration::Letta => letta_dir().unwrap().join("settings.json"),
            RetiredIntegration::Target(IntegrationTarget::Mastracode) => {
                let path = mastracode_dir().unwrap().join("hooks.json");
                let hooks = json!({"SessionStart": [
                    {"type": "command", "command": mastracode_hook_command(&hook, "session")},
                    {"type": "command", "command": "echo keep"}
                ]});
                write(&path, &hooks.to_string());
                return vec![path];
            }
            RetiredIntegration::Target(target) => panic!("{target:?} is not retired"),
        };
        if !config.exists() {
            write(&config, &nested_hooks(&session).to_string());
        }
        vec![config]
    }

    #[test]
    fn install_of_a_retired_target_fails_before_touching_files() {
        let _lock = integration_env_lock();
        let temp = TempHome::new("install");
        for target in IntegrationTarget::RETIRED {
            let label = integration_target_label(target);
            let err = crate::integration::install_target(target).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "{label} integration is no longer supported in Kelpie 0.3.5; run `kelpie integration uninstall {label}` to remove an earlier install"
                )
            );
        }
        assert!(temp.is_empty(), "install of a retired target wrote files");
    }

    #[test]
    fn uninstall_removes_a_planted_install_and_keeps_user_hooks() {
        let _lock = integration_env_lock();
        let _temp = TempHome::new("uninstall");
        for integration in RetiredIntegration::all() {
            let label = integration.label();
            let configs = plant_install(integration);
            let hook = integration.hook_path().unwrap();

            let messages = uninstall(integration).unwrap();
            assert!(!hook.exists(), "{label}: hook left at {}", hook.display());
            assert_eq!(
                messages.last().map(String::as_str),
                Some(format!("{label} support was removed in 0.3.5").as_str()),
                "{label}: {messages:?}"
            );
            for config in configs {
                let content = fs::read_to_string(&config).unwrap();
                assert!(content.contains("keep"), "{label}: {content}");
                assert!(!content.contains("session"), "{label}: {content}");
                assert!(!content.contains(KIMI_CONFIG_BLOCK_BEGIN), "{label}");
            }

            let again = uninstall(integration).unwrap();
            assert!(
                again
                    .iter()
                    .all(|message| !message.contains("support was removed")),
                "{label}: {again:?}"
            );
            assert!(
                again.iter().any(|message| message.starts_with("no ")),
                "{label}: {again:?}"
            );
        }
    }

    #[test]
    fn status_and_notice_list_only_retired_hooks_that_exist() {
        let _lock = integration_env_lock();
        let _temp = TempHome::new("status");
        assert!(installed_retired_integrations().is_empty());
        assert!(retired_installs_notice().is_none());

        let droid = RetiredIntegration::Target(IntegrationTarget::Droid);
        plant_install(droid);
        assert_eq!(
            installed_retired_integrations(),
            [RetiredIntegrationStatus {
                label: "droid",
                path: droid.hook_path().unwrap(),
                installed_version: Some(5),
            }]
        );
        assert_eq!(
            retired_installs_notice().as_deref(),
            Some("kelpie 0.3.5 no longer supports installed integrations; run kelpie integration uninstall droid.")
        );
    }

    #[test]
    fn uninstall_refuses_a_symlink_at_the_hook_path() {
        let _lock = integration_env_lock();
        let temp = TempHome::new("symlink");
        let droid = RetiredIntegration::Target(IntegrationTarget::Droid);
        let configs = plant_install(droid);
        let hook = droid.hook_path().unwrap();
        let victim = temp.base.join("victim.txt");
        write(&victim, "not kelpie's");
        fs::remove_file(&hook).unwrap();
        if !super::super::test_support::symlink_file(&victim, &hook) {
            return;
        }
        let settings_before = fs::read_to_string(&configs[0]).unwrap();

        let err = uninstall(droid).unwrap_err().to_string();
        assert!(err.contains("symbolic link or junction"), "{err}");
        assert_eq!(fs::read_to_string(&victim).unwrap(), "not kelpie's");
        assert!(fs::symlink_metadata(&hook).is_ok(), "the link itself stays");
        assert_eq!(fs::read_to_string(&configs[0]).unwrap(), settings_before);
    }
}
