//! Adapter for one verified Session, with access fixed before Open.
//! Session acquisition and authorization belong to the runtime, not the queue.

#[cfg(test)]
mod tests;

use super::control::Control;
use super::*;
use anyhow::{Result, ensure};
use ewe_core::turn_scheduler::{
    Delivery, Dispatch, Evidence, Maintenance, MaintenanceKind, MaintenanceResult,
    PermissionRequest, ReplyProbe, SessionAccess, SessionSpec, SessionStep, Target, TokenUsage,
    TurnScheduler, Uuid, unix_ms,
};

pub(super) fn access(spec: &SessionSpec) -> AgentAccessLevel {
    match spec.policy.access {
        SessionAccess::ReadOnly => AgentAccessLevel::ReadOnly,
        SessionAccess::Workspace => AgentAccessLevel::Workspace,
    }
}

pub(super) fn mcp_matches(spec: &SessionSpec, servers: &[McpServerSpec]) -> bool {
    let names = spec.policy.mcp_names.iter().map(String::as_str);
    servers.iter().map(McpServerSpec::name).eq(names)
}

fn usage(sample: &Usage) -> Result<TokenUsage> {
    Ok(TokenUsage {
        input_tokens: sample.input_tokens.as_str().parse()?,
        output_tokens: sample.output_tokens.as_str().parse()?,
        context_tokens: sample
            .context_tokens
            .as_ref()
            .map(|n| n.as_str().parse())
            .transpose()?,
        context_limit: sample
            .context_limit
            .as_ref()
            .map(|n| n.as_str().parse())
            .transpose()?,
    })
}

#[derive(Deserialize)]
pub(super) struct Inspection {
    binding: Binding,
    healthy: bool,
    effective_profile_id: String,
    effective_cwd: String,
    effective_access: AgentAccessLevel,
    active_start_id: Option<String>,
    execution: Option<Execution>,
    pending_permissions: Vec<Pending>,
    cursor: String,
}

#[derive(Deserialize)]
struct Pending {
    start_id: String,
    turn_id: String,
    permission_id: String,
    permission_revision: String,
    state: String,
    expires_at_ms: i64,
    tool_summary: String,
}

impl Inspection {
    fn permissions(
        self,
        target: &Target,
        start: &Accepted,
    ) -> Result<Vec<PermissionRequest>, Reason> {
        let e = self.execution.ok_or(Reason::ExecutionUnknown)?;
        if !self.healthy
            || self.binding != start.binding
            || e.binding != start.binding
            || self.effective_profile_id != target.spec.profile_id
            || self.effective_cwd != target.spec.cwd
            || self.effective_access != access(&target.spec)
            || !counter(&self.cursor)
            || !counter(&e.last_seq)
            || self.active_start_id.as_ref() != Some(&start.start_id)
            || e.start_id != start.start_id
            || e.turn_id != start.turn_id
        {
            return Err(Reason::BindingConflict);
        }
        if e.cancel_requested
            || e.cancel_reason.is_some()
            || e.released
            || e.stop_reason.is_some()
            || e.phase != Phase::WaitingPermission
        {
            return Ok(Vec::new());
        }
        self.pending_permissions
            .into_iter()
            .map(|p| {
                if p.start_id != e.start_id
                    || p.turn_id != e.turn_id
                    || !valid_id(&p.permission_id)
                    || !counter(&p.permission_revision)
                    || p.state != "pending"
                {
                    return Err(Reason::PermissionStale);
                }
                Ok(PermissionRequest {
                    id: p.permission_id.parse().map_err(|_| Reason::InvalidSpec)?,
                    revision: p.permission_revision,
                    expires_at_ms: p.expires_at_ms,
                    tool_summary: p.tool_summary,
                })
            })
            .collect()
    }
}

enum Destination {
    Opening(SessionSpec),
    Maintenance,
    Turn(Target, Option<Uuid>),
    Permission { expires_at_ms: Option<i64> },
}

/// A claimed write is consumed once. No scheduler borrow survives a network wait.
pub struct Step {
    request: Request,
    destination: Destination,
}

impl Step {
    pub(super) fn query_id(&self) -> Result<Option<Uuid>> {
        match &self.request {
            Request::GetOperation(query) => Ok(Some(query.operation_id.parse()?)),
            _ => Ok(None),
        }
    }
}

pub struct Decision {
    pub(super) inspected: Option<Uuid>,
    step: Step,
    receipt: Receipt,
    pending: Option<Vec<PermissionRequest>>,
}

impl Decision {
    pub(super) fn answer(&self) -> Option<Uuid> {
        match &self.step.destination {
            Destination::Turn(_, answer) if self.pending.is_some() => *answer,
            _ => None,
        }
    }
}

impl Control {
    pub(super) fn in_scope(&self, spec: &SessionSpec) -> bool {
        self.scope.machine_id == spec.machine_id
            && self.scope.worker_store_id == spec.worker_store_id.to_string()
            && self.profile == spec.profile_id
    }

    /// Call on commands, Worker notifications and bounded reconciliation timers.
    /// The caller must supply the currently authorized context, not copy it from
    /// the recovery inventory. Control alone is not execution permission.
    pub fn plan(
        &self,
        store: &mut TurnScheduler,
        thread: Uuid,
        spec: &SessionSpec,
    ) -> Result<Option<Step>> {
        self.plan_with_mcp(store, thread, spec, Vec::new())
    }

    pub(super) fn plan_with_mcp(
        &self,
        store: &mut TurnScheduler,
        thread: Uuid,
        spec: &SessionSpec,
        mcp_servers: Vec<McpServerSpec>,
    ) -> Result<Option<Step>> {
        self.check(false)
            .map_err(|reason| anyhow::anyhow!("control unavailable: {reason:?}"))?;
        ensure!(self.in_scope(spec), "execution scope changed");
        let allowed = self
            .caps
            .check_access(access(spec), ApprovalMode::Interactive)
            .is_ok()
            && mcp_matches(spec, &mcp_servers);
        let writable = self.check(true).is_ok();
        let step = match store.session_step(thread, spec, self.delivery, allowed && writable)? {
            SessionStep::Idle => return Ok(None),
            SessionStep::Blocked(reason) => anyhow::bail!("session open rejected: {reason}"),
            SessionStep::Open(id) => Step {
                request: Request::Open(Open {
                    scope: self.scope.clone(),
                    window_id: self.delivery.window_id.to_string(),
                    operation_id: id.to_string(),
                    profile_id: spec.profile_id.clone(),
                    cwd: spec.cwd.clone(),
                    extra_dirs: vec![],
                    access: access(spec),
                    mcp_servers,
                    model: None,
                }),
                destination: Destination::Opening(spec.clone()),
            },
            SessionStep::Query(id) => Step {
                request: Request::GetOperation(GetOperation {
                    scope: self.scope.clone(),
                    operation_id: id.to_string(),
                }),
                destination: Destination::Opening(spec.clone()),
            },
            SessionStep::Bound(target) => {
                let session = ManagedSession {
                    target: &target,
                    delivery: self.delivery,
                    capabilities: &self.caps,
                };
                let dispatch = if writable {
                    session.claim(store, thread, allowed)?
                } else {
                    None
                };
                let request = match dispatch {
                    Some(request) => request,
                    None => match store.active_start(thread)? {
                        Some(id) => session.query(id),
                        None if !writable => {
                            anyhow::bail!("delivery window expired; renew control")
                        }
                        None => return Ok(None),
                    },
                };
                let answer = match &request {
                    Request::GetOperation(q) => store.awaiting_answer(q.operation_id.parse()?)?,
                    _ => None,
                };
                Step {
                    request,
                    destination: Destination::Turn(target, answer),
                }
            }
        };
        Ok(Some(step))
    }

    pub(super) fn claim_answer(
        &self,
        store: &mut TurnScheduler,
        operation: Uuid,
        resolve: &impl Fn(Uuid, Option<&str>) -> Option<SessionSpec>,
    ) -> Result<Option<Step>> {
        let Some(reply) =
            store.claim_permission(self.delivery, operation, |thread, subject, spec| {
                self.check(true).is_ok()
                    && self
                        .caps
                        .check_access(access(spec), ApprovalMode::Interactive)
                        .is_ok()
                    && resolve(thread, Some(subject)).as_ref() == Some(spec)
            })?
        else {
            return Ok(None);
        };
        Ok(Some(Step {
            request: Request::PermissionReply(PermissionReply {
                scope: self.scope.clone(),
                window_id: self.delivery.window_id.to_string(),
                operation_id: reply.operation_id.to_string(),
                start_id: reply.key.start_id.to_string(),
                turn_id: reply.key.turn_id.to_string(),
                permission_id: reply.key.permission_id.to_string(),
                permission_revision: reply.key.permission_revision,
                decision: reply.decision,
            }),
            destination: Destination::Permission {
                expires_at_ms: Some(reply.expires_at_ms),
            },
        }))
    }

    pub(super) fn maintenance(&self, job: &Maintenance) -> Step {
        let scope = self.scope.clone();
        let operation_id = job.operation_id.to_string();
        let window_id = self.delivery.window_id.to_string();
        let request = match &job.kind {
            _ if job.query => Request::GetOperation(GetOperation {
                scope,
                operation_id,
            }),
            MaintenanceKind::Ack(target) => Request::Ack(Ack {
                scope,
                window_id,
                operation_id,
                target_operation_id: target.to_string(),
            }),
            MaintenanceKind::Close(target) => Request::Close(Close {
                scope,
                window_id,
                operation_id,
                binding: Binding {
                    session_id: target.session_id.to_string(),
                    binding_generation: target.binding_generation.to_string(),
                },
            }),
            MaintenanceKind::Cancel(_) => {
                unreachable!("cancel is dispatched by the foreground claim")
            }
        };
        Step {
            request,
            destination: Destination::Maintenance,
        }
    }

    pub(super) fn query_reply(&self, probe: &ReplyProbe) -> Step {
        Step {
            request: Request::GetOperation(GetOperation {
                scope: self.scope.clone(),
                operation_id: probe.operation_id.to_string(),
            }),
            destination: Destination::Permission {
                expires_at_ms: None,
            },
        }
    }

    pub async fn execute(&self, step: Step) -> std::result::Result<Decision, Details> {
        self.reconcile(step, None).await
    }

    pub(super) async fn reconcile(
        &self,
        step: Step,
        inspect_active: Option<Uuid>,
    ) -> std::result::Result<Decision, Details> {
        let unknown = |reason| step.request.details(reason, Outcome::Unknown);
        if let Destination::Permission {
            expires_at_ms: Some(expiry),
        } = &step.destination
            && unix_ms().map_or(true, |now| now >= *expiry)
        {
            return Err(unknown(Reason::PermissionStale));
        }
        let receipt = match self.send(&step.request).await {
            Ok(receipt) => receipt,
            Err(details)
                if matches!(&step.request, Request::Start(_))
                    && details.rejects_start(step.request.operation_id()) =>
            {
                // A correlated durable rejection is a fact about this Start;
                // all other errors remain receipt-unknown and must be queried.
                Receipt {
                    operation_id: step.request.operation_id().to_owned(),
                    status: Status::Rejected(details),
                    execution: None,
                }
            }
            Err(details) => return Err(details),
        };
        let mut pending = None;
        if let (Destination::Turn(target, _), Status::Accepted(start), Some(e)) =
            (&step.destination, &receipt.status, &receipt.execution)
        {
            if (inspect_active.is_some() || e.phase == Phase::WaitingPermission)
                && !e.cancel_requested
                && e.cancel_reason.is_none()
                && !e.released
                && e.stop_reason.is_none()
            {
                if start.effective_access != access(&target.spec)
                    || start.binding.session_id != target.session_id.to_string()
                    || start.binding.binding_generation != target.binding_generation.to_string()
                {
                    return Err(unknown(Reason::BindingConflict));
                }
                pending = Some(
                    self.inspect(&start.binding)
                        .await
                        .and_then(|i| i.permissions(target, start))
                        // A missing Session is not a missing Start receipt.
                        .map_err(|e| {
                            unknown(if e == Reason::NotFound {
                                Reason::BindingConflict
                            } else {
                                e
                            })
                        })?,
                );
            } else {
                pending = Some(Vec::new());
            }
        }
        Ok(Decision {
            inspected: inspect_active
                .filter(|_| pending.is_some() || !matches!(receipt.status, Status::Accepted(_))),
            step,
            receipt,
            pending,
        })
    }

    /// Persist only a correlated result. After a lost reply `plan` queries the
    /// original operation even if the runtime has since acquired a new lease.
    pub fn record(&self, store: &mut TurnScheduler, decision: Decision) -> Result<()> {
        let Decision {
            step: Step {
                request,
                destination,
            },
            receipt,
            pending,
            ..
        } = decision;
        ensure!(request.scope() == &self.scope, "stale control response");
        match destination {
            Destination::Opening(spec) => {
                let outcome = match receipt.status {
                    Status::Committed(Committed::Opened {
                        binding,
                        effective_profile_id,
                        effective_cwd,
                        effective_access,
                        healthy,
                    }) => {
                        if !healthy
                            || effective_profile_id != spec.profile_id
                            || effective_cwd != spec.cwd
                            || effective_access != access(&spec)
                        {
                            Err("effective_session_mismatch")
                        } else {
                            let generation = control::parse_generation(&binding.binding_generation)
                                .map_err(|_| anyhow::anyhow!("invalid binding generation"))?;
                            Ok((binding.session_id.parse()?, generation))
                        }
                    }
                    Status::Rejected(d) if d.outcome == Outcome::NotStarted => {
                        Err("session_open_rejected")
                    }
                    _ => anyhow::bail!("session open not confirmed"),
                };
                store.record_open(
                    self.delivery.domain_id,
                    receipt.operation_id.parse()?,
                    &spec,
                    outcome,
                )
            }
            Destination::Maintenance => {
                let outcome = match receipt.status {
                    Status::Committed(Committed::Closed { closed: true }) => {
                        MaintenanceResult::Closed
                    }
                    Status::Committed(Committed::Acknowledged { acknowledged: true }) => {
                        MaintenanceResult::Acknowledged
                    }
                    Status::Committed(Committed::Cancelled {
                        target_start_id,
                        disposition,
                        ..
                    }) => MaintenanceResult::Cancelled(target_start_id.parse()?, disposition),
                    Status::Rejected(d) if d.outcome == Outcome::NotStarted => {
                        MaintenanceResult::Rejected
                    }
                    _ => anyhow::bail!("unconfirmed cleanup receipt"),
                };
                store.record_maintenance(
                    self.delivery.domain_id,
                    receipt.operation_id.parse()?,
                    outcome,
                )
            }
            Destination::Turn(target, _) => {
                ManagedSession {
                    target: &target,
                    delivery: self.delivery,
                    capabilities: &self.caps,
                }
                .record(store, &request, &receipt)?;
                if let (Status::Accepted(start), Some(pending)) = (&receipt.status, pending) {
                    store.sync_permissions(
                        self.delivery,
                        start.start_id.parse()?,
                        start.turn_id.parse()?,
                        &pending,
                    )?;
                }
                Ok(())
            }
            Destination::Permission { .. } => {
                let outcome = match receipt.status {
                    Status::Committed(Committed::Permission {
                        permission_id,
                        disposition,
                    }) => Some((permission_id.parse()?, disposition.into())),
                    Status::Rejected(d) if d.outcome == Outcome::NotStarted => None,
                    _ => anyhow::bail!("unconfirmed permission receipt"),
                };
                store.record_reply(
                    self.delivery.domain_id,
                    receipt.operation_id.parse()?,
                    outcome,
                )
            }
        }
    }
}

struct ManagedSession<'a> {
    pub target: &'a Target,
    pub delivery: Delivery,
    pub capabilities: &'a Capabilities,
}

impl ManagedSession<'_> {
    fn scope(&self) -> Scope {
        Scope {
            machine_id: self.target.spec.machine_id.clone(),
            worker_store_id: self.target.spec.worker_store_id.to_string(),
            domain_id: self.delivery.domain_id.to_string(),
            runtime_id: self.delivery.runtime_id.to_string(),
            control_generation: self.delivery.control_generation.to_string(),
        }
    }

    fn binding(&self) -> Binding {
        Binding {
            session_id: self.target.session_id.to_string(),
            binding_generation: self.target.binding_generation.to_string(),
        }
    }

    pub fn claim(
        &self,
        scheduler: &mut TurnScheduler,
        thread: Uuid,
        authorized: bool,
    ) -> Result<Option<Request>> {
        let scope = self.scope();
        let caps = self.capabilities;
        ensure!(
            caps.protocol == PROTOCOL
                && caps.machine_id == scope.machine_id
                && caps.worker_store_id == scope.worker_store_id,
            "Worker identity or protocol changed"
        );
        let access = access(&self.target.spec);
        let approval_mode = ApprovalMode::Interactive;
        let allowed = authorized && caps.check_access(access, approval_mode).is_ok();
        let Some(dispatch) = scheduler.claim(thread, self.target, self.delivery, allowed)? else {
            return Ok(None);
        };
        let window_id = self.delivery.window_id.to_string();
        let binding = self.binding();
        Ok(Some(match dispatch {
            Dispatch::Start { start_id, prompt } => Request::Start(Start {
                scope,
                window_id,
                operation_id: start_id.to_string(),
                binding,
                prompt: vec![AgentPromptBlock::Text { text: prompt }],
                access,
                approval_mode,
                model: None,
                effort: None,
                permission_timeout_ms: None,
            }),
            Dispatch::Cancel {
                operation_id,
                target_start_id,
                superseded,
                timed_out,
            } => Request::Cancel(Cancel {
                scope,
                window_id,
                operation_id: operation_id.to_string(),
                target_start_id: target_start_id.to_string(),
                reason: if timed_out {
                    CancelReason::Timeout
                } else if superseded {
                    CancelReason::Superseded
                } else {
                    CancelReason::UserStop
                },
                binding: Some(binding),
            }),
        }))
    }

    pub fn query(&self, start_id: Uuid) -> Request {
        Request::GetOperation(GetOperation {
            scope: self.scope(),
            operation_id: start_id.to_string(),
        })
    }

    /// Only consume a correlated Worker decision. Neither a transport error nor a
    /// successful Cancel request is evidence that the Session can be reused.
    pub fn record(
        &self,
        scheduler: &mut TurnScheduler,
        request: &Request,
        receipt: &Receipt,
    ) -> Result<()> {
        ensure!(
            request.scope() == &self.scope()
                && request.operation_id() == receipt.operation_id
                && request.matches_receipt(receipt),
            "mismatched Worker receipt"
        );
        if let (
            Request::Cancel(_),
            Status::Committed(Committed::Cancelled {
                target_start_id,
                disposition,
                ..
            }),
        ) = (request, &receipt.status)
        {
            scheduler.record_maintenance(
                self.delivery.domain_id,
                receipt.operation_id.parse()?,
                MaintenanceResult::Cancelled(target_start_id.parse()?, *disposition),
            )?;
        }
        let (start, evidence) = match &receipt.status {
            Status::Accepted(value) => {
                ensure!(
                    value.binding == self.binding()
                        && value.effective_access == access(&self.target.spec),
                    "Worker accepted a different execution context"
                );
                let execution = receipt.execution.as_ref();
                let finished = execution.filter(|e| e.phase == Phase::Finished);
                (
                    &value.start_id,
                    Evidence::Execution {
                        turn_id: value.turn_id.parse()?,
                        stop_reason: finished.and_then(|e| e.stop_reason),
                        released: execution.is_some_and(|e| e.released),
                        effects: finished.map_or(Effects::Unknown, |e| e.effects),
                        last_seq: execution
                            .map(|e| e.last_seq.parse())
                            .transpose()?
                            .unwrap_or(0),
                        input_ack: execution.and_then(|e| e.input_ack),
                        usage: finished
                            .and_then(|e| e.usage.as_ref())
                            .map(usage)
                            .transpose()?,
                    },
                )
            }
            Status::Prevented { start_id, .. } => (start_id, Evidence::NotStarted),
            Status::Committed(Committed::Cancelled {
                target_start_id,
                disposition: Disposition::Prevented,
                ..
            }) if matches!(request, Request::Cancel(_)) => (target_start_id, Evidence::NotStarted),
            Status::Rejected(details)
                if matches!(request, Request::Start(_) | Request::GetOperation(_))
                    && details.rejects_start(&receipt.operation_id) =>
            {
                let evidence = match details.resource() {
                    Some(reason) => Evidence::ResourceRejected {
                        reason,
                        retry_after_ms: details.retry_after_ms,
                    },
                    None => Evidence::NotStarted,
                };
                (&receipt.operation_id, evidence)
            }
            _ => return Ok(()),
        };
        scheduler.observe(
            self.delivery.domain_id,
            self.target,
            start.parse()?,
            evidence,
        )
    }
}
