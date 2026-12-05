use std::io;

use super::registry::{integration_target_label, integration_target_supported};
use super::retired::{self, RetiredIntegration};
use super::targets::{
    install_antigravity_cli, install_claude, install_codex, install_copilot, install_cursor,
    install_grok, install_hermes, install_opencode, install_pi, install_qwen,
    uninstall_antigravity_cli, uninstall_claude, uninstall_codex, uninstall_copilot,
    uninstall_cursor, uninstall_grok, uninstall_hermes, uninstall_opencode, uninstall_pi,
    uninstall_qwen,
};
use super::types::OpenCodeUninstallResult;

pub(crate) fn install_target(
    target: crate::api::schema::IntegrationTarget,
) -> io::Result<Vec<String>> {
    let result = install_target_inner(target);
    let outcome = if result.is_ok() { "ok" } else { "error" };
    crate::logging::integration_action("install", integration_target_label(target), outcome);
    result
}

/// Removes an earlier install of the CLI-only Letta integration, retired in
/// 0.3.5 together with the retired `IntegrationTarget` variants.
pub(crate) fn uninstall_retired_letta() -> io::Result<Vec<String>> {
    let result = retired::uninstall(RetiredIntegration::Letta);
    let outcome = if result.is_ok() { "ok" } else { "error" };
    crate::logging::integration_action("uninstall", super::RETIRED_LETTA_LABEL, outcome);
    result
}

fn install_target_inner(target: crate::api::schema::IntegrationTarget) -> io::Result<Vec<String>> {
    // Before any file is touched, and before the platform check, so a retired
    // target always gets the same answer.
    if target.is_retired() {
        return Err(retired::install_error(integration_target_label(target)));
    }
    if !integration_target_supported(target) {
        return Err(io::Error::other(format!(
            "{} integration is not supported on Windows",
            integration_target_label(target)
        )));
    }

    let messages = match target {
        crate::api::schema::IntegrationTarget::Pi => {
            let path = install_pi()?;
            vec![format!("installed pi integration to {}", path.display())]
        }
        crate::api::schema::IntegrationTarget::Claude => {
            let installed = install_claude()?;
            vec![
                format!(
                    "installed claude integration hook to {}",
                    installed.hook_path.display()
                ),
                format!(
                    "ensured claude settings at {}",
                    installed.settings_path.display()
                ),
            ]
        }
        crate::api::schema::IntegrationTarget::Codex => {
            let installed = install_codex()?;
            vec![
                format!(
                    "installed codex integration hook to {}",
                    installed.hook_path.display()
                ),
                format!("ensured codex hooks at {}", installed.hooks_path.display()),
                format!(
                    "ensured codex config at {}",
                    installed.config_path.display()
                ),
            ]
        }
        crate::api::schema::IntegrationTarget::Copilot => {
            let installed = install_copilot()?;
            vec![
                format!(
                    "installed copilot integration hook to {}",
                    installed.hook_path.display()
                ),
                format!(
                    "ensured copilot settings at {}",
                    installed.settings_path.display()
                ),
            ]
        }
        crate::api::schema::IntegrationTarget::Opencode => {
            let installed = install_opencode()?;
            let mut messages = vec![
                format!(
                    "installed opencode integration plugin to {}",
                    installed.plugin_path.display()
                ),
                format!(
                    "installed opencode tui integration plugin to {}",
                    installed.tui_plugin_path.display()
                ),
                format!(
                    "ensured opencode tui plugin config at {}",
                    installed.tui_config_path.display()
                ),
            ];
            if installed.cli_config_path.is_none() {
                messages.push(
                    "to enable OpenCode V2, start opencode2 once, then reinstall this integration"
                        .to_string(),
                );
            }
            messages
        }
        crate::api::schema::IntegrationTarget::Hermes => {
            let installed = install_hermes()?;
            vec![
                format!(
                    "installed hermes integration plugin to {}",
                    installed.plugin_dir.display()
                ),
                format!(
                    "enabled hermes plugin in {}",
                    installed.config_path.display()
                ),
            ]
        }
        crate::api::schema::IntegrationTarget::Qwen => {
            let installed = install_qwen()?;
            vec![
                format!(
                    "installed qwen integration hook to {}",
                    installed.hook_path.display()
                ),
                format!(
                    "ensured qwen settings at {}",
                    installed.settings_path.display()
                ),
            ]
        }
        crate::api::schema::IntegrationTarget::Cursor => {
            let installed = install_cursor()?;
            vec![
                format!(
                    "installed cursor integration hook to {}",
                    installed.hook_path.display()
                ),
                format!("updated cursor hooks at {}", installed.hooks_path.display()),
            ]
        }
        crate::api::schema::IntegrationTarget::AntigravityCli => {
            let installed = install_antigravity_cli()?;
            vec![
                format!(
                    "installed antigravity-cli integration hook to {}",
                    installed.hook_path.display()
                ),
                format!(
                    "ensured antigravity-cli hooks at {}",
                    installed.hooks_path.display()
                ),
            ]
        }
        crate::api::schema::IntegrationTarget::Omp
        | crate::api::schema::IntegrationTarget::Devin
        | crate::api::schema::IntegrationTarget::Droid
        | crate::api::schema::IntegrationTarget::Kimi
        | crate::api::schema::IntegrationTarget::Kilo
        | crate::api::schema::IntegrationTarget::Qodercli
        | crate::api::schema::IntegrationTarget::Mastracode => {
            return Err(retired::install_error(integration_target_label(target)));
        }
        crate::api::schema::IntegrationTarget::Grok => {
            let installed = install_grok()?;
            vec![
                format!(
                    "installed grok integration hook to {}",
                    installed.hook_path.display()
                ),
                format!(
                    "registered grok hook config at {}",
                    installed.config_path.display()
                ),
            ]
        }
    };

    Ok(messages)
}

fn opencode_uninstall_messages(result: &OpenCodeUninstallResult) -> Vec<String> {
    let mut messages = vec![if result.removed_plugin {
        format!(
            "removed opencode integration plugin at {}",
            result.plugin_path.display()
        )
    } else {
        format!(
            "no opencode integration plugin found at {}",
            result.plugin_path.display()
        )
    }];
    messages.push(if result.removed_tui_plugin {
        format!(
            "removed opencode tui integration plugin at {}",
            result.tui_plugin_path.display()
        )
    } else {
        format!(
            "no opencode tui integration plugin found at {}",
            result.tui_plugin_path.display()
        )
    });
    for path in &result.updated_tui_configs {
        messages.push(format!(
            "removed kelpie opencode plugin entry from {}",
            path.display()
        ));
    }
    if let Some(global_install) = &result.global_install {
        messages.extend(opencode_uninstall_messages(global_install));
    }
    messages
}

pub(crate) fn uninstall_target(
    target: crate::api::schema::IntegrationTarget,
) -> io::Result<Vec<String>> {
    if target.is_retired() {
        let result = retired::uninstall(RetiredIntegration::Target(target));
        let outcome = if result.is_ok() { "ok" } else { "error" };
        crate::logging::integration_action("uninstall", integration_target_label(target), outcome);
        return result;
    }
    let messages = match target {
        crate::api::schema::IntegrationTarget::Pi => {
            let result = uninstall_pi()?;
            if result.removed_extension {
                vec![format!(
                    "removed pi integration extension at {}",
                    result.extension_path.display()
                )]
            } else {
                vec![format!(
                    "no pi integration extension found at {}",
                    result.extension_path.display()
                )]
            }
        }
        crate::api::schema::IntegrationTarget::Claude => {
            let result = uninstall_claude()?;
            let mut messages = Vec::new();
            if result.removed_hook_file {
                messages.push(format!(
                    "removed claude hook at {}",
                    result.hook_path.display()
                ));
            } else {
                messages.push(format!(
                    "no claude hook found at {}",
                    result.hook_path.display()
                ));
            }
            if result.updated_settings {
                messages.push(format!(
                    "removed kelpie claude hook entries from {}",
                    result.settings_path.display()
                ));
            } else {
                messages.push(format!(
                    "no kelpie claude hook entries found in {}",
                    result.settings_path.display()
                ));
            }
            messages
        }
        crate::api::schema::IntegrationTarget::Codex => {
            let result = uninstall_codex()?;
            let mut messages = Vec::new();
            if result.removed_hook_file {
                messages.push(format!(
                    "removed codex hook at {}",
                    result.hook_path.display()
                ));
            } else {
                messages.push(format!(
                    "no codex hook found at {}",
                    result.hook_path.display()
                ));
            }
            if result.updated_hooks {
                messages.push(format!(
                    "removed kelpie codex hook entries from {}",
                    result.hooks_path.display()
                ));
            } else {
                messages.push(format!(
                    "no kelpie codex hook entries found in {}",
                    result.hooks_path.display()
                ));
            }
            messages.push(format!(
                "left codex config unchanged at {}",
                result.config_path.display()
            ));
            messages
        }
        crate::api::schema::IntegrationTarget::Copilot => {
            let result = uninstall_copilot()?;
            let mut messages = Vec::new();
            if result.removed_hook_file {
                messages.push(format!(
                    "removed copilot hook at {}",
                    result.hook_path.display()
                ));
            } else {
                messages.push(format!(
                    "no copilot hook found at {}",
                    result.hook_path.display()
                ));
            }
            if result.updated_settings {
                messages.push(format!(
                    "removed kelpie copilot hook entries from {}",
                    result.settings_path.display()
                ));
            } else {
                messages.push(format!(
                    "no kelpie copilot hook entries found in {}",
                    result.settings_path.display()
                ));
            }
            messages
        }
        crate::api::schema::IntegrationTarget::Opencode => {
            opencode_uninstall_messages(&uninstall_opencode()?)
        }
        crate::api::schema::IntegrationTarget::Hermes => {
            let result = uninstall_hermes()?;
            let mut messages = Vec::new();
            if result.removed_plugin_dir {
                messages.push(format!(
                    "removed hermes integration plugin at {}",
                    result.plugin_dir.display()
                ));
            } else {
                messages.push(format!(
                    "no hermes integration plugin found at {}",
                    result.plugin_dir.display()
                ));
            }
            if result.updated_config {
                messages.push(format!(
                    "disabled hermes plugin in {}",
                    result.config_path.display()
                ));
            } else {
                messages.push(format!(
                    "no hermes plugin entry found in {}",
                    result.config_path.display()
                ));
            }
            messages
        }
        crate::api::schema::IntegrationTarget::Qwen => {
            let result = uninstall_qwen()?;
            let mut messages = Vec::new();
            if result.removed_hook_file {
                messages.push(format!(
                    "removed qwen hook at {}",
                    result.hook_path.display()
                ));
            } else {
                messages.push(format!(
                    "no qwen hook found at {}",
                    result.hook_path.display()
                ));
            }
            if result.updated_settings {
                messages.push(format!(
                    "removed kelpie qwen hook entries from {}",
                    result.settings_path.display()
                ));
            } else {
                messages.push(format!(
                    "no kelpie qwen hook entries found in {}",
                    result.settings_path.display()
                ));
            }
            messages
        }
        crate::api::schema::IntegrationTarget::Cursor => {
            let result = uninstall_cursor()?;
            let mut messages = Vec::new();
            if result.removed_hook_file {
                messages.push(format!(
                    "removed cursor hook at {}",
                    result.hook_path.display()
                ));
            } else {
                messages.push(format!(
                    "no cursor hook found at {}",
                    result.hook_path.display()
                ));
            }
            if result.updated_hooks {
                messages.push(format!(
                    "removed kelpie cursor hook entries from {}",
                    result.hooks_path.display()
                ));
            } else {
                messages.push(format!(
                    "no kelpie cursor hook entries found in {}",
                    result.hooks_path.display()
                ));
            }
            messages
        }
        crate::api::schema::IntegrationTarget::AntigravityCli => {
            let result = uninstall_antigravity_cli()?;
            let mut messages = Vec::new();
            if result.removed_hook_file {
                messages.push(format!(
                    "removed antigravity-cli hook at {}",
                    result.hook_path.display()
                ));
            } else {
                messages.push(format!(
                    "no antigravity-cli hook found at {}",
                    result.hook_path.display()
                ));
            }
            if result.updated_hooks {
                messages.push(format!(
                    "removed kelpie antigravity-cli hook entries from {}",
                    result.hooks_path.display()
                ));
            } else {
                messages.push(format!(
                    "no kelpie antigravity-cli hook entries found in {}",
                    result.hooks_path.display()
                ));
            }
            messages
        }
        crate::api::schema::IntegrationTarget::Omp
        | crate::api::schema::IntegrationTarget::Devin
        | crate::api::schema::IntegrationTarget::Droid
        | crate::api::schema::IntegrationTarget::Kimi
        | crate::api::schema::IntegrationTarget::Kilo
        | crate::api::schema::IntegrationTarget::Qodercli
        | crate::api::schema::IntegrationTarget::Mastracode => {
            retired::uninstall(RetiredIntegration::Target(target))?
        }
        crate::api::schema::IntegrationTarget::Grok => {
            let result = uninstall_grok()?;
            let mut messages = Vec::new();
            if result.removed_hook_file {
                messages.push(format!(
                    "removed grok hook at {}",
                    result.hook_path.display()
                ));
            } else {
                messages.push(format!(
                    "no grok hook found at {}",
                    result.hook_path.display()
                ));
            }
            if result.removed_config_file {
                messages.push(format!(
                    "removed grok hook config at {}",
                    result.config_path.display()
                ));
            } else {
                messages.push(format!(
                    "no grok hook config found at {}",
                    result.config_path.display()
                ));
            }
            messages
        }
    };

    crate::logging::integration_action("uninstall", integration_target_label(target), "ok");
    Ok(messages)
}
