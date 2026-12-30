use super::*;

const MAX_PROBES: u32 = 120;
const DEADLINE_MS: i64 = 15 * 60 * 1000;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Recheck {
    pub operation_id: Uuid,
    pub attempts: u32,
    /// None requires an explicit Recheck. Time is never evidence of release.
    pub next_ms: Option<i64>,
    pub deadline_ms: i64,
}

/// A database has one domain. A control handoff changes neither the owner nor the stream.
pub struct WatchScope {
    pub domain_id: Uuid,
    pub worker_store_id: Uuid,
    pub owner: String,
}

#[derive(Default)]
pub struct WorkerInventory {
    /// All receipts except emergency Cancels, which carry their own operation IDs.
    pub operations: Vec<Uuid>,
    pub emergency_starts: Vec<Uuid>,
    pub emergency_cancels: Vec<EmergencyCancel>,
}

#[derive(Clone, Copy)]
pub struct EmergencyCancel {
    pub operation_id: Uuid,
    pub target_start_id: Uuid,
    pub disposition: CancelDisposition,
}

fn import_cancel(tx: &Transaction<'_>, worker: &str, receipt: EmergencyCancel) -> Result<()> {
    let EmergencyCancel {
        operation_id,
        target_start_id,
        disposition,
    } = receipt;
    ensure!(
        valid_id(operation_id) && operation_id != target_start_id,
        "invalid emergency receipt"
    );
    let result = serde_json::to_string(&disposition)?;
    tx.execute("INSERT INTO operations(id,run_id,kind,result,emergency_start_id)
        SELECT ?1,r.id,'cancel',?2,e.start_id FROM turns e JOIN runs r ON r.id=e.run_id
        JOIN threads t ON t.id=r.thread_id WHERE e.start_id=?3 AND json_extract(t.spec,'$.workerStoreId')=?4
        ON CONFLICT(id) DO NOTHING",params![operation_id,result,target_start_id,worker])?;
    ensure!(
        tx.prepare("SELECT 1 FROM operations WHERE id=? AND emergency_start_id=? AND result=?")?
            .exists(params![operation_id, target_start_id, result])?,
        "unknown or conflicting emergency receipt"
    );
    maintenance::ack(tx, operation_id)
}

pub(super) fn expedite(tx: &Transaction<'_>, operation: Uuid, worker: Option<&str>) -> Result<bool> {
    Ok(tx.execute(
        "UPDATE rechecks SET next_ms=0 WHERE operation_id=?1 AND next_ms>0
         AND (?2 IS NULL OR EXISTS (SELECT 1 FROM threads t WHERE t.id=rechecks.thread_id
                              AND json_extract(t.spec,'$.workerStoreId')=?2))",
        params![operation, worker],
    )? != 0)
}

impl TurnScheduler {
    pub fn watch_cursor(&self, scope: &WatchScope) -> Result<Option<u64>> {
        ensure!(
            scope.domain_id == self.domain_id
                && valid_id(scope.worker_store_id)
                && !scope.owner.trim().is_empty(),
            "invalid watch scope"
        );
        let value: Option<String> = self
            .db
            .query_row(
                "SELECT cursor FROM watch_cursors WHERE worker_store_id=? AND owner=?",
                params![scope.worker_store_id, scope.owner],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value.map(|s| s.parse()).transpose()?)
    }

    /// Pin this single-Worker runtime before dispatch. A failed writer cannot mark itself
    /// clean, even if neither side could persist the user's emergency Cancel.
    pub fn begin_runtime(&mut self, scope: &WatchScope) -> Result<()> {
        self.pin_runtime(scope, None)
    }

    /// The Worker issues one persistent generation per acquisition, not per renewal.
    /// A skipped grant can mean a second copy acted even if all receipts were ACKed.
    pub fn begin_controlled_runtime(
        &mut self,
        scope: &WatchScope,
        delivery: Delivery,
        parallel_sessions: bool,
    ) -> Result<()> {
        self.check_delivery(delivery)?;
        ensure!(
            delivery.control_generation != 0,
            "invalid control generation"
        );
        self.pin_runtime(scope, Some(delivery.control_generation))?;
        self.control_generation = Some(delivery.control_generation);
        if !parallel_sessions {
            self.active_limit = 1;
        }
        Ok(())
    }

    fn pin_runtime(&mut self, scope: &WatchScope, generation: Option<u64>) -> Result<()> {
        self.watch_cursor(scope)?;
        self.write(|tx| {
            tx.execute(
                "INSERT OR IGNORE INTO runtime_guard(singleton,worker_store_id,owner,dirty) VALUES(1,?,?,0)",
                params![scope.worker_store_id, scope.owner],
            )?;
            let (dirty, prior): (bool, Option<String>) = tx.query_row(
                "SELECT dirty,control_generation FROM runtime_guard WHERE worker_store_id=? AND owner=?",
                params![scope.worker_store_id, scope.owner], |r| Ok((r.get(0)?, r.get(1)?)),
            ).optional()?.ok_or_else(|| anyhow::anyhow!("runtime owner or Worker changed"))?;
            if let Some(prior) = prior {
                ensure!(generation.is_some() && prior.parse::<u64>()?.checked_add(1) == generation,
                    "unexpected Worker control generation; manual reconciliation required");
            }
            if dirty {
                // Preserve the actual Turn outcome. Only a new Resume / ResumeQueue may
                // restart automation when the previous controller couldn't report its intent.
                let paused = tx.prepare("UPDATE runs SET state='pausing' WHERE state IN ('running','waiting') RETURNING id")?
                    .query_map([], |r| r.get::<_,Uuid>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
                for &run in &paused {
                    run_state::pause_at_boundary(tx,run)?;
                }
                let held = tx.execute("UPDATE threads SET queue_revision=queue_revision+1 WHERE id IN
                    (SELECT thread_id FROM runs WHERE state='queued' AND after_stop IS NULL)", [])?;
                tx.execute("UPDATE runs SET state='held' WHERE state='queued' AND after_stop IS NULL", [])?;
                if held != 0 || !paused.is_empty() {
                    advance(tx)?;
                }
            }
            tx.execute("UPDATE runtime_guard SET dirty=1,control_generation=?", [generation.map(|n| n.to_string())])?;
            Ok(())
        })
    }

    pub fn finish_runtime(&mut self) -> Result<()> {
        self.write(|tx| {
            tx.execute("UPDATE runtime_guard SET dirty=0", [])?;
            Ok(())
        })
    }

    /// A frozen writer may still read the exact execution to stop. Never infer a target from focus.
    pub fn emergency_target(
        &self,
        domain: Uuid,
        thread: Uuid,
        run: Uuid,
        start: Uuid,
    ) -> Result<Target> {
        ensure!(
            self.frozen && domain == self.domain_id,
            "emergency stop unavailable"
        );
        let target: String = self.db.query_row(
            "SELECT t.target FROM threads t JOIN runs r ON r.thread_id=t.id JOIN turns e ON e.run_id=r.id
             WHERE t.id=? AND r.id=? AND e.start_id=? AND r.foreground=1
               AND (e.settled=0 OR e.turn_id=r.next_after_turn_id)",
            [thread,run,start], |r|r.get(0))?;
        Ok(serde_json::from_str(&target)?)
    }

    pub fn record_watch(
        &mut self,
        scope: &WatchScope,
        cursor: u64,
        operations: &[Uuid],
    ) -> Result<()> {
        self.record_inventory(scope, cursor, operations, &[])
    }

    /// Only a durable emergency receipt in a complete snapshot may invalidate a plan.
    /// Neither the snapshot nor the stream can certify release or reset a budget.
    pub fn record_inventory(
        &mut self,
        scope: &WatchScope,
        cursor: u64,
        operations: &[Uuid],
        emergency_starts: &[Uuid],
    ) -> Result<()> {
        self.apply_inventory(scope, cursor, operations, emergency_starts, None)
    }

    /// A complete Worker snapshot must not reveal writes missing from this copy
    /// of the scheduler. Only a verified emergency Cancel can lack a local claim.
    pub fn record_worker_inventory(
        &mut self,
        scope: &WatchScope,
        cursor: u64,
        inventory: &WorkerInventory,
    ) -> Result<()> {
        self.apply_inventory(
            scope,
            cursor,
            &inventory.operations,
            &inventory.emergency_starts,
            Some(&inventory.emergency_cancels),
        )
    }

    fn apply_inventory(
        &mut self,
        scope: &WatchScope,
        cursor: u64,
        operations: &[Uuid],
        emergency_starts: &[Uuid],
        cancels: Option<&[EmergencyCancel]>,
    ) -> Result<()> {
        ensure!(
            self.watch_cursor(scope)?.is_none_or(|old| cursor >= old),
            "Worker cursor regressed"
        );
        self.write(|tx| {
            let worker = scope.worker_store_id.to_string();
            let mut changed = false;
            if cancels.is_some() || !emergency_starts.is_empty() {
                ensure!(tx.prepare("SELECT 1 FROM runtime_guard WHERE worker_store_id=? AND owner=? AND dirty=1")?
                    .exists(params![scope.worker_store_id,scope.owner])?, "wrong emergency scope");
            }
            let cancels_iter = cancels.unwrap_or_default().iter().map(|c| &c.target_start_id);
            if let Some(receipts) = cancels {
                for &receipt in receipts {
                    import_cancel(tx,&worker,receipt)?;
                }
                let mut known = tx.prepare("SELECT 1 FROM operations o LEFT JOIN runs r ON r.id=o.run_id
                    JOIN threads t ON t.id=coalesce(o.thread_id,r.thread_id)
                    WHERE o.id=? AND o.delivery IS NOT NULL AND json_extract(t.spec,'$.workerStoreId')=?
                    AND (NOT ? OR o.kind='start')")?;
                for (ids, start_only) in [(operations, false), (emergency_starts, true)] {
                    for id in ids {
                        ensure!(known.exists(params![id,worker,start_only])?, "unrecognized Worker operation; reconcile possible scheduler rollback");
                    }
                }
            }
            for &start in emergency_starts.iter().chain(cancels_iter.clone()) {
                let active = tx.query_row(
                    "SELECT r.id,t.id,e.settled FROM turns e JOIN runs r ON r.id=e.run_id JOIN threads t ON t.id=r.thread_id
                     WHERE e.start_id=? AND r.foreground=1 AND NOT r.stopping AND json_extract(t.spec,'$.workerStoreId')=?
                       AND (e.settled=0 OR e.turn_id=r.next_after_turn_id OR e.start_id=r.waiting_start_id)",
                    params![start,worker],|r|Ok((r.get::<_,Uuid>(0)?,r.get::<_,Uuid>(1)?,r.get::<_,bool>(2)?))).optional()?;
                if let Some((run,thread,settled)) = active {
                    commands::hold_queue(tx,thread,run)?;
                    permissions::revoke(tx,start)?;
                    run_state::settle(tx,run,true,settled.then_some(RunState::Stopped))?;
                    queue_changed(tx,thread)?;
                    changed = true;
                }
            }
            for &operation in operations.iter().chain(emergency_starts).chain(cancels_iter) {
                changed |= expedite(tx, operation, Some(&worker))?;
            }
            if changed {
                advance(tx)?;
            }
            tx.execute(
                "INSERT INTO watch_cursors VALUES(?,?,?) ON CONFLICT(worker_store_id,owner)
                 DO UPDATE SET cursor=excluded.cursor",
                params![scope.worker_store_id, scope.owner, cursor.to_string()],
            )?;
            Ok(())
        })
    }

    pub fn recheck(&self, thread: Uuid) -> Result<Option<Recheck>> {
        self.operation_check(thread, None)
    }

    pub(super) fn operation_check(
        &self,
        thread: Uuid,
        operation: Option<Uuid>,
    ) -> Result<Option<Recheck>> {
        Ok(self
            .db
            .query_row(
                "SELECT operation_id,attempts,next_ms,deadline_ms FROM rechecks c JOIN operations o ON o.id=c.operation_id
                 WHERE c.thread_id=?1 AND ((?2 IS NULL AND o.kind IN ('open','start')) OR c.operation_id=?2)",
                params![thread, operation],
                |r| {
                    Ok(Recheck {
                        operation_id: r.get(0)?,
                        attempts: r.get(1)?,
                        next_ms: r.get(2)?,
                        deadline_ms: r.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    /// Spend the query attempt before sending it. A crash may cost one probe,
    /// but cannot renew the budget or turn an unknown write into a new Start.
    pub fn reserve_recheck(&mut self, thread: Uuid, operation: Uuid, now_ms: i64) -> Result<bool> {
        let previous = self.operation_check(thread, Some(operation))?;
        if let Some(check) = &previous
            && check.next_ms.is_none_or(|due| now_ms < due)
        {
            return Ok(false);
        }
        self.write(|tx| {
            ensure!(tx.prepare(
                "SELECT 1 FROM operations o JOIN threads t ON t.id=? LEFT JOIN runs r ON r.id=o.run_id
                 WHERE o.id=? AND ((o.kind='open' AND o.thread_id=t.id AND t.target IS NULL AND t.open_error IS NULL)
                    OR (o.kind IN ('cancel','close','ack') AND o.delivery IS NOT NULL AND o.result IS NULL
                        AND coalesce(o.thread_id,r.thread_id)=t.id)
                    OR (o.kind='permission' AND r.thread_id=t.id AND EXISTS
                        (SELECT 1 FROM permissions WHERE operation_id=o.id AND state='unconfirmed'))
                    OR (o.kind='start' AND r.thread_id=t.id AND r.foreground=1
                        AND EXISTS(SELECT 1 FROM turns e LEFT JOIN operations c ON c.id=e.cancel_id
                            WHERE e.start_id=o.id AND e.settled=0 AND (e.cancel_id IS NULL OR c.delivery IS NOT NULL))))"
            )?.exists([thread,operation])?, "operation is not awaiting reconciliation");
            let (attempts, deadline) = previous.map_or((0, now_ms.saturating_add(DEADLINE_MS)), |p| (p.attempts, p.deadline_ms));
            let allowed = attempts < MAX_PROBES && now_ms < deadline;
            let delay = (250_i64 << attempts.min(6)).min(10_000);
            let next = allowed.then(|| now_ms.saturating_add(delay).min(deadline));
            tx.execute(
                "INSERT INTO rechecks(thread_id,operation_id,attempts,next_ms,deadline_ms) VALUES(?,?,?,?,?)
                 ON CONFLICT(operation_id) DO UPDATE SET attempts=excluded.attempts,next_ms=excluded.next_ms",
                params![thread,operation,attempts + u32::from(allowed),next,deadline],
            )?;
            if allowed && tx.prepare("SELECT 1 FROM operations WHERE id=? AND kind IN ('open','start')")?.exists([operation])? {
                admission::served(tx, thread)?;
            }
            advance(tx)?;
            Ok(allowed)
        })
    }

    /// A notification is only a hint to query the matching operation sooner.
    /// It cannot certify release, change the budget, or unblock manual review.
    pub fn expedite_recheck(&mut self, domain: Uuid, operation: Uuid) -> Result<bool> {
        ensure!(domain == self.domain_id, "wrong domain");
        self.write(|tx| {
            let changed = expedite(tx, operation, None)?;
            if changed {
                advance(tx)?;
            }
            Ok(changed)
        })
    }

    pub fn set_blocked(&mut self, thread: Uuid, reason: Option<&'static str>) -> Result<()> {
        self.write(|tx| {
            if tx.execute(
                "UPDATE threads SET blocked_reason=?1 WHERE id=?2 AND blocked_reason IS NOT ?1",
                params![reason, thread],
            )? != 0
            {
                advance(tx)?;
            }
            Ok(())
        })
    }
}
