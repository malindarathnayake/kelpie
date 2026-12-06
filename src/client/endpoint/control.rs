use super::ClientEndpointId;

pub(crate) struct DecodedAgentViewProjection {
    pub(crate) boot_id: String,
    pub(crate) revision: u64,
    pub(crate) view: Result<Option<crate::api::schema::AgentViewSetParams>, ()>,
}

pub(crate) enum EndpointControlMessage {
    HealthPong,
    AgentViewProjection(DecodedAgentViewProjection),
    AgentCompletions(crate::protocol::endpoint::EndpointAgentCompletions),
    Snapshot(Box<crate::protocol::ClientShellSnapshot>),
    /// Fork: raw `host.facts` API response JSON for the host panel.
    HostFacts(String),
    /// Fork: owner-private account usage, already on the client clock.
    AccountUsage(Box<crate::protocol::account_usage::UsageDocument>),
    /// Fork: system meter figures, already on the client clock.
    SystemStats(Box<crate::protocol::system_stats::SystemStatsUpdate>),
    /// Fork: the owner-private public IP document.
    SystemIp(crate::protocol::system_stats::SystemIpDocument),
    /// Fork: "restart agents" plan or run progress.
    AgentRestart(Box<crate::protocol::agent_restart::PlanDocument>),
    Ignored,
}

pub(crate) fn decode_endpoint_control(
    kind: &str,
    data: &str,
) -> Result<EndpointControlMessage, String> {
    if kind == crate::protocol::endpoint::HEALTH_PONG_KIND {
        return Ok(EndpointControlMessage::HealthPong);
    }
    if kind == crate::protocol::endpoint::HOST_FACTS_RESPONSE_KIND {
        return Ok(EndpointControlMessage::HostFacts(data.to_owned()));
    }
    if kind == crate::protocol::endpoint::ACCOUNT_USAGE_UPDATE_KIND {
        return Ok(crate::protocol::account_usage::UsageDocument::decode(
            data,
            crate::supervisor::now_ms(),
        )
        .map(|document| EndpointControlMessage::AccountUsage(Box::new(document)))
        .unwrap_or(EndpointControlMessage::Ignored));
    }
    if kind == crate::protocol::endpoint::SYSTEM_STATS_UPDATE_KIND {
        return Ok(crate::protocol::system_stats::SystemStatsUpdate::decode(
            data,
            crate::supervisor::now_ms(),
        )
        .map(|update| EndpointControlMessage::SystemStats(Box::new(update)))
        .unwrap_or(EndpointControlMessage::Ignored));
    }
    if kind == crate::protocol::endpoint::SYSTEM_IP_UPDATE_KIND {
        return Ok(
            crate::protocol::system_stats::SystemIpDocument::decode(data)
                .map(EndpointControlMessage::SystemIp)
                .unwrap_or(EndpointControlMessage::Ignored),
        );
    }
    if kind == crate::protocol::agent_restart::PLAN_KIND {
        return Ok(serde_json::from_str(data)
            .map(|document| EndpointControlMessage::AgentRestart(Box::new(document)))
            .unwrap_or(EndpointControlMessage::Ignored));
    }
    if kind == crate::protocol::endpoint::AGENT_COMPLETIONS_KIND {
        return Ok(serde_json::from_str(data)
            .map(EndpointControlMessage::AgentCompletions)
            .unwrap_or(EndpointControlMessage::Ignored));
    }
    if kind == crate::protocol::endpoint::AGENT_VIEW_PROJECTION_KIND {
        let Ok(projection): Result<crate::protocol::endpoint::EndpointAgentViewProjection, _> =
            serde_json::from_str(data)
        else {
            return Ok(EndpointControlMessage::Ignored);
        };
        let view = match projection.view {
            Some(value) => serde_json::from_value(value)
                .map(Some)
                .map_err(|_| ())
                .and_then(|mut view| {
                    view.as_mut()
                        .map(crate::app::agent_view::validate_agent_view)
                        .transpose()
                        .map(|_| view)
                        .map_err(|_| ())
                }),
            None => Ok(None),
        };
        return Ok(EndpointControlMessage::AgentViewProjection(
            DecodedAgentViewProjection {
                boot_id: projection.boot_id,
                revision: projection.revision,
                view,
            },
        ));
    }
    if kind == crate::protocol::endpoint::ENDPOINT_SNAPSHOT_KIND {
        let mut snapshot = serde_json::from_str(data)
            .map_err(|error| format!("invalid endpoint snapshot: {error}"))?;
        crate::protocol::endpoint::normalize_snapshot_clock(
            &mut snapshot,
            crate::supervisor::now_ms(),
        );
        return Ok(EndpointControlMessage::Snapshot(Box::new(snapshot)));
    }
    if kind.starts_with("shell.snapshot.") {
        return Err(format!(
            "unsupported mandatory endpoint snapshot codec {kind:?}"
        ));
    }
    Ok(EndpointControlMessage::Ignored)
}

pub(crate) fn protocol_failure_is_fatal(endpoint_id: &ClientEndpointId) -> bool {
    endpoint_id.is_local()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::endpoint::ProfileId;

    #[test]
    fn unknown_optional_controls_are_ignored() {
        assert!(matches!(
            decode_endpoint_control("future.optional", "not json").unwrap(),
            EndpointControlMessage::Ignored
        ));
    }

    #[test]
    fn completion_guard_optional_control_round_trips_without_changing_snapshot_codec() {
        let projection = crate::protocol::endpoint::EndpointAgentCompletions {
            boot_id: "boot".into(),
            revision: 3,
            completions: [("pane".into(), 7)].into_iter().collect(),
        };
        let crate::protocol::ServerMessage::EndpointControl { kind, data } =
            crate::protocol::endpoint::agent_completions_message(&projection).unwrap()
        else {
            panic!("expected optional control");
        };
        let EndpointControlMessage::AgentCompletions(decoded) =
            decode_endpoint_control(&kind, &data).unwrap()
        else {
            panic!("expected completion projection");
        };
        assert_eq!(decoded, projection);
        assert!(matches!(
            decode_endpoint_control(&kind, "invalid").unwrap(),
            EndpointControlMessage::Ignored
        ));
    }

    #[test]
    fn agent_view_projection_decodes_and_validates_the_view() {
        let view = crate::api::schema::AgentViewSetParams {
            source: "example.views".into(),
            label: Some("focus".into()),
            filter: None,
            sort: Vec::new(),
        };
        let crate::protocol::ServerMessage::EndpointControl { kind, data } =
            crate::protocol::endpoint::agent_view_projection_message("boot", 4, Some(&view))
                .unwrap()
        else {
            panic!("projection control");
        };
        let EndpointControlMessage::AgentViewProjection(decoded) =
            decode_endpoint_control(&kind, &data).unwrap()
        else {
            panic!("decoded projection");
        };
        assert_eq!(decoded.boot_id, "boot");
        assert_eq!(decoded.revision, 4);
        assert_eq!(decoded.view, Ok(Some(view)));
    }

    #[test]
    fn unsupported_agent_view_payload_falls_back_without_rejecting_endpoint() {
        let projection = crate::protocol::endpoint::EndpointAgentViewProjection {
            boot_id: "boot".into(),
            revision: 5,
            view: Some(serde_json::json!({
                "source": "example.views",
                "filter": {"op": "future_filter"}
            })),
        };
        let decoded = decode_endpoint_control(
            crate::protocol::endpoint::AGENT_VIEW_PROJECTION_KIND,
            &serde_json::to_string(&projection).unwrap(),
        )
        .unwrap();
        let EndpointControlMessage::AgentViewProjection(decoded) = decoded else {
            panic!("decoded projection");
        };
        assert_eq!(decoded.view, Err(()));
    }

    #[test]
    fn malformed_agent_view_envelope_is_ignored() {
        assert!(matches!(
            decode_endpoint_control(
                crate::protocol::endpoint::AGENT_VIEW_PROJECTION_KIND,
                "not json"
            )
            .unwrap(),
            EndpointControlMessage::Ignored
        ));
    }

    #[test]
    fn system_feeds_decode_or_are_ignored() {
        let update = crate::protocol::system_stats::SystemStatsUpdate {
            revision: 3,
            ..Default::default()
        };
        let crate::protocol::ServerMessage::EndpointControl { kind, data } =
            update.update_message(1_000).unwrap()
        else {
            panic!("expected control");
        };
        let EndpointControlMessage::SystemStats(decoded) =
            decode_endpoint_control(&kind, &data).unwrap()
        else {
            panic!("expected system stats");
        };
        assert_eq!(decoded.revision, 3);
        assert!(matches!(
            decode_endpoint_control(&kind, "[1]").unwrap(),
            EndpointControlMessage::Ignored
        ));

        let document = crate::protocol::system_stats::SystemIpDocument {
            generation: 2,
            ip: Some("203.0.113.7".parse().unwrap()),
            checked_at_ms: None,
        };
        let crate::protocol::ServerMessage::EndpointControl { kind, data } =
            document.update_message().unwrap()
        else {
            panic!("expected control");
        };
        let EndpointControlMessage::SystemIp(decoded) =
            decode_endpoint_control(&kind, &data).unwrap()
        else {
            panic!("expected system ip");
        };
        assert_eq!(decoded, document);
        assert!(matches!(
            decode_endpoint_control(&kind, r#"{"ip":"example.com"}"#).unwrap(),
            EndpointControlMessage::Ignored
        ));
    }

    #[test]
    fn account_usage_wire_control_decodes_or_is_ignored() {
        let document = crate::protocol::account_usage::UsageDocument {
            revision: 7,
            server_now_ms: crate::supervisor::now_ms(),
            state: crate::protocol::account_usage::UsageState::Off,
            sources: Vec::new(),
        };
        let crate::protocol::ServerMessage::EndpointControl { kind, data } =
            document.update_message(document.server_now_ms).unwrap()
        else {
            panic!("expected optional control");
        };
        let EndpointControlMessage::AccountUsage(decoded) =
            decode_endpoint_control(&kind, &data).unwrap()
        else {
            panic!("expected account usage");
        };
        assert_eq!(decoded.revision, 7);
        for bad in ["not json", "[1]", "{}"] {
            assert!(matches!(
                decode_endpoint_control(&kind, bad).unwrap(),
                EndpointControlMessage::Ignored
            ));
        }
    }

    #[test]
    fn unknown_snapshot_codecs_are_rejected() {
        assert_eq!(
            decode_endpoint_control("shell.snapshot.v2", "{}")
                .err()
                .as_deref(),
            Some("unsupported mandatory endpoint snapshot codec \"shell.snapshot.v2\"")
        );
    }

    #[test]
    fn only_local_protocol_failures_end_the_client() {
        let remote =
            ClientEndpointId::Ssh(ProfileId::parse("0123456789abcdef0123456789abcdef").unwrap());
        assert!(protocol_failure_is_fatal(&ClientEndpointId::Local));
        assert!(!protocol_failure_is_fatal(&remote));
    }
}
