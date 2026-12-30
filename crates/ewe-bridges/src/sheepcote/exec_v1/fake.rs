//! Deterministic single-session Worker. Only the harness crosses the Prompt/exit barriers.

use super::*;
use ewe_core::turn_scheduler::{PermissionRequest, unix_ms};
use serde_json::{Value, json};
use std::collections::HashMap;

pub struct FakeWorker {
    pub scope: Scope,
    pub window_id: String,
    pub binding: Binding,
    pub capabilities: Capabilities,
    pub prompt_texts: Vec<String>,
    pub active: Option<String>,
    pub reject_start: Option<Reason>,
    pub pending: Vec<PermissionRequest>,
    records: HashMap<String, (Option<Request>, Receipt)>,
    turns: u64,
}

impl FakeWorker {
    pub fn new(scope: Scope, window_id: String, binding: Binding) -> Self {
        let capabilities = Capabilities {
            protocol: PROTOCOL.into(),
            machine_id: scope.machine_id.clone(),
            worker_store_id: scope.worker_store_id.clone(),
            features: REQUIRED
                .into_iter()
                .chain([
                    "workspace_exclusion",
                    "enforced_read_only",
                    "scoped_approval",
                ])
                .map(String::from)
                .collect(),
            lease_ms: 30_000,
            window_ms: 30_000,
        };
        Self {
            scope,
            window_id,
            binding,
            capabilities,
            prompt_texts: Vec::new(),
            active: None,
            reject_start: None,
            pending: Vec::new(),
            records: HashMap::new(),
            turns: 0,
        }
    }

    pub fn call(&mut self, request: Request) -> Result<Receipt, Details> {
        let unknown = |reason| request.details(reason, Outcome::Unknown);
        let scope = request.scope();
        if scope.worker_store_id != self.scope.worker_store_id
            || scope.machine_id != self.scope.machine_id
        {
            return Err(unknown(Reason::StoreMismatch));
        }
        if scope != &self.scope {
            return Err(unknown(Reason::StaleControl));
        }
        let id = request.operation_id();
        let window = match &request {
            Request::Open(x) => &x.window_id,
            Request::Close(x) => &x.window_id,
            Request::Ack(x) => &x.window_id,
            Request::Start(x) => &x.window_id,
            Request::Cancel(x) => &x.window_id,
            Request::PermissionReply(x) => &x.window_id,
            Request::GetOperation(_) => {
                return self
                    .records
                    .get(id)
                    .map(|(_, r)| r.clone())
                    .ok_or_else(|| unknown(Reason::NotFound));
            }
        };
        if window != &self.window_id {
            return Err(unknown(Reason::WindowExpired));
        }
        if let Some((original, receipt)) = self.records.get(id) {
            if original.is_none() && matches!(request, Request::Start(_)) {
                return Err(request.details(Reason::StartPrevented, Outcome::NotStarted));
            }
            if original.as_ref() != Some(&request) {
                return Err(unknown(Reason::OperationConflict));
            }
            return Self::write_result(receipt);
        }

        let receipt = match &request {
            Request::Open(open) => Ok(Receipt {
                operation_id: open.operation_id.clone(),
                status: Status::Committed(Committed::Opened {
                    binding: self.binding.clone(),
                    effective_profile_id: open.profile_id.clone(),
                    effective_cwd: open.cwd.clone(),
                    effective_access: open.access,
                    healthy: true,
                }),
                execution: None,
            }),
            Request::Close(close) if close.binding != self.binding => Err(Reason::BindingConflict),
            Request::Close(_) if self.active.is_some() => Err(Reason::SessionBusy),
            Request::Close(_) => Ok(Receipt {
                operation_id: id.into(),
                status: Status::Committed(Committed::Closed { closed: true }),
                execution: None,
            }),
            Request::Ack(ack) => {
                let record = self
                    .records
                    .get(&ack.target_operation_id)
                    .expect("unknown ACK target");
                if let Some(e) = &record.1.execution {
                    assert!(
                        e.phase == Phase::Finished && e.released && e.effects != Effects::Unknown
                    );
                }
                Ok(Receipt {
                    operation_id: id.into(),
                    status: Status::Committed(Committed::Acknowledged { acknowledged: true }),
                    execution: None,
                })
            }
            Request::Start(start) => self.start(start),
            Request::Cancel(cancel) => self.cancel(cancel),
            Request::PermissionReply(reply) => self.reply(reply),
            Request::GetOperation(_) => unreachable!(),
        }
        .unwrap_or_else(|reason| Receipt {
            operation_id: id.into(),
            status: Status::Rejected(request.details(reason, Outcome::NotStarted)),
            execution: None,
        });
        let result = Self::write_result(&receipt);
        self.records.insert(id.into(), (Some(request), receipt));
        result
    }

    // Writes replay the initial decision only; queries include the latest execution.
    fn write_result(receipt: &Receipt) -> Result<Receipt, Details> {
        if let Status::Rejected(details) = &receipt.status {
            return Err(details.clone());
        }
        Ok(Receipt {
            operation_id: receipt.operation_id.clone(),
            status: receipt.status.clone(),
            execution: None,
        })
    }

    fn start(&mut self, start: &Start) -> Result<Receipt, Reason> {
        self.capabilities.check_start(start)?;
        if let Some(reason) = self.reject_start.take() {
            return Err(reason);
        }
        if start.binding != self.binding {
            return Err(Reason::BindingConflict);
        }
        if self.active.is_some() {
            return Err(Reason::SessionBusy);
        }
        self.turns += 1;
        let turn_id = match self.turns {
            1 => "53098418-3ed8-42e6-ae9b-447aa45eb098".into(),
            2 => "aa2d4615-4bd8-4274-88a4-267fc151649c".into(),
            n => format!("00000000-0000-4000-8000-{n:012x}"),
        };
        let id = start.operation_id.clone();
        self.active = Some(id.clone());
        Ok(Receipt {
            operation_id: id.clone(),
            status: Status::Accepted(Accepted {
                start_id: id.clone(),
                binding: self.binding.clone(),
                turn_id: turn_id.clone(),
                effective_access: start.access,
            }),
            execution: Some(Execution {
                start_id: id,
                binding: self.binding.clone(),
                turn_id,
                phase: Phase::Preparing,
                cancel_requested: false,
                released: false,
                effects: Effects::None,
                last_seq: "0".into(),
                cancel_reason: None,
                stop_reason: None,
                input_ack: None,
                usage: None,
            }),
        })
    }

    fn cancel(&mut self, cancel: &Cancel) -> Result<Receipt, Reason> {
        let target = &cancel.target_start_id;
        if target == &cancel.operation_id {
            return Err(Reason::InvalidSpec);
        }
        if cancel
            .binding
            .as_ref()
            .is_some_and(|binding| binding != &self.binding)
        {
            return Err(Reason::BindingConflict);
        }
        let (_, receipt) = self.records.entry(target.clone()).or_insert_with(|| {
            (
                None,
                Receipt {
                    operation_id: target.clone(),
                    status: Status::Prevented {
                        start_id: target.clone(),
                        reason: Some(cancel.reason),
                    },
                    execution: None,
                },
            )
        });
        let disposition = match &mut receipt.execution {
            Some(e) if e.phase == Phase::Finished => Disposition::AlreadyFinished,
            Some(e) => {
                self.pending.clear();
                e.cancel_requested = true;
                e.cancel_reason.get_or_insert(cancel.reason);
                Disposition::Requested
            }
            None if matches!(receipt.status, Status::Committed(_)) => {
                return Err(Reason::InvalidSpec);
            }
            None => Disposition::Prevented,
        };
        Ok(Receipt {
            operation_id: cancel.operation_id.clone(),
            status: Status::Committed(Committed::Cancelled {
                target_start_id: target.clone(),
                disposition,
                reason: Some(cancel.reason),
            }),
            execution: None,
        })
    }

    pub fn acknowledgements(&self, target: &str) -> usize {
        self.records.values().filter(|(request, _)| {
            matches!(request, Some(Request::Ack(ack)) if ack.target_operation_id == target)
        }).count()
    }

    pub fn emergency_receipts(&self) -> Vec<Value> {
        self.records
            .values()
            .filter_map(|(_, receipt)| {
                matches!(
                    receipt.status,
                    Status::Committed(Committed::Cancelled {
                        reason: Some(CancelReason::Emergency),
                        ..
                    })
                )
                .then(|| json!(receipt))
            })
            .collect()
    }

    pub fn ask(&mut self, permission_id: &str, revision: &str) {
        let start = self.active.as_ref().unwrap();
        let e = self
            .records
            .get_mut(start)
            .unwrap()
            .1
            .execution
            .as_mut()
            .unwrap();
        assert!(
            !e.cancel_requested && matches!(e.phase, Phase::Running | Phase::WaitingPermission)
        );
        e.phase = Phase::WaitingPermission;
        self.pending.push(PermissionRequest {
            id: permission_id.parse().unwrap(),
            revision: revision.into(),
            expires_at_ms: unix_ms().unwrap() + 60_000,
            tool_summary: "Read project metadata".into(),
        });
    }

    pub fn inspect(&self) -> Value {
        let id = self.active.as_ref().unwrap();
        let e = self.records[id].1.execution.as_ref().unwrap();
        let pending: Vec<_> = self.pending.iter().map(|p| json!({
            "start_id": id, "turn_id": e.turn_id, "permission_id": p.id, "permission_revision": p.revision,
            "state": "pending", "expires_at_ms": p.expires_at_ms, "tool_summary": p.tool_summary,
        })).collect();
        json!({"binding":self.binding,"healthy":true,"effective_profile_id":"test","effective_cwd":"/test",
            "effective_access":AgentAccessLevel::ReadOnly,"active_start_id":id,"execution":e,
            "pending_permissions":pending,"cursor":"17"})
    }

    fn reply(&mut self, reply: &PermissionReply) -> Result<Receipt, Reason> {
        let stale = Reason::PermissionStale;
        let (Some(Request::Start(start)), receipt) =
            self.records.get_mut(&reply.start_id).ok_or(stale)?
        else {
            return Err(stale);
        };
        let e = receipt.execution.as_mut().ok_or(stale)?;
        if self.active.as_ref() != Some(&reply.start_id)
            || start.scope != reply.scope
            || e.turn_id != reply.turn_id
            || e.cancel_requested
            || e.phase != Phase::WaitingPermission
        {
            return Err(stale);
        }
        let index = self
            .pending
            .iter()
            .position(|p| {
                p.id.to_string() == reply.permission_id
                    && p.revision == reply.permission_revision
                    && p.expires_at_ms > unix_ms().unwrap()
            })
            .ok_or(stale)?;
        self.pending.remove(index);
        if self.pending.is_empty() {
            e.phase = Phase::Running;
        }
        let disposition = match reply.decision {
            PermissionDecision::Allow => PermissionDisposition::Allowed,
            PermissionDecision::Deny => PermissionDisposition::Denied,
        };
        Ok(Receipt {
            operation_id: reply.operation_id.clone(),
            status: Status::Committed(Committed::Permission {
                permission_id: reply.permission_id.clone(),
                disposition,
            }),
            execution: None,
        })
    }

    pub fn prompt(&mut self, id: &str) -> bool {
        let (Some(Request::Start(start)), receipt) = self.records.get_mut(id).unwrap() else {
            panic!("not a Start")
        };
        let e = receipt.execution.as_mut().unwrap();
        if e.cancel_requested || e.phase != Phase::Preparing {
            return false;
        }
        assert_eq!(self.active.as_deref(), Some(id));
        e.phase = Phase::Running;
        self.prompt_texts.push(
            start
                .prompt
                .iter()
                .filter_map(|block| match block {
                    AgentPromptBlock::Text { text } => Some(text.as_str()),
                    AgentPromptBlock::LocalFile { .. } => None,
                })
                .collect(),
        );
        true
    }

    pub fn finish(&mut self, id: &str) {
        self.finish_with_output(id, 0);
    }

    pub fn finish_with_output(&mut self, id: &str, last_seq: u64) {
        let e = self
            .records
            .get_mut(id)
            .unwrap()
            .1
            .execution
            .as_mut()
            .unwrap();
        self.pending.clear();
        e.phase = Phase::Finished;
        e.last_seq = last_seq.to_string();
        e.stop_reason = Some(if e.cancel_requested {
            StopReason::Cancelled
        } else {
            StopReason::Completed
        });
    }

    pub fn interrupt(&mut self, id: &str) {
        self.finish(id);
        let e = self
            .records
            .get_mut(id)
            .unwrap()
            .1
            .execution
            .as_mut()
            .unwrap();
        e.stop_reason = Some(StopReason::Interrupted);
        e.effects = Effects::Unknown;
    }

    pub fn release(&mut self, id: &str) {
        let e = self
            .records
            .get_mut(id)
            .unwrap()
            .1
            .execution
            .as_mut()
            .unwrap();
        assert_eq!(e.phase, Phase::Finished);
        e.released = true;
        if self.active.as_deref() == Some(id) {
            self.active = None;
        }
    }
}
