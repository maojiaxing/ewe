//! Turn Execution v1 wire contract. No transport or fallback to legacy turn methods.

use ewe_core::turn_scheduler::Resource;
use serde::{Deserialize, Serialize};
pub use sheepcote_proto::methods::{
    AgentAccessLevel, AgentPromptBlock, ApprovalMode, McpServerSpec,
};
use sheepcote_proto::rpc::{JSONRPC_VERSION, RpcId, RpcRequest, RpcResponse};

pub mod control;
#[cfg(test)]
pub(crate) mod fake;
pub mod runtime;
pub mod scheduler;
#[cfg(test)]
mod vectors;

pub const PROTOCOL: &str = "turn_execution_v1";
const REQUIRED: [&str; 6] = [
    "control",
    "durable_receipts",
    "cancel_by_start",
    "release_evidence",
    "replay",
    "managed_session",
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub protocol: String,
    pub machine_id: String,
    pub worker_store_id: String,
    pub features: Vec<String>,
    pub lease_ms: u64,
    pub window_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub machine_id: String,
    pub worker_store_id: String,
    pub domain_id: String,
    pub runtime_id: String,
    pub control_generation: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub session_id: String,
    pub binding_generation: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params")]
pub enum Request {
    #[serde(rename = "agent.exec.session_open")]
    Open(Open),
    #[serde(rename = "agent.exec.session_close")]
    Close(Close),
    #[serde(rename = "agent.exec.ack")]
    Ack(Ack),
    #[serde(rename = "agent.exec.start")]
    Start(Start),
    #[serde(rename = "agent.exec.cancel")]
    Cancel(Cancel),
    #[serde(rename = "agent.exec.permission_reply")]
    PermissionReply(PermissionReply),
    #[serde(rename = "agent.exec.get_operation")]
    GetOperation(GetOperation),
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Close {
    pub scope: Scope,
    pub window_id: String,
    pub operation_id: String,
    pub binding: Binding,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ack {
    pub scope: Scope,
    pub window_id: String,
    pub operation_id: String,
    pub target_operation_id: String,
}

// Do not derive Debug: MCP configuration and prompt bodies must not enter logs.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Open {
    pub scope: Scope,
    pub window_id: String,
    pub operation_id: String,
    pub profile_id: String,
    pub cwd: String,
    pub extra_dirs: Vec<String>,
    pub access: AgentAccessLevel,
    pub mcp_servers: Vec<sheepcote_proto::methods::McpServerSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Start {
    pub scope: Scope,
    pub window_id: String,
    pub operation_id: String,
    pub binding: Binding,
    pub prompt: Vec<AgentPromptBlock>,
    pub access: AgentAccessLevel,
    pub approval_mode: ApprovalMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cancel {
    pub scope: Scope,
    pub window_id: String,
    pub operation_id: String,
    pub target_start_id: String,
    pub reason: CancelReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binding: Option<Binding>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionReply {
    pub scope: Scope,
    pub window_id: String,
    pub operation_id: String,
    pub start_id: String,
    pub turn_id: String,
    pub permission_id: String,
    pub permission_revision: String,
    pub decision: PermissionDecision,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDisposition {
    Allowed,
    Denied,
}

impl From<PermissionDisposition> for PermissionDecision {
    fn from(value: PermissionDisposition) -> Self {
        match value {
            PermissionDisposition::Allowed => Self::Allow,
            PermissionDisposition::Denied => Self::Deny,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetOperation {
    pub scope: Scope,
    pub operation_id: String,
}

pub use sheepcote_proto::methods::ExecCancelReason as CancelReason;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub operation_id: String,
    #[serde(flatten)]
    pub status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution: Option<Execution>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "value", rename_all = "snake_case")]
pub enum Status {
    Accepted(Accepted),
    Committed(Committed),
    Rejected(Details),
    Prevented {
        start_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<CancelReason>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Accepted {
    pub start_id: String,
    pub binding: Binding,
    pub turn_id: String,
    pub effective_access: AgentAccessLevel,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Committed {
    Closed {
        closed: bool,
    },
    Acknowledged {
        acknowledged: bool,
    },
    Opened {
        binding: Binding,
        effective_profile_id: String,
        effective_cwd: String,
        effective_access: AgentAccessLevel,
        healthy: bool,
    },
    Permission {
        permission_id: String,
        disposition: PermissionDisposition,
    },
    Cancelled {
        target_start_id: String,
        disposition: Disposition,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<CancelReason>,
    },
}

pub use ewe_core::turn_scheduler::CancelDisposition as Disposition;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Execution {
    pub start_id: String,
    pub binding: Binding,
    pub turn_id: String,
    pub phase: Phase,
    pub cancel_requested: bool,
    pub released: bool,
    pub effects: Effects,
    pub last_seq: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancel_reason: Option<CancelReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_ack: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

pub use sheepcote_proto::methods::{ExecPhase as Phase, ExecUsage as Usage};

pub use ewe_core::turn_scheduler::{Effects, PermissionDecision, StopReason};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Details {
    pub reason: Reason,
    pub outcome: Outcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_start_id: Option<String>,
    // A hint from RpcError.data, never evidence from the receipt body.
    #[serde(skip)]
    pub retry_after_ms: Option<u64>,
}

impl Details {
    fn rejects_start(&self, start: &str) -> bool {
        self.outcome == Outcome::NotStarted
            && self.operation_id.as_deref() == Some(start)
            && self.target_start_id.is_none()
    }

    fn resource(&self) -> Option<Resource> {
        match self.reason {
            Reason::SessionBusy => Some(Resource::SessionBusy),
            Reason::WorkspaceBusy => Some(Resource::WorkspaceBusy),
            Reason::Capacity => Some(Resource::Capacity),
            _ => None,
        }
    }
}

pub use sheepcote_proto::rpc::{ExecErrorReason as Reason, ExecOutcome as Outcome};

// Keep the scheduler's String fields; enforce SC0's UUID and counter formats on the wire.
fn valid_id(id: &str) -> bool {
    ewe_core::turn_scheduler::Uuid::parse_str(id)
        .is_ok_and(|uuid| ewe_core::turn_scheduler::valid_id(uuid) && uuid.to_string() == id)
}

fn counter(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

impl Binding {
    fn valid(&self) -> bool {
        valid_id(&self.session_id) && counter(&self.binding_generation)
    }
}

impl Request {
    fn valid_ids(&self) -> bool {
        let scope = self.scope();
        valid_id(&scope.worker_store_id)
            && valid_id(&scope.domain_id)
            && valid_id(&scope.runtime_id)
            && counter(&scope.control_generation)
            && valid_id(self.operation_id())
            && match self {
                Self::Open(x) => {
                    valid_id(&x.window_id)
                        && !x.profile_id.trim().is_empty()
                        && !x.cwd.trim().is_empty()
                }
                Self::Close(x) => valid_id(&x.window_id) && x.binding.valid(),
                Self::Ack(x) => {
                    valid_id(&x.window_id)
                        && valid_id(&x.target_operation_id)
                        && x.operation_id != x.target_operation_id
                }
                Self::Start(x) => valid_id(&x.window_id) && x.binding.valid(),
                Self::Cancel(x) => {
                    valid_id(&x.window_id)
                        && valid_id(&x.target_start_id)
                        && x.operation_id != x.target_start_id
                        && x.binding.as_ref().is_none_or(Binding::valid)
                }
                Self::PermissionReply(x) => {
                    valid_id(&x.window_id)
                        && valid_id(&x.start_id)
                        && valid_id(&x.turn_id)
                        && valid_id(&x.permission_id)
                        && counter(&x.permission_revision)
                        && x.operation_id != x.start_id
                }
                Self::GetOperation(_) => true,
            }
    }
    pub fn operation_id(&self) -> &str {
        match self {
            Self::Open(x) => &x.operation_id,
            Self::Close(x) => &x.operation_id,
            Self::Ack(x) => &x.operation_id,
            Self::Start(x) => &x.operation_id,
            Self::Cancel(x) => &x.operation_id,
            Self::PermissionReply(x) => &x.operation_id,
            Self::GetOperation(x) => &x.operation_id,
        }
    }

    pub fn scope(&self) -> &Scope {
        match self {
            Self::Open(x) => &x.scope,
            Self::Close(x) => &x.scope,
            Self::Ack(x) => &x.scope,
            Self::Start(x) => &x.scope,
            Self::Cancel(x) => &x.scope,
            Self::PermissionReply(x) => &x.scope,
            Self::GetOperation(x) => &x.scope,
        }
    }

    fn details(&self, reason: Reason, outcome: Outcome) -> Details {
        Details {
            reason,
            outcome,
            operation_id: Some(self.operation_id().to_owned()),
            target_start_id: match self {
                Self::Cancel(x) => Some(x.target_start_id.clone()),
                Self::PermissionReply(x) => Some(x.start_id.clone()),
                _ => None,
            },
            retry_after_ms: None,
        }
    }

    pub fn encode(&self, id: RpcId, caps: &Capabilities) -> Result<RpcRequest, Reason> {
        let (method, params) = self.rpc_parts(caps)?;
        Ok(RpcRequest::new(id, method, params))
    }

    fn rpc_parts(&self, caps: &Capabilities) -> Result<(String, serde_json::Value), Reason> {
        if !self.valid_ids() {
            return Err(Reason::InvalidSpec);
        }
        if self.scope().machine_id != caps.machine_id
            || self.scope().worker_store_id != caps.worker_store_id
        {
            return Err(Reason::StoreMismatch);
        }
        if caps.protocol != PROTOCOL {
            return Err(Reason::Unsupported);
        }
        // Loss of a Start capability must not block reconciliation or targeted Stop.
        match self {
            Self::Start(start) => caps.check_start(start)?,
            Self::PermissionReply(_) => {
                // The scheduler checks the exact Start grant before claiming a reply.
                caps.check_access(AgentAccessLevel::ReadOnly, ApprovalMode::Interactive)
                    .or_else(|_| {
                        caps.check_access(AgentAccessLevel::Workspace, ApprovalMode::Interactive)
                    })?
            }
            Self::Open(open) => caps.check_access(open.access, ApprovalMode::Policy)?,
            _ => (),
        }
        let mut wire = serde_json::to_value(self).map_err(|_| Reason::InvalidSpec)?;
        let method = wire["method"]
            .as_str()
            .ok_or(Reason::InvalidSpec)?
            .to_owned();
        Ok((method, wire["params"].take()))
    }

    /// Missing, malformed or misdirected evidence can never prove non-execution.
    pub fn decode_response(&self, id: &RpcId, response: &RpcResponse) -> Result<Receipt, Details> {
        if response.id.as_ref() != Some(id) {
            return Err(self.details(Reason::ExecutionUnknown, Outcome::Unknown));
        }
        self.decode_correlated(response)
    }

    /// Use the exact authenticated session that granted control. SessionHandle
    /// allocates and correlates the transport ID; never fall back to another route.
    async fn call(
        &self,
        session: &sheepcote_runtime::SessionHandle,
        caps: &Capabilities,
        timeout: std::time::Duration,
    ) -> Result<Receipt, Details> {
        let (method, params) = self
            .rpc_parts(caps)
            .map_err(|reason| self.details(reason, Outcome::Unknown))?;
        let response = super::client::call_rpc_with_timeout(session, &method, params, timeout)
            .await
            .map_err(|_| self.details(Reason::ExecutionUnknown, Outcome::Unknown))?;
        self.decode_correlated(&response)
    }

    fn decode_correlated(&self, response: &RpcResponse) -> Result<Receipt, Details> {
        let unknown = || self.details(Reason::ExecutionUnknown, Outcome::Unknown);
        if response.jsonrpc != JSONRPC_VERSION || response.id.is_none() {
            return Err(unknown());
        }
        let value = match (&response.result, &response.error) {
            (Some(value), None) => value,
            (None, Some(error)) => {
                let data = error.data.as_ref().ok_or_else(unknown)?;
                let mut details = data
                    .details
                    .as_ref()
                    .and_then(|value| serde_json::from_value::<Details>(value.clone()).ok())
                    .filter(|details| self.matches_details(details))
                    .ok_or_else(unknown)?;
                if data.retryable
                    && matches!(self, Self::Start(_))
                    && details.rejects_start(self.operation_id())
                    && details.resource().is_some()
                {
                    details.retry_after_ms = data.retry_after_ms.filter(|ms| *ms > 0);
                }
                return Err(details);
            }
            _ => return Err(unknown()),
        };
        let receipt: Receipt = serde_json::from_value(value.clone()).map_err(|_| unknown())?;
        if receipt.operation_id != self.operation_id() || !self.matches_receipt(&receipt) {
            return Err(unknown());
        }
        Ok(receipt)
    }

    fn matches_details(&self, details: &Details) -> bool {
        if matches!(self, Self::Start(_))
            && details.outcome == Outcome::NotStarted
            && !details.rejects_start(self.operation_id())
        {
            return false;
        }
        if details
            .operation_id
            .as_deref()
            .is_some_and(|id| id != self.operation_id())
        {
            return false;
        }
        if details
            .target_start_id
            .as_deref()
            .is_some_and(|id| !valid_id(id))
        {
            return false;
        }
        if let Some(target) = &details.target_start_id {
            match self {
                Self::Cancel(x) if target != &x.target_start_id => return false,
                Self::PermissionReply(x) if target != &x.start_id => return false,
                _ => (),
            }
        }
        details.outcome == Outcome::Unknown
            || matches!(
                details.reason,
                Reason::SessionBusy
                    | Reason::WorkspaceBusy
                    | Reason::Capacity
                    | Reason::StartPrevented
                    | Reason::InvalidSpec
                    | Reason::AccessDenied
                    | Reason::Unsupported
                    | Reason::BindingConflict
                    | Reason::PermissionStale
            )
    }

    fn matches_receipt(&self, receipt: &Receipt) -> bool {
        if let Status::Accepted(start) = &receipt.status
            && (!valid_id(&start.turn_id) || !start.binding.valid())
        {
            return false;
        }
        if let Some(execution) = &receipt.execution {
            let (Self::GetOperation(_), Status::Accepted(start)) = (self, &receipt.status) else {
                return false;
            };
            if execution.start_id != start.start_id
                || execution.turn_id != start.turn_id
                || execution.binding != start.binding
                || !counter(&execution.last_seq)
            {
                return false;
            }
        }
        match (self, &receipt.status) {
            (Self::Start(x), Status::Accepted(a)) => {
                a.start_id == x.operation_id
                    && a.binding == x.binding
                    && a.effective_access == x.access
            }
            (Self::Start(_), Status::Rejected(details)) => {
                details.outcome == Outcome::NotStarted && self.matches_details(details)
            }
            (
                Self::Close(_) | Self::GetOperation(_),
                Status::Committed(Committed::Closed { closed: true }),
            )
            | (
                Self::Ack(_) | Self::GetOperation(_),
                Status::Committed(Committed::Acknowledged { acknowledged: true }),
            ) => true,
            (Self::Open(_), Status::Committed(Committed::Opened { binding, .. })) => {
                binding.valid()
            }
            (
                Self::Cancel(x),
                Status::Committed(Committed::Cancelled {
                    target_start_id,
                    reason,
                    ..
                }),
            ) => target_start_id == &x.target_start_id && reason.is_none_or(|r| r == x.reason),
            (
                Self::PermissionReply(x),
                Status::Committed(Committed::Permission {
                    permission_id,
                    disposition,
                }),
            ) => permission_id == &x.permission_id && x.decision == (*disposition).into(),
            (
                Self::GetOperation(_),
                Status::Committed(Committed::Permission { permission_id, .. }),
            ) => valid_id(permission_id),
            (Self::GetOperation(x), Status::Accepted(a)) => a.start_id == x.operation_id,
            (Self::GetOperation(x), Status::Prevented { start_id, .. }) => {
                start_id == &x.operation_id
            }
            (Self::GetOperation(_), Status::Rejected(details)) => self.matches_details(details),
            (
                Self::GetOperation(_),
                Status::Committed(Committed::Cancelled {
                    target_start_id, ..
                }),
            ) => valid_id(target_start_id),
            (Self::GetOperation(_), Status::Committed(Committed::Opened { binding, .. })) => {
                binding.valid()
            }
            _ => false,
        }
    }
}

impl Capabilities {
    /// Capability discovery is read-only and never grants execution authority.
    pub async fn discover(
        session: &sheepcote_runtime::SessionHandle,
        machine_id: &str,
        profile_id: &str,
        timeout: std::time::Duration,
    ) -> Result<Self, Reason> {
        let response = super::client::call_rpc_with_timeout(
            session,
            "agent.exec.capabilities",
            serde_json::json!({"machine_id": machine_id, "profile_id": profile_id}),
            timeout,
        )
        .await
        .map_err(|_| Reason::ExecutionUnknown)?;
        Self::from_response(machine_id, response)
    }

    fn from_response(machine_id: &str, response: RpcResponse) -> Result<Self, Reason> {
        let caps: Self = control::decode_control_response(response)?;
        if caps.machine_id != machine_id || !valid_id(&caps.worker_store_id) {
            return Err(Reason::StoreMismatch);
        }
        if caps.protocol != PROTOCOL || caps.window_ms == 0 || caps.window_ms > caps.lease_ms {
            return Err(Reason::Unsupported);
        }
        Ok(caps)
    }

    pub fn check_start(&self, start: &Start) -> Result<(), Reason> {
        if self.machine_id != start.scope.machine_id
            || self.worker_store_id != start.scope.worker_store_id
        {
            return Err(Reason::StoreMismatch);
        }
        self.check_access(start.access, start.approval_mode)?;
        let has = |feature: &str| self.features.iter().any(|f| f == feature);
        if (start.model.is_some() && !has("in_place_model"))
            || (start.effort.is_some() && !has("in_place_effort"))
        {
            return Err(Reason::Unsupported);
        }
        Ok(())
    }

    fn check_access(&self, level: AgentAccessLevel, approval: ApprovalMode) -> Result<(), Reason> {
        let has = |feature: &str| self.features.iter().any(|f| f == feature);
        let access = match level {
            AgentAccessLevel::ReadOnly => "enforced_read_only",
            AgentAccessLevel::Workspace => "workspace_exclusion",
            AgentAccessLevel::Full => return Err(Reason::Unsupported),
        };
        if self.protocol != PROTOCOL
            || !REQUIRED.into_iter().all(has)
            || !has(access)
            || (approval != ApprovalMode::Policy && !has("scoped_approval"))
        {
            return Err(Reason::Unsupported);
        }
        Ok(())
    }
}
