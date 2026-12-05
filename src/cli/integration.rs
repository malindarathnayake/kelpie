use crate::api::schema::IntegrationTarget;

pub(super) fn run_integration_command(args: &[String]) -> std::io::Result<i32> {
    let Some(subcommand) = args.first().map(|arg| arg.as_str()) else {
        print_integration_help();
        return Ok(2);
    };

    match subcommand {
        "install" => integration_install(&args[1..]),
        "uninstall" => integration_uninstall(&args[1..]),
        "status" => integration_status(&args[1..]),
        "help" | "--help" | "-h" => {
            print_integration_help();
            Ok(0)
        }
        _ => {
            print_integration_help();
            Ok(2)
        }
    }
}

fn integration_status(args: &[String]) -> std::io::Result<i32> {
    let outdated_only = match args {
        [] => false,
        [flag] if flag == "--outdated-only" => true,
        _ => {
            eprintln!("usage: kelpie integration status [--outdated-only]");
            return Ok(2);
        }
    };

    if outdated_only {
        crate::integration::print_outdated_update_notice();
        return Ok(0);
    }

    for status in crate::integration::installed_integration_statuses() {
        let target = crate::integration::integration_target_label(status.target);
        let state = describe_integration_state(
            status.state,
            status.installed_version,
            status.expected_version,
        );
        println!("{target}: {state} ({})", status.path.display());
    }

    for status in crate::integration::installed_retired_integrations() {
        println!("{}", describe_retired_integration(&status));
    }

    Ok(0)
}

fn describe_retired_integration(status: &crate::integration::RetiredIntegrationStatus) -> String {
    let version = match status.installed_version {
        Some(version) => format!("v{version}"),
        None => "legacy".to_string(),
    };
    format!(
        "{label}: retired (installed {version}, {}) — run kelpie integration uninstall {label}",
        status.path.display(),
        label = status.label,
    )
}

fn describe_integration_state(
    state: crate::integration::IntegrationStatusKind,
    installed_version: Option<u32>,
    expected_version: u32,
) -> String {
    let version = match installed_version {
        Some(version) => format!("v{version}"),
        None => "legacy".to_string(),
    };
    match state {
        crate::integration::IntegrationStatusKind::NotInstalled => "not installed".to_string(),
        crate::integration::IntegrationStatusKind::Current => format!("current ({version})"),
        crate::integration::IntegrationStatusKind::Outdated
            if installed_version.is_some_and(|installed| installed >= expected_version) =>
        {
            format!("needs repair ({version})")
        }
        crate::integration::IntegrationStatusKind::Outdated => {
            format!("outdated ({version} < v{expected_version})")
        }
    }
}

fn integration_install(args: &[String]) -> std::io::Result<i32> {
    let Some(target) = parse_integration_target(args, "install")? else {
        return Ok(2);
    };

    let installed = match target {
        IntegrationCommandTarget::Builtin(target) => crate::integration::install_target(target),
        IntegrationCommandTarget::Letta => Err(crate::integration::retired_install_error(
            crate::integration::RETIRED_LETTA_LABEL,
        )),
    };
    match installed {
        Ok(messages) => {
            print_integration_messages(messages);
            Ok(0)
        }
        Err(err) => {
            eprintln!("{err}");
            Ok(1)
        }
    }
}

fn integration_uninstall(args: &[String]) -> std::io::Result<i32> {
    let Some(target) = parse_integration_target(args, "uninstall")? else {
        return Ok(2);
    };

    let removed = match target {
        IntegrationCommandTarget::Builtin(target) => crate::integration::uninstall_target(target),
        IntegrationCommandTarget::Letta => crate::integration::uninstall_retired_letta(),
    };
    match removed {
        Ok(messages) => {
            print_integration_messages(messages);
            Ok(0)
        }
        Err(err) => {
            eprintln!("{err}");
            Ok(1)
        }
    }
}

fn print_integration_messages(messages: Vec<String>) {
    for message in messages {
        println!("{message}");
    }
}

/// Integration target accepted by the CLI. Letta was never part of the frozen
/// client endpoint `IntegrationTarget` enum; it was retired in 0.3.5 and is
/// accepted by name only so that an earlier install can be removed.
#[derive(Debug)]
enum IntegrationCommandTarget {
    Builtin(IntegrationTarget),
    Letta,
}

fn supported_target_labels() -> Vec<&'static str> {
    IntegrationTarget::SUPPORTED
        .into_iter()
        .map(crate::integration::integration_target_label)
        .collect()
}

/// Targets an earlier release could install; `uninstall` accepts these too.
fn retired_target_labels() -> Vec<&'static str> {
    IntegrationTarget::RETIRED
        .into_iter()
        .map(crate::integration::integration_target_label)
        .chain([crate::integration::RETIRED_LETTA_LABEL])
        .collect()
}

fn integration_usage(action: &str) -> String {
    let mut labels = supported_target_labels();
    if action == "uninstall" {
        labels.extend(retired_target_labels());
    }
    format!("usage: kelpie integration {action} <{}>", labels.join("|"))
}

fn parse_integration_target(
    args: &[String],
    action: &str,
) -> std::io::Result<Option<IntegrationCommandTarget>> {
    let [target] = args else {
        eprintln!("{}", integration_usage(action));
        return Ok(None);
    };
    let target = target.as_str();

    // A retired label is accepted for install too, so that install reports
    // that the integration is no longer supported instead of "unknown".
    let parsed = match target {
        "antigravity_cli" | "agy" => {
            IntegrationCommandTarget::Builtin(IntegrationTarget::AntigravityCli)
        }
        label if label == crate::integration::RETIRED_LETTA_LABEL => {
            IntegrationCommandTarget::Letta
        }
        label => match IntegrationTarget::ALL
            .into_iter()
            .find(|target| crate::integration::integration_target_label(*target) == label)
        {
            Some(target) => IntegrationCommandTarget::Builtin(target),
            None => {
                eprintln!("unknown integration target: {target}");
                eprintln!(
                    "currently supported: {}",
                    supported_target_labels().join(", ")
                );
                return Ok(None);
            }
        },
    };

    Ok(Some(parsed))
}

fn print_integration_help() {
    eprintln!("kelpie integration commands:");
    for label in supported_target_labels() {
        eprintln!("  kelpie integration install {label}");
    }
    for label in supported_target_labels() {
        eprintln!("  kelpie integration uninstall {label}");
    }
    eprintln!("  kelpie integration status [--outdated-only]");
    eprintln!(
        "  retired in 0.3.5, uninstall only: {}",
        retired_target_labels().join(", ")
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antigravity_cli_target_accepts_agent_label_alias() {
        for name in ["antigravity-cli", "antigravity_cli", "agy"] {
            let parsed = parse_integration_target(&[name.to_string()], "install").unwrap();
            assert!(
                matches!(
                    parsed,
                    Some(IntegrationCommandTarget::Builtin(
                        IntegrationTarget::AntigravityCli
                    ))
                ),
                "{name}"
            );
        }
        assert!(
            parse_integration_target(&["antigravity".to_string()], "install")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn retired_targets_parse_so_install_can_refuse_them() {
        for name in [
            "omp",
            "devin",
            "droid",
            "kimi",
            "kilo",
            "qodercli",
            "mastracode",
        ] {
            let parsed = parse_integration_target(&[name.to_string()], "install")
                .unwrap()
                .unwrap_or_else(|| panic!("{name}"));
            let IntegrationCommandTarget::Builtin(target) = parsed else {
                panic!("{name}: {parsed:?}");
            };
            assert!(target.is_retired(), "{name}");
        }
        assert!(matches!(
            parse_integration_target(&["letta".to_string()], "uninstall").unwrap(),
            Some(IntegrationCommandTarget::Letta)
        ));
        assert!(parse_integration_target(&["maki".to_string()], "uninstall")
            .unwrap()
            .is_none());
    }

    #[test]
    fn install_of_retired_letta_fails_with_the_retired_message() {
        assert_eq!(
            integration_install(&["letta".to_string()]).unwrap(),
            1,
            "install letta must exit 1"
        );
    }

    #[test]
    fn status_line_for_a_retired_install_names_the_uninstall_command() {
        let status = crate::integration::RetiredIntegrationStatus {
            label: "droid",
            path: std::path::PathBuf::from("hooks/kelpie-agent-state.sh"),
            installed_version: Some(5),
        };
        assert_eq!(
            describe_retired_integration(&status),
            format!(
                "droid: retired (installed v5, {}) — run kelpie integration uninstall droid",
                status.path.display()
            )
        );
    }

    #[test]
    fn usage_lists_retired_targets_for_uninstall_only() {
        assert!(!integration_usage("install").contains("droid"));
        assert!(integration_usage("uninstall").contains("droid"));
        assert!(integration_usage("uninstall").contains("letta"));
        assert!(integration_usage("install").contains("antigravity-cli"));
    }
}
