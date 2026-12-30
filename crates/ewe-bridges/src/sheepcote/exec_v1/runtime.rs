//! Host-owned, single-writer runtime for one local Worker and Profile. Windows
//! subscribe to revisions; dropping a subscription never cancels an execution.

use super::{
    ApprovalMode, Details, McpServerSpec,
    control::Control,
    scheduler::{Decision, access, mcp_matches},
};
use anyhow::{Result, anyhow, ensure};
use ewe_core::turn_scheduler::{
    Command, Receipt, Recheck, SessionSpec, Snapshot, TurnScheduler, Uuid, unix_ms,
};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    sync::{Mutex, Notify, oneshot, watch},
    task::{JoinHandle, JoinSet},
    time::{Instant, sleep_until},
};

mod feed;
mod output;

type Resolver = dyn Fn(Uuid, Option<&str>) -> Option<SessionSpec> + Send + Sync;

struct Shared {
    store: Mutex<TurnScheduler>,
    resolve: Box<Resolver>,
    mcp: Box<dyn Fn(Uuid) -> Vec<McpServerSpec> + Send + Sync>,
    wake: Notify,
    revision: watch::Sender<Option<i64>>,
    failed_control: OnceLock<Arc<Control>>,
}

impl Shared {
    fn publish(&self, store: &TurnScheduler) -> Result<()> {
        let current = store.revision()?;
        self.revision.send_if_modified(|old| {
            if old.is_none() || *old == Some(current) {
                return false;
            }
            *old = Some(current);
            true
        });
        Ok(())
    }
}

struct DriverExit(watch::Sender<Option<i64>>);

impl Drop for DriverExit {
    fn drop(&mut self) {
        self.0.send_replace(None);
    }
}

pub struct AgentRuntime {
    shared: Arc<Shared>,
    stop: oneshot::Sender<()>,
    driver: JoinHandle<Result<()>>,
}

impl AgentRuntime {
    /// `control` comes from Sheepcote::acquire_local_execution. Resolve the
    /// currently authorized context from host state, never from recovery rows.
    /// The resolver is a synchronous local lookup, not an RPC. For a permission
    /// or decision reply, effect review or emergency Stop, the second argument is
    /// the authenticated principal. The host must authorize the action for this Thread.
    pub fn spawn(
        store: TurnScheduler,
        control: Control,
        resolve: impl Fn(Uuid, Option<&str>) -> Option<SessionSpec> + Send + Sync + 'static,
    ) -> Result<Self> {
        Self::spawn_with_mcp(store, control, resolve, |_| Vec::new())
    }

    /// Resolve session-scoped servers from trusted host memory, never from a command.
    /// The host's context fingerprint must cover the effective tool and permission set.
    pub fn spawn_with_mcp(
        mut store: TurnScheduler,
        control: Control,
        resolve: impl Fn(Uuid, Option<&str>) -> Option<SessionSpec> + Send + Sync + 'static,
        mcp: impl Fn(Uuid) -> Vec<McpServerSpec> + Send + Sync + 'static,
    ) -> Result<Self> {
        ensure!(
            control.delivery.domain_id == store.domain_id()
                && control.delivery.runtime_id == store.runtime_id(),
            "wrong runtime control"
        );
        control
            .check(false)
            .map_err(|e| anyhow!("control unavailable: {e:?}"))?;
        let scope = control
            .watch_scope()
            .map_err(|e| anyhow!("invalid watch scope: {e:?}"))?;
        let parallel = control
            .capabilities()
            .features
            .iter()
            .any(|f| f == "parallel_sessions");
        store.begin_controlled_runtime(&scope, control.delivery, parallel)?;
        let shared = Arc::new(Shared {
            revision: watch::channel(Some(store.revision()?)).0,
            store: Mutex::new(store),
            failed_control: OnceLock::new(),
            resolve: Box::new(resolve),
            mcp: Box::new(mcp),
            wake: Notify::new(),
        });
        let (stop, shutdown) = oneshot::channel();
        let owner = shared.clone();
        let exit = DriverExit(owner.revision.clone());
        let driver = tokio::spawn(async move {
            let mut control = Arc::new(control);
            let result = drive(&owner, &mut control, shutdown).await;
            if result.is_err() {
                // Keep the existing grant only until it expires. A failed writer cannot renew it.
                let _ = owner.failed_control.set(control);
                return result;
            }
            drop(exit);
            control
                .release()
                .await
                .map_err(|e| anyhow!("control release failed: {e:?}"))?;
            owner.store.lock().await.finish_runtime()
        });
        Ok(Self {
            shared,
            stop,
            driver,
        })
    }

    /// The host must authenticate and authorize each command before submitting.
    pub async fn submit(
        &self,
        domain: Uuid,
        subject: &str,
        id: Uuid,
        command: &Command,
    ) -> Result<Receipt> {
        let mut store = self.shared.store.lock().await;
        ensure!(
            !self.driver.is_finished() && self.shared.revision.borrow().is_some(),
            "runtime stopped; reacquire control"
        );
        if let Command::AnswerPermission { thread_id, .. }
        | Command::PlanHandoff { thread_id, .. }
        | Command::ConfirmQueued { thread_id, .. }
        | Command::RetryOpen { thread_id, .. }
        | Command::ReviewAndStop { thread_id, .. }
        | Command::AnswerDecision { thread_id, .. } = command
        {
            ensure!(
                domain == store.domain_id() && !subject.trim().is_empty(),
                "invalid command scope"
            );
            // Check even a command retry before returning a prior receipt.
            let grant = (self.shared.resolve)(*thread_id, Some(subject))
                .ok_or_else(|| anyhow!("answer not authorized"))?;
            ensure!(
                store.matches_spec(*thread_id, &grant)?,
                "authorization changed"
            );
        }
        let receipt = store
            .submit(domain, subject, id, command)
            .inspect_err(|_| self.wake())?;
        self.shared.publish(&store)?;
        self.wake();
        Ok(receipt)
    }

    /// The host must authorize the caller for this exact Run. No local durable receipt is
    /// promised. Even a confirmed cancellation request does not prove process exit.
    pub async fn emergency_stop(
        &self,
        domain: Uuid,
        subject: &str,
        thread: Uuid,
        run: Uuid,
        start: Uuid,
    ) -> Result<super::Disposition> {
        ensure!(!subject.trim().is_empty(), "invalid emergency principal");
        let target = tokio::time::timeout(super::control::TIMEOUT, async {
            let target = self
                .shared
                .store
                .lock()
                .await
                .emergency_target(domain, thread, run, start)?;
            self.wake();
            self.subscribe().wait_for(Option::is_none).await?;
            anyhow::Ok(target)
        })
        .await
        .map_err(|_| anyhow!("emergency grant unavailable; stop unconfirmed"))??;
        let control = self
            .shared
            .failed_control
            .get()
            .ok_or_else(|| anyhow!("no active emergency grant"))?;
        ensure!(
            control.in_scope(&target.spec)
                && (self.shared.resolve)(thread, Some(subject)).as_ref() == Some(&target.spec),
            "emergency stop not authorized"
        );
        let request = super::Request::Cancel(super::Cancel {
            scope: control.scope.clone(),
            operation_id: ewe_core::turn_scheduler::new_id()?.to_string(),
            window_id: control.delivery.window_id.to_string(),
            target_start_id: start.to_string(),
            binding: Some(super::Binding {
                session_id: target.session_id.to_string(),
                binding_generation: target.binding_generation.to_string(),
            }),
            reason: super::CancelReason::Emergency,
        });
        match control.send(&request).await {
            Ok(super::Receipt {
                status:
                    super::Status::Committed(super::Committed::Cancelled {
                        disposition,
                        reason: Some(super::CancelReason::Emergency),
                        ..
                    }),
                ..
            }) => Ok(disposition),
            _ => Err(anyhow!(
                "emergency stop unconfirmed; reconcile before resuming"
            )),
        }
    }

    pub async fn receipt(&self, domain: Uuid, subject: &str, id: Uuid) -> Result<Option<Receipt>> {
        self.shared.store.lock().await.receipt(domain, subject, id)
    }

    pub async fn snapshot(&self, thread: Uuid) -> Result<Snapshot> {
        self.shared.store.lock().await.snapshot(thread)
    }

    /// Coalesced snapshot revision. None signals shutdown or lost control;
    /// reacquire on a fresh authenticated connection before restarting.
    pub fn subscribe(&self) -> watch::Receiver<Option<i64>> {
        self.shared.revision.subscribe()
    }

    /// Called by the authenticated Worker event consumer, not by clients.
    pub async fn operation_changed(&self, domain: Uuid, operation: Uuid) -> Result<()> {
        let mut store = self.shared.store.lock().await;
        ensure!(self.shared.revision.borrow().is_some(), "runtime stopped");
        if store.expedite_recheck(domain, operation)? {
            self.shared.publish(&store)?;
            self.wake();
        }
        Ok(())
    }

    /// Called by the host after verifying the external event, never by a client.
    pub async fn signal_wait(
        &self,
        domain: Uuid,
        thread: Uuid,
        run: Uuid,
        turn: Uuid,
        event: Uuid,
    ) -> Result<bool> {
        let mut store = self.shared.store.lock().await;
        ensure!(self.shared.revision.borrow().is_some(), "runtime stopped");
        let changed = store
            .signal_wait(domain, thread, run, turn, event)
            .inspect_err(|_| self.wake())?;
        if changed {
            self.shared.publish(&store)?;
            self.wake();
        }
        Ok(changed)
    }

    /// Re-evaluate authorization after a host policy change.
    pub fn wake(&self) {
        self.shared.wake.notify_one();
    }

    /// Drain outstanding RPCs and hand back the lease, without cancelling Runs.
    pub async fn shutdown(self) -> Result<()> {
        let _ = self.stop.send(());
        let result = self.driver.await?;
        if let Some(control) = self.shared.failed_control.get()
            && control.check(false).is_ok()
        {
            // Explicit shutdown ends the emergency window, not the dirty recovery guard.
            control
                .release()
                .await
                .map_err(|e| anyhow!("failed runtime could not release control: {e:?}"))?;
        }
        result
    }
}

// Reply receipts have their own budget and must not hold a later foreground Run.
enum Call {
    Foreground(Option<Uuid>, Instant),
    Background(Uuid),
}
type Completion = (Uuid, Call, Result<Decision, Details>);

fn due(check: Option<Recheck>, now: i64, wake_at: &mut Instant) -> bool {
    let Some(check) = check else { return true };
    let Some(next) = check.next_ms else {
        return false;
    };
    if next <= now {
        return true;
    }
    *wake_at = (*wake_at).min(Instant::now() + Duration::from_millis((next - now) as u64));
    false
}

async fn drive(
    shared: &Arc<Shared>,
    control: &mut Arc<Control>,
    mut shutdown: oneshot::Receiver<()>,
) -> Result<()> {
    let mut feed = feed::Feed::new(control, &*shared.store.lock().await)?;
    let mut outputs = output::Readers::default();
    let mut calls = JoinSet::<Completion>::new();
    let mut active = HashMap::<Uuid, usize>::new();
    let mut replies = HashSet::new();
    let mut cleanup = HashSet::new();
    let mut stopping = false;
    loop {
        if !stopping
            && !matches!(
                shutdown.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            )
        {
            stopping = true;
        }
        // Each call has a transport timeout. Drain before rotating the window;
        // never repackage a claimed operation under a different grant.
        if calls.is_empty() && feed.opening.is_empty() && outputs.opening.is_empty() {
            if stopping {
                drop(feed);
                outputs.running.shutdown().await;
                return Ok(());
            }
            if Instant::now() >= control.renew_at() {
                Arc::get_mut(control)
                    .expect("RPCs drained")
                    .renew()
                    .await
                    .map_err(|e| anyhow!("control renewal failed: {e:?}"))?;
            }
        }
        let dispatch = !stopping && Instant::now() < control.renew_at();
        let mut wake_at = control.renew_at();
        if dispatch {
            control
                .check(false)
                .map_err(|e| anyhow!("control lost: {e:?}"))?;
            feed.schedule(control, &mut wake_at);
            let mut store = shared.store.lock().await;
            let now_ms = unix_ms()?;
            for expiry in [
                store.expire_permissions(now_ms)?,
                store.expire_waits(now_ms)?,
                store.expire_budgets(now_ms)?,
            ]
            .into_iter()
            .flatten()
            {
                wake_at =
                    wake_at.min(Instant::now() + Duration::from_millis((expiry - now_ms) as u64));
            }
            for pending in store.pending_threads()? {
                let thread = pending.thread_id;
                if feed.connecting() && !pending.cancel_due {
                    continue;
                }
                // Stop can overtake a stalled Start or query on this same Thread.
                if !pending.cancel_due
                    && (active.contains_key(&thread) || active.len() >= store.active_limit())
                {
                    continue;
                }
                if !due(store.recheck(thread)?, now_ms, &mut wake_at) {
                    continue;
                }
                if let Some(retry_ms) = pending.retry_ms
                    && retry_ms > now_ms
                {
                    wake_at = wake_at
                        .min(Instant::now() + Duration::from_millis((retry_ms - now_ms) as u64));
                    continue;
                }
                let spec = &pending.spec;
                let blocked = if !control.in_scope(spec) {
                    Some("execution_scope_changed")
                } else if !pending.recovering
                    && (shared.resolve)(thread, None).as_ref() != Some(spec)
                {
                    Some("authorization_changed")
                } else if !pending.recovering
                    && control
                        .capabilities()
                        .check_access(access(spec), ApprovalMode::Interactive)
                        .is_err()
                {
                    Some("worker_unsupported")
                } else {
                    None
                };
                let mcp = if blocked.is_none()
                    && !pending.recovering
                    && !spec.policy.mcp_names.is_empty()
                {
                    (shared.mcp)(thread)
                } else {
                    Vec::new()
                };
                let blocked =
                    if blocked.is_none() && !pending.recovering && !mcp_matches(spec, &mcp) {
                        Some("mcp_unavailable")
                    } else {
                        blocked
                    };
                store.set_blocked(thread, blocked)?;
                if blocked.is_some() {
                    continue;
                }
                let Some(step) = control.plan_with_mcp(&mut store, thread, spec, mcp)? else {
                    continue;
                };
                let mut inspect = None;
                let query = step.query_id()?;
                if let Some(operation) = query {
                    if !store.reserve_recheck(thread, operation, now_ms)? {
                        continue;
                    }
                    inspect = feed.inspect.contains(&operation).then_some(operation);
                }
                *active.entry(thread).or_default() += 1;
                let current = control.clone();
                let call = Call::Foreground(query, Instant::now());
                calls.spawn(async move { (thread, call, current.reconcile(step, inspect).await) });
            }
            if feed.ready() {
                outputs.schedule(&store, control, now_ms, &mut wake_at)?;
            }
            // A full foreground batch cannot starve answer receipts and cleanup.
            for probe in store.reply_probes()? {
                let thread = probe.thread_id;
                let op = probe.operation_id;
                if replies.len() >= 4 {
                    break;
                }
                if replies.contains(&op) || !control.in_scope(&probe.spec) {
                    continue;
                }
                let step = control.query_reply(&probe);
                if !due(probe.recheck, now_ms, &mut wake_at)
                    || !store.reserve_recheck(thread, op, now_ms)?
                {
                    continue;
                }
                replies.insert(op);
                let current = control.clone();
                calls.spawn(
                    async move { (thread, Call::Background(op), current.execute(step).await) },
                );
            }
            for job in store.pending_maintenance()? {
                if !feed.ready() || cleanup.len() >= 4 {
                    break;
                }
                let op = job.operation_id;
                let thread = job.thread_id;
                if cleanup.contains(&op)
                    || !control.in_scope(&job.spec)
                    || (matches!(
                        job.kind,
                        ewe_core::turn_scheduler::MaintenanceKind::Cancel(_)
                    ) && active.contains_key(&thread))
                {
                    continue;
                }
                let step = control.maintenance(&job);
                if job.query {
                    if !due(job.recheck, now_ms, &mut wake_at)
                        || !store.reserve_recheck(thread, op, now_ms)?
                    {
                        continue;
                    }
                } else if control.check(true).is_err()
                    || !store.claim_maintenance(op, control.delivery)?
                {
                    continue;
                }
                cleanup.insert(op);
                let current = control.clone();
                calls.spawn(
                    async move { (thread, Call::Background(op), current.execute(step).await) },
                );
            }
            shared.publish(&store)?;
        }
        tokio::select! {
            _ = &mut shutdown, if !stopping => stopping = true,
            Some(result) = calls.join_next(), if !calls.is_empty() => {
                let (thread, call, outcome) = result?;
                if let Call::Background(op) = call {
                    replies.remove(&op);
                    cleanup.remove(&op);
                } else {
                    let count = active.get_mut(&thread).expect("claimed thread");
                    *count -= 1;
                    if *count == 0 { active.remove(&thread); }
                }
                // Even a lost write response leads only to a bounded receipt
                // lookup. Never treat transport success or failure as release.
                let mut store = shared.store.lock().await;
                let problem = match outcome {
                    Ok(decision) => {
                        let answer = decision.answer();
                        let inspected = decision.inspected;
                        if control.record(&mut store, decision).is_err() {
                            Some("receipt_mismatch")
                        } else {
                            if let Some(op) = inspected { feed.inspect.remove(&op); }
                            if !stopping && feed.ready() && let Some(op) = answer
                                && let Some(step) = control.claim_answer(&mut store, op, &shared.resolve)? {
                                replies.insert(op);
                                let current = control.clone();
                                calls.spawn(async move { (thread, Call::Background(op), current.execute(step).await) });
                            }
                            None
                        }
                    }
                    Err(error) => {
                        if let Call::Foreground(Some(operation), sent) = call
                            && error.reason == super::Reason::NotFound && error.outcome == super::Outcome::Unknown {
                            store.fence_missing_start(thread, operation, |d| control.window_closed(d, sent))?;
                        }
                        Some("receipt_unknown")
                    }
                };
                if matches!(call, Call::Foreground(..)) && let Some(reason) = problem {
                    // Isolate bad evidence on this thread. A frozen database
                    // rejects the write too, stopping the entire driver.
                    store.set_blocked(thread, Some(reason))?;
                }
                shared.publish(&store)?;
            }
            result = outputs.opening.join_next(), if !outputs.opening.is_empty() => {
                outputs.pump(shared.clone(), result.expect("pending attach")?);
            }
            result = outputs.running.join_next(), if !outputs.running.is_empty() => {
                let start = result.expect("pending output")??;
                outputs.closed(start);
                let mut store = shared.store.lock().await;
                store.output_disconnected(start, unix_ms()?)?;
                shared.publish(&store)?;
            }
            update = feed.next(), if !stopping || !feed.opening.is_empty() => {
                if !stopping && let Some(operations) = update? {
                    let mut store = shared.store.lock().await;
                    feed.commit(&mut store, operations)?;
                    shared.publish(&store)?;
                }
            }
            _ = shared.wake.notified(), if dispatch => (),
            _ = sleep_until(wake_at), if dispatch => (),
        }
    }
}
