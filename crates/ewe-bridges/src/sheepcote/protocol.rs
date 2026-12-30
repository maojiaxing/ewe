//! 直接复用 `sheepcote-proto` 线协议契约，仅提供向 `ewe-core` 后端无关领域模型的薄投影。

use ewe_core::bridge::{AgentTurnState, DomainEvent, TerminalStatus, TurnControlDecision};
pub use sheepcote_proto::frame::{Frame, FrameKind};
pub use sheepcote_proto::methods::{
    AgentTurnClientFrame, EventCursor, EventEnvelope, EventPayload, EventScope, FeatureFlag,
    HelloParams, HelloResult,
};
pub use sheepcote_proto::rpc::RpcError;

fn map_terminal_status(st: sheepcote_proto::methods::TerminalStatus) -> TerminalStatus {
    match st {
        sheepcote_proto::methods::TerminalStatus::Idle => TerminalStatus::Idle,
        sheepcote_proto::methods::TerminalStatus::Working => TerminalStatus::Working,
        sheepcote_proto::methods::TerminalStatus::Done => TerminalStatus::Done,
        sheepcote_proto::methods::TerminalStatus::Blocked => TerminalStatus::Blocked,
        sheepcote_proto::methods::TerminalStatus::Error => TerminalStatus::Error,
    }
}

fn map_turn_state(st: sheepcote_proto::methods::AgentTurnState) -> AgentTurnState {
    match st {
        sheepcote_proto::methods::AgentTurnState::Running => AgentTurnState::Running,
        sheepcote_proto::methods::AgentTurnState::WaitingPermission => {
            AgentTurnState::WaitingPermission
        }
        sheepcote_proto::methods::AgentTurnState::Completed => AgentTurnState::Completed,
        sheepcote_proto::methods::AgentTurnState::Cancelled => AgentTurnState::Cancelled,
        sheepcote_proto::methods::AgentTurnState::Failed => AgentTurnState::Failed,
    }
}

/// 将 `ewe-core` 通用审批/取消决策转换为 Sheepcote 上行帧结构。
pub fn turn_decision_to_client_frame(decision: TurnControlDecision) -> AgentTurnClientFrame {
    match decision {
        TurnControlDecision::PermissionResponse {
            request_id,
            allow,
            option_id,
            remember,
        } => AgentTurnClientFrame::PermissionResponse {
            request_id,
            allow: Some(allow),
            option_id,
            remember,
        },
        TurnControlDecision::Cancel { reason } => AgentTurnClientFrame::Cancel { reason },
        TurnControlDecision::CancelSubagent { session_id, reason } => {
            AgentTurnClientFrame::CancelSubagent { session_id, reason }
        }
    }
}

/// 将 Sheepcote `EventEnvelope` 投影为 `ewe-core` 后端无关的 `DomainEvent`。
pub fn event_envelope_to_domain_event(env: EventEnvelope) -> DomainEvent {
    match env.payload {
        EventPayload::TerminalStatusChanged {
            machine_id,
            terminal_id,
            status,
            turn,
        } => DomainEvent::TerminalStatusChanged {
            machine_id,
            terminal_id,
            status: map_terminal_status(status),
            turn,
        },
        EventPayload::TerminalExited {
            machine_id,
            terminal_id,
            exit_code,
            signal,
        } => DomainEvent::TerminalExited {
            machine_id,
            terminal_id,
            exit_code,
            signal,
        },
        EventPayload::AgentSessionChanged {
            machine_id,
            session_id,
            profile_id,
            parent_session_id,
            parent_tool_call_id,
            role_label,
            state,
            ..
        } => DomainEvent::AgentSessionChanged {
            machine_id,
            session_id,
            profile_id,
            parent_session_id,
            parent_tool_call_id,
            role_label,
            state: match state {
                sheepcote_proto::methods::AgentSessionState::Active => "active".into(),
                sheepcote_proto::methods::AgentSessionState::Closed => "closed".into(),
            },
        },
        EventPayload::AgentTurnStateChanged {
            session_id,
            turn_id,
            state,
            parent_session_id,
            ..
        } => DomainEvent::AgentTurnUpdated {
            conversation_id: session_id,
            turn_id,
            state: map_turn_state(state),
            parent_session_id,
            delta: None,
        },
        EventPayload::AgentProfilesChanged {
            machine_id,
            profiles,
        } => DomainEvent::AgentProfilesChanged {
            machine_id,
            profiles: serde_json::to_value(profiles).unwrap_or(serde_json::Value::Null),
        },
        EventPayload::StoreUpdated {
            namespace,
            key,
            version,
            sha256,
        } => DomainEvent::StoreUpdated {
            key: format!("{namespace}/{key}"),
            extra: serde_json::json!({ "version": version, "sha256": sha256 }),
        },
        other => DomainEvent::Raw {
            source: "sheepcote".into(),
            payload: serde_json::to_value(other).unwrap_or(serde_json::Value::Null),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_cancel_subagent_decision_to_wire_frame() {
        let frame = turn_decision_to_client_frame(TurnControlDecision::CancelSubagent {
            session_id: "sub_42".into(),
            reason: Some("stop_child".into()),
        });
        assert_eq!(
            frame,
            AgentTurnClientFrame::CancelSubagent {
                session_id: "sub_42".into(),
                reason: Some("stop_child".into()),
            }
        );
    }
}
